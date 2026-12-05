//! ScreenCast: `org.freedesktop.impl.portal.ScreenCast`, which xdg-desktop-portal calls for an
//! application's `org.freedesktop.portal.ScreenCast`.
//!
//! An application shares its screen in three calls on one session: CreateSession opens it,
//! SelectSources says what may be shared and how (source types, several or one, the cursor,
//! whether to remember the choice, restore data from an earlier one), and Start asks the user,
//! or restores the earlier choice ([`restore`]), and starts the streams ([`start`]), whose
//! PipeWire nodes it answers with, and restore data when the choice is to be remembered. The
//! session ([`session`]) lasts until the frontend closes it, because the application closed it
//! or went away, which stops its streams; or until its last stream ends (the monitor was
//! unplugged, PipeWire went away), which closes it with `Closed`.
//!
//! An application that controls the seat shares its screen through its RemoteDesktop session:
//! it calls SelectSources on that one, which is recorded there, and the session's own Start
//! starts the streams (`remote_desktop/mod.rs`). Such a choice is never remembered, as the
//! remote control is not.
//!
//! The frontend copies `version` once, when it first sees the portal's name, so the interface
//! is served before the name is claimed; a frontend that reports version 0 started before, and
//! is restarted (`session_env`). The source types and cursor modes are what Skarn offers:
//! monitors (all of them at once, too, as "All monitors") and windows, with the cursor hidden,
//! embedded, or beside the frames as metadata when Skarn has cursor sessions
//! (`capture/cursor.rs`; `SKARN_PORTAL_NO_METADATA=1` keeps that mode back).

pub mod restore;
pub mod session;
pub mod start;

use std::sync::{Arc, Weak};

use zbus::message::Header;
use zbus::zvariant::OwnedObjectPath;
use zbus::{fdo, interface};

use crate::dbus::PortalCore;
use crate::dbus::options::{self, Options, Reply, Response, Results};
use crate::dismissals::Dismissals;
use crate::media::api::{Capabilities, CastId, EndReason, PersistMode, SessionKey};
use crate::remote_desktop::session::RemoteDesktopSession;
use session::{ScreenCastSession, SelectOpts};

/// The D-Bus name of the interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.ScreenCast";

/// The version of the interface: 4 brought restore data, 5 `mapping_id`, 6 `pipewire-serial`.
pub const VERSION: u32 = 6;

/// The ScreenCast interface at the portal's path.
pub struct ScreenCast {
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
    capabilities: Capabilities,
    /// The applications whose user dismissed their picker lately, which are not asked again for
    /// a while.
    dismissals: Dismissals,
}

impl ScreenCast {
    /// The interface of `core`, offering what the compositor does.
    pub fn new(core: &Arc<PortalCore>) -> Self {
        ScreenCast {
            core: Arc::downgrade(core),
            capabilities: *core.capabilities(),
            dismissals: Dismissals::new(core.dismissal_cooldown()),
        }
    }

    /// The core, while the portal runs.
    fn core(&self) -> fdo::Result<Arc<PortalCore>> {
        self.core
            .upgrade()
            .ok_or_else(|| fdo::Error::Failed("the portal is shutting down".into()))
    }
}

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCast {
    /// Opens a session; the results carry its id, the last element of its path.
    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        _options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, None).await?;
        let session = ScreenCastSession::new(core.media().clone());
        core.create_session(&session_handle, &app_id, session).await?;
        let mut results = Results::new();
        let id = session_handle.rsplit('/').next().unwrap_or_default();
        options::insert(&mut results, "session_id", id);
        request.finish().await;
        Ok(options::success(results))
    }

    /// Records what may be shared and how; nothing is shown or started yet.
    #[zbus(out_args("response", "results"))]
    async fn select_sources(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, Some(session_handle.as_str())).await?;
        let opts = SelectOpts::parse(&options, core.capabilities());
        tracing::debug!(session = %session_handle, "SelectSources: {opts:?}");
        // The session is a ScreenCast one, or a RemoteDesktop one that shares its screen: the
        // options go to whichever it is.
        let sessions = core.sessions();
        let mut opts = Some(opts);
        let selected = sessions
            .with::<ScreenCastSession, _>(&session_handle, |session| {
                opts.take().map_or(Err("twice"), |opts| session.select(opts))
            })
            .or_else(|| {
                sessions.with::<RemoteDesktopSession, _>(&session_handle, |session| {
                    let Some(opts) = opts.take() else {
                        return Err("twice");
                    };
                    // Remote control is asked for every time, and so is what it sees.
                    session.select_sources(SelectOpts {
                        persist_mode: PersistMode::None,
                        restore_data: None,
                        ..opts
                    })
                })
            });
        let response = match selected {
            Some(Ok(())) => Response::Success,
            Some(Err(why)) => {
                tracing::warn!(session = %session_handle, "SelectSources {why}");
                Response::Other
            }
            None => {
                tracing::warn!(session = %session_handle, "SelectSources on no ScreenCast or RemoteDesktop session");
                Response::Other
            }
        };
        request.finish().await;
        Ok(response.reply())
    }

    /// Asks the user what to share and starts the streams; the results list them.
    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        _options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, Some(session_handle.as_str())).await?;
        let key: SessionKey = Arc::from(session_handle.as_str());
        let sessions = core.sessions();
        let select = match sessions.with::<ScreenCastSession, _>(&key, ScreenCastSession::begin_start) {
            Some(Ok(select)) => select,
            Some(Err(why)) => {
                tracing::warn!(session = %key, "Start {why}");
                request.finish().await;
                return Ok(Response::Other.reply());
            }
            None => {
                tracing::warn!(session = %key, "Start on no ScreenCast session");
                request.finish().await;
                return Ok(Response::Other.reply());
            }
        };
        let started = request
            .run(start::start(
                core.media(),
                &self.capabilities,
                &self.dismissals,
                &key,
                &app_id,
                &parent_window,
                &select,
            ))
            .await;
        let reply = match started {
            Some(Ok(started)) => {
                let casts: Vec<CastId> = started.streams.iter().map(|stream| stream.cast).collect();
                match sessions.with::<ScreenCastSession, _>(&key, |session| session.started(&casts)) {
                    Some(live) if !live.is_empty() => {
                        // The restore data describes the streams that live.
                        let streams: Vec<_> = started
                            .streams
                            .into_iter()
                            .filter(|stream| live.contains(&stream.cast))
                            .collect();
                        tracing::info!(session = %key, app_id, "the screencast started with {} streams", streams.len());
                        options::success(start::results(&streams, &started.persist))
                    }
                    Some(_) => {
                        tracing::warn!(session = %key, "every stream ended before the screencast could start");
                        Response::Other.reply()
                    }
                    // Its closing stopped the streams.
                    None => Response::Cancelled.reply(),
                }
            }
            Some(Err(response)) => {
                sessions.with::<ScreenCastSession, _>(&key, ScreenCastSession::start_failed);
                response.reply()
            }
            None => {
                tracing::info!(session = %key, "the Start was closed");
                sessions.with::<ScreenCastSession, _>(&key, ScreenCastSession::start_failed);
                Response::Cancelled.reply()
            }
        };
        request.finish().await;
        Ok(reply)
    }

    /// The source types Skarn offers: monitors (1) and windows (2).
    #[zbus(property(emits_changed_signal = "const"))]
    fn available_source_types(&self) -> u32 {
        self.capabilities.source_types.bits()
    }

    /// The cursor modes Skarn offers: hidden (1) and embedded (2), and metadata (4) with cursor
    /// sessions (7 then).
    #[zbus(property(emits_changed_signal = "const"))]
    fn available_cursor_modes(&self) -> u32 {
        self.capabilities.cursor_modes.bits()
    }

    /// [`VERSION`]; lower-case, as the frontend reads it.
    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// A stream of `session` ended (`MediaEvent::CastEnded`): the session closes with its last one,
/// and the application hears `Closed`.
pub async fn cast_ended(core: &PortalCore, session: &SessionKey, cast: CastId, reason: EndReason) {
    let why = match reason {
        EndReason::SourceGone => "its source went away",
        EndReason::CaptureFailed => "its capture kept failing",
        EndReason::StreamFailed => "its PipeWire stream failed",
        EndReason::PipeWireGone => "PipeWire went away",
    };
    // A RemoteDesktop session that shares its screen ends with its last stream too.
    let sessions = core.sessions();
    let last = sessions
        .with::<ScreenCastSession, _>(session, |state| state.cast_ended(cast))
        .or_else(|| sessions.with::<RemoteDesktopSession, _>(session, |state| state.cast_ended(cast)));
    match last {
        Some(true) => {
            tracing::info!(%session, "the last stream ended ({why}): closing the session");
            core.close_session(session, true).await;
        }
        Some(false) => tracing::info!(%session, cast, "a stream ended ({why})"),
        None => tracing::debug!(%session, cast, "a stream of a closed session ended ({why})"),
    }
}
