//! The helper's end of the link (01 §3.2, §4.4, §5.1): the entry checks on the inherited socket,
//! the blocking read of Skarn's `Hello` before any thread exists (contract A28), the answering
//! `Hello`, and the dispatch of Skarn's messages to the services.
//!
//! Anything Skarn sends that breaks the protocol (a framing or decoding error, a broken bound, a
//! second `Hello`) ends the helper with [`Exit::Fatal`]: Skarn sees the link close and its policy
//! restarts the helper, as for a crash (01 §4.5).

use std::fmt;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::net::{AddressFamily, RecvFlags, SocketType};
use skarn_panel_proto::panel::{HelperHello, Service, SkarnHello, ToHelper, ToSkarn};
use skarn_panel_proto::wire::{self, Received, Receiver, WireError};
use skarn_panel_proto::{AsyncLink, BUILD_ID, BuildId, Validate};
use tokio::sync::mpsc;

use crate::services::{Notice, Router, Shared};
use crate::{Exit, ImageNotice, VERSION};

/// The variable naming the helper's end of the link (set by Skarn's `spawn_helper`).
pub const HELPER_FD_ENV: &str = "SKARN_HELPER_FD";

/// The variable holding Skarn's pid.
pub const PID_ENV: &str = "SKARN_PID";

/// How long the helper waits for Skarn's `Hello`, which Skarn writes right after the spawn.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// Entry checks
// ---------------------------------------------------------------------------------------------

/// Why the entry checks stopped the helper.
#[derive(Debug, PartialEq, Eq)]
pub enum EntryError {
    /// Skarn died before the death signal was set: nobody is left to serve (exit 0).
    Orphaned,
    /// Not started by Skarn, or not with a usable link (exit 2).
    CannotRun(String),
}

impl fmt::Display for EntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntryError::Orphaned => f.write_str("Skarn exited before the helper started"),
            EntryError::CannotRun(why) => f.write_str(why),
        }
    }
}

/// The first thing `main` does (01 §3.2): asks for SIGTERM when Skarn dies, checks that Skarn is
/// still the parent, takes the link fd named by `SKARN_HELPER_FD` after checking it is an
/// `AF_UNIX` `SOCK_SEQPACKET` socket whose peer is Skarn, and marks every other inherited fd
/// close-on-exec, so no program the helper runs inherits anything of Skarn's.
///
/// Doing the death signal here, not in a `pre_exec` of Skarn's, keeps Skarn's spawn on
/// `posix_spawn`; the parent check afterwards closes the window in which Skarn could have died.
pub fn entry_checks() -> Result<OwnedFd, EntryError> {
    rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))
        .map_err(|err| EntryError::CannotRun(format!("cannot set the parent death signal: {err}")))?;
    let skarn = parse_pid(std::env::var(PID_ENV).ok().as_deref())
        .ok_or_else(|| EntryError::CannotRun(format!("must be started by Skarn: {PID_ENV} is not a pid")))?;
    if rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32) != Some(skarn) {
        return Err(EntryError::Orphaned);
    }
    let raw = parse_fd(std::env::var(HELPER_FD_ENV).ok().as_deref())
        .ok_or_else(|| EntryError::CannotRun(format!("must be started by Skarn: {HELPER_FD_ENV} is not an fd")))?;
    // SAFETY: only checked, not owned, until the checks pass; `fcntl` fails on a closed number.
    let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };
    rustix::io::fcntl_getfd(borrowed)
        .map_err(|err| EntryError::CannotRun(format!("{HELPER_FD_ENV}={raw} is not open: {err}")))?;
    check_link(borrowed, skarn).map_err(EntryError::CannotRun)?;
    // SAFETY: the fd is open, a socket to Skarn, and nothing else in this process refers to it.
    let link = unsafe { OwnedFd::from_raw_fd(raw) };
    rustix::io::fcntl_setfd(&link, rustix::io::FdFlags::CLOEXEC)
        .map_err(|err| EntryError::CannotRun(format!("cannot make the link close-on-exec: {err}")))?;
    close_range_cloexec();
    Ok(link)
}

/// Whether `socket` is a link to `skarn`: `AF_UNIX`, `SOCK_SEQPACKET`, its peer's pid Skarn's.
pub fn check_link(socket: BorrowedFd<'_>, skarn: u32) -> Result<(), String> {
    let domain =
        rustix::net::sockopt::socket_domain(socket).map_err(|err| format!("{HELPER_FD_ENV} is not a socket: {err}"))?;
    let kind =
        rustix::net::sockopt::socket_type(socket).map_err(|err| format!("{HELPER_FD_ENV} is not a socket: {err}"))?;
    if domain != AddressFamily::UNIX || kind != SocketType::SEQPACKET {
        return Err(format!("{HELPER_FD_ENV} is not a Unix SOCK_SEQPACKET socket"));
    }
    let peer =
        rustix::net::sockopt::socket_peercred(socket).map_err(|err| format!("cannot read the link's peer: {err}"))?;
    let peer = peer.pid.as_raw_nonzero().get() as u32;
    if peer != skarn {
        return Err(format!("the link's peer is pid {peer}, not Skarn's {skarn}"));
    }
    Ok(())
}

fn parse_pid(value: Option<&str>) -> Option<u32> {
    value?.trim().parse().ok().filter(|pid| *pid > 0)
}

fn parse_fd(value: Option<&str>) -> Option<RawFd> {
    value?.trim().parse().ok().filter(|fd| *fd > 2)
}

/// Marks every fd from 3 up close-on-exec (the link already is).
fn close_range_cloexec() {
    // SAFETY: plain syscall; only flags change, no fd is closed.
    let result = unsafe { libc::close_range(3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) };
    if result != 0 {
        // Kernels before 5.11 lack the flag: the inherited fds stay as they are, which only
        // matters for the programs the helper runs.
        eprintln!(
            "skarn-panel-helper: close_range(CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The handshake
// ---------------------------------------------------------------------------------------------

/// Why Skarn's `Hello` did not come.
#[derive(Debug)]
pub enum HelloError {
    /// Skarn was built from another tree (exit 2).
    Mismatch { ours: BuildId, skarn: BuildId },
    /// The first message was not a valid `Hello` (exit 2: the two ends cannot talk).
    Invalid(String),
    /// Nothing within the timeout (exit 1: Skarn's own timeout restarts the helper).
    Timeout,
    /// Skarn closed the link first (exit 0).
    Closed,
}

impl HelloError {
    /// How `main` ends for this error.
    pub fn exit(&self) -> Exit {
        match self {
            HelloError::Mismatch { .. } | HelloError::Invalid(_) => Exit::CannotRun,
            HelloError::Timeout => Exit::Fatal,
            HelloError::Closed => Exit::Normal,
        }
    }
}

impl fmt::Display for HelloError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HelloError::Mismatch { ours, skarn } => write!(
                f,
                "skarn-panel-helper was built from another tree (build {ours}, skarn has {skarn}); \
                 rebuild with cargo build --workspace"
            ),
            HelloError::Invalid(why) => write!(f, "Skarn's first message is not a valid Hello: {why}"),
            HelloError::Timeout => write!(f, "no Hello from Skarn within {HELLO_TIMEOUT:?}"),
            HelloError::Closed => f.write_str("Skarn closed the link before its Hello"),
        }
    }
}

/// Reads Skarn's `Hello` from the (blocking or not) link, waiting at most `timeout` with `poll`:
/// no thread, no runtime (contract A28). The build id is compared on the raw bytes before the
/// message is decoded, so a Skarn from another tree, whose `Hello` may not even decode here, is
/// still told apart from a broken one. Reads only the `Hello`'s own packets: what Skarn sent after
/// it stays queued for the link.
pub fn read_hello(socket: impl AsFd, timeout: Duration) -> Result<SkarnHello, HelloError> {
    let deadline = Instant::now() + timeout;
    let mut rx = Receiver::new();
    let message = loop {
        match rx.recv(socket.as_fd(), RecvFlags::DONTWAIT) {
            Ok(Received::Message(message)) => break message,
            Ok(Received::Partial { .. }) => {}
            Ok(Received::WouldBlock) => wait_readable(socket.as_fd(), deadline)?,
            Ok(Received::Closed) | Err(WireError::Io(Errno::CONNRESET)) => return Err(HelloError::Closed),
            Err(err) => return Err(HelloError::Invalid(err.to_string())),
        }
    };
    if let Some(skarn) = hello_build(&message.bytes) {
        if skarn != BUILD_ID {
            return Err(HelloError::Mismatch { ours: BUILD_ID, skarn });
        }
    }
    let (msg, _fds) = wire::decode_message::<ToHelper>(message).map_err(|err| HelloError::Invalid(err.to_string()))?;
    let ToHelper::Hello(hello) = msg else {
        return Err(HelloError::Invalid(format!("a {} message came first", msg_kind(&msg))));
    };
    if hello.build != BUILD_ID {
        return Err(HelloError::Mismatch {
            ours: BUILD_ID,
            skarn: hello.build,
        });
    }
    hello.validate().map_err(|err| HelloError::Invalid(err.to_string()))?;
    Ok(hello)
}

fn msg_kind(msg: &ToHelper) -> &'static str {
    skarn_panel_proto::WireMessage::kind(msg)
}

/// The build id of a `ToHelper::Hello` payload: postcard writes the variant index (0, one byte)
/// and then `SkarnHello::build`, 16 raw bytes. `None` for any other message.
fn hello_build(payload: &[u8]) -> Option<BuildId> {
    match payload {
        [0, build @ ..] if build.len() >= 16 => Some(BuildId(build[..16].try_into().ok()?)),
        _ => None,
    }
}

fn wait_readable(socket: BorrowedFd<'_>, deadline: Instant) -> Result<(), HelloError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(HelloError::Timeout);
        }
        let timeout = Timespec::try_from(left).unwrap_or(Timespec {
            tv_sec: i64::MAX,
            tv_nsec: 0,
        });
        let mut fds = [PollFd::new(&socket, PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(HelloError::Timeout),
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(err) => return Err(HelloError::Invalid(format!("poll: {err}"))),
        }
    }
}

/// Sends the helper's `Hello` (01 §5.1): this build, this process, the services compiled in.
/// `false` when the link is already gone.
pub async fn answer_hello(link: &AsyncLink<ToHelper, ToSkarn>, services: Vec<Service>) -> bool {
    let hello = HelperHello {
        build: BUILD_ID,
        pid: std::process::id(),
        version: VERSION.to_owned(),
        services,
    };
    link.send(ToSkarn::Hello(hello), Vec::new()).await.is_ok()
}

// ---------------------------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------------------------

/// Serves Skarn's messages until the link ends ([`Exit::Normal`]), Skarn says `Shutdown`
/// ([`Exit::Normal`]), `stop` resolves ([`Exit::Normal`]) or Skarn breaks the protocol
/// ([`Exit::Fatal`]).
pub async fn dispatch(
    mut link: AsyncLink<ToHelper, ToSkarn>,
    shared: Shared,
    router: Router,
    images: mpsc::UnboundedSender<ImageNotice>,
    stop: impl std::future::Future<Output = ()>,
) -> Exit {
    tokio::pin!(stop);
    loop {
        let incoming = tokio::select! {
            incoming = link.recv() => incoming,
            () = &mut stop => return Exit::Normal,
        };
        let (msg, mut fds) = match incoming {
            None => {
                tracing::info!("Skarn closed the link");
                return Exit::Normal;
            }
            Some(Err(err)) => {
                tracing::warn!("protocol error from Skarn ({}): {err}", err.kind());
                return Exit::Fatal;
            }
            Some(Ok(incoming)) => (incoming.msg, incoming.fds),
        };
        if let Err(err) = msg.validate() {
            tracing::warn!(
                "protocol error from Skarn: a {} message breaks a bound: {err}",
                msg_kind(&msg)
            );
            return Exit::Fatal;
        }
        tracing::trace!(kind = msg_kind(&msg), "from Skarn");
        match msg {
            ToHelper::Hello(_) => {
                tracing::warn!("protocol error from Skarn: a second Hello");
                return Exit::Fatal;
            }
            ToHelper::Config(config) => {
                shared.config.send_replace(std::sync::Arc::new(config));
            }
            ToHelper::Sizes(sizes) => {
                shared.sizes.send_replace(sizes);
            }
            ToHelper::Watch(watch) => {
                shared.watch.send_replace(watch);
            }
            ToHelper::LockState { locked } => {
                shared.locked.send_replace(locked);
            }
            ToHelper::Request { req, body } => router.request(req, body),
            ToHelper::ImageRelease { ids } => {
                let _ = images.send(ImageNotice::Released(ids));
            }
            ToHelper::ImageWanted { ids } => {
                let _ = images.send(ImageNotice::Wanted(ids));
            }
            ToHelper::ClipboardOffered {
                serial,
                mime_types,
                source,
            } => router.notice(Notice::ClipboardOffered {
                serial,
                mime_types,
                source,
            }),
            ToHelper::ClipboardData { serial, mime_type } => {
                // The fd count was checked when the message was decoded.
                if let Some(pipe) = fds.pop() {
                    router.notice(Notice::ClipboardData {
                        serial,
                        mime_type,
                        pipe,
                    });
                }
            }
            ToHelper::ClipboardCleared => router.notice(Notice::ClipboardCleared),
            ToHelper::SleepLockReady { cookie } => router.notice(Notice::SleepLockReady { cookie }),
            ToHelper::NetConnectSecret { row, secret } => router.notice(Notice::NetConnectSecret { row, secret }),
            ToHelper::NetConnectHidden { ssid, security, secret } => {
                router.notice(Notice::NetConnectHidden { ssid, security, secret })
            }
            ToHelper::PromptSecret { prompt, secret } => router.notice(Notice::PromptSecret { prompt, secret }),
            ToHelper::Shutdown => {
                tracing::info!("Skarn asked the helper to shut down");
                return Exit::Normal;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, WatchSet};
    use skarn_panel_proto::testing::{Peer, socketpair};

    use super::*;

    pub(crate) fn hello(build: BuildId) -> SkarnHello {
        SkarnHello {
            build,
            skarn_pid: 1,
            config: PanelHelperConfig {
                favourites_file: PathBuf::from("/tmp/favourites.json"),
                calculator: Default::default(),
                currency_rates: false,
                weather: None,
                notifications: None,
                clipboard: None,
                wallpaper_folder: PathBuf::from("/tmp/w"),
                tray: false,
                gpu: Default::default(),
                sandbox: false,
                icon_theme: "breeze".into(),
                lock_on_sleep: false,
                lock_on_logind_request: false,
                network: None,
                bluetooth: None,
            },
            sizes: ImageSizes::default(),
            held_images: Vec::new(),
            locked: false,
            watch: WatchSet::empty(),
        }
    }

    #[test]
    fn the_hello_is_read_without_a_runtime() {
        let (peer, ours) = Peer::pair().unwrap();
        peer.send(&ToHelper::Hello(hello(BUILD_ID)), Vec::new()).unwrap();
        peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
        assert_eq!(read_hello(&ours, HELLO_TIMEOUT).unwrap(), hello(BUILD_ID));
        // What came after the Hello is still there for the link.
        let mut rx = Receiver::new();
        let Ok(Received::Message(next)) = rx.recv(&ours, RecvFlags::DONTWAIT) else {
            panic!("the Shutdown was consumed");
        };
        assert!(matches!(
            wire::decode_message::<ToHelper>(next).unwrap().0,
            ToHelper::Shutdown
        ));
    }

    #[test]
    fn a_hello_from_another_tree_is_a_mismatch() {
        let other = BuildId([0x5a; 16]);
        let (peer, ours) = Peer::pair().unwrap();
        peer.send(&ToHelper::Hello(hello(other)), Vec::new()).unwrap();
        let err = read_hello(&ours, HELLO_TIMEOUT).unwrap_err();
        assert!(
            matches!(err, HelloError::Mismatch { skarn, .. } if skarn == other),
            "{err:?}"
        );
        assert_eq!(err.exit(), Exit::CannotRun);
        let text = err.to_string();
        assert!(text.contains(&BUILD_ID.hex()) && text.contains(&other.hex()), "{text}");
    }

    /// A Hello whose layout this build cannot decode (another tree's) is still named a mismatch
    /// by its leading build id.
    #[test]
    fn an_undecodable_hello_from_another_tree_is_a_mismatch() {
        let (peer, ours) = Peer::pair().unwrap();
        let mut payload = vec![0u8];
        payload.extend([0x11; 16]);
        payload.extend([0xff; 8]);
        peer.send_payload(&payload, Vec::new()).unwrap();
        assert!(matches!(
            read_hello(&ours, HELLO_TIMEOUT),
            Err(HelloError::Mismatch { .. })
        ));
    }

    #[test]
    fn the_first_message_must_be_a_hello() {
        let (peer, ours) = Peer::pair().unwrap();
        peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
        let err = read_hello(&ours, HELLO_TIMEOUT).unwrap_err();
        assert!(matches!(err, HelloError::Invalid(_)), "{err:?}");
        assert_eq!(err.exit(), Exit::CannotRun);
    }

    #[test]
    fn no_hello_times_out_and_a_closed_link_ends_quietly() {
        let (peer, ours) = Peer::pair().unwrap();
        assert!(matches!(
            read_hello(&ours, Duration::from_millis(50)),
            Err(HelloError::Timeout)
        ));
        drop(peer);
        let err = read_hello(&ours, HELLO_TIMEOUT).unwrap_err();
        assert!(matches!(err, HelloError::Closed), "{err:?}");
        assert_eq!(err.exit(), Exit::Normal);
    }

    #[test]
    fn the_link_must_be_a_seqpacket_socket_to_skarn() {
        let (_, ours) = socketpair().unwrap();
        assert_eq!(check_link(ours.as_fd(), std::process::id()), Ok(()));
        let err = check_link(ours.as_fd(), std::process::id() + 1).unwrap_err();
        assert!(err.contains("not Skarn's"), "{err}");

        let (stream, _other) = rustix::net::socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            rustix::net::SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        assert!(check_link(stream.as_fd(), std::process::id()).is_err());

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"x").unwrap();
        assert!(
            check_link(file.as_fd(), std::process::id())
                .unwrap_err()
                .contains("not a socket")
        );
    }

    #[test]
    fn pids_and_fds_parse_strictly() {
        assert_eq!(parse_pid(Some("42")), Some(42));
        assert_eq!(parse_pid(Some("0")), None);
        assert_eq!(parse_pid(Some("x")), None);
        assert_eq!(parse_pid(None), None);
        assert_eq!(parse_fd(Some("3")), Some(3));
        assert_eq!(parse_fd(Some("2")), None, "stdio is never the link");
        assert_eq!(parse_fd(Some("-1")), None);
    }

    #[test]
    fn the_build_id_leads_a_hello_payload() {
        let bytes = wire::encode(&ToHelper::Hello(hello(BUILD_ID))).unwrap();
        assert_eq!(hello_build(&bytes), Some(BUILD_ID));
        assert_eq!(hello_build(&wire::encode(&ToHelper::Shutdown).unwrap()), None);
    }
}
