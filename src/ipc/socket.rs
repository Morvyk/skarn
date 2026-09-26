//! Where the IPC socket lives, and the checks that make it safe to put it there (02 §3.1).
//!
//! The socket is `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`. Everything the kernel checks
//! for a Unix socket is the permission of the directories on its path, so the runtime directory
//! must be ours and closed to everybody else (the XDG Base Directory spec: "MUST be owned by the
//! user … access mode MUST be 0700"), and so must `skarn/` inside it, which Skarn creates and
//! repairs. A runtime directory that fails the checks switches the IPC off rather than exposing
//! the socket: any other user who could reach it could drive the desktop.
//!
//! A socket left behind by a Skarn that crashed is replaced; one something still listens on is
//! never taken over (impossible while the Wayland display name is unique, so that is an error).
//! [`IpcSocket`] unlinks its path when dropped only while the path is still the socket it bound,
//! so an instance never removes another's.

use std::{
    fmt, io,
    os::{fd::OwnedFd, unix::net::UnixListener},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{FileType, Mode, OFlags},
    io::Errno,
    net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
};
use tracing::warn;

/// The longest socket path `sun_path` holds (108 bytes with the terminating NUL).
const MAX_SOCKET_PATH: usize = 107;

/// The listen backlog: connections the kernel queues before Skarn accepts them.
const BACKLOG: i32 = 32;

/// Why the socket could not be put in place. Every one of them leaves the IPC off.
#[derive(Debug)]
pub enum SocketError {
    /// `XDG_RUNTIME_DIR` is unset or empty.
    NoRuntimeDir,
    /// `XDG_RUNTIME_DIR` is not an absolute path.
    RelativeRuntimeDir(PathBuf),
    /// The Wayland display name holds a `/`.
    BadDisplayName(String),
    /// The runtime directory belongs to another user.
    RuntimeDirOwner { uid: u32 },
    /// Other users have some access to the runtime directory.
    RuntimeDirMode { mode: u32 },
    /// `skarn/` in the runtime directory is not a directory (a symbolic link, a file).
    NotADirectory(PathBuf),
    /// `skarn/` belongs to another user.
    DirOwner { uid: u32 },
    /// The socket path does not fit `sun_path`.
    PathTooLong(PathBuf),
    /// Something listens on the socket path already.
    InUse(PathBuf),
    /// A system call failed (what Skarn was doing, and the error).
    Io(&'static str, io::Error),
}

impl fmt::Display for SocketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SocketError::NoRuntimeDir => f.write_str("XDG_RUNTIME_DIR is not set"),
            SocketError::RelativeRuntimeDir(dir) => {
                write!(f, "XDG_RUNTIME_DIR ({}) is not an absolute path", dir.display())
            }
            SocketError::BadDisplayName(name) => write!(f, "the display name {name:?} holds a '/'"),
            SocketError::RuntimeDirOwner { uid } => {
                write!(f, "XDG_RUNTIME_DIR belongs to uid {uid}, not to this user")
            }
            SocketError::RuntimeDirMode { mode } => write!(
                f,
                "XDG_RUNTIME_DIR has mode {mode:04o}: other users may enter it (it must be 0700)"
            ),
            SocketError::NotADirectory(path) => write!(f, "{} is not a directory", path.display()),
            SocketError::DirOwner { uid } => write!(f, "the skarn runtime directory belongs to uid {uid}"),
            SocketError::PathTooLong(path) => {
                write!(
                    f,
                    "the socket path {} is longer than {MAX_SOCKET_PATH} bytes",
                    path.display()
                )
            }
            SocketError::InUse(path) => write!(f, "another process listens on {}", path.display()),
            SocketError::Io(what, err) => write!(f, "cannot {what}: {err}"),
        }
    }
}

impl std::error::Error for SocketError {}

fn io_error(what: &'static str) -> impl FnOnce(Errno) -> SocketError {
    move |errno| SocketError::Io(what, errno.into())
}

/// The bound socket: its path, and the inode it bound there.
#[derive(Debug)]
pub struct IpcSocket {
    /// The listening socket, until the event loop takes it ([`IpcSocket::take_listener`]).
    listener: Option<UnixListener>,
    path: PathBuf,
    /// `st_dev` and `st_ino` of the socket file right after binding.
    inode: (u64, u64),
}

impl IpcSocket {
    /// Binds `runtime_dir/skarn/<display>.sock` for the user `euid` (02 §3.1): the checks (every
    /// directory must be `euid`'s; tests pass another uid to see directories that belong to
    /// somebody else), the directory, the stale-socket rule, mode 0600, and a non-blocking,
    /// close-on-exec listener.
    pub fn bind(runtime_dir: Option<&Path>, display: &str, euid: u32) -> Result<IpcSocket, SocketError> {
        if display.contains('/') || display.is_empty() {
            return Err(SocketError::BadDisplayName(display.to_owned()));
        }
        let runtime_dir = match runtime_dir {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => return Err(SocketError::NoRuntimeDir),
        };
        if !runtime_dir.is_absolute() {
            return Err(SocketError::RelativeRuntimeDir(runtime_dir.to_owned()));
        }

        let runtime = rustix::fs::open(
            runtime_dir,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error("open XDG_RUNTIME_DIR"))?;
        let stat = rustix::fs::fstat(&runtime).map_err(io_error("stat XDG_RUNTIME_DIR"))?;
        if stat.st_uid != euid {
            return Err(SocketError::RuntimeDirOwner { uid: stat.st_uid });
        }
        if stat.st_mode & 0o077 != 0 {
            return Err(SocketError::RuntimeDirMode {
                mode: stat.st_mode & 0o7777,
            });
        }

        let dir_path = runtime_dir.join("skarn");
        match rustix::fs::mkdirat(&runtime, "skarn", Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(errno) => return Err(io_error("create the skarn runtime directory")(errno)),
        }
        // Not O_PATH, so that its mode can be repaired through the descriptor; O_NOFOLLOW
        // refuses a symbolic link planted in its place.
        let dir = match rustix::fs::openat(
            &runtime,
            "skarn",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(dir) => dir,
            Err(Errno::LOOP | Errno::NOTDIR) => return Err(SocketError::NotADirectory(dir_path)),
            Err(errno) => return Err(io_error("open the skarn runtime directory")(errno)),
        };
        let stat = rustix::fs::fstat(&dir).map_err(io_error("stat the skarn runtime directory"))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(SocketError::NotADirectory(dir_path));
        }
        if stat.st_uid != euid {
            return Err(SocketError::DirOwner { uid: stat.st_uid });
        }
        if stat.st_mode & 0o077 != 0 {
            // Ours, and inside a directory only we can enter: safe to repair.
            warn!(
                dir = %dir_path.display(),
                mode = format_args!("{:04o}", stat.st_mode & 0o7777),
                "the skarn runtime directory was open to other users; setting it to 0700"
            );
            rustix::fs::fchmod(&dir, Mode::from_raw_mode(0o700))
                .map_err(io_error("set the mode of the skarn runtime directory"))?;
        }

        let path = dir_path.join(format!("{display}.sock"));
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(SocketError::PathTooLong(path));
        }
        let listener = match listen_at(&path) {
            Ok(listener) => listener,
            Err(Errno::ADDRINUSE) => {
                if connects(&path) {
                    return Err(SocketError::InUse(path));
                }
                // Left behind by a Skarn that did not exit cleanly: nobody listens on it.
                match rustix::fs::unlink(&path) {
                    Ok(()) | Err(Errno::NOENT) => {}
                    Err(errno) => return Err(io_error("remove a stale socket")(errno)),
                }
                listen_at(&path).map_err(io_error("bind the socket"))?
            }
            Err(errno) => return Err(io_error("bind the socket")(errno)),
        };
        let stat = rustix::fs::stat(&path).map_err(io_error("stat the socket"))?;
        Ok(IpcSocket {
            listener: Some(listener),
            path,
            inode: (stat.st_dev, stat.st_ino),
        })
    }

    /// The socket's path (`SKARN_SOCKET`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hands the listening socket to the event loop (once).
    pub fn take_listener(&mut self) -> Option<UnixListener> {
        self.listener.take()
    }
}

impl Drop for IpcSocket {
    /// Unlinks the path while it is still the socket this bound: a second instance that bound
    /// the same path after this one's was removed keeps its socket.
    fn drop(&mut self) {
        match rustix::fs::stat(&self.path) {
            Ok(stat) if (stat.st_dev, stat.st_ino) == self.inode => {
                if let Err(err) = rustix::fs::unlink(&self.path) {
                    warn!(path = %self.path.display(), "cannot remove the IPC socket: {err}");
                }
            }
            _ => {}
        }
    }
}

/// A listening socket bound at `path`: mode 0600 before anything can connect, then listening
/// with [`BACKLOG`], non-blocking and close-on-exec.
fn listen_at(path: &Path) -> Result<UnixListener, Errno> {
    let socket: OwnedFd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    let address = SocketAddrUnix::new(path)?;
    rustix::net::bind(&socket, &address)?;
    if let Err(errno) =
        rustix::fs::chmod(path, Mode::from_raw_mode(0o600)).and_then(|()| rustix::net::listen(&socket, BACKLOG))
    {
        let _ = rustix::fs::unlink(path);
        return Err(errno);
    }
    Ok(UnixListener::from(socket))
}

/// Whether something listens on `path`: a connection is accepted into its backlog. A refused
/// or missing socket is stale.
fn connects(path: &Path) -> bool {
    let Ok(socket) = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)
    else {
        return false;
    };
    let Ok(address) = SocketAddrUnix::new(path) else {
        return false;
    };
    rustix::net::connect(&socket, &address).is_ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::{
        fs::{symlink, MetadataExt, PermissionsExt},
        net::UnixStream,
    };

    use super::*;

    /// A fresh 0700 directory standing in for `XDG_RUNTIME_DIR`, removed when dropped.
    pub(crate) struct RuntimeDir(pub PathBuf);

    impl RuntimeDir {
        pub(crate) fn new(name: &str) -> RuntimeDir {
            // Short: the socket path must fit sun_path.
            let dir = std::env::temp_dir().join(format!("sk-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            RuntimeDir(dir)
        }
    }

    impl Drop for RuntimeDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn euid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[test]
    fn binds_a_0600_socket_in_a_0700_directory() {
        let runtime = RuntimeDir::new("bind");
        let mut socket = IpcSocket::bind(Some(&runtime.0), "wayland-7", euid()).unwrap();
        assert_eq!(socket.path(), runtime.0.join("skarn/wayland-7.sock"));
        let dir = std::fs::metadata(runtime.0.join("skarn")).unwrap();
        assert_eq!(dir.mode() & 0o7777, 0o700);
        let file = std::fs::symlink_metadata(socket.path()).unwrap();
        assert_eq!(file.mode() & 0o7777, 0o600);
        let listener = socket.take_listener().unwrap();
        let _client = UnixStream::connect(socket.path()).unwrap();
        assert!(listener.accept().is_ok());
        assert!(socket.take_listener().is_none(), "handed out once");
        let path = socket.path().to_owned();
        drop(socket);
        assert!(!path.exists(), "unlinked when dropped");
    }

    #[test]
    fn refuses_unsafe_or_missing_runtime_directories() {
        let runtime = RuntimeDir::new("unsafe");
        assert!(matches!(
            IpcSocket::bind(None, "wayland-1", euid()),
            Err(SocketError::NoRuntimeDir)
        ));
        assert!(matches!(
            IpcSocket::bind(Some(Path::new("")), "wayland-1", euid()),
            Err(SocketError::NoRuntimeDir)
        ));
        assert!(matches!(
            IpcSocket::bind(Some(Path::new("run/user/1000")), "wayland-1", euid()),
            Err(SocketError::RelativeRuntimeDir(_))
        ));
        assert!(matches!(
            IpcSocket::bind(Some(&runtime.0), "../wayland-1", euid()),
            Err(SocketError::BadDisplayName(_))
        ));

        // Somebody else's runtime directory (seen through another uid).
        assert!(matches!(
            IpcSocket::bind(Some(&runtime.0), "wayland-1", euid() + 1),
            Err(SocketError::RuntimeDirOwner { .. })
        ));

        // A runtime directory others can enter.
        std::fs::set_permissions(&runtime.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap_err();
        assert!(matches!(err, SocketError::RuntimeDirMode { mode: 0o755 }), "{err}");
        std::fs::set_permissions(&runtime.0, std::fs::Permissions::from_mode(0o700)).unwrap();

        // `skarn/` replaced by a symbolic link (to a directory the attacker controls).
        let elsewhere = RuntimeDir::new("elsewhere");
        symlink(&elsewhere.0, runtime.0.join("skarn")).unwrap();
        let err = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap_err();
        assert!(matches!(err, SocketError::NotADirectory(_)), "{err}");
        assert!(
            std::fs::read_dir(&elsewhere.0).unwrap().next().is_none(),
            "nothing bound there"
        );
        std::fs::remove_file(runtime.0.join("skarn")).unwrap();

        // `skarn/` as a plain file.
        std::fs::write(runtime.0.join("skarn"), b"").unwrap();
        assert!(matches!(
            IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()),
            Err(SocketError::NotADirectory(_))
        ));
        std::fs::remove_file(runtime.0.join("skarn")).unwrap();

        // A path that does not fit sun_path.
        let long = "w".repeat(100);
        assert!(matches!(
            IpcSocket::bind(Some(&runtime.0), &long, euid()),
            Err(SocketError::PathTooLong(_))
        ));
    }

    #[test]
    fn repairs_the_mode_of_its_own_directory() {
        let runtime = RuntimeDir::new("repair");
        std::fs::create_dir(runtime.0.join("skarn")).unwrap();
        std::fs::set_permissions(runtime.0.join("skarn"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let _socket = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap();
        assert_eq!(
            std::fs::metadata(runtime.0.join("skarn")).unwrap().mode() & 0o7777,
            0o700
        );
    }

    #[test]
    fn a_stale_socket_is_replaced_and_a_live_one_refused() {
        let runtime = RuntimeDir::new("stale");
        std::fs::create_dir(runtime.0.join("skarn")).unwrap();
        std::fs::set_permissions(runtime.0.join("skarn"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = runtime.0.join("skarn/wayland-1.sock");
        // A listener that went away without unlinking: std leaves the file behind.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let mut socket = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap();
        let listener = socket.take_listener().unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        assert!(listener.accept().is_ok(), "the new socket answers");

        // A second instance on the same path finds the first one listening.
        let err = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap_err();
        assert!(matches!(err, SocketError::InUse(_)), "{err}");
        assert!(path.exists(), "the live socket stays");
        drop(listener);
    }

    #[test]
    fn only_its_own_inode_is_unlinked() {
        let runtime = RuntimeDir::new("inode");
        let first = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap();
        let path = first.path().to_owned();
        // Something else took the path over (the first socket was removed meanwhile).
        std::fs::remove_file(&path).unwrap();
        let second = IpcSocket::bind(Some(&runtime.0), "wayland-1", euid()).unwrap();
        drop(first);
        assert!(path.exists(), "the first socket leaves the second one's file alone");
        drop(second);
        assert!(!path.exists());
    }
}
