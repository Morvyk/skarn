//! The D-Bus side: the portal's objects on the session bus, from claiming the name to the
//! shutdown.
//!
//! It runs on the main thread's tokio current-thread runtime. zbus answers each method call on a
//! task of its own, so a Start waiting for the picker holds up nothing else, and all state is
//! shared through the [`PortalCore`]. The media thread is reached only through its channels.
//!
//! The startup order matters to the frontend, which keeps the routing files and the environment
//! it was started with, and copies the interfaces' properties once, when it first sees the name.
//! So the routing files are put in place first ([`crate::routing`]), then Skarn's environment is
//! exported (a frontend activated for the name finds both), and the interfaces are served before
//! the name is claimed. A name another process owns holds the export back until the claim
//! succeeds: a portal that gives up on it (exit 3) leaves the other session's environment alone.
//! Then the sessions a crashed instance left open are closed, a frontend left behind by another
//! session or started before the routing files is restarted, and only then does Skarn hear
//! `ready` and start the applications that might call the portal.

pub mod options;
pub mod request;
pub mod sender;
pub mod session;
mod tree;

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use zbus::Connection;
use zbus::fdo::{self, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName};

use crate::Exit;
use crate::file_chooser::{self, FileChooser};
use crate::media::api::{Capabilities, MediaCommand, MediaEvent, MediaEvents, MediaHandle, NotifyRequest};
use crate::notify::Notifier;
use crate::remote_desktop::{self, RemoteDesktop};
use crate::routing::{self, Routing};
use crate::runtime_state::SessionRecords;
use crate::screencast::{self, ScreenCast};
use crate::screenshot::Screenshot;
use crate::session_env;
use crate::shortcuts::{self, GlobalShortcuts};
use sender::SenderCheck;
use session::SessionTable;
use tree::ObjectTree;

/// The portal's bus name, the `DBusName` of `skarn.portal`.
pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.skarn";

/// Where the portal interfaces live.
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// How often a taken name is asked for again before giving up, and how long apart: the owner
/// may be a previous instance that is still exiting.
const NAME_RETRIES: u32 = 5;
const NAME_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// How the D-Bus side is set up.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// `--allow-any-sender`: skip the check that calls come from the frontend, and what relies
    /// on a frontend: noticing that it went away, and that a session's application did.
    pub allow_any_sender: bool,
    /// What the compositor offers.
    pub capabilities: Capabilities,
    /// Where the session record lives ([`crate::paths::runtime_dir`]); none records nothing.
    pub runtime_dir: Option<PathBuf>,
    /// The first environment batch Skarn sent (an empty value unsets), exported before the name
    /// is claimed, or once it is when another process owned it. Later batches arrive as media
    /// events.
    pub environment: Vec<(String, String)>,
    /// Whether a frontend or xdg-desktop-portal-gtk started for another session is restarted
    /// once the name is claimed; off with `SKARN_PORTAL_NO_XDP_RESTART=1`.
    pub restart_stale_frontend: bool,
    /// Where the frontend looks for the routing files, and whether the portal may install its
    /// own copies there, first thing at startup ([`routing::ensure`]). None leaves the files
    /// alone and out of the stale-frontend check (the tests of the D-Bus side).
    pub routing: Option<routing::Setup>,
    /// How long the calls of an application that would show its picker, shortcuts dialog,
    /// screenshot picker or colour picker are cancelled without asking after its user dismissed
    /// that dialog, the first time; it grows when that happens again soon
    /// ([`crate::dismissals`]). The portal uses
    /// [`crate::dismissals::DISMISSAL_COOLDOWN`]; zero asks every time.
    pub dismissal_cooldown: Duration,
    /// Where screenshots go instead of `Screenshots` in the user's pictures directory, which is
    /// looked up for each (`None`, the portal's).
    pub screenshot_dir: Option<PathBuf>,
    /// The global shortcut assignments ([`shortcuts::store`]); none keeps them in memory for
    /// this run only. The portal uses `global-shortcuts.toml` in Skarn's config directory
    /// ([`shortcuts::store::default_file`]).
    pub shortcuts_store: Option<PathBuf>,
}

/// What every interface of the D-Bus side shares.
pub struct PortalCore {
    conn: Connection,
    media: MediaHandle,
    capabilities: Capabilities,
    sessions: SessionTable,
    sender: SenderCheck,
    /// The Request and Session objects; shared with the requests, whose guards remove theirs.
    objects: Arc<ObjectTree>,
    /// [`Config::environment`], exported by the start.
    environment: Vec<(String, String)>,
    /// [`Config::restart_stale_frontend`].
    restart_stale_frontend: bool,
    /// [`Config::routing`].
    routing: Option<routing::Setup>,
    /// [`Config::dismissal_cooldown`].
    dismissal_cooldown: Duration,
    /// [`Config::screenshot_dir`].
    screenshot_dir: Option<PathBuf>,
    /// [`Config::shortcuts_store`].
    shortcuts_store: Option<PathBuf>,
    /// Skarn's notifications ([`crate::notify`]).
    notifier: Arc<Notifier>,
}

impl PortalCore {
    /// The core for `conn`. Starts following the frontend's name for the sender check first,
    /// so that no call can arrive before the check knows the frontend.
    pub async fn new(conn: Connection, media: MediaHandle, config: Config) -> zbus::Result<Arc<Self>> {
        let sender = if config.allow_any_sender {
            tracing::warn!("--allow-any-sender: any D-Bus peer may call the portal interfaces");
            SenderCheck::any()
        } else {
            SenderCheck::watch(&conn).await?
        };
        if config.runtime_dir.is_none() {
            tracing::warn!("XDG_RUNTIME_DIR is not set: open sessions are not recorded, and a crash leaves them open");
        }
        Ok(Arc::new(PortalCore {
            notifier: Arc::new(Notifier::new(&config.environment)),
            objects: Arc::new(ObjectTree::new(conn.clone())),
            conn,
            media,
            capabilities: config.capabilities,
            sessions: SessionTable::new(SessionRecords::new(config.runtime_dir)),
            sender,
            environment: config.environment,
            restart_stale_frontend: config.restart_stale_frontend,
            routing: config.routing,
            dismissal_cooldown: config.dismissal_cooldown,
            screenshot_dir: config.screenshot_dir,
            shortcuts_store: config.shortcuts_store,
        }))
    }

    /// The session bus connection.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// The media thread.
    pub fn media(&self) -> &MediaHandle {
        &self.media
    }

    /// What the compositor offers.
    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The open sessions.
    pub fn sessions(&self) -> &SessionTable {
        &self.sessions
    }

    /// [`Config::dismissal_cooldown`].
    pub fn dismissal_cooldown(&self) -> Duration {
        self.dismissal_cooldown
    }

    /// [`Config::screenshot_dir`].
    pub fn screenshot_dir(&self) -> Option<&Path> {
        self.screenshot_dir.as_deref()
    }

    /// [`Config::shortcuts_store`].
    pub fn shortcuts_store(&self) -> Option<&Path> {
        self.shortcuts_store.as_deref()
    }

    /// The check every method runs on its caller.
    pub fn sender_check(&self) -> &SenderCheck {
        &self.sender
    }

    /// Fails with `AccessDenied` unless the call `hdr` comes from the frontend. Every method of
    /// the portal interfaces calls this first.
    pub fn check_sender(&self, hdr: &Header<'_>) -> fdo::Result<()> {
        self.sender.check(hdr)
    }
}

/// Connects to the session bus (`DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`).
pub async fn session_bus() -> zbus::Result<Connection> {
    zbus::connection::Builder::session()?.build().await
}

/// The D-Bus side, from the connection to the shutdown: returns how the portal exits. It ends
/// when the media thread reports that Skarn closed the connection or that it failed, when the
/// name is lost, or when `stop` resolves (SIGTERM, SIGINT, SIGHUP).
pub async fn dbus_main(
    conn: Connection,
    media: MediaHandle,
    events: MediaEvents,
    config: Config,
    stop: impl Future<Output = ()>,
) -> Exit {
    let core = match PortalCore::new(conn, media, config).await {
        Ok(core) => core,
        Err(err) => {
            tracing::error!("cannot follow the frontend's name on the session bus: {err}");
            return Exit::NoSessionBus;
        }
    };
    run(core, events, stop).await
}

/// Everything after [`PortalCore::new`]: serve, claim the name, close what a previous instance
/// left open, tell Skarn, then handle the media thread's events until the end, and shut down.
/// Tests call this on a core they added test objects to.
pub async fn run(core: Arc<PortalCore>, mut events: MediaEvents, stop: impl Future<Output = ()>) -> Exit {
    let mut stop = pin!(stop);
    let mut frontend = core.sender_check().watch_frontend();
    let started = tokio::select! {
        started = start(&core) => started,
        () = &mut stop => Err(Exit::Normal),
    };
    let exit = match started {
        Err(exit) => exit,
        Ok(mut name_lost) => loop {
            tokio::select! {
                () = &mut stop => break Exit::Normal,
                lost = name_lost.next() => match lost {
                    Some(_) => {
                        tracing::warn!("lost the bus name {BUS_NAME}");
                        break Exit::Normal;
                    }
                    // The bus may come back (a restarted bus daemon), so Skarn is to restart
                    // the portal; should it stay gone, the next start exits 2.
                    None => {
                        tracing::error!("the session bus connection closed");
                        break Exit::Fatal;
                    }
                },
                event = events.recv() => match event {
                    Some(event) => {
                        if let Some(exit) = handle_event(&core, event).await {
                            break exit;
                        }
                    }
                    None => {
                        tracing::error!("the media thread is gone");
                        break Exit::Fatal;
                    }
                },
                gone = frontend.gone() => frontend_gone(&core, &gone).await,
            }
        },
    };
    shutdown(&core).await;
    exit
}

/// Puts the routing files in place, exports the first environment batch, serves the interfaces,
/// claims the name, closes stale sessions, restarts a stale frontend and sends `ready`. Returns
/// the stream that reports the loss of the name.
///
/// While another process owns the name, the batch waits until the claim succeeds. That owner is
/// most likely the portal of another Skarn session of the same user: should it stay, this portal
/// gives up (exit 3), and must not have pointed that session's activated services at this
/// session's display first. A previous instance that is still exiting frees the name within the
/// retries, and the batch then goes out before anything else is done.
async fn start(core: &Arc<PortalCore>) -> Result<fdo::NameLostStream, Exit> {
    // A few small files, read and written before anything else: from here on, a frontend that
    // starts routes to the portal.
    let routing = core.routing.as_ref().map(routing::ensure);
    let bus = fdo::DBusProxy::new(core.connection()).await.map_err(bus_failed)?;
    let taken = name_taken(&bus).await;
    if !taken {
        session_env::apply(core.connection(), &core.environment).await;
    }
    if let Err(err) = serve_interfaces(core).await {
        tracing::error!("cannot serve the portal interfaces: {err}");
        return Err(Exit::NoSessionBus);
    }
    let name_lost = bus
        .receive_name_lost_with_args(&[(0, BUS_NAME)])
        .await
        .map_err(bus_failed)?;
    claim_name(core.connection()).await?;
    tracing::info!("serving as {BUS_NAME}");
    if taken {
        session_env::apply(core.connection(), &core.environment).await;
    }
    core.reap_stale_sessions().await;
    restart_stale_frontend(core, routing.as_ref()).await;
    if core.media().send(MediaCommand::Ready).is_err() {
        tracing::warn!("cannot tell Skarn that the portal is ready: the media thread is gone");
    }
    Ok(name_lost)
}

/// Restarts a frontend or xdg-desktop-portal-gtk started for another session, before the
/// portal owned its name (D38), or before the `routing` files changed. Without a display Skarn
/// exported there is nothing to compare with, and a restart would not lead to Skarn (`--dev`
/// without Skarn's portal protocol).
async fn restart_stale_frontend(core: &PortalCore, routing: Option<&Routing>) {
    if !core.restart_stale_frontend {
        tracing::info!("{}: not checking the frontend", session_env::NO_RESTART_ENV);
        return;
    }
    match session_env::exported_display(&core.environment) {
        Some(display) => session_env::restart_stale(core.connection(), display, routing).await,
        None => tracing::debug!("no WAYLAND_DISPLAY was exported: not checking the frontend"),
    }
}

fn bus_failed(err: zbus::Error) -> Exit {
    tracing::error!("the session bus failed: {err}");
    Exit::NoSessionBus
}

/// Serves the portal interfaces at [`PORTAL_PATH`]. This runs before the name is claimed: the
/// frontend copies the interfaces' properties once, when it first sees the name.
async fn serve_interfaces(core: &Arc<PortalCore>) -> zbus::Result<()> {
    // The object server also serves the Request and Session objects.
    let server = core.connection().object_server();
    server.at(PORTAL_PATH, ScreenCast::new(core)).await?;
    server.at(PORTAL_PATH, GlobalShortcuts::new(core)).await?;
    server.at(PORTAL_PATH, FileChooser::new(core)).await?;
    server.at(PORTAL_PATH, Screenshot::new(core)).await?;
    server.at(PORTAL_PATH, RemoteDesktop::new(core)).await?;
    Ok(())
}

/// Claims [`BUS_NAME`] without queueing and without allowing replacement, so that no other
/// process can take the calls over. A taken name is asked for again five times, 500 ms apart:
/// its owner may be a previous instance that is still exiting. Still taken, it belongs to
/// another live instance (another Skarn session of the same user): [`Exit::NameTaken`].
pub async fn claim_name(conn: &Connection) -> Result<(), Exit> {
    let mut retries = 0;
    loop {
        match conn
            .request_name_with_flags(BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .await
        {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => return Ok(()),
            // Only possible with queueing.
            Ok(RequestNameReply::InQueue) => {
                tracing::error!("the session bus queued the request for {BUS_NAME}");
                return Err(Exit::NoSessionBus);
            }
            Ok(RequestNameReply::Exists) | Err(zbus::Error::NameTaken) if retries < NAME_RETRIES => {
                retries += 1;
                tracing::debug!("{BUS_NAME} is taken; asking again ({retries}/{NAME_RETRIES})");
                tokio::time::sleep(NAME_RETRY_INTERVAL).await;
            }
            Ok(RequestNameReply::Exists) | Err(zbus::Error::NameTaken) => {
                let owner = name_owner(conn).await.unwrap_or_else(|| "another process".to_owned());
                tracing::error!("{BUS_NAME} belongs to {owner}: is another Skarn session running?");
                return Err(Exit::NameTaken);
            }
            Err(err) => {
                tracing::error!("cannot claim {BUS_NAME}: {err}");
                return Err(Exit::NoSessionBus);
            }
        }
    }
}

/// Whether another process owns [`BUS_NAME`] before the portal asks for it. A bus that cannot
/// tell counts as free, which exports the first batch at once as usual.
async fn name_taken(bus: &fdo::DBusProxy<'_>) -> bool {
    match bus
        .name_has_owner(BusName::from_static_str(BUS_NAME).expect("a valid bus name"))
        .await
    {
        Ok(taken) => {
            if taken {
                tracing::info!("{BUS_NAME} is taken: exporting the environment only once it is ours");
            }
            taken
        }
        Err(err) => {
            tracing::debug!("cannot tell whether {BUS_NAME} is taken: {err}");
            false
        }
    }
}

/// Who owns [`BUS_NAME`], for the error when it is taken: its unique name and process.
async fn name_owner(conn: &Connection) -> Option<String> {
    let bus = fdo::DBusProxy::new(conn).await.ok()?;
    let name = BusName::from_static_str(BUS_NAME).ok()?;
    let owner = bus.get_name_owner(name.clone()).await.ok()?;
    Some(match bus.get_connection_unix_process_id(name).await {
        Ok(pid) => format!("{owner} (pid {pid})"),
        Err(_) => owner.to_string(),
    })
}

/// Acts on one event of the media thread; `Some` ends the portal with that exit.
async fn handle_event(core: &PortalCore, event: MediaEvent) -> Option<Exit> {
    match event {
        MediaEvent::Environment(batch) => {
            core.notifier.export(&batch);
            session_env::apply(core.connection(), &batch).await;
            None
        }
        MediaEvent::Notify { serial, notification } => {
            notify(core, serial, notification);
            None
        }
        MediaEvent::Disconnected => {
            tracing::info!("Skarn closed the Wayland connection");
            Some(Exit::Normal)
        }
        MediaEvent::Fatal(reason) => {
            tracing::error!("the media thread failed: {reason}");
            Some(Exit::Fatal)
        }
        MediaEvent::CastEnded { session, cast, reason } => {
            screencast::cast_ended(core, &session, cast, reason).await;
            None
        }
        event @ (MediaEvent::ShortcutActivated { .. }
        | MediaEvent::ShortcutDeactivated { .. }
        | MediaEvent::ShortcutRejected { .. }) => {
            shortcuts::shortcut_event(core, event).await;
            None
        }
        MediaEvent::DialogParentClosed { id } => {
            file_chooser::parent_closed(core, id).await;
            None
        }
        MediaEvent::RemoteClosed { session } => {
            remote_desktop::closed(core, &session).await;
            None
        }
    }
}

/// Shows Skarn's notification `serial` on a task of its own, so that a slow or activating
/// notification server holds up no other event, and answers Skarn once it is shown or failed.
fn notify(core: &PortalCore, serial: u32, notification: NotifyRequest) {
    let conn = core.connection().clone();
    let media = core.media().clone();
    let notifier = core.notifier.clone();
    tokio::spawn(async move {
        let result = notifier.show(&conn, &notification).await;
        if let Err(reason) = &result {
            tracing::warn!(serial, "cannot show a notification: {reason}");
        }
        // The media thread is gone when it cannot be told; Skarn went with it.
        let _ = media.send(MediaCommand::NotifyResult { serial, result });
    });
}

/// Closes every session: the frontend `gone`, which opened them, went away. The applications
/// keep the PipeWire connections it handed them, and the frontend that comes next knows none of
/// these sessions, so nothing else would ever close them: they would stream, and their pending
/// pickers stay up, until the portal exits. No `Closed` is emitted, as there is nobody to
/// forward it.
async fn frontend_gone(core: &PortalCore, gone: &OwnedUniqueName) {
    let sessions = core.sessions().keys();
    if sessions.is_empty() {
        tracing::debug!("the frontend {gone} went away");
        return;
    }
    tracing::info!("the frontend {gone} went away: closing its {} sessions", sessions.len());
    for key in sessions {
        core.close_session(&key, false).await;
    }
}

/// Ends the D-Bus side: closes every session (the applications learn it from `Closed`) and opens
/// none after that, stops the media thread, which takes the streams down, and removes the session
/// record, which then lists nothing.
async fn shutdown(core: &PortalCore) {
    core.close_all_sessions().await;
    // The media thread is gone already when it ended the portal.
    let _ = core.media().send(MediaCommand::Shutdown);
    core.sessions().remove_records();
}
