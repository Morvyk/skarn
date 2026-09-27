//! The entry checks (01 §3.2): whoever started skarn-auth must be the Skarn that owns its link.
//!
//! Skarn spawns it with `SKARN_HELPER_FD` naming its end of a socket pair and `SKARN_PID` holding
//! Skarn's pid. Before anything else skarn-auth asks for SIGTERM when its parent dies, leaves
//! quietly if the parent already died (it would be an orphan nobody talks to), and checks that the
//! fd is an `AF_UNIX` `SOCK_SEQPACKET` socket whose peer is that pid. Every other inherited fd is
//! marked close-on-exec, so PAM's children (`unix_chkpwd`, `pam_exec`'s programs) inherit none.

use std::fmt;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

use rustix::net::{AddressFamily, SocketType};
use rustix::process::Signal;

/// The variable naming the link's fd (Skarn's `HELPER_FD_ENV`).
pub const HELPER_FD_ENV: &str = "SKARN_HELPER_FD";

/// The variable holding Skarn's pid (Skarn's `PID_ENV`).
pub const PID_ENV: &str = "SKARN_PID";

/// The link, checked.
#[derive(Debug)]
pub struct Link {
    pub socket: OwnedFd,
    /// The pid at the other end, which Skarn's `Hello` must name.
    pub skarn_pid: u32,
}

/// Why skarn-auth cannot run.
#[derive(Debug, PartialEq, Eq)]
pub enum EntryError {
    /// The parent is not Skarn any more: Skarn died before the death signal was set. Not an
    /// error: skarn-auth leaves with status 0.
    Orphaned,
    /// A variable is missing or not a number.
    Variable(&'static str),
    /// The fd is not a socket of the right kind.
    NotALink(String),
    /// The socket's peer is not Skarn.
    WrongPeer { peer: Option<u32>, skarn: u32 },
}

impl fmt::Display for EntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntryError::Orphaned => f.write_str("Skarn is gone"),
            EntryError::Variable(name) => write!(
                f,
                "{name} is missing or invalid: skarn-auth is started by Skarn, not by hand"
            ),
            EntryError::NotALink(why) => write!(f, "{HELPER_FD_ENV} is not Skarn's link: {why}"),
            EntryError::WrongPeer { peer, skarn } => match peer {
                Some(peer) => write!(f, "the link's peer is pid {peer}, not Skarn's pid {skarn}"),
                None => write!(f, "the link's peer has no pid, not Skarn's pid {skarn}"),
            },
        }
    }
}

impl std::error::Error for EntryError {}

/// Runs the checks in order and returns the link. Must run while the process has one thread.
pub fn take_link() -> Result<Link, EntryError> {
    let skarn = number(PID_ENV)?;
    let fd = RawFd::try_from(number(HELPER_FD_ENV)?).map_err(|_| EntryError::Variable(HELPER_FD_ENV))?;

    // First the death signal, then the parent check: a Skarn dying in between is caught by one of
    // the two.
    let _ = rustix::process::set_parent_process_death_signal(Some(Signal::TERM));
    if rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32) != Some(skarn) {
        return Err(EntryError::Orphaned);
    }
    if fd < 3 {
        return Err(EntryError::NotALink(format!("fd {fd} is a standard stream")));
    }
    // Checked before it is owned: an fd that is not open must not be closed later as ours.
    // SAFETY: `fcntl(F_GETFD)` on any number is harmless; it fails with EBADF when not open.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(EntryError::NotALink(format!("fd {fd} is not open")));
    }
    // SAFETY: the fd is open and was handed to this process for it alone (Skarn closed its copy).
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    check_link(&socket, skarn)?;

    // Every fd from 3 up, the link included, is closed on exec: PAM runs setuid helpers and
    // `pam_exec` programs, which must inherit nothing of ours.
    // SAFETY: close_range only sets flags here (CLOSE_RANGE_CLOEXEC).
    let _ = unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as i32) };
    Ok(Link {
        socket,
        skarn_pid: skarn,
    })
}

/// Checks that `socket` is an `AF_UNIX` `SOCK_SEQPACKET` socket whose peer is `skarn`.
pub fn check_link(socket: &OwnedFd, skarn: u32) -> Result<(), EntryError> {
    let not = |what: &str, err: rustix::io::Errno| EntryError::NotALink(format!("{what}: {err}"));
    let kind = rustix::net::sockopt::socket_type(socket).map_err(|err| not("not a socket", err))?;
    if kind != SocketType::SEQPACKET {
        return Err(EntryError::NotALink(format!("a {kind:?} socket, not SOCK_SEQPACKET")));
    }
    let domain = rustix::net::sockopt::socket_domain(socket).map_err(|err| not("no domain", err))?;
    if domain != AddressFamily::UNIX {
        return Err(EntryError::NotALink(format!("a {domain:?} socket, not AF_UNIX")));
    }
    let cred = rustix::net::sockopt::socket_peercred(socket).map_err(|err| not("no peer credentials", err))?;
    let peer = Some(cred.pid.as_raw_nonzero().get() as u32);
    if peer != Some(skarn) {
        return Err(EntryError::WrongPeer { peer, skarn });
    }
    Ok(())
}

fn number(name: &'static str) -> Result<u32, EntryError> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or(EntryError::Variable(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::SocketFlags;

    fn me() -> u32 {
        std::process::id()
    }

    #[test]
    fn a_seqpacket_pair_made_by_this_process_is_its_link() {
        let (a, _b) =
            rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None).unwrap();
        assert_eq!(check_link(&a, me()), Ok(()));
        assert_eq!(
            check_link(&a, me() + 1),
            Err(EntryError::WrongPeer {
                peer: Some(me()),
                skarn: me() + 1
            })
        );
    }

    #[test]
    fn other_sockets_and_files_are_refused() {
        let (a, _b) =
            rustix::net::socketpair(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
        assert!(matches!(check_link(&a, me()), Err(EntryError::NotALink(why)) if why.contains("SOCK_SEQPACKET")));
        let file = OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        assert!(matches!(check_link(&file, me()), Err(EntryError::NotALink(why)) if why.contains("not a socket")));
    }
}
