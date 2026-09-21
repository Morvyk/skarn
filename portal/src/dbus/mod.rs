//! The D-Bus side: the portal's objects on the session bus, from claiming the name to the
//! shutdown.
//!
//! It runs on the main thread's tokio current-thread runtime. zbus answers each method call on a
//! task of its own, so a Start waiting for the picker holds up nothing else, and all state is
//! shared through the [`PortalCore`]. The media thread is reached only through its channels.
//!
//! The startup order matters to the frontend, which copies the interfaces' properties once,
//! when it first sees the name: the interfaces are served before the name is claimed. Then the
//! sessions a crashed instance left open are closed, and only then does Skarn hear `ready` and
//! start the applications that might call the portal.

pub mod options;
pub mod request;
pub mod sender;
pub mod session;

use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use zbus::Connection;
use zbus::fdo::{self, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::BusName;

use crate::Exit;
use crate::media::api::{Capabilities, MediaCommand, MediaEvent, MediaEvents, MediaHandle};
use crate::runtime_state::SessionRecords;
use sender::SenderCheck;
use session::SessionTable;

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
    /// `--allow-any-sender`: skip the check that calls come from the frontend.
    pub allow_any_sender: bool,
    /// What the compositor offers.
    pub capabilities: Capabilities,
    /// Where the session record lives ([`crate::paths::runtime_dir`]); none records nothing.
    pub runtime_dir: Option<PathBuf>,
}

/// What every interface of the D-Bus side shares.
pub struct PortalCore {
    conn: Connection,
    media: MediaHandle,
    capabilities: Capabilities,
    sessions: SessionTable,
    sender: SenderCheck,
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
            conn,
            media,
            capabilities: config.capabilities,
            sessions: SessionTable::new(SessionRecords::new(config.runtime_dir)),
            sender,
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
/// name is lost, or when `stop` resolves (SIGTERM, SIGINT).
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
                    None => {
                        tracing::error!("the session bus connection closed");
                        break Exit::NoSessionBus;
                    }
                },
                event = events.recv() => match event {
                    Some(event) => {
                        if let Some(exit) = handle_event(event) {
                            break exit;
                        }
                    }
                    None => {
                        tracing::error!("the media thread is gone");
                        break Exit::Fatal;
                    }
                },
            }
        },
    };
    shutdown(&core).await;
    exit
}

/// Serves the interfaces, claims the name, closes stale sessions and sends `ready`. Returns the
/// stream that reports the loss of the name. The session environment (applied before the
/// interfaces are served) and the restart of a stale frontend (after the stale sessions are
/// closed) join this order once they exist.
async fn start(core: &Arc<PortalCore>) -> Result<fdo::NameLostStream, Exit> {
    if let Err(err) = serve_interfaces(core).await {
        tracing::error!("cannot serve the portal interfaces: {err}");
        return Err(Exit::NoSessionBus);
    }
    let bus = fdo::DBusProxy::new(core.connection()).await.map_err(bus_failed)?;
    let name_lost = bus
        .receive_name_lost_with_args(&[(0, BUS_NAME)])
        .await
        .map_err(bus_failed)?;
    claim_name(core.connection()).await?;
    tracing::info!("serving as {BUS_NAME}");
    core.reap_stale_sessions().await;
    if core.media().send(MediaCommand::Ready).is_err() {
        tracing::warn!("cannot tell Skarn that the portal is ready: the media thread is gone");
    }
    Ok(name_lost)
}

fn bus_failed(err: zbus::Error) -> Exit {
    tracing::error!("the session bus failed: {err}");
    Exit::NoSessionBus
}

/// Serves the portal interfaces at [`PORTAL_PATH`]. This runs before the name is claimed: the
/// frontend copies the interfaces' properties once, when it first sees the name.
async fn serve_interfaces(core: &Arc<PortalCore>) -> zbus::Result<()> {
    // Starts the object server, which also serves the Request and Session objects. ScreenCast,
    // GlobalShortcuts and FileChooser are served here once they exist.
    let _server = core.connection().object_server();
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
fn handle_event(event: MediaEvent) -> Option<Exit> {
    match event {
        MediaEvent::Disconnected => {
            tracing::info!("Skarn closed the Wayland connection");
            Some(Exit::Normal)
        }
        MediaEvent::Fatal(reason) => {
            tracing::error!("the media thread failed: {reason}");
            Some(Exit::Fatal)
        }
        // Streams end in ScreenCast, shortcut events go to GlobalShortcuts, dialog parents to
        // FileChooser and environment batches to the session environment, once they exist.
        event => {
            tracing::debug!("no handler for {event:?}");
            None
        }
    }
}

/// Ends the D-Bus side: closes every session (the applications learn it from `Closed`), stops
/// the media thread and removes the session record, which then lists nothing.
async fn shutdown(core: &PortalCore) {
    core.close_all_sessions().await;
    // The media thread is gone already when it ended the portal.
    let _ = core.media().send(MediaCommand::Shutdown);
    core.sessions().remove_records();
}
