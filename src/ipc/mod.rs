//! Skarn's IPC (docs/design/shell/02-ipc.md): the server side of the `skarn-ipc` crate's wire.
//!
//! Programs of the user talk to Skarn over a Unix socket at
//! `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`, which every program Skarn starts finds in
//! `SKARN_SOCKET` ([`Skarn::child_env`](crate::state::Skarn::child_env)): JSON Lines, a request
//! `{"id":…,"method":…,"params":…}` answered by `{"id":…,"ok":…}` or `{"id":…,"error":…}`.
//!
//! * [`socket`]: where the socket lives and the checks that make that safe.
//! * [`admission`]: who is at the other end; sandboxed applications are refused.
//! * [`conn`]: one connection's reads, writes and file descriptors.
//! * [`server`]: connections in the event loop, limits, classes, and the methods the server
//!   answers itself; the rest go to a [`server::Dispatcher`], which is Skarn (below) and a fake
//!   in the tests.
//! * [`actions`]: the one action executor, for `[binds]` and the IPC alike.
//! * [`host`]: the queries (`windows`, `focus`, `outputs`, …), built from the compositor's
//!   state by [`model`]; [`window_data`] is what the IPC keeps in each window.
//! * [`icons`]: window icons, their descriptors, `window-icon` and the icon thread.
//! * [`config`], the `[ipc]` table.
//!
//! The socket is opened after XWayland and before the portal and the startup commands, so that
//! all of them see `SKARN_SOCKET` (02 §3.2), and closed on exit before the portal stops. The
//! event stream, screenshots, `config-get` and runtime binds come with the packages after
//! S1.IPC.4: until then their methods answer `unsupported`.

pub mod actions;
pub mod admission;
pub mod config;
pub mod conn;
pub mod host;
pub mod icons;
pub mod model;
pub mod server;
pub mod socket;
#[cfg(test)]
mod tests;
pub mod window_data;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::Serialize;
use skarn_ipc::{
    model::{ConfigInfo, Peer},
    wire::{to_line, Reply},
    Request, RequestId,
};
use smithay::reexports::calloop::{channel::Sender, ping::Ping, LoopHandle, RegistrationToken};
use tracing::{error, info};

pub use self::config::IpcConfig;
use self::{
    actions::{ActionContext, ActionStart, IpcError},
    admission::AdmissionPool,
    conn::Connection,
    server::{Dispatcher, Handled},
    socket::IpcSocket,
};
use crate::state::Skarn;

// Limits (02 §3.5). The event stream's (`EVENT_SOFT_LIMIT`, `TRANSIENT_FIFO`, …) come with it.

/// Connections served at once, admitted or being admitted; one more is told
/// `too-many-connections` and closed.
pub const MAX_CONNECTIONS: usize = 128;
/// The longest request line; a longer one is answered `request-too-large` and the connection
/// closed (its framing is lost).
pub const MAX_LINE: usize = 64 * 1024;
/// Requests read and not answered yet (replies not written, jobs in flight) before reading from
/// the connection pauses.
pub const MAX_PIPELINED: usize = 64;
/// Requests parsed per wake-up of one connection; the rest on the next loop turn.
pub const READS_PER_WAKE: usize = 32;
/// Asynchronous requests in flight per connection (`busy` beyond).
pub const MAX_ASYNC: usize = 8;
/// The same for `window-icon`.
pub const MAX_ASYNC_ICONS: usize = 16;
/// Unwritten output after which a connection that does not read is closed.
pub const REPLY_HARD_LIMIT: usize = 16 << 20;
/// Output pending with no byte written for this long closes the connection.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How often stalls are looked for while nothing else wakes the loop.
pub const STALL_CHECK: Duration = Duration::from_secs(5);
/// Received file descriptors kept unclaimed per connection; more are closed on receipt.
pub const MAX_FDS_PENDING: usize = 4;
/// Requests per second a connection may make, sustained…
pub const REQUEST_RATE: f64 = 500.0;
/// …and in a burst.
pub const REQUEST_BURST: f64 = 1000.0;
/// Actions in one `batch`.
pub const MAX_BATCH: usize = 64;
/// How long an admission worker has to identify a peer before it is refused.
pub const ADMISSION_DEADLINE: Duration = Duration::from_secs(1);
/// How long `shutdown` events (and the last reply before a close) are given to be written.
pub const SHUTDOWN_FLUSH: Duration = Duration::from_millis(100);
/// Bytes read from a connection at a time.
pub(crate) const READ_CHUNK: usize = 64 * 1024;

/// An IPC connection, unique for the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnId(pub u64);

impl fmt::Display for ConnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An asynchronous request's job, completed later with its reply (02 §9.5): the async arms (the
/// typist, X11 `kill-window`, `screenshot`) allocate it with [`IpcState::new_job`] and finish it
/// with [`IpcState::complete`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub u64);

/// A job's bookkeeping.
#[derive(Debug)]
pub(crate) struct Job {
    pub(crate) conn: ConnId,
    /// The request it answers, once the server knows it (after the arm returned `Pending`).
    request: Option<Option<RequestId>>,
    /// A completion that came before the request was known.
    early: Option<Reply>,
    /// Part of a `batch`, which does not wait for it: its completion is dropped.
    detached: bool,
}

/// A peer waiting for an admission worker.
#[derive(Debug)]
pub(crate) struct Admitting {
    pub(crate) stream: UnixStream,
    pub(crate) pid: i32,
    pub(crate) program: Option<String>,
    pub(crate) deadline: Instant,
    pub(crate) timer: RegistrationToken,
}

/// The IPC's state in [`Skarn`] (02 §19.2).
#[derive(Debug)]
pub struct IpcState {
    pub(crate) config: IpcConfig,
    /// `None` while off (disabled, or the runtime directory was refused).
    pub(crate) socket: Option<IpcSocket>,
    /// The listener, the wake-up, the admission channel and the stall timer in the loop.
    pub(crate) tokens: Vec<RegistrationToken>,
    pub(crate) wake: Option<Ping>,
    pub(crate) answers: Option<Sender<admission::Answer>>,
    pub(crate) connections: BTreeMap<ConnId, Connection>,
    /// Peers waiting for an admission worker, by ticket.
    pub(crate) admitting: BTreeMap<u64, Admitting>,
    pub(crate) pool: AdmissionPool,
    pub(crate) jobs: HashMap<JobId, Job>,
    /// Connections with work left over for the next turn.
    pub(crate) needs_service: BTreeSet<ConnId>,
    pub(crate) next_conn: u64,
    pub(crate) next_job: u64,
    /// The event stream's sequence number (S1.IPC.5), which `sync` reports.
    pub(crate) seq: u64,
    /// This process's mount namespace, read once at start.
    pub(crate) own_mnt_ns: Option<String>,
    /// `/proc`, except in tests.
    pub(crate) proc_root: PathBuf,
    /// The user whose peers are served.
    pub(crate) euid: u32,
    /// Other users already warned about.
    pub(crate) refused_uids: HashSet<u32>,
    pub(crate) warned_pool_full: bool,
    /// The active window (02 I14), settled once per loop turn.
    pub(crate) active: host::ActiveWindowState,
    /// The config file's state (the `config` query); its path is filled in when asked.
    pub(crate) config_info: ConfigInfo,
    /// Window icons and the icon thread.
    pub(crate) icons: icons::IconService,
}

impl IpcState {
    /// The state before the socket is opened ([`Skarn::start_ipc`]).
    pub fn new(config: IpcConfig) -> IpcState {
        let proc_root = PathBuf::from("/proc");
        IpcState {
            config,
            socket: None,
            tokens: Vec::new(),
            wake: None,
            answers: None,
            connections: BTreeMap::new(),
            admitting: BTreeMap::new(),
            pool: AdmissionPool::default(),
            jobs: HashMap::new(),
            needs_service: BTreeSet::new(),
            next_conn: 1,
            next_job: 1,
            seq: 0,
            own_mnt_ns: admission::mount_namespace(&proc_root, "self"),
            proc_root,
            euid: rustix::process::geteuid().as_raw(),
            refused_uids: HashSet::new(),
            warned_pool_full: false,
            active: host::ActiveWindowState::default(),
            config_info: ConfigInfo {
                ok: true,
                ..ConfigInfo::default()
            },
            icons: icons::IconService::default(),
        }
    }

    /// The socket's path while it is open (`SKARN_SOCKET`).
    pub fn path(&self) -> Option<&Path> {
        self.socket.as_ref().map(IpcSocket::path)
    }

    /// Allocates a job for an asynchronous request of `conn`; its arm answers `Pending(job)`
    /// and later calls [`IpcState::complete`]. A job whose connection closed completes into
    /// nothing.
    pub fn new_job(&mut self, conn: ConnId) -> JobId {
        let job = JobId(self.next_job);
        self.next_job += 1;
        if let Some(connection) = self.connections.get_mut(&conn) {
            connection.jobs += 1;
        }
        self.jobs.insert(
            job,
            Job {
                conn,
                request: None,
                early: None,
                detached: false,
            },
        );
        job
    }

    /// Completes `job` with its reply (the method's reply struct) or its error; the reply is
    /// written on the next loop turn at the latest.
    pub fn complete<T: Serialize>(&mut self, job: JobId, result: Result<T, IpcError>) {
        let Some(entry) = self.jobs.get_mut(&job) else {
            return;
        };
        let reply = |id: Option<RequestId>| match &result {
            Ok(value) => Reply::ok(id, value),
            Err(error) => Reply::error(id, error.clone()),
        };
        match &entry.request {
            None if !entry.detached => {
                // Completed inside the arm that allocated it: sent once the request is known.
                entry.early = Some(reply(None));
            }
            request => {
                let id = request.clone().flatten();
                let detached = entry.detached;
                let conn = entry.conn;
                self.jobs.remove(&job);
                self.finish_job(conn, (!detached).then(|| reply(id)));
            }
        }
    }

    /// The server learnt which request `job` answers.
    pub(crate) fn bind_job(&mut self, job: JobId, request: Option<RequestId>) {
        let Some(entry) = self.jobs.get_mut(&job) else {
            return;
        };
        match entry.early.take() {
            Some(mut reply) => {
                reply.id = request;
                let conn = entry.conn;
                self.jobs.remove(&job);
                self.finish_job(conn, Some(reply));
            }
            None => entry.request = Some(request),
        }
    }

    /// A `batch` does not wait for `job`.
    pub(crate) fn detach_job(&mut self, job: JobId) {
        let Some(entry) = self.jobs.get_mut(&job) else {
            return;
        };
        if entry.early.is_some() {
            let conn = entry.conn;
            self.jobs.remove(&job);
            self.finish_job(conn, None);
        } else {
            entry.detached = true;
            entry.request = Some(None);
        }
    }

    /// A job of `conn` is over: its reply (if any) is queued and the connection serviced.
    fn finish_job(&mut self, conn: ConnId, reply: Option<Reply>) {
        let Some(connection) = self.connections.get_mut(&conn) else {
            return;
        };
        connection.jobs = connection.jobs.saturating_sub(1);
        if let Some(reply) = reply {
            connection.queue(to_line(&reply), true, Instant::now());
        }
        self.needs_service.insert(conn);
        if let Some(wake) = &self.wake {
            wake.ping();
        }
    }
}

impl Dispatcher for Skarn {
    fn ipc(&mut self) -> &mut IpcState {
        &mut self.ipc
    }

    fn loop_handle(&self) -> LoopHandle<'static, Self> {
        self.handle.clone()
    }

    fn run_action(&mut self, action: &skarn_ipc::Action, ctx: &ActionContext) -> ActionStart {
        Skarn::run_action(self, action, ctx)
    }

    /// The queries are [`Skarn::ipc_query`]'s, `window-icon` is [`Skarn::ipc_window_icon`]'s;
    /// the event stream, screenshots, `config-get` and runtime binds come with S1.IPC.5,
    /// S1.IPC.15, S1.IPC.7 and S1.IPC.14.
    fn request(&mut self, conn: ConnId, _peer: &Peer, request: &Request, _fd: Option<OwnedFd>) -> Handled {
        if let Some(result) = self.ipc_query(request) {
            return Handled::Done(result);
        }
        let feature = match request {
            Request::WindowIcon(params) => return self.ipc_window_icon(conn, params),
            Request::Subscribe(_) | Request::Unsubscribe(_) => "events",
            Request::ConfigGet(_) => "config-get",
            Request::Screenshot(_) => "screenshot",
            Request::PickColor(_) => "pick-color",
            Request::PickWindow(_) => "pick-window",
            Request::RegisterBind(_) | Request::UnregisterBind(_) => "runtime-binds",
            request => request.method(),
        };
        server::unsupported(feature)
    }

    fn features(&self) -> Vec<String> {
        let mut features = Vec::new();
        if self.ipc.icons.running() {
            features.push("icons".to_owned());
            // `_NET_WM_ICON` pixels (the X11 helper connected to XWayland).
            if self.x11_icons_available() {
                features.push("x11-icons".to_owned());
            }
        }
        features
    }

    fn connection_closed(&mut self, conn: ConnId) {
        self.on_ipc_connection_closed(conn);
    }

    fn time_ms(&self) -> u64 {
        Duration::from(self.clock.now()).as_millis() as u64
    }
}

impl Skarn {
    /// Opens the socket unless `[ipc] enable = false` (called once by the backend's startup,
    /// after XWayland and before the portal). A runtime directory that is not safe leaves the
    /// IPC off, with an error in the log.
    pub fn start_ipc(&mut self) {
        self.ipc.config = self.config.ipc.clone();
        // The config was loaded just before the backend started.
        self.ipc.config_info.time_ms = self.time_ms();
        // The titlebars take their desktop index from the icon thread, socket or not.
        self.start_icons();
        if !self.ipc.config.enable {
            info!("[ipc] enable = false: no IPC socket");
            return;
        }
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let display = self.socket_name.clone();
        match server::start(self, runtime_dir.as_deref(), &display) {
            Ok(path) => {
                info!(path = %path.display(), "IPC socket listening");
                // The icon cache lives next to the socket, in the directory it checked.
                if let Some(dir) = path.parent() {
                    self.ipc_icons_directory(dir);
                }
            }
            Err(err) => error!("the IPC is off: {err}"),
        }
    }

    /// Closes the socket as Skarn exits: `shutdown` to every connection, written for 100 ms at
    /// most, then the socket is unlinked and the icon thread told to stop.
    pub fn stop_ipc(&mut self) {
        server::stop(self, "exit");
        self.stop_icons();
    }

    /// The IPC's step of the loop turn: the synthetic-input gate ([`Skarn::synthetic_refresh`]),
    /// then the active window of the turn is settled (a focus that bounced within the turn is no
    /// change), then `sync` replies, deadlines, and connections with work left over. Nothing else
    /// when there are no connections and the gate did not close.
    pub fn ipc_refresh(&mut self) {
        self.synthetic_refresh();
        // The event stream (S1.IPC.5) publishes `focus-changed` when this says so.
        let _focus_changed = self.ipc.active.settle();
        server::refresh(self, Instant::now());
    }

    /// Applies `[ipc]` on reload: `enable` opens or closes the socket (the exported
    /// `SKARN_SOCKET` follows); the classes apply to the next request of every connection.
    pub fn ipc_apply_config(&mut self, config: &IpcConfig) {
        let was = self.ipc.config.enable;
        self.ipc.config = config.clone();
        if was == config.enable {
            return;
        }
        if config.enable {
            info!("[ipc] enable = true: opening the IPC socket");
            self.start_ipc();
            if let Some(path) = self.ipc.path().map(|path| path.to_string_lossy().into_owned()) {
                self.portal.supervisor.set_env("SKARN_SOCKET", &path);
            }
        } else {
            info!("[ipc] enable = false: closing the IPC socket");
            server::disable(self, "disabled");
            if self.portal.supervisor.env_value("SKARN_SOCKET").is_some() {
                self.portal.supervisor.set_env("SKARN_SOCKET", "");
            }
        }
    }
}
