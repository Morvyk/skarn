//! Who is at the other end of a Wayland connection.
//!
//! Every client Skarn inserts carries a [`ClientState`] whose [`ClientRole`] is chosen by the
//! code that accepted the connection and never changes afterwards; nothing a client sends can
//! raise it. The privileged protocols and the capture policy ([`crate::capture::policy`]) decide
//! from the role alone:
//!
//! * [`ClientRole::Regular`]: connected to the listening socket (`WAYLAND_DISPLAY`).
//! * [`ClientRole::Portal`]: xdg-desktop-portal-skarn, which Skarn spawns itself and hands one
//!   end of a socket pair (`WAYLAND_SOCKET`). There is no second listening socket and no pid
//!   check: the socket pair is the privilege.
//! * [`ClientRole::PortalDialog`]: a socket the portal passes in for a dialog it runs (the file
//!   chooser). Unprivileged: it may list windows like a regular client but never capture, and
//!   its windows are parented to the application that asked for the dialog.
//! * [`ClientRole::Sandboxed`]: connected through a `wp_security_context_v1` listener.
//! * [`ClientRole::Typist`]: Skarn's own typist ([`crate::synthetic::typist`]), a thread of this
//!   process on a socket pair that types the IPC's `type` and `send-keys` through a virtual
//!   keyboard. It sees that keyboard's manager and nothing privileged: no capture, no window
//!   list.
//!
//! XWayland is the one client without a role: Smithay inserts it with its own
//! `XWaylandClientData`, and every check treats a missing role as the least privileged.
//!
//! # wp_security_context_v1
//!
//! A sandbox engine (Flatpak) cannot rely on Skarn telling its applications apart from native
//! ones by their socket: they would all connect to `WAYLAND_DISPLAY`. Instead the engine, a
//! regular client itself, creates a listening socket, attaches the sandbox's name and the
//! application id to it through the protocol and mounts it into the sandbox as the
//! application's display. Skarn accepts connections on that socket for as long as the engine
//! keeps the context's close fd open, and every client that connects through it is
//! [`ClientRole::Sandboxed`]. The manager global is only shown to regular clients and the
//! portal: a sandboxed client must not be able to hand itself (or anyone) a fresh context, and
//! dialog clients and XWayland have no use for one.
//!
//! The listening socket is whatever file descriptor the engine sent, and nothing checks what
//! it is. A listener that fails is therefore closed on its own ([`GuardedListener`]) rather
//! than allowed to take the compositor's event loop down with it. The display socket cannot be
//! closed like that: it rests after a failed `accept` and listens again ([`RetryingListener`]).

use std::{
    fmt, io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::Arc,
    time::Duration,
};

use smithay::reexports::calloop::{
    self,
    ping::Ping,
    timer::{TimeoutAction, Timer},
    EventSource, Poll, PostAction, Readiness, Token, TokenFactory,
};
use smithay::reexports::wayland_server::{
    backend::{ClientData, ClientId, DisconnectReason},
    Client,
};
use smithay::wayland::compositor::CompositorClientState;
use smithay::wayland::security_context::{SecurityContext, SecurityContextHandler, SecurityContextListenerSource};
use tracing::{debug, error, info, warn};

use crate::state::Skarn;

/// Id of a dialog link created by `skarn_portal_manager_v1.create_dialog_client`.
pub type DialogId = u64;

/// Who is at the other end of a Wayland connection. Set only by Skarn when it inserts the client.
#[derive(Debug, Clone, Default)]
pub enum ClientRole {
    /// Connected to the listening socket (`WAYLAND_DISPLAY`).
    #[default]
    Regular,
    /// xdg-desktop-portal-skarn, inserted by the supervisor over a socketpair (`WAYLAND_SOCKET`).
    Portal,
    /// A socket handed in by `create_dialog_client` (the file chooser). Unprivileged.
    PortalDialog { dialog: DialogId },
    /// Connected through a `wp_security_context_v1` listener (Flatpak, …).
    Sandboxed(SecurityContext),
    /// Skarn's typist, inserted over a socket pair by the typist's setup (02 §13.6).
    Typist,
}

/// The kind of role, for the log (`role=sandboxed`). The sandbox's own names are logged as
/// separate fields where a client connects, so they are quoted like any client-chosen string.
impl fmt::Display for ClientRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ClientRole::Regular => "regular",
            ClientRole::Portal => "portal",
            ClientRole::PortalDialog { .. } => "portal-dialog",
            ClientRole::Sandboxed(_) => "sandboxed",
            ClientRole::Typist => "typist",
        })
    }
}

/// Per-client data of every client Skarn inserts (XWayland keeps `XWaylandClientData`).
#[derive(Debug, Default)]
pub struct ClientState {
    /// Compositor (transaction/blocker) state of this client.
    pub compositor_state: CompositorClientState,
    /// Who is at the other end of the connection (privileged protocols and the capture policy
    /// check this).
    pub role: ClientRole,
    /// Pinged from `ClientData::disconnected`; only set for the portal's client, whose
    /// supervisor has to notice a disconnect even when the process lingers.
    pub disconnect: Option<Ping>,
    /// `/proc/<pid>/comm` of the peer for clients that connected to a listening socket (the
    /// display socket or a security-context listener), `"xdg-desktop-portal-skarn"` for the
    /// portal, `None` for dialog clients (SO_PEERCRED of the portal's socketpair names the portal).
    pub program: Option<String>,
    /// The peer's process (`SO_PEERCRED`) for clients that connected to a listening socket, which
    /// the IPC reports as a window's `pid` (02 §12.6). `None` for the portal and its dialogs.
    #[allow(dead_code)] // Read by the IPC's window model (S1.IPC.4).
    pub pid: Option<u32>,
    /// A pidfd of that process (`SO_PEERPIDFD`, kernels from 6.5): `kill-window` signals through
    /// it, so a pid reused after the client exited is never hit.
    #[allow(dead_code)] // Read by `kill-window` (S1.IPC.6).
    pub pidfd: Option<OwnedFd>,
}

impl ClientState {
    /// The state of a new client with `role`.
    pub fn with_role(role: ClientRole) -> Self {
        Self {
            role,
            ..Default::default()
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, client_id: ClientId) {
        debug!(?client_id, "wayland client initialised");
    }

    /// A protocol error is logged loudly: it kills the client, and the interface and message
    /// say which request the compositor rejected.
    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        match reason {
            DisconnectReason::ProtocolError(err) => error!(
                ?client_id,
                interface = err.object_interface,
                code = err.code,
                object = err.object_id,
                "wayland client killed by a protocol error: {}",
                err.message
            ),
            reason => debug!(?client_id, ?reason, "wayland client disconnected"),
        }
        if let Some(ping) = &self.disconnect {
            ping.ping();
        }
    }
}

/// The role of `client`; `None` for XWayland (its data is `XWaylandClientData`).
pub fn client_role(client: &Client) -> Option<&ClientRole> {
    client.get_data::<ClientState>().map(|state| &state.role)
}

/// Whether `client` is xdg-desktop-portal-skarn.
pub fn is_portal_client(client: &Client) -> bool {
    matches!(client_role(client), Some(ClientRole::Portal))
}

/// Whether a client with `role` may see `wp_security_context_manager_v1`. Sandboxed clients
/// must not (Smithay's filter contract: a context created from inside a sandbox would escape
/// it), and neither dialog clients nor XWayland have any business creating sandboxes.
pub fn may_create_security_contexts(role: Option<&ClientRole>) -> bool {
    matches!(role, Some(ClientRole::Regular | ClientRole::Portal))
}

/// Whether a client with `role` may see a GPU's lease global (`wp_drm_lease_device_v1`,
/// [`crate::backend::lease`]); `xwayland`: it is XWayland, which has no role. A lease is the
/// display itself, driven with KMS: the programs of the session may have it, XWayland for the
/// X11 ones among them, and nothing in a sandbox, nor the portal and its helpers.
pub fn may_lease_displays(role: Option<&ClientRole>, xwayland: bool) -> bool {
    match role {
        Some(ClientRole::Regular) => true,
        Some(_) => false,
        None => xwayland,
    }
}

/// The process id at the other end of a client socket (`SO_PEERCRED`).
pub(crate) fn peer_pid(stream: &UnixStream) -> Option<i32> {
    use std::os::fd::AsFd;
    rustix::net::sockopt::socket_peercred(stream.as_fd())
        .ok()
        .map(|cred| rustix::process::Pid::as_raw(Some(cred.pid)))
}

/// The command name of `pid` (`/proc/<pid>/comm`), for the client log lines.
pub(crate) fn process_name(pid: i32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(comm.trim().to_owned())
}

impl Skarn {
    /// Inserts a client that connected to one of Skarn's listening sockets (the display socket
    /// or a security-context listener) with `role`, and logs who it is: the program behind the
    /// socket, so a client that misbehaves can be named, and its role, so a sandboxed
    /// application can be told from a native one.
    pub fn accept_client(&mut self, stream: UnixStream, role: ClientRole) {
        let pid = peer_pid(&stream);
        let data = Arc::new(ClientState {
            program: pid.and_then(process_name),
            pid: pid.and_then(|pid| u32::try_from(pid).ok()),
            pidfd: crate::ipc::admission::peer_pidfd(&stream),
            ..ClientState::with_role(role)
        });
        let client = match self.display_handle.insert_client(stream, data.clone()) {
            Ok(client) => client,
            Err(err) => {
                warn!(role = %data.role, "failed to add wayland client: {err}");
                return;
            }
        };
        let sandbox = match &data.role {
            ClientRole::Sandboxed(context) => Some(context),
            _ => None,
        };
        info!(
            client = ?client.id(),
            pid,
            program = data.program.as_deref(),
            role = %data.role,
            sandbox_engine = sandbox.and_then(|context| context.sandbox_engine.as_deref()),
            app_id = sandbox.and_then(|context| context.app_id.as_deref()),
            "wayland client connected"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// wp_security_context_v1
// ---------------------------------------------------------------------------------------------

impl SecurityContextHandler for Skarn {
    /// A sandbox engine committed a context: listen on its socket until the engine closes the
    /// context's close fd (the listener source then removes itself), and insert everything that
    /// connects as [`ClientRole::Sandboxed`] with the context's names.
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        info!(
            sandbox_engine = context.sandbox_engine.as_deref(),
            app_id = context.app_id.as_deref(),
            instance_id = context.instance_id.as_deref(),
            creator = ?context.creator_client_id,
            "security context created"
        );
        let listener = GuardedListener::new(source, context.sandbox_engine.clone(), context.app_id.clone());
        let inserted = self.handle.insert_source(listener, move |stream, _, state| {
            state.accept_client(stream, ClientRole::Sandboxed(context.clone()));
        });
        if let Err(err) = inserted {
            warn!("cannot listen on a security context socket: {}", err.error);
        }
    }
}
crate::dispatch::delegate_security_context!(Skarn);

/// A security-context listener whose failures stay its own.
///
/// Smithay's [`SecurityContextListenerSource`] returns every `accept` error but `EWOULDBLOCK`
/// from `process_events`, and calloop hands such an error out of `EventLoop::dispatch`, which
/// ends Skarn's main loop. The listening socket comes from a client, though: a pipe or a
/// connected socket passed as `listen_fd` fails its first `accept` (`ENOTSOCK`, `EINVAL`), and a
/// real listener fails while Skarn is out of file descriptors. The error is logged instead and
/// this one listener is removed, as a level-triggered socket that keeps failing would otherwise
/// wake the loop forever. The sandbox loses that context and everything else carries on.
pub(crate) struct GuardedListener<S> {
    inner: S,
    /// The context's names, for the warning.
    sandbox_engine: Option<String>,
    app_id: Option<String>,
}

impl<S> GuardedListener<S> {
    /// Guards `inner`, the listener of the context `sandbox_engine` created for `app_id`.
    pub(crate) fn new(inner: S, sandbox_engine: Option<String>, app_id: Option<String>) -> Self {
        GuardedListener {
            inner,
            sandbox_engine,
            app_id,
        }
    }
}

impl<S: EventSource<Error = io::Error>> EventSource for GuardedListener<S> {
    type Event = S::Event;
    type Metadata = S::Metadata;
    type Ret = S::Ret;
    type Error = io::Error;

    fn process_events<F>(&mut self, readiness: Readiness, token: Token, callback: F) -> io::Result<PostAction>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        match self.inner.process_events(readiness, token, callback) {
            Ok(action) => Ok(action),
            Err(err) => {
                warn!(
                    sandbox_engine = self.sandbox_engine.as_deref(),
                    app_id = self.app_id.as_deref(),
                    "security context socket failed, no longer listening on it: {err}"
                );
                Ok(PostAction::Remove)
            }
        }
    }

    fn register(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.register(poll, token_factory)
    }

    fn reregister(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.inner.unregister(poll)
    }
}

/// How long the display socket rests after a failed `accept` ([`RetryingListener`]).
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// The display socket (`WAYLAND_DISPLAY`), kept listening through `accept` errors.
///
/// Smithay's `ListeningSocketSource` returns every `accept` error from `process_events` just
/// like a security context's listener ([`GuardedListener`]), and the error would end Skarn's
/// main loop the same way. On the display socket such an error nearly always passes: Skarn is
/// out of file descriptors (`EMFILE`, `ENFILE`) or memory, or a client gave up on its
/// connection before it was accepted. Unlike a sandbox's listener the display socket is how
/// every new client gets in, so it is never given up: the error is logged and the socket rests
/// for [`ACCEPT_RETRY`] before it listens again. The connection that could not be accepted
/// stays in the backlog, so a level-triggered socket that kept listening would wake the loop at
/// once and fail the same way, spinning for as long as the descriptors stay short.
///
/// A rest is the listener unregistered and a timer registered in its place, both inside this
/// one source, which switches between them through `PostAction::Reregister`.
pub(crate) struct RetryingListener<S> {
    inner: S,
    /// Whether `inner` is registered with the loop, i.e. not resting.
    listening: bool,
    /// The timer ending the rest while resting.
    resting: Option<Timer>,
    /// Failed `accept`s since the socket last worked, so a storm is logged once, not per rest.
    failures: u32,
}

impl<S> RetryingListener<S> {
    /// Guards `inner`, the display socket.
    pub(crate) fn new(inner: S) -> Self {
        RetryingListener {
            inner,
            listening: false,
            resting: None,
            failures: 0,
        }
    }
}

impl<S: EventSource<Error = io::Error>> EventSource for RetryingListener<S> {
    type Event = S::Event;
    type Metadata = S::Metadata;
    type Ret = S::Ret;
    type Error = io::Error;

    fn process_events<F>(&mut self, readiness: Readiness, token: Token, callback: F) -> io::Result<PostAction>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        if let Some(timer) = &mut self.resting {
            let mut over = false;
            timer.process_events(readiness, token, |_, _| {
                over = true;
                TimeoutAction::Drop
            })?;
            if !over {
                return Ok(PostAction::Continue);
            }
            // Listen again (`reregister`): a connection still waiting is accepted, or the
            // same error starts the next rest.
            self.resting = None;
            return Ok(PostAction::Reregister);
        }
        match self.inner.process_events(readiness, token, callback) {
            Ok(action) => {
                if self.failures > 0 {
                    info!(failures = self.failures, "accepting wayland clients again");
                    self.failures = 0;
                }
                Ok(action)
            }
            Err(err) => {
                if self.failures == 0 {
                    warn!(
                        "cannot accept a wayland client, retrying every {} ms: {err}",
                        ACCEPT_RETRY.as_millis()
                    );
                } else {
                    debug!(failures = self.failures, "still cannot accept a wayland client: {err}");
                }
                self.failures = self.failures.saturating_add(1);
                self.resting = Some(Timer::from_duration(ACCEPT_RETRY));
                Ok(PostAction::Reregister)
            }
        }
    }

    fn register(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        match &mut self.resting {
            Some(timer) => timer.register(poll, token_factory),
            None => {
                self.inner.register(poll, token_factory)?;
                self.listening = true;
                Ok(())
            }
        }
    }

    fn reregister(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        match &mut self.resting {
            Some(timer) => {
                if self.listening {
                    self.inner.unregister(poll)?;
                    self.listening = false;
                }
                timer.reregister(poll, token_factory)
            }
            None if self.listening => self.inner.reregister(poll, token_factory),
            None => {
                // The rest is over; its timer fired and is gone.
                self.inner.register(poll, token_factory)?;
                self.listening = true;
                Ok(())
            }
        }
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        if let Some(timer) = &mut self.resting {
            timer.unregister(poll)?;
        }
        if self.listening {
            self.inner.unregister(poll)?;
            self.listening = false;
        }
        Ok(())
    }
}

/// Client data that is not a [`ClientState`], standing in for XWayland's in tests.
#[cfg(test)]
pub(crate) struct ForeignClientData;

#[cfg(test)]
impl ClientData for ForeignClientData {}

/// A client inserted into `display` with `data`, for tests that need a real [`Client`] to
/// classify. The returned stream is the client's end; keep it alive with the client.
#[cfg(test)]
pub(crate) fn test_client<D: 'static>(
    display: &smithay::reexports::wayland_server::Display<D>,
    data: impl ClientData + 'static,
) -> (Client, UnixStream) {
    let (server, peer) = UnixStream::pair().expect("socket pair");
    let client = display
        .handle()
        .insert_client(server, Arc::new(data))
        .expect("insert test client");
    (client, peer)
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::fd::OwnedFd, os::unix::net::UnixListener, time::Instant};

    use calloop::{generic::Generic, EventLoop, Interest, Mode};
    use smithay::reexports::wayland_server::Display;

    use super::*;

    fn sandboxed(creator: ClientId) -> ClientRole {
        ClientRole::Sandboxed(SecurityContext {
            sandbox_engine: Some("org.flatpak".into()),
            app_id: Some("org.example.App".into()),
            instance_id: Some("1234".into()),
            creator_client_id: creator,
        })
    }

    #[test]
    fn roles_are_read_back_from_the_client() {
        let display = Display::<()>::new().unwrap();
        let (regular, _a) = test_client(&display, ClientState::default());
        let (portal, _b) = test_client(&display, ClientState::with_role(ClientRole::Portal));
        let (dialog, _c) = test_client(&display, ClientState::with_role(ClientRole::PortalDialog { dialog: 7 }));
        let (sandbox, _d) = test_client(&display, ClientState::with_role(sandboxed(regular.id())));
        let (xwayland, _e) = test_client(&display, ForeignClientData);

        assert!(matches!(client_role(&regular), Some(ClientRole::Regular)));
        assert!(matches!(client_role(&portal), Some(ClientRole::Portal)));
        assert!(matches!(client_role(&dialog), Some(ClientRole::PortalDialog { dialog: 7 })));
        assert!(matches!(
            client_role(&sandbox),
            Some(ClientRole::Sandboxed(context)) if context.app_id.as_deref() == Some("org.example.App")
        ));
        assert!(client_role(&xwayland).is_none());

        assert!(is_portal_client(&portal));
        for other in [&regular, &dialog, &sandbox, &xwayland] {
            assert!(!is_portal_client(other));
        }
    }

    #[test]
    fn the_session_s_own_programs_and_xwayland_lease_displays_and_no_sandbox() {
        let display = Display::<()>::new().unwrap();
        let (regular, _peer) = test_client(&display, ClientState::default());
        assert!(may_lease_displays(Some(&ClientRole::Regular), false));
        // XWayland has no role; nor has a client Skarn knows nothing of, which gets nothing.
        assert!(may_lease_displays(None, true));
        assert!(!may_lease_displays(None, false));
        assert!(!may_lease_displays(Some(&sandboxed(regular.id())), false));
        assert!(!may_lease_displays(Some(&ClientRole::Portal), false));
        assert!(!may_lease_displays(Some(&ClientRole::PortalDialog { dialog: 1 }), false));
        assert!(!may_lease_displays(Some(&ClientRole::Typist), false));
    }

    #[test]
    fn only_regular_clients_and_the_portal_create_security_contexts() {
        let display = Display::<()>::new().unwrap();
        let (regular, _peer) = test_client(&display, ClientState::default());
        assert!(may_create_security_contexts(Some(&ClientRole::Regular)));
        assert!(may_create_security_contexts(Some(&ClientRole::Portal)));
        // No nesting: a sandboxed client never sees the manager.
        assert!(!may_create_security_contexts(Some(&sandboxed(regular.id()))));
        assert!(!may_create_security_contexts(Some(&ClientRole::PortalDialog { dialog: 1 })));
        // XWayland (no ClientState).
        assert!(!may_create_security_contexts(None));
    }

    #[test]
    fn roles_log_as_their_kind() {
        let display = Display::<()>::new().unwrap();
        let (regular, _peer) = test_client(&display, ClientState::default());
        assert_eq!(ClientRole::Regular.to_string(), "regular");
        assert_eq!(ClientRole::Portal.to_string(), "portal");
        assert_eq!(ClientRole::PortalDialog { dialog: 3 }.to_string(), "portal-dialog");
        assert_eq!(sandboxed(regular.id()).to_string(), "sandboxed");
    }

    #[test]
    fn a_new_client_state_is_a_regular_client_without_extras() {
        let state = ClientState::default();
        assert!(matches!(state.role, ClientRole::Regular));
        assert!(state.disconnect.is_none());
        assert!(state.program.is_none());
        assert!(state.pid.is_none() && state.pidfd.is_none());
    }

    /// Puts `listener` into `event_loop` the way a security context's listener goes into
    /// Skarn's: guarded, accepting inside `process_events` and returning its error. The loop's
    /// state counts the `accept` attempts.
    fn listen(event_loop: &EventLoop<'static, u32>, listener: UnixListener) {
        listener.set_nonblocking(true).unwrap();
        let source = Generic::new(listener, Interest::READ, Mode::Level);
        let guarded = GuardedListener::new(source, Some("org.flatpak".into()), Some("org.example.App".into()));
        event_loop
            .handle()
            .insert_source(guarded, |_, listener, attempts| {
                *attempts += 1;
                listener.accept()?;
                Ok(PostAction::Continue)
            })
            .unwrap();
    }

    #[test]
    fn a_failing_security_context_listener_is_removed_without_stopping_the_loop() {
        // What a client can pass as `listen_fd`: a connected socket with data waiting. It
        // polls readable, and `accept` on it fails with EINVAL.
        let (not_a_listener, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"x").unwrap();
        let mut event_loop = EventLoop::<u32>::try_new().unwrap();
        listen(&event_loop, UnixListener::from(OwnedFd::from(not_a_listener)));

        let mut attempts = 0;
        event_loop
            .dispatch(Some(Duration::ZERO), &mut attempts)
            .expect("the accept error stays inside the listener");
        assert_eq!(attempts, 1);
        // Level-triggered and still readable: had the listener stayed, it would fail again.
        event_loop.dispatch(Some(Duration::ZERO), &mut attempts).unwrap();
        assert_eq!(attempts, 1, "the failed listener was removed");
    }

    #[test]
    fn a_working_security_context_listener_keeps_accepting() {
        let dir = std::env::temp_dir().join(format!("skarn-test-listener-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("socket");
        let _ = std::fs::remove_file(&path);
        let mut event_loop = EventLoop::<u32>::try_new().unwrap();
        listen(&event_loop, UnixListener::bind(&path).unwrap());

        let mut attempts = 0;
        for connection in 1..=2 {
            let _client = UnixStream::connect(&path).unwrap();
            event_loop.dispatch(Some(Duration::ZERO), &mut attempts).unwrap();
            assert_eq!(attempts, connection);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_peer_of_a_socket_pair_is_this_process() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&ours), Some(std::process::id() as i32));
        assert!(process_name(std::process::id() as i32).is_some_and(|name| !name.is_empty()));
    }

    /// What the display socket's loop sees: `accept` attempts and clients accepted.
    #[derive(Default)]
    struct Accepts {
        attempts: u32,
        accepted: u32,
    }

    /// Puts `listener` into `event_loop` the way the display socket goes into Skarn's: kept
    /// listening through errors, accepting inside `process_events` like Smithay's socket source
    /// and returning its error. Attempts for which `emfile` holds fail with `EMFILE` before they
    /// get to `accept`, as they would with Skarn out of file descriptors.
    fn listen_retrying(
        event_loop: &EventLoop<'static, Accepts>,
        listener: UnixListener,
        emfile: impl Fn(u32) -> bool + 'static,
    ) {
        listener.set_nonblocking(true).unwrap();
        let source = Generic::new(listener, Interest::READ, Mode::Level);
        event_loop
            .handle()
            .insert_source(RetryingListener::new(source), move |_, listener, accepts| {
                accepts.attempts += 1;
                if emfile(accepts.attempts) {
                    return Err(rustix::io::Errno::MFILE.into());
                }
                loop {
                    match listener.accept() {
                        Ok(_) => accepts.accepted += 1,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(PostAction::Continue),
                        Err(err) => return Err(err),
                    }
                }
            })
            .unwrap();
    }

    /// Dispatches `event_loop` until `done` holds, for at most two seconds.
    fn dispatch_until(
        event_loop: &mut EventLoop<'static, Accepts>,
        accepts: &mut Accepts,
        done: impl Fn(&Accepts) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done(accepts) && Instant::now() < deadline {
            event_loop.dispatch(Some(ACCEPT_RETRY), accepts).unwrap();
        }
    }

    #[test]
    fn a_failing_display_socket_rests_between_attempts_and_is_never_removed() {
        // A connected socket with data waiting polls readable for ever, and every `accept` on
        // it fails (EINVAL): an error that does not go away, like a long EMFILE storm.
        let (not_a_listener, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"x").unwrap();
        let mut event_loop = EventLoop::<Accepts>::try_new().unwrap();
        listen_retrying(&event_loop, UnixListener::from(OwnedFd::from(not_a_listener)), |_| false);

        let mut accepts = Accepts::default();
        let start = Instant::now();
        event_loop
            .dispatch(Some(Duration::ZERO), &mut accepts)
            .expect("the accept error stays inside the listener");
        assert_eq!(accepts.attempts, 1);
        // Still readable, but resting: no attempt until the rest is over.
        for _ in 0..3 {
            event_loop.dispatch(Some(Duration::ZERO), &mut accepts).unwrap();
        }
        assert_eq!(accepts.attempts, 1, "the socket rests instead of failing in a loop");

        dispatch_until(&mut event_loop, &mut accepts, |accepts| accepts.attempts == 2);
        assert_eq!(accepts.attempts, 2, "the socket listens again after its rest");
        assert!(start.elapsed() >= ACCEPT_RETRY);
        dispatch_until(&mut event_loop, &mut accepts, |accepts| accepts.attempts == 3);
        assert_eq!(accepts.attempts, 3, "the socket keeps coming back");
    }

    #[test]
    fn the_display_socket_accepts_the_waiting_client_after_a_failed_accept() {
        let dir = std::env::temp_dir().join(format!("skarn-test-display-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("socket");
        let _ = std::fs::remove_file(&path);
        let mut event_loop = EventLoop::<Accepts>::try_new().unwrap();
        listen_retrying(&event_loop, UnixListener::bind(&path).unwrap(), |attempt| attempt == 1);

        let mut accepts = Accepts::default();
        let _first = UnixStream::connect(&path).unwrap();
        event_loop.dispatch(Some(Duration::ZERO), &mut accepts).unwrap();
        assert_eq!((accepts.attempts, accepts.accepted), (1, 0));
        // The connection waits in the backlog through the rest and is accepted after it.
        dispatch_until(&mut event_loop, &mut accepts, |accepts| accepts.accepted == 1);
        assert_eq!((accepts.attempts, accepts.accepted), (2, 1));
        // Back to normal: the next client is accepted at once.
        let _second = UnixStream::connect(&path).unwrap();
        event_loop.dispatch(Some(Duration::ZERO), &mut accepts).unwrap();
        assert_eq!((accepts.attempts, accepts.accepted), (3, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
