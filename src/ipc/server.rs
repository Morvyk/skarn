//! The IPC server (02 §3, §4, §12): the listening socket in the event loop, admission,
//! connections, framing, limits, classes, and the methods the server answers itself (`hello`,
//! `version`, `permissions`, `sync`, `action`, `batch`, and the runtime binds'
//! `register-bind` and `unregister-bind`, [`super::binds`]). Every other method goes to the
//! [`Dispatcher`].
//!
//! Everything is generic over the [`Dispatcher`], which is the event loop's data: Skarn in the
//! compositor, a fake in the tests (`super::tests`), which drive a real calloop loop over real
//! sockets. The functions here take the dispatcher, reach the [`IpcState`] through it, and let go
//! of that borrow before they call the dispatcher back, so a request can do anything to Skarn.
//!
//! # Connections
//!
//! A connection's socket is watched edge-triggered for reading and writing, and
//! [`service`] does all its I/O: it writes what is queued, then parses and answers requests, and
//! reads more only once no whole line is left. It stops reading, and so leaves the rest in the
//! kernel's buffer and the peer blocked on a full socket, while [`MAX_PIPELINED`] requests wait
//! for their replies to be written, while a `sync` waits for the end of the loop turn, and after
//! [`READS_PER_WAKE`] requests (the rest follow on the next turn, so one busy client cannot hold
//! the compositor). A peer that shuts its writing half down still gets every reply.
//!
//! # Ordering (02 §4.7)
//!
//! Requests of a connection are answered in the order they were read: synchronous ones at
//! once, `sync` and `subscribe` at the end of the turn (after the turn's events), with nothing
//! read after them answered first; an asynchronous request (a job, [`IpcState::new_job`]) is
//! answered when it completes, possibly after later requests.
//!
//! # Events
//!
//! The end of every loop turn ([`refresh`]) publishes the turn's events first
//! ([`super::publisher`]): the dispatcher builds what changed, the batch goes to every
//! subscriber, the turn's `subscribe`s are answered with their snapshots, and subscribers that
//! had fallen behind and caught up get what they missed. Replies read during the turn are
//! queued before that, so the reply to an action always comes before the events of its effect.

use std::{
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    time::Instant,
};

use serde::Serialize;
use serde_json::{json, Value};
use skarn_ipc::{
    event::{Event, TopicSet},
    model::{Peer, Permissions, Version},
    request::{BatchParams, BatchReply, BatchResult, HelloParams, HelloReply, SyncReply},
    wire::{to_line, ClientMessage, Reply},
    Action, BindId, Class, ClassSet, ErrorBody, ErrorCode, Request, RequestId, PROTOCOL,
};
use smithay::reexports::calloop::{
    channel::{self, Channel},
    generic::Generic,
    ping::make_ping,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction,
};
use tracing::{debug, info, warn};

use super::{
    actions::{ActionContext, ActionOrigin, ActionStart, IpcError},
    admission::{self, Fast, PeerInfo, PeerKind, Refusal},
    binds,
    conn::{ConnState, Connection, ReadOutcome, TokenBucket},
    publisher::{self, Update},
    socket::{IpcSocket, SocketError},
    Admitting, ConnId, IpcState, JobId, ADMISSION_DEADLINE, MAX_ASYNC, MAX_ASYNC_ICONS, MAX_BATCH, MAX_CONNECTIONS,
    MAX_PIPELINED, READS_PER_WAKE, REPLY_HARD_LIMIT, REQUEST_BURST, REQUEST_RATE, SHUTDOWN_FLUSH, STALL_CHECK,
    STALL_TIMEOUT,
};
use crate::{client::RetryingListener, config::Chord};

/// An audit line (02 §12.7): target `skarn::ipc::audit`, at info with `[ipc] audit = true`, else
/// at debug.
macro_rules! audit {
    ($on:expr, $($arg:tt)+) => {
        if $on {
            tracing::info!(target: "skarn::ipc::audit", $($arg)+)
        } else {
            tracing::debug!(target: "skarn::ipc::audit", $($arg)+)
        }
    };
}

/// How a method the server does not answer itself went.
#[derive(Debug)]
pub enum Handled {
    /// Its reply (the method's reply struct as JSON), or why it failed.
    Done(Result<Value, IpcError>),
    /// It completes later through [`IpcState::complete`].
    #[allow(dead_code)] // Constructed by `window-icon`, `screenshot` and `pick-*` (IPC.13, IPC.15).
    Pending(JobId),
}

/// What the server needs from the rest of Skarn (and what the tests fake).
pub trait Dispatcher: Sized + 'static {
    fn ipc(&mut self) -> &mut IpcState;

    fn loop_handle(&self) -> LoopHandle<'static, Self>;

    /// Runs an action for the `action` and `batch` methods ([`crate::state::Skarn::run_action`]).
    fn run_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart;

    /// Answers every method but those the server answers itself. `fd` is the descriptor sent
    /// with the request line when its params ask for one (`"fd": true`).
    fn request(&mut self, conn: ConnId, peer: &Peer, request: &Request, fd: Option<OwnedFd>) -> Handled;

    /// `version.features` (02 §5).
    fn features(&self) -> Vec<String>;

    /// A connection closed, for whatever reason: its jobs and runtime binds are gone, and what
    /// it held (an idle inhibitor, a screenshot) is released
    /// ([`crate::state::Skarn::on_ipc_connection_closed`]).
    fn connection_closed(&mut self, conn: ConnId);

    /// The `[binds]` entry or global shortcut that has `chord` (normalised,
    /// [`super::binds::normalise`]), by its bind id: `register-bind` refuses it
    /// ([`super::binds::taken_by`]). `None` for a dispatcher with neither.
    fn bind_taken(&self, _chord: &Chord) -> Option<BindId> {
        None
    }

    /// The runtime binds changed (registered, unregistered, gone with their connection): global
    /// shortcuts keep off their chords ([`crate::state::Skarn::ipc_client_binds_changed`]).
    fn client_binds_changed(&mut self) {}

    /// The IPC clock (`time_ms` on the wire): milliseconds of Skarn's monotonic clock.
    fn time_ms(&self) -> u64;

    /// The objects the event stream needs at the end of this turn
    /// ([`crate::state::Skarn::ipc_event_update`]): everything of the topics
    /// [`publisher::Publisher::uninstalled`] names, and what may have changed of the others.
    /// Nothing, for a dispatcher without state.
    fn event_update(&mut self, _now: Instant) -> Update {
        Update::default()
    }
}

/// The classes a peer of `kind` may use under `config`, worked out at each request so that a
/// reload applies to the next one.
fn allowed(config: &super::IpcConfig, kind: &PeerKind) -> ClassSet {
    match kind {
        PeerKind::Host => config.allow,
        PeerKind::Flatpak { .. } | PeerKind::Snap { .. } if config.admits_sandboxed(kind.app_id()) => {
            config.sandboxed_classes()
        }
        _ => ClassSet::NONE,
    }
}

/// Opens the socket in `runtime_dir` for the Wayland display `display` and puts it, with the
/// server's helpers, into the event loop. Returns the socket's path.
pub fn start<D: Dispatcher>(d: &mut D, runtime_dir: Option<&Path>, display: &str) -> Result<PathBuf, SocketError> {
    if d.ipc().socket.is_some() {
        return Ok(d
            .ipc()
            .socket
            .as_ref()
            .map(|socket| socket.path().to_owned())
            .unwrap_or_default());
    }
    let euid = d.ipc().euid;
    let mut socket = IpcSocket::bind(runtime_dir, display, euid)?;
    let path = socket.path().to_owned();
    let listener = socket.take_listener().expect("a freshly bound socket has its listener");
    let handle = d.loop_handle();

    let source = RetryingListener::new(Generic::new(listener, Interest::READ, Mode::Level));
    let listening = handle.insert_source(source, |_, listener, d: &mut D| loop {
        match listener.accept() {
            Ok((stream, _)) => accept(d, stream, Instant::now()),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(PostAction::Continue),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    });
    let listening = listening.map_err(|err| SocketError::Io("watch the socket", err.error.into()))?;

    // Leftover work (requests beyond READS_PER_WAKE, replies of completed jobs) wakes the loop.
    let (ping, ping_source) = make_ping().map_err(|err| SocketError::Io("create the IPC wake-up", err))?;
    let woken = handle
        .insert_source(ping_source, |_, _, d: &mut D| service_pending(d, Instant::now()))
        .map_err(|err| SocketError::Io("watch the IPC wake-up", err.error.into()))?;

    let (sender, answers): (_, Channel<admission::Answer>) = channel::channel();
    let answering = handle
        .insert_source(answers, |event, _, d: &mut D| {
            if let channel::Event::Msg((ticket, kind)) = event {
                answered(d, ticket, kind, Instant::now());
            }
        })
        .map_err(|err| SocketError::Io("watch the admission workers", err.error.into()))?;

    let ipc = d.ipc();
    ipc.socket = Some(socket);
    // The stall timer is not among them: it only runs while some connection has output waiting
    // ([`arm_stall_timer`]), so an idle Skarn's loop sleeps.
    ipc.tokens = vec![listening, woken, answering];
    ipc.wake = Some(ping);
    ipc.answers = Some(sender);
    Ok(path)
}

/// Stops the server for good (Skarn exits): every connection gets `shutdown` with `reason`,
/// flushed for at most [`SHUTDOWN_FLUSH`] (blocking: the loop does not run any more), then
/// everything is closed and the socket unlinked.
pub fn stop<D: Dispatcher>(d: &mut D, reason: &str) {
    let now = Instant::now();
    let ids: Vec<ConnId> = d.ipc().connections.keys().copied().collect();
    let line = to_line(&Event::Shutdown { reason: reason.into() });
    for id in &ids {
        if let Some(conn) = d.ipc().connections.get_mut(id) {
            conn.queue(line.clone(), false, now);
        }
    }
    let deadline = now + SHUTDOWN_FLUSH;
    loop {
        let now = Instant::now();
        let mut waiting = Vec::new();
        for conn in d.ipc().connections.values_mut() {
            if matches!(conn.flush(now), Ok(false)) {
                waiting.push(conn.stream.clone());
            }
        }
        if waiting.is_empty() || now >= deadline {
            break;
        }
        let mut fds: Vec<_> = waiting
            .iter()
            .map(|stream| rustix::event::PollFd::new(stream.as_ref(), rustix::event::PollFlags::OUT))
            .collect();
        let left = deadline.saturating_duration_since(now);
        let timeout = rustix::event::Timespec::try_from(left).ok();
        let _ = rustix::event::poll(&mut fds, timeout.as_ref());
    }
    for id in ids {
        close(d, id, None);
    }
    close_socket(d);
}

/// Stops listening while Skarn runs on (`[ipc] enable = false` on reload): every connection
/// gets `shutdown` with `reason` and closes once that is written, after
/// [`SHUTDOWN_FLUSH`] at the latest; the socket is unlinked at once.
pub fn disable<D: Dispatcher>(d: &mut D, reason: &str) {
    let now = Instant::now();
    let line = to_line(&Event::Shutdown { reason: reason.into() });
    let ids: Vec<ConnId> = d.ipc().connections.keys().copied().collect();
    for id in ids {
        if let Some(conn) = d.ipc().connections.get_mut(&id) {
            conn.queue(line.clone(), false, now);
        }
        begin_closing(d, id, now);
        service(d, id, now);
    }
    close_socket(d);
}

/// Removes the listener and the helpers from the loop, refuses peers still being admitted and
/// unlinks the socket.
fn close_socket<D: Dispatcher>(d: &mut D) {
    let handle = d.loop_handle();
    let ipc = d.ipc();
    for token in ipc.tokens.drain(..).chain(ipc.stall_timer.take()) {
        handle.remove(token);
    }
    for (_, admitting) in std::mem::take(&mut ipc.admitting) {
        handle.remove(admitting.timer);
    }
    ipc.wake = None;
    ipc.answers = None;
    ipc.socket = None;
}

/// The end of a loop turn: publishes the turn's events, answers the `subscribe`s and `sync`s
/// read this turn, closes what is past a deadline, and carries on with connections that have
/// work left.
pub fn refresh<D: Dispatcher>(d: &mut D, now: Instant) {
    publish(d, now);
    let ipc = d.ipc();
    if ipc.connections.is_empty() && ipc.admitting.is_empty() {
        return;
    }
    // A subscriber that has fallen behind gets its `sync` answer after what it missed (02 §10.5).
    let publisher = &ipc.publisher;
    let syncs: Vec<(ConnId, Option<RequestId>)> = ipc
        .connections
        .values_mut()
        .filter(|conn| !publisher.in_pending(conn.id))
        .filter_map(|conn| conn.sync.take().map(|id| (conn.id, id)))
        .collect();
    if !syncs.is_empty() {
        let reply = SyncReply {
            seq: d.ipc().publisher.seq(),
            time_ms: d.time_ms(),
        };
        for (conn, id) in syncs {
            queue_reply(d, conn, Reply::ok(id, &reply), now);
            d.ipc().needs_service.insert(conn);
        }
    }
    check_deadlines(d, now);
    service_pending(d, now);
}

/// The event stream's part of the end of a turn (02 §10.4): the dispatcher builds what changed,
/// the batch goes out, the turn's `subscribe`s are answered, and subscribers whose output drained
/// get what they missed. A throttled change arms a wake-up for the turn it is due in.
pub fn publish<D: Dispatcher>(d: &mut D, now: Instant) {
    if d.ipc().publisher.idle() {
        return;
    }
    let update = d.event_update(now);
    let time_ms = d.time_ms();
    let ipc = d.ipc();
    let IpcState {
        publisher,
        connections,
        needs_service,
        ..
    } = ipc;
    if let Some(batch) = publisher.apply(update, now, time_ms) {
        publisher.fan_out(&batch, connections, now);
        // Written by the connections' own service, which the refresh runs next.
        needs_service.extend(publisher.subscriptions().map(|(conn, _)| conn));
    }
    // Reading goes on after a `subscribe` is answered.
    needs_service.extend(publisher.answer_subscribes(connections, now, time_ms));
    needs_service.extend(publisher.flush_drained(connections, now, time_ms));
    let wake = publisher.take_wake();
    if let Some(at) = wake {
        arm_event_timer(d, at, now);
    }
}

/// Wakes the loop at `at` (a throttled change is due then), unless a wake-up comes earlier.
fn arm_event_timer<D: Dispatcher>(d: &mut D, at: Instant, now: Instant) {
    if d.ipc().event_timer.is_some_and(|(armed, _)| armed <= at && armed > now) {
        return;
    }
    let handle = d.loop_handle();
    if let Some((_, token)) = d.ipc().event_timer.take() {
        handle.remove(token);
    }
    // The timer only wakes the loop: the turn it ends publishes what is due.
    let timer = handle.insert_source(Timer::from_deadline(at), move |_, _, d: &mut D| {
        if d.ipc().event_timer.is_some_and(|(armed, _)| armed == at) {
            d.ipc().event_timer = None;
        }
        TimeoutAction::Drop
    });
    match timer {
        Ok(token) => d.ipc().event_timer = Some((at, token)),
        Err(err) => warn!("cannot arm the IPC event timer: {}", err.error),
    }
}

/// `[ipc] allow` changed: every subscriber loses the topics it may no longer read, and is told
/// with `unsubscribed {reason: "permission"}` (02 §3.2).
pub fn revoke_topics<D: Dispatcher>(d: &mut D, now: Instant) {
    let ipc = d.ipc();
    let mut revoked = Vec::new();
    for (conn, topics) in ipc.publisher.subscriptions() {
        let Some(connection) = ipc.connections.get(&conn) else {
            continue;
        };
        let classes = allowed(&ipc.config, &connection.peer.kind);
        let lost: TopicSet = topics.iter().filter(|topic| !classes.contains(topic.class())).collect();
        if !lost.is_empty() {
            revoked.push((conn, lost));
        }
    }
    for (conn, lost) in revoked {
        ipc.publisher.unsubscribe(conn, lost);
        let event = Event::Unsubscribed {
            topics: lost.iter().collect(),
            reason: "permission".into(),
        };
        if let Some(connection) = ipc.connections.get_mut(&conn) {
            connection.queue(to_line(&event), false, now);
        }
        ipc.needs_service.insert(conn);
    }
    if ipc.publisher.wanted().is_empty() {
        ipc.marks = Default::default();
    }
}

/// Services every connection that has work left over.
pub fn service_pending<D: Dispatcher>(d: &mut D, now: Instant) {
    let pending = std::mem::take(&mut d.ipc().needs_service);
    for conn in pending {
        service(d, conn, now);
    }
}

/// Closes connections past a deadline: closing ones whose output did not drain in time, and
/// ones whose reader stalled for [`STALL_TIMEOUT`]; refuses peers whose admission worker did not
/// answer in time.
pub fn check_deadlines<D: Dispatcher>(d: &mut D, now: Instant) {
    let audit = d.ipc().config.audit;
    let mut expired = Vec::new();
    for conn in d.ipc().connections.values() {
        if matches!(conn.state, ConnState::Closing { deadline } if deadline <= now) {
            expired.push((conn.id, None));
        } else if conn.stalled_for(now) >= STALL_TIMEOUT {
            info!(conn = %conn.id, pid = conn.peer.pid, "closing an IPC connection that stopped reading");
            expired.push((conn.id, Some("stall")));
        }
    }
    for (conn, limit) in expired {
        if let Some(limit) = limit {
            audit!(audit, conn = %conn, limit, "IPC connection closed for a limit");
        }
        close(d, conn, None);
    }
    expire_admissions(d, now);
}

/// Refuses the peers whose admission worker has not answered by `now` (fail closed).
pub fn expire_admissions<D: Dispatcher>(d: &mut D, now: Instant) {
    let late: Vec<u64> = d
        .ipc()
        .admitting
        .iter()
        .filter(|(_, admitting)| admitting.deadline <= now)
        .map(|(ticket, _)| *ticket)
        .collect();
    for ticket in late {
        let Some(admitting) = d.ipc().admitting.remove(&ticket) else {
            continue;
        };
        d.loop_handle().remove(admitting.timer);
        let peer = PeerInfo {
            pid: u32::try_from(admitting.pid).ok(),
            program: admitting.program,
            kind: PeerKind::Unknown {
                reason: format!("no answer within {} s", ADMISSION_DEADLINE.as_secs()),
            },
        };
        refuse_sandboxed(d, admitting.stream, &peer);
    }
}

/// A connection was accepted: admission steps 1–3, then admitted, refused, or handed to a
/// worker.
fn accept<D: Dispatcher>(d: &mut D, stream: UnixStream, now: Instant) {
    let ipc = d.ipc();
    let audit = ipc.config.audit;
    if let Err(err) = stream.set_nonblocking(true) {
        warn!("cannot make an IPC connection non-blocking: {err}");
        return;
    }
    if ipc.connections.len() + ipc.admitting.len() >= MAX_CONNECTIONS {
        write_refusal(
            &stream,
            ErrorBody::new(
                ErrorCode::TooManyConnections,
                format!("Skarn serves at most {MAX_CONNECTIONS} IPC connections"),
            ),
        );
        audit!(audit, limit = "connections", "IPC connection refused for a limit");
        return;
    }
    match admission::identify_fast(&stream, ipc.own_mnt_ns.as_deref(), &ipc.proc_root, ipc.euid) {
        Fast::Admit(peer) => decide(d, stream, peer, now),
        Fast::Refuse(Refusal::OtherUser { uid }) => {
            // Silently: another user learns nothing. Logged once per uid.
            if ipc.refused_uids.insert(uid) {
                warn!(uid, "refused IPC connections of another user");
            }
        }
        Fast::Refuse(Refusal::Gone(reason)) => debug!("IPC connection dropped: {reason}"),
        Fast::SlowPath { pid, pidfd, program } => {
            let sender = ipc.answers.clone();
            let ticket = match &sender {
                Some(sender) => ipc.pool.start(&ipc.proc_root.clone(), pid, pidfd.as_ref(), sender),
                None => None,
            };
            let Some(ticket) = ticket else {
                if !ipc.warned_pool_full {
                    ipc.warned_pool_full = true;
                    warn!("IPC admission workers are all busy; refusing peers in other mount namespaces");
                }
                let peer = PeerInfo {
                    pid: u32::try_from(pid).ok(),
                    program,
                    kind: PeerKind::Unknown {
                        reason: "every admission worker is busy".into(),
                    },
                };
                refuse_sandboxed(d, stream, &peer);
                return;
            };
            let timer = d
                .loop_handle()
                .insert_source(Timer::from_duration(ADMISSION_DEADLINE), |_, _, d: &mut D| {
                    expire_admissions(d, Instant::now());
                    TimeoutAction::Drop
                });
            let timer = match timer {
                Ok(timer) => timer,
                Err(err) => {
                    warn!("cannot arm an IPC admission deadline: {}", err.error);
                    return;
                }
            };
            d.ipc().admitting.insert(
                ticket,
                Admitting {
                    stream,
                    pid,
                    program,
                    deadline: now + ADMISSION_DEADLINE,
                    timer,
                },
            );
        }
    }
}

/// A worker identified the peer it was given `ticket` for.
fn answered<D: Dispatcher>(d: &mut D, ticket: u64, kind: PeerKind, now: Instant) {
    let ipc = d.ipc();
    ipc.pool.finished();
    ipc.warned_pool_full = false;
    // Too late: the peer was refused at its deadline.
    let Some(admitting) = ipc.admitting.remove(&ticket) else {
        return;
    };
    d.loop_handle().remove(admitting.timer);
    let peer = PeerInfo {
        pid: u32::try_from(admitting.pid).ok(),
        program: admitting.program,
        kind,
    };
    decide(d, admitting.stream, peer, now);
}

/// Step 5 of admission: a host peer and a sandboxed one `[ipc] sandboxed_read` lists are
/// admitted, every other one refused.
fn decide<D: Dispatcher>(d: &mut D, stream: UnixStream, peer: PeerInfo, now: Instant) {
    let config = &d.ipc().config;
    let admitted = match &peer.kind {
        PeerKind::Host => true,
        PeerKind::Flatpak { .. } | PeerKind::Snap { .. } => config.admits_sandboxed(peer.kind.app_id()),
        PeerKind::Unknown { .. } => false,
    };
    if admitted {
        admit(d, stream, peer, now);
    } else {
        refuse_sandboxed(d, stream, &peer);
    }
}

/// Sends a sandboxed (or unidentifiable) peer its one line and closes the connection.
fn refuse_sandboxed<D: Dispatcher>(d: &mut D, stream: UnixStream, peer: &PeerInfo) {
    let audit = d.ipc().config.audit;
    let reason = match &peer.kind {
        PeerKind::Unknown { reason } => reason.as_str(),
        _ => "sandboxed",
    };
    audit!(
        audit,
        pid = peer.pid,
        program = peer.program.as_deref(),
        kind = peer.kind.as_str(),
        app_id = peer.kind.app_id(),
        reason,
        "IPC connection refused"
    );
    write_refusal(
        &stream,
        ErrorBody::new(ErrorCode::Sandboxed, "sandboxed applications cannot use Skarn's IPC"),
    );
}

/// Writes one error line to a connection about to be dropped, as far as the socket takes it
/// without blocking.
fn write_refusal(stream: &UnixStream, error: ErrorBody) {
    let line = to_line(&Reply::error(None, error));
    let _ = rustix::net::send(
        stream,
        &line,
        rustix::net::SendFlags::NOSIGNAL | rustix::net::SendFlags::DONTWAIT,
    );
}

/// Makes `stream` an admitted connection and watches it.
fn admit<D: Dispatcher>(d: &mut D, stream: UnixStream, peer: PeerInfo, now: Instant) {
    let ipc = d.ipc();
    let id = ConnId(ipc.next_conn);
    ipc.next_conn += 1;
    let classes = allowed(&ipc.config, &peer.kind);
    audit!(
        ipc.config.audit,
        conn = %id,
        pid = peer.pid,
        program = peer.program.as_deref(),
        kind = peer.kind.as_str(),
        app_id = peer.kind.app_id(),
        allowed = %class_list(classes),
        "IPC connection admitted"
    );
    let mut conn = Connection::new(
        id,
        stream,
        peer,
        TokenBucket::new(REQUEST_RATE, REQUEST_BURST, now),
        now,
    );
    let source = Generic::new(conn.stream.clone(), Interest::BOTH, Mode::Edge);
    let token = d.loop_handle().insert_source(source, move |_, _, d: &mut D| {
        // An edge: there may be something to read again (or the end of the stream).
        if let Some(conn) = d.ipc().connections.get_mut(&id) {
            conn.readable = true;
        }
        service(d, id, Instant::now());
        Ok(PostAction::Continue)
    });
    match token {
        Ok(token) => conn.token = Some(token),
        Err(err) => {
            warn!("cannot watch an IPC connection: {}", err.error);
            return;
        }
    }
    d.ipc().connections.insert(id, conn);
    // What arrived with the connection is read at once.
    service(d, id, now);
}

/// Closes a connection: its source, its jobs, its descriptors; then the dispatcher hears of it.
/// `limit` names the limit it was closed for, for the audit log.
fn close<D: Dispatcher>(d: &mut D, id: ConnId, limit: Option<&'static str>) {
    let handle = d.loop_handle();
    let ipc = d.ipc();
    let Some(conn) = ipc.connections.remove(&id) else {
        return;
    };
    if let Some(limit) = limit {
        audit!(ipc.config.audit, conn = %id, limit, "IPC connection closed for a limit");
    }
    if let Some(token) = conn.token {
        handle.remove(token);
    }
    ipc.jobs.retain(|_, job| job.conn != id);
    ipc.needs_service.remove(&id);
    ipc.publisher.remove(id);
    if ipc.publisher.wanted().is_empty() {
        // Nothing marked is built any more: the marks would only keep dead windows alive.
        ipc.marks = Default::default();
    }
    // Its runtime binds go with it (`bind-removed` to the `binds` subscribers).
    let unbound = !ipc.client_binds.remove_conn(id).is_empty();
    if unbound {
        ipc.touch(skarn_ipc::Topic::Binds);
    }
    debug!(conn = %id, client = conn.client_name.as_deref(), "IPC connection closed");
    drop(conn);
    if unbound {
        d.client_binds_changed();
    }
    d.connection_closed(id);
}

/// Stops reading from a connection: what is queued is written, then it closes, after
/// [`SHUTDOWN_FLUSH`] at the latest.
fn begin_closing<D: Dispatcher>(d: &mut D, id: ConnId, now: Instant) {
    let Some(conn) = d.ipc().connections.get_mut(&id) else {
        return;
    };
    if matches!(conn.state, ConnState::Closing { .. }) {
        return;
    }
    conn.state = ConnState::Closing {
        deadline: now + SHUTDOWN_FLUSH,
    };
    let timer = d
        .loop_handle()
        .insert_source(Timer::from_duration(SHUTDOWN_FLUSH), |_, _, d: &mut D| {
            check_deadlines(d, Instant::now());
            TimeoutAction::Drop
        });
    if let Err(err) = timer {
        warn!("cannot arm an IPC close deadline: {}", err.error);
    }
}

/// Queues `reply` on `conn`.
fn queue_reply<D: Dispatcher>(d: &mut D, conn: ConnId, reply: Reply, now: Instant) {
    if let Some(conn) = d.ipc().connections.get_mut(&conn) {
        conn.queue(to_line(&reply), true, now);
    }
}

/// Makes sure the stall check runs every [`STALL_CHECK`] while some connection has output
/// waiting, which is all it looks at besides deadlines that have timers of their own; with none
/// waiting it stops, and the next flush that leaves output behind arms it again. An idle Skarn's
/// loop thus has nothing of the IPC's to wake for.
fn arm_stall_timer<D: Dispatcher>(d: &mut D) {
    if d.ipc().stall_timer.is_some() {
        return;
    }
    let armed = d
        .loop_handle()
        .insert_source(Timer::from_duration(STALL_CHECK), |_, _, d: &mut D| {
            d.ipc().stall_timer = None;
            check_deadlines(d, Instant::now());
            if d.ipc().connections.values().any(|conn| conn.out_bytes() > 0) {
                arm_stall_timer(d);
            }
            TimeoutAction::Drop
        });
    match armed {
        Ok(token) => d.ipc().stall_timer = Some(token),
        Err(err) => warn!("cannot arm the IPC stall timer: {}", err.error),
    }
}

/// Does a connection's I/O (see the [module docs](self)).
pub fn service<D: Dispatcher>(d: &mut D, id: ConnId, now: Instant) {
    let mut processed = 0;
    loop {
        let ipc = d.ipc();
        let Some(conn) = ipc.connections.get_mut(&id) else {
            return;
        };
        if let Err(err) = conn.flush(now) {
            debug!(conn = %id, "IPC connection lost: {err}");
            close(d, id, None);
            return;
        }
        if conn.out_bytes() > REPLY_HARD_LIMIT {
            warn!(conn = %id, pid = conn.peer.pid, "closing an IPC connection that does not read its replies");
            close(d, id, Some("output"));
            return;
        }
        // Output the flush could not write: a reader that stopped is noticed by the stall check.
        if conn.out_bytes() > 0 {
            arm_stall_timer(d);
        }
        let ipc = d.ipc();
        let Some(conn) = ipc.connections.get_mut(&id) else {
            return;
        };
        let idle = conn.out_bytes() == 0 && conn.jobs == 0;
        if matches!(conn.state, ConnState::Closing { .. }) {
            if conn.out_bytes() == 0 {
                close(d, id, None);
            }
            return;
        }
        if conn.sync.is_some() || ipc.publisher.awaits(id) || conn.unanswered() >= MAX_PIPELINED {
            return;
        }
        if processed >= READS_PER_WAKE {
            ipc.needs_service.insert(id);
            if let Some(wake) = &ipc.wake {
                wake.ping();
            }
            return;
        }
        match conn.next_line() {
            Some(Ok((line, end))) => {
                processed += 1;
                handle_line(d, id, &line, end, now);
                continue;
            }
            Some(Err(too_long)) => {
                let error = ErrorBody::new(ErrorCode::RequestTooLarge, too_long.to_string());
                queue_reply(d, id, Reply::error(None, error), now);
                close_for_limit(d, id, "line", now);
                continue;
            }
            None => {}
        }
        if conn.eof {
            // Every reply is out, or nobody is left to read the ones still to come (a peer that
            // only shut its writing half down waits for its jobs).
            if idle || conn.hung_up() {
                close(d, id, None);
            }
            return;
        }
        if !conn.readable {
            return;
        }
        match conn.read() {
            Ok(ReadOutcome::Data(_)) => {}
            Ok(ReadOutcome::WouldBlock) => {
                conn.readable = false;
                return;
            }
            Ok(ReadOutcome::Eof) => conn.eof = true,
            Err(err) => {
                debug!(conn = %id, "IPC connection lost: {err}");
                close(d, id, None);
                return;
            }
        }
    }
}

/// Closes `id` once what is queued is written, and audits the limit it hit.
fn close_for_limit<D: Dispatcher>(d: &mut D, id: ConnId, limit: &'static str, now: Instant) {
    let audit = d.ipc().config.audit;
    audit!(audit, conn = %id, limit, "IPC connection closed for a limit");
    begin_closing(d, id, now);
}

/// One request line: the rate bucket, the envelope, then the request.
fn handle_line<D: Dispatcher>(d: &mut D, id: ConnId, line: &[u8], end: u64, now: Instant) {
    let Some(conn) = d.ipc().connections.get_mut(&id) else {
        return;
    };
    if let Err(wait) = conn.bucket.take(now) {
        conn.drop_fds_before(end);
        let retry_ms = wait.as_millis().max(1) as u64;
        let id_of = ClientMessage::parse(line).ok().and_then(|message| message.id);
        let error =
            ErrorBody::new(ErrorCode::RateLimited, "too many requests").with_data(json!({ "retry_ms": retry_ms }));
        queue_reply(d, id, Reply::error(id_of, error), now);
        return;
    }
    match ClientMessage::parse(line) {
        Ok(message) => handle_request(d, id, message, end, now),
        Err(err) => queue_reply(d, id, err.reply(), now),
    }
    if let Some(conn) = d.ipc().connections.get_mut(&id) {
        conn.drop_fds_before(end);
    }
}

/// The class list of a set, for logs: `read,window`.
fn class_list(classes: ClassSet) -> String {
    classes.iter().map(Class::as_str).collect::<Vec<_>>().join(",")
}

/// Whether `action` may answer later (a job), and so counts against [`MAX_ASYNC`].
fn action_may_wait(action: &Action) -> bool {
    matches!(
        action,
        Action::SendKeys { .. } | Action::Type { .. } | Action::Screenshot(_) | Action::KillWindow { .. }
    )
}

/// Whether `action` may go in a `batch` (02 §9.7): not the ones that answer later. (`kill-window`
/// is asynchronous only for X11 windows, which is known when it runs: the batch runs it and does
/// not wait, see [`run_batch`].)
fn batchable(action: &Action) -> bool {
    !matches!(
        action,
        Action::SendKeys { .. } | Action::Type { .. } | Action::Screenshot(_)
    )
}

/// The in-flight limit of a method the dispatcher answers, if it may answer later.
fn request_async_limit(request: &Request) -> Option<usize> {
    match request {
        Request::Screenshot(_)
        | Request::PickColor(_)
        | Request::PickWindow(_)
        | Request::ClipboardEntry(_)
        | Request::ClipboardCopy(_)
        | Request::ClipboardDelete(_)
        | Request::ClipboardClear(_) => Some(MAX_ASYNC),
        Request::WindowIcon(_) => Some(MAX_ASYNC_ICONS),
        _ => None,
    }
}

/// A parsed request: classes, then the method.
fn handle_request<D: Dispatcher>(d: &mut D, id: ConnId, message: ClientMessage, end: u64, now: Instant) {
    let ClientMessage {
        id: request_id,
        request,
    } = message;
    let ipc = d.ipc();
    let audit = ipc.config.audit;
    let Some(conn) = ipc.connections.get_mut(&id) else {
        return;
    };
    let allowed = allowed(&ipc.config, &conn.peer.kind);
    let needed = request.classes();
    if let Some(class) = needed.missing_from(allowed).iter().next() {
        let error = ErrorBody::new(
            ErrorCode::PermissionDenied,
            format!("`{}` needs the {class} class", request.method()),
        )
        .with_data(json!({ "class": class.as_str() }));
        queue_reply(d, id, Reply::error(request_id, error), now);
        return;
    }
    for class in needed.missing_from(conn.used).iter() {
        audit!(audit, conn = %id, class = class.as_str(), method = request.method(), "IPC class used");
    }
    conn.used = conn.used.union(needed);
    let peer = conn.wire_peer();
    let jobs = conn.jobs;

    let reply = match request {
        Request::Hello(params) => Some(Reply::ok_or_error(
            request_id.clone(),
            hello(d, id, params, allowed, now),
        )),
        Request::Version(_) => Some(Reply::ok(request_id.clone(), &version(d))),
        Request::Permissions(_) => Some(Reply::ok(request_id.clone(), &permissions(d, id, allowed))),
        Request::Sync(_) => {
            if let Some(conn) = d.ipc().connections.get_mut(&id) {
                conn.sync = Some(request_id);
            }
            return;
        }
        Request::Subscribe(params) => {
            // Answered with its snapshot at the end of the turn (see `publish`).
            let topics = match params.topics {
                Some(topics) => topics.into_iter().collect(),
                None => TopicSet::DEFAULT,
            };
            d.ipc().publisher.subscribe(id, request_id, topics, params.snapshot);
            return;
        }
        Request::Unsubscribe(params) => {
            let topics = match params.topics {
                Some(topics) => topics.into_iter().collect(),
                None => TopicSet::ALL,
            };
            let left = d.ipc().publisher.unsubscribe(id, topics);
            if d.ipc().publisher.wanted().is_empty() {
                d.ipc().marks = Default::default();
            }
            Some(Reply::ok(request_id.clone(), &publisher::unsubscribe_reply(left)))
        }
        Request::Action(action) => {
            if action_may_wait(&action) && jobs >= MAX_ASYNC {
                Some(Reply::error(request_id.clone(), busy()))
            } else {
                run_ipc_action(d, id, peer, allowed, request_id.clone(), &action)
            }
        }
        Request::Batch(params) => Some(Reply::ok_or_error(
            request_id.clone(),
            run_batch(d, id, peer, allowed, params),
        )),
        Request::RegisterBind(params) => Some(Reply::ok_or_error(
            request_id.clone(),
            binds::register(d, id, peer, &params),
        )),
        Request::UnregisterBind(params) => Some(Reply::ok_or_error(
            request_id.clone(),
            binds::unregister(d, id, &params.id).map(|()| json!({})),
        )),
        request => {
            if request_async_limit(&request).is_some_and(|limit| jobs >= limit) {
                Some(Reply::error(request_id.clone(), busy()))
            } else {
                let fd = match wants_fd(&request) {
                    true => match d.ipc().connections.get_mut(&id).and_then(|conn| conn.claim_fd(end)) {
                        Some(fd) => Some(fd),
                        None => {
                            let error = ErrorBody::new(
                                ErrorCode::InvalidParams,
                                "`fd` is true but no file descriptor came with the request",
                            )
                            .with_data(json!({ "field": "params.fd" }));
                            queue_reply(d, id, Reply::error(request_id, error), now);
                            return;
                        }
                    },
                    false => None,
                };
                let first_job = d.ipc().next_job;
                match d.request(id, &peer, &request, fd) {
                    Handled::Done(result) => {
                        forget_jobs_since(d, id, first_job, None);
                        Some(match result {
                            Ok(value) => Reply {
                                id: request_id.clone(),
                                result: skarn_ipc::ReplyResult::Ok(value),
                            },
                            Err(error) => Reply::error(request_id.clone(), error),
                        })
                    }
                    Handled::Pending(job) => {
                        forget_jobs_since(d, id, first_job, Some(job));
                        d.ipc().bind_job(job, request_id.clone());
                        None
                    }
                }
            }
        }
    };
    if let Some(reply) = reply {
        queue_reply(d, id, reply, now);
    }
}

/// The request's params ask for the descriptor sent with its line.
fn wants_fd(request: &Request) -> bool {
    matches!(request, Request::Screenshot(params) if params.fd)
        || matches!(request, Request::ClipboardEntry(params) if params.fd)
}

fn busy() -> ErrorBody {
    ErrorBody::new(ErrorCode::Busy, "this connection has too many requests in flight")
}

/// Jobs a dispatch allocated for `conn` from `first` on that it did not return (`keep`): an arm
/// that failed after allocating one. They would otherwise count against the connection forever.
fn forget_jobs_since<D: Dispatcher>(d: &mut D, conn: ConnId, first: u64, keep: Option<JobId>) {
    let ipc = d.ipc();
    let stray: Vec<JobId> = ipc
        .jobs
        .iter()
        .filter(|(job, entry)| job.0 >= first && entry.conn == conn && Some(**job) != keep)
        .map(|(job, _)| *job)
        .collect();
    for job in stray {
        ipc.jobs.remove(&job);
        if let Some(conn) = ipc.connections.get_mut(&conn) {
            conn.jobs = conn.jobs.saturating_sub(1);
        }
    }
}

/// `hello`: names the client for the log and checks the protocol major.
fn hello<D: Dispatcher>(
    d: &mut D,
    id: ConnId,
    params: HelloParams,
    allowed: ClassSet,
    now: Instant,
) -> Result<HelloReply, ErrorBody> {
    let name = params.client.map(|mut name| {
        if name.len() > 64 {
            let mut end = 64;
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            name.truncate(end);
        }
        name
    });
    if let Some(conn) = d.ipc().connections.get_mut(&id) {
        debug!(conn = %id, client = name.as_deref(), "IPC hello");
        conn.client_name = name;
    }
    if let Some(major) = params.ipc_major.filter(|major| *major != PROTOCOL.major) {
        begin_closing(d, id, now);
        return Err(ErrorBody::new(
            ErrorCode::UnsupportedVersion,
            format!("this Skarn speaks IPC protocol {}, not {major}", PROTOCOL.major),
        ));
    }
    Ok(HelloReply {
        version: version(d),
        permissions: permissions(d, id, allowed),
    })
}

/// `version`.
fn version<D: Dispatcher>(d: &mut D) -> Version {
    Version {
        compositor: env!("CARGO_PKG_VERSION").to_owned(),
        commit: option_env!("SKARN_GIT_COMMIT").map(str::to_owned),
        ipc: PROTOCOL,
        features: d.features(),
    }
}

/// `permissions` of connection `id`.
fn permissions<D: Dispatcher>(d: &mut D, id: ConnId, allowed: ClassSet) -> Permissions {
    let Some(conn) = d.ipc().connections.get(&id) else {
        return Permissions::default();
    };
    Permissions {
        peer: conn.wire_peer(),
        sandboxed: conn.peer.kind.is_sandboxed(),
        allowed: allowed.iter().collect(),
    }
}

/// The actions whose every use is audited (02 §12.7).
fn audited(action: &Action) -> bool {
    matches!(
        action.class(),
        Class::Exec | Class::Session | Class::Output | Class::Capture
    )
}

/// The `action` method: runs it for the connection; `None` when it answers later.
fn run_ipc_action<D: Dispatcher>(
    d: &mut D,
    id: ConnId,
    peer: Peer,
    allowed: ClassSet,
    request_id: Option<RequestId>,
    action: &Action,
) -> Option<Reply> {
    let audit = d.ipc().config.audit;
    let first_job = d.ipc().next_job;
    let ctx = ActionContext {
        origin: ActionOrigin::Ipc { conn: id, peer },
        allowed,
    };
    let start = d.run_action(action, &ctx);
    if audited(action) {
        let result = match &start {
            ActionStart::Done(Ok(_)) => "ok".to_owned(),
            ActionStart::Done(Err(err)) => err.code.to_string(),
            ActionStart::Pending(_) => "pending".to_owned(),
        };
        audit!(audit, conn = %id, action = %action.to_value(), result, "IPC action");
    }
    match start {
        ActionStart::Done(result) => {
            forget_jobs_since(d, id, first_job, None);
            Some(Reply::ok_or_error(request_id, result))
        }
        ActionStart::Pending(job) => {
            forget_jobs_since(d, id, first_job, Some(job));
            d.ipc().bind_job(job, request_id);
            None
        }
    }
}

/// The `batch` method (02 §9.7): every class was checked before (all or nothing); asynchronous
/// actions refuse the whole batch; the rest run in order, up to the first error with
/// `stop_on_error`. An action that turns out to answer later (`kill-window` of an X11 window)
/// counts as done: its job is detached and its completion dropped.
fn run_batch<D: Dispatcher>(
    d: &mut D,
    id: ConnId,
    peer: Peer,
    allowed: ClassSet,
    params: BatchParams,
) -> Result<BatchReply, ErrorBody> {
    if params.actions.len() > MAX_BATCH {
        return Err(ErrorBody::new(
            ErrorCode::BatchTooLarge,
            format!("a batch holds at most {MAX_BATCH} actions"),
        ));
    }
    if let Some(action) = params.actions.iter().find(|action| !batchable(action)) {
        return Err(ErrorBody::new(
            ErrorCode::NotBatchable,
            format!("`{}` answers later and cannot go in a batch", action.name()),
        ));
    }
    let audit = d.ipc().config.audit;
    let ctx = ActionContext {
        origin: ActionOrigin::Ipc { conn: id, peer },
        allowed,
    };
    let mut results = Vec::with_capacity(params.actions.len());
    for action in &params.actions {
        let first_job = d.ipc().next_job;
        let start = d.run_action(action, &ctx);
        let result = match start {
            ActionStart::Done(result) => {
                forget_jobs_since(d, id, first_job, None);
                result
            }
            ActionStart::Pending(job) => {
                forget_jobs_since(d, id, first_job, Some(job));
                d.ipc().detach_job(job);
                Ok(Default::default())
            }
        };
        if audited(action) {
            let outcome = match &result {
                Ok(_) => "ok".to_owned(),
                Err(err) => err.code.to_string(),
            };
            audit!(audit, conn = %id, action = %action.to_value(), result = outcome, "IPC action");
        }
        let failed = result.is_err();
        results.push(match result {
            Ok(reply) => BatchResult::Ok(reply),
            Err(error) => BatchResult::Error(error),
        });
        if failed && params.stop_on_error {
            break;
        }
    }
    Ok(BatchReply { results })
}

/// Building replies from results.
trait ReplyExt {
    fn ok_or_error<T: Serialize>(id: Option<RequestId>, result: Result<T, ErrorBody>) -> Reply;
}

impl ReplyExt for Reply {
    fn ok_or_error<T: Serialize>(id: Option<RequestId>, result: Result<T, ErrorBody>) -> Reply {
        match result {
            Ok(value) => Reply::ok(id, &value),
            Err(error) => Reply::error(id, error),
        }
    }
}

/// The `unsupported` answer of a method whose package has not landed (02 §22: its IPC paths
/// answer `unsupported` until then).
pub fn unsupported(feature: &str) -> Handled {
    Handled::Done(Err(ErrorBody::new(
        ErrorCode::Unsupported,
        format!("{feature} is not supported by this build of Skarn yet"),
    )
    .with_data(json!({ "feature": feature }))))
}
