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
//! * [`binds`]: runtime binds, the key chords a connection registers for itself.
//! * [`shot`]: `screenshot`, `pick-color` and `pick-window` over the screenshot tool, and the
//!   `screenshot-taken` event.
//! * [`publisher`]: the event stream; the event sites mark what may have changed
//!   ([`IpcState::touch`], [`IpcState::touch_window`]), and [`Skarn::ipc_event_update`] builds
//!   the marked objects once per loop turn.
//! * [`config`], the `[ipc]` table.
//!
//! The socket is opened after XWayland and before the portal and the startup commands, so that
//! all of them see `SKARN_SOCKET` (02 §3.2), and closed on exit before the portal stops.

pub mod actions;
pub mod admission;
pub mod binds;
pub mod clipboard;
pub mod config;
pub mod conn;
pub mod host;
pub mod icons;
pub mod model;
pub mod output_settings;
mod chord_capture;
pub mod publisher;
pub mod server;
pub mod shot;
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
    event::{Event, Topic, TopicSet},
    model::{ConfigInfo, Peer},
    wire::{to_line, Reply},
    Request, RequestId,
};
use smithay::{
    desktop::Window,
    input::pointer::CursorImageStatus,
    reexports::calloop::{channel::Sender, ping::Ping, LoopHandle, RegistrationToken},
};
use tracing::{error, info};

pub use self::config::IpcConfig;
use self::{
    actions::{ActionContext, ActionStart, IpcError},
    admission::AdmissionPool,
    conn::Connection,
    publisher::{Update, Windows},
    server::{Dispatcher, Handled},
    socket::IpcSocket,
};
use crate::{shell::Interactive, state::Skarn, window as win};

// Limits (02 §3.5).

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
/// How often stalls are looked for while a connection has output waiting (never otherwise).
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
/// Unwritten output from which a subscriber's deltas are merged into its pending set instead of
/// being written (02 §10.5)…
pub const EVENT_SOFT_LIMIT: usize = 256 << 10;
/// …and below which the pending set is written and the connection is back to whole batches.
pub const EVENT_LOW_WATER: usize = 64 << 10;
/// Notifications kept for a subscriber that has fallen behind; the oldest go, and are counted in
/// `events-lost`.
pub const TRANSIENT_FIFO: usize = 256;
/// A window's move or resize is published at most this often while the pointer drives it.
pub const GEOMETRY_INTERVAL: Duration = Duration::from_millis(50);
/// `cursor-changed` comes at most this often (a 1000 Hz mouse would send a thousand a second).
pub const CURSOR_INTERVAL: Duration = Duration::from_millis(16);
/// A change of `SessionState.last_activity_ms` alone is published at most this often (A36).
pub const ACTIVITY_INTERVAL: Duration = Duration::from_secs(1);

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
    pub(crate) early: Option<Reply>,
    /// Part of a `batch`, which does not wait for it: its completion is dropped.
    detached: bool,
}

/// What the event sites marked since the last loop turn (02 §10.4), and what the turn's cheap
/// checks compare with to find changes no event site reports.
#[derive(Debug, Default)]
pub(crate) struct Marks {
    /// Topics to build again; `windows` here means every window.
    topics: TopicSet,
    /// Windows to build again.
    windows: Vec<Window>,
    /// The toplevel list as of the last turn: how many windows, and the last `listing_serial`.
    /// Any window listed or unlisted changes it (an xdg toplevel that unmaps and maps again
    /// leaves the list without closing).
    listing: (usize, u64),
    /// The mapped windows bottom to top as of the last turn (`Window.stack` of every window
    /// follows it).
    stack: Vec<Window>,
    /// The keyboard's active layout, Caps Lock and Num Lock as of the last turn.
    keyboard: Option<(u32, bool, bool)>,
    /// A hash of the portal's global shortcuts as of the last turn.
    shortcuts: u64,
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
    /// The listener, the wake-up and the admission channel in the loop.
    pub(crate) tokens: Vec<RegistrationToken>,
    /// The check for writers that stopped reading, while any connection has output waiting.
    pub(crate) stall_timer: Option<RegistrationToken>,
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
    /// The event stream: its model, subscribers and their pending sets.
    pub(crate) publisher: publisher::Publisher,
    /// What the event sites marked since the last turn.
    pub(crate) marks: Marks,
    /// The wake-up of a throttled change, and when it fires.
    pub(crate) event_timer: Option<(Instant, RegistrationToken)>,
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
    /// The connections' runtime binds (02 §16).
    pub(crate) client_binds: binds::ClientBinds,
    pub(crate) output_previews: output_settings::OutputPreviews,
    pub(crate) chord_capture: Option<chord_capture::Capture>,
    pub(crate) captured_buttons: std::collections::HashSet<u32>,
    /// The clipboard history's requests waiting for the helper.
    pub(crate) clipboard: clipboard::IpcClipboard,
}

impl IpcState {
    /// The state before the socket is opened ([`Skarn::start_ipc`]).
    pub fn new(config: IpcConfig) -> IpcState {
        let proc_root = PathBuf::from("/proc");
        IpcState {
            config,
            socket: None,
            tokens: Vec::new(),
            stall_timer: None,
            wake: None,
            answers: None,
            connections: BTreeMap::new(),
            admitting: BTreeMap::new(),
            pool: AdmissionPool::default(),
            jobs: HashMap::new(),
            needs_service: BTreeSet::new(),
            next_conn: 1,
            next_job: 1,
            publisher: publisher::Publisher::default(),
            marks: Marks::default(),
            event_timer: None,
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
            client_binds: binds::ClientBinds::default(),
            output_previews: output_settings::OutputPreviews::default(),
            chord_capture: None,
            captured_buttons: Default::default(),
            clipboard: Default::default(),
        }
    }

    /// The socket's path while it is open (`SKARN_SOCKET`).
    pub fn path(&self) -> Option<&Path> {
        self.socket.as_ref().map(IpcSocket::path)
    }

    /// `topic`'s objects may have changed (02 §10.4): they are built again at the end of the
    /// turn. Nothing when no connection follows the topic.
    pub fn touch(&mut self, topic: Topic) {
        if self.publisher.wanted().contains(topic) {
            self.marks.topics.insert(topic);
        }
    }

    /// `window` may have changed: its object is built again at the end of the turn.
    pub fn touch_window(&mut self, window: &Window) {
        if self.publisher.wanted().contains(Topic::Windows) && !self.marks.windows.contains(window) {
            self.marks.windows.push(window.clone());
        }
    }

    /// Every window may have changed (outputs moved, the workspaces changed, a reload).
    pub fn touch_windows(&mut self) {
        self.touch(Topic::Windows);
    }

    /// A notification for the subscribers of its topic (`bind-triggered`, `screenshot-taken`,
    /// `custom`), sent with the turn's batch. A runtime bind's `bind-triggered` is not one: it
    /// goes to its owner alone ([`IpcState::notify_owner`]).
    pub fn notify(&mut self, event: Event) {
        self.publisher.notify(&event);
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

    /// The queries are [`Skarn::ipc_query`]'s, `window-icon` is [`Skarn::ipc_window_icon`]'s,
    /// `config-get` is [`Skarn::config_get`]'s, screenshots and the pickers are [`shot`]'s.
    /// The server answers `subscribe`, `unsubscribe`, `register-bind` and `unregister-bind`
    /// itself.
    fn request(&mut self, conn: ConnId, peer: &Peer, request: &Request, fd: Option<OwnedFd>) -> Handled {
        if let Some(result) = self.ipc_query(request) {
            return Handled::Done(result);
        }
        let feature = match request {
            Request::CaptureChord(_) => return self.ipc_capture_chord(conn),
            Request::IdentifyOutputs(_) => return Handled::Done(self.identify_outputs(conn)),
            Request::OutputSettings(_) => return Handled::Done(serde_json::to_value(self.ipc_output_settings()).map_err(|e| IpcError::new(skarn_ipc::ErrorCode::InternalError, e.to_string()))),
            Request::PreviewOutputs(params) => return self.ipc_preview_outputs(conn, params),
            Request::KeepOutputPreview(params) => return Handled::Done(self.ipc_keep_output_preview(conn, params.lease)),
            Request::RevertOutputPreview(params) => return Handled::Done(self.ipc_revert_output_preview(conn, params.lease)),
            Request::OutputPreviewStatus(params) => return Handled::Done(self.ipc_output_preview_status(params.lease)),
            Request::WindowIcon(params) => return self.ipc_window_icon(conn, params),
            Request::ConfigGet(params) => return Handled::Done(self.config_get(params.key.as_deref())),
            Request::Screenshot(params) => return self.ipc_screenshot(conn, peer, params, fd),
            Request::PickColor(_) => return self.ipc_pick_color(conn, peer),
            Request::PickWindow(_) => return self.ipc_pick_window(conn, peer),
            Request::ClipboardHistory(params) => return Handled::Done(self.ipc_clipboard_history(params)),
            Request::ClipboardEntry(params) => return self.ipc_clipboard_entry(conn, params, fd),
            Request::ClipboardCopy(params) => return self.ipc_clipboard_copy(conn, params.id),
            Request::ClipboardDelete(params) => return self.ipc_clipboard_delete(conn, params.id),
            Request::ClipboardClear(_) => return self.ipc_clipboard_clear(conn),
            Request::ClipboardSet(params) => return Handled::Done(self.ipc_clipboard_set(params)),
            request => request.method(),
        };
        server::unsupported(feature)
    }

    /// In 02 §5's order. The ones every build has are listed too, so that a client can check
    /// for a feature instead of reasoning from the protocol's minor; the others only while this
    /// session has them.
    fn features(&self) -> Vec<String> {
        // Workspaces, screenshots and both pickers, output power and runtime binds are always
        // built, whatever the backend; the typist (`type`, `send-keys`) too, as it needs no
        // global the config can take away.
        let mut features: Vec<&str> = vec!["workspaces", "screenshot", "pick-color", "pick-window", "dpms"];
        // The virtual keyboard and pointer managers for wtype and wlrctl, offered while
        // `[input] virtual_devices` is on.
        if self.synthetic.virtual_devices() {
            features.extend(["virtual-keyboard", "virtual-pointer"]);
        }
        features.extend(["typing", "capture-chord", "bind-origins", "release-binds"]);
        if self.ipc.icons.running() {
            features.push("icons");
            // `_NET_WM_ICON` pixels (the X11 helper connected to XWayland).
            if self.x11_icons_available() {
                features.push("x11-icons");
            }
        }
        features.push("runtime-binds");
        features.push("software-brightness");
        features.push("night-light");
        features.push("zoom");
        features.extend(["configure-output", "output-settings", "output-preview", "identify-outputs"]);
        // The history lives in the panel helper.
        if self.ipc_clipboard_enabled() {
            features.push("clipboard-history");
        }
        features.into_iter().map(str::to_owned).collect()
    }

    fn connection_closed(&mut self, conn: ConnId) {
        self.on_ipc_connection_closed(conn);
    }

    fn bind_taken(&self, chord: &crate::config::Chord) -> Option<skarn_ipc::BindId> {
        self.ipc_bind_taken(chord)
    }

    fn client_binds_changed(&mut self) {
        self.ipc_client_binds_changed();
    }

    fn event_update(&mut self, now: Instant) -> Update {
        self.ipc_event_update(now)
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
    /// change), then the turn's events, `subscribe` and `sync` replies, deadlines, and
    /// connections with work left over. Nothing else when there are no connections and the gate
    /// did not close.
    pub fn ipc_refresh(&mut self) {
        self.output_preview_refresh();
        self.synthetic_refresh();
        self.remote_refresh();
        if self.ipc.active.settle() {
            self.ipc.touch(Topic::Focus);
        }
        server::refresh(self, Instant::now());
    }

    /// Builds what the event stream needs this turn (02 §10.4): every object of a topic that has
    /// just got its first subscriber, the objects the event sites marked, and those the turn's
    /// cheap checks find changed. Objects of topics nobody follows are never built, and a turn
    /// in which nothing was marked builds nothing but the outputs (their HDR, VRR and mode change
    /// inside the backend without a mark; with a few outputs that costs microseconds).
    pub(crate) fn ipc_event_update(&mut self, now: Instant) -> Update {
        let wanted = self.ipc.publisher.wanted();
        let full = self.ipc.publisher.uninstalled();
        let marked = std::mem::take(&mut self.ipc.marks.topics);
        let marked_windows = std::mem::take(&mut self.ipc.marks.windows);
        let mut update = Update::default();
        if wanted.is_empty() {
            self.ipc.marks = Marks::default();
            return update;
        }
        let build = |topic: Topic| wanted.contains(topic) && (full.contains(topic) || marked.contains(topic));

        if wanted.contains(Topic::Windows) {
            let moved = self.ipc_windows_moved();
            if build(Topic::Windows) || moved {
                update.windows = Some(Windows::All(self.ipc_windows()));
                // Throttled geometry is part of what was just built.
                self.ipc.publisher.take_due_windows(now);
            } else {
                let mut windows: Vec<_> = marked_windows
                    .iter()
                    .filter_map(|window| self.ipc_window(window))
                    .collect();
                for id in self.ipc.publisher.take_due_windows(now) {
                    if !windows.iter().any(|window| window.id == id) {
                        windows.extend(self.ipc_window_by_id(&id));
                    }
                }
                if !windows.is_empty() {
                    update.windows = Some(Windows::Some(windows));
                }
            }
            update.interactive = match &self.interactive {
                Some(Interactive::Move(window) | Interactive::Resize(window)) => self.ipc_window_id(window),
                None => None,
            };
        }
        if build(Topic::Workspaces) {
            update.workspaces = Some(self.ipc_workspaces());
        }
        if wanted.contains(Topic::Outputs) {
            update.outputs = Some(self.ipc_outputs());
        }
        if build(Topic::Layers) {
            update.layers = Some(self.ipc_layers());
        }
        if wanted.contains(Topic::Binds) && (self.ipc_shortcuts_changed() || build(Topic::Binds)) {
            update.binds = Some(self.ipc_binds());
        }
        if build(Topic::Focus) {
            update.focus = Some(self.ipc_focus());
        }
        if wanted.contains(Topic::Keyboard) && (self.ipc_keyboard_changed() || build(Topic::Keyboard)) {
            update.keyboard = Some(self.ipc_keyboard());
        }
        if wanted.contains(Topic::Cursor) {
            if full.contains(Topic::Cursor) {
                update.cursor = Some(self.ipc_cursor());
            } else if self.ipc_cursor_moved() || marked.contains(Topic::Cursor) {
                match self.ipc.publisher.throttled(Topic::Cursor, CURSOR_INTERVAL, now) {
                    Some(due) => {
                        // Looked at again when it is due.
                        self.ipc.marks.topics.insert(Topic::Cursor);
                        self.ipc.publisher.wake_at(due);
                    }
                    None => update.cursor = Some(self.ipc_cursor()),
                }
            }
        }
        if build(Topic::Config) {
            update.config = Some(self.ipc_config_info());
        }
        if build(Topic::Capture) {
            update.capture = Some(self.ipc_capture_sessions());
        }
        if build(Topic::Session) {
            update.session = Some(self.ipc_session());
        } else if wanted.contains(Topic::Session) {
            // The activity clock moves with every key: published at most once a second (A36).
            let published = self.ipc.publisher.model().session.as_ref();
            if published.is_some_and(|session| session.last_activity_ms != self.last_activity_ms()) {
                match self.ipc.publisher.throttled(Topic::Session, ACTIVITY_INTERVAL, now) {
                    Some(due) => self.ipc.publisher.wake_at(due),
                    None => update.session = Some(self.ipc_session()),
                }
            }
        }
        if build(Topic::Input) {
            update.input = Some(self.ipc_input_devices());
        }
        if wanted.contains(Topic::Clipboard) {
            let generation = self.panel.core.clipboard_gen;
            if std::mem::replace(&mut self.ipc.clipboard.seen, generation) != generation
                || full.contains(Topic::Clipboard)
                || marked.contains(Topic::Clipboard)
            {
                update.clipboard = Some(self.ipc_clipboard_entries());
            }
        }
        update
    }

    /// Whether a window was listed or unlisted, or the stacking order changed, since the last
    /// turn: every window is built again then.
    fn ipc_windows_moved(&mut self) -> bool {
        let listing = self
            .capture
            .toplevels()
            .fold((0, 0), |(count, last), info| (count + 1, last.max(info.listing_serial)));
        let space = &self.space;
        let mapped = || space.elements().filter(|window| !win::is_override_redirect(window));
        let restacked = !mapped().eq(self.ipc.marks.stack.iter());
        if restacked {
            self.ipc.marks.stack = mapped().cloned().collect();
        }
        let relisted = std::mem::replace(&mut self.ipc.marks.listing, listing) != listing;
        restacked || relisted
    }

    /// Whether the pointer moved (or was hidden or shown) since the cursor was last published.
    fn ipc_cursor_moved(&self) -> bool {
        let Some(cursor) = &self.ipc.publisher.model().cursor else {
            return true;
        };
        let at = self.pointer.current_location();
        let hidden = matches!(self.client_cursor, CursorImageStatus::Hidden) && !self.ui.is_modal();
        cursor.x != at.x || cursor.y != at.y || cursor.hidden != hidden
    }

    /// Whether the active layout or a lock LED changed since the last turn.
    fn ipc_keyboard_changed(&mut self) -> bool {
        let Some(handle) = self.seat.get_keyboard() else {
            return false;
        };
        let modifiers = handle.modifier_state();
        let layout = handle.with_xkb_state(self, |context| context.xkb().lock().unwrap().active_layout().0);
        let now = Some((layout, modifiers.caps_lock, modifiers.num_lock));
        std::mem::replace(&mut self.ipc.marks.keyboard, now) != now
    }

    /// Whether the portal's global shortcuts changed since the last turn.
    fn ipc_shortcuts_changed(&mut self) -> bool {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for grab in self.portal.grabs.iter() {
            (&grab.app_id, &grab.shortcut_id, grab.active).hash(&mut hasher);
        }
        let hash = hasher.finish();
        std::mem::replace(&mut self.ipc.marks.shortcuts, hash) != hash
    }

    /*
     * The marks of the hooks (contract A11): each says which objects an event may change.
     */

    /// `on_window_changed`: the window, and the workspaces that count its urgency, its
    /// fullscreen state and its membership.
    pub(crate) fn ipc_window_changed(&mut self, window: &Window, change: crate::hooks::WindowChange) {
        use crate::hooks::WindowChange;
        self.ipc.touch_window(window);
        if change.intersects(WindowChange::URGENT | WindowChange::STATE | WindowChange::WORKSPACE) {
            self.ipc.touch(Topic::Workspaces);
        }
    }

    /// `on_workspaces_changed`: workspaces, where every window is, and the focus's workspace.
    pub(crate) fn ipc_workspaces_changed(&mut self) {
        self.ipc.touch(Topic::Workspaces);
        self.ipc.touch(Topic::Focus);
        self.ipc.touch_windows();
    }

    /// `on_focused_output_changed`: the focus and which workspace is the focused one.
    pub(crate) fn ipc_focused_output_changed(&mut self) {
        self.ipc.touch(Topic::Focus);
        self.ipc.touch(Topic::Workspaces);
    }

    /// `on_output_added` and `on_output_removed`: everything that names an output.
    pub(crate) fn ipc_outputs_changed(&mut self) {
        for topic in [
            Topic::Outputs,
            Topic::Workspaces,
            Topic::Layers,
            Topic::Focus,
            Topic::Cursor,
        ] {
            self.ipc.touch(topic);
        }
        self.ipc.touch_windows();
    }

    /// `on_lock_changed` and `on_idle_inhibit_changed`: the session state, the focus (the lock
    /// holds the keyboard), and the windows (which of them inhibit idle).
    pub(crate) fn ipc_session_changed(&mut self) {
        self.ipc.touch(Topic::Session);
        self.ipc.touch(Topic::Focus);
        self.ipc.touch_windows();
    }

    /// What holds the idle timers off changed (`SessionState.lock_held_by`,
    /// `screen_off_held_by`).
    pub(crate) fn ipc_idle_holds_changed(&mut self) {
        self.ipc.touch(Topic::Session);
    }

    /// `on_modal_changed`: a dialog holds the keyboard and is under the pointer.
    pub(crate) fn ipc_modal_changed(&mut self) {
        self.ipc.touch(Topic::Focus);
        self.ipc.touch(Topic::Cursor);
    }

    /// `on_capture_sessions_changed`: the sessions, and which windows are captured.
    pub(crate) fn ipc_capture_changed(&mut self) {
        self.ipc.touch(Topic::Capture);
        self.ipc.touch_windows();
    }

    /// The config file was loaded again (`reload_config`), successfully or not: the `config`
    /// object says so, and what the config shapes is built again.
    pub(crate) fn ipc_config_reloaded(&mut self, result: &Result<(), String>) {
        let time_ms = self.time_ms();
        let info = &mut self.ipc.config_info;
        info.ok = result.is_ok();
        info.error = result.as_ref().err().cloned();
        info.reloads += 1;
        info.time_ms = time_ms;
        for topic in [
            Topic::Config,
            Topic::Binds,
            Topic::Keyboard,
            Topic::Outputs,
            Topic::Workspaces,
        ] {
            self.ipc.touch(topic);
        }
        // Frames follow `[decorations]`.
        self.ipc.touch_windows();
    }

    /// Applies `[ipc]` on reload: `enable` opens or closes the socket (the exported
    /// `SKARN_SOCKET` follows); the classes apply to the next request of every connection, and
    /// a subscriber loses the topics it may no longer read (`unsubscribed`).
    pub fn ipc_apply_config(&mut self, config: &IpcConfig) {
        let was = self.ipc.config.enable;
        self.ipc.config = config.clone();
        // Subscriptions to topics a connection may no longer read go (02 §3.2).
        server::revoke_topics(self, Instant::now());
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

#[cfg(test)]
mod feature_tests {
    use super::server::Dispatcher;
    use crate::input::seat_tests::Harness;

    /// `version.features` without the icon features, which follow the icon thread.
    fn features(harness: &Harness) -> Vec<String> {
        let mut features = Dispatcher::features(&harness.state);
        features.retain(|feature| !feature.ends_with("icons"));
        features
    }

    /// The features every build has are reported, the virtual devices only while
    /// `[input] virtual_devices` offers them, and `configure-output` off `--headless`.
    #[test]
    fn features_name_what_this_session_has() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.state.synthetic_set_virtual_devices(true);
        let all = [
            "workspaces",
            "screenshot",
            "pick-color",
            "pick-window",
            "dpms",
            "virtual-keyboard",
            "virtual-pointer",
            "typing",
            "capture-chord",
            "bind-origins",
            "release-binds",
            "runtime-binds",
            "software-brightness",
            "night-light",
            "zoom",
            "configure-output",
            "output-settings",
            "output-preview",
            "identify-outputs",
        ];
        assert_eq!(features(&harness), all);

        harness.state.synthetic_set_virtual_devices(false);
        let without: Vec<&str> = all
            .into_iter()
            .filter(|feature| !feature.starts_with("virtual-"))
            .collect();
        assert_eq!(features(&harness), without);
    }
}
