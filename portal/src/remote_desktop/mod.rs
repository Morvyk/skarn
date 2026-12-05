//! RemoteDesktop: `org.freedesktop.impl.portal.RemoteDesktop` (version 2), which
//! xdg-desktop-portal calls for an application's `org.freedesktop.portal.RemoteDesktop`: an
//! application that controls the keyboard, the pointer and the touchscreen, and usually shares
//! the screen it controls.
//!
//! A session is opened by CreateSession. SelectDevices says what the application asks to
//! control; ScreenCast's SelectSources, called on the same session, says what it asks to see
//! (`screencast/mod.rs` records it here). Start then has Skarn ask the user, in a dialog of
//! Skarn's own that no client can cover or answer, whether the application may control the
//! seat; when they allow it and sources were selected, the screencast starts as any other does
//! (`screencast/start.rs`: the picker, then the streams). The results name the devices allowed
//! and the streams. A refusal is response 1, as is a dismissed picker; an application that asks
//! again right after either is not asked for a while ([`Dismissals`]). Remote control is never
//! remembered: the user is asked every time, whatever `persist_mode` asks for, and the results
//! say so (`persist_mode` 0). The clipboard is not shared (`clipboard_enabled` false).
//!
//! Once started, the application's input arrives call by call (`Notify…`), with positions inside
//! a stream it names by its PipeWire node, or through libei on a socket Skarn serves
//! (`ConnectToEIS`). The portal checks only that the session started and was allowed the
//! device, and passes the input on (`MediaCommand::RemoteNotify`); what reaches the seat is
//! Skarn's to say: nothing while the screen is locked, nothing into Skarn's own dialogs, and no
//! key of it triggers Skarn's bindings. Input that makes no sense (a number that is none, a
//! stream that is not the session's, a state that is neither pressed nor released) is dropped.
//!
//! The session lasts until the frontend closes it, until Skarn ends it (the user took the
//! control back, `MediaEvent::RemoteClosed`) or, when it shares the screen, until its last
//! stream ends; the portal closes it with `Closed` in the last two cases. However it ends, the
//! remote control and the streams end with it.

pub mod session;

use std::sync::{Arc, Weak};
use std::time::Instant;

use tokio::sync::oneshot;
use zbus::message::Header;
use zbus::zvariant::{self, ObjectPath, OwnedObjectPath};
use zbus::{fdo, interface};

use crate::dbus::PortalCore;
use crate::dbus::options::{self, Options, Reply, Response, Results};
use crate::dismissals::{Dismissals, Refusal, requester};
use crate::media::api::{
    Capabilities, CastId, DeviceTypes, MediaCommand, MediaGone, MediaHandle, RemoteAnswer, RemoteInput, RemoteRequest,
    SessionKey, StreamInfo, Undo,
};
use crate::screencast;
use crate::screencast::start::Persist;
use session::{DeviceOpts, RemoteDesktopSession, Selection};

/// The D-Bus name of the interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.RemoteDesktop";

/// The version of the interface: 2 brought `ConnectToEIS`.
pub const VERSION: u32 = 2;

/// The RemoteDesktop interface at the portal's path.
pub struct RemoteDesktop {
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
    capabilities: Capabilities,
    /// The applications whose user refused them lately, or dismissed their picker, which are
    /// not asked again for a while.
    dismissals: Dismissals,
}

impl RemoteDesktop {
    /// The interface of `core`, offering what the compositor does.
    pub fn new(core: &Arc<PortalCore>) -> Self {
        RemoteDesktop {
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

    /// Passes on the input `input` makes of session `handle`, when that is a RemoteDesktop
    /// session (a call on anything else fails), `input` makes any, and the session may send it:
    /// it started, and the user allowed the device.
    fn notify(
        &self,
        hdr: &Header<'_>,
        handle: &ObjectPath<'_>,
        input: impl FnOnce(&RemoteDesktopSession) -> Option<RemoteInput>,
    ) -> fdo::Result<()> {
        let core = self.core()?;
        core.check_sender(hdr)?;
        let input = core
            .sessions()
            .with::<RemoteDesktopSession, _>(handle.as_str(), |session| {
                input(session).filter(|input| session.allows(input.device()))
            });
        match input {
            Some(Some(input)) => {
                let session: SessionKey = Arc::from(handle.as_str());
                // The media thread is gone when it cannot be told; the portal ends with it.
                let _ = core.media().send(MediaCommand::RemoteNotify { session, input });
                Ok(())
            }
            Some(None) => {
                tracing::trace!(session = %handle, "dropping input the session may not send, or that is none");
                Ok(())
            }
            None => Err(fdo::Error::Failed(format!("{handle} is no RemoteDesktop session"))),
        }
    }
}

/// `state` as the Notify methods spell it: 1 pressed, 0 released, anything else nothing.
fn pressed(state: u32) -> Option<bool> {
    match state {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// A key, button or keysym as the Notify methods carry it; a negative one is none.
fn code(value: i32) -> Option<u32> {
    u32::try_from(value).ok()
}

/// Two numbers that are numbers.
fn finite(a: f64, b: f64) -> Option<(f64, f64)> {
    (a.is_finite() && b.is_finite()).then_some((a, b))
}

#[interface(name = "org.freedesktop.impl.portal.RemoteDesktop")]
impl RemoteDesktop {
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
        let session = RemoteDesktopSession::new(core.media().clone());
        core.create_session(&session_handle, &app_id, session).await?;
        let mut results = Results::new();
        let id = session_handle.rsplit('/').next().unwrap_or_default();
        options::insert(&mut results, "session_id", id);
        request.finish().await;
        Ok(options::success(results))
    }

    /// Records what the application asks to control; nobody is asked yet.
    #[zbus(out_args("response", "results"))]
    async fn select_devices(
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
        let opts = DeviceOpts::parse(&options, self.capabilities.device_types());
        tracing::debug!(session = %session_handle, "SelectDevices: {opts:?}");
        let selected = core
            .sessions()
            .with::<RemoteDesktopSession, _>(&session_handle, |session| session.select_devices(opts));
        let response = match selected {
            Some(Ok(())) => Response::Success,
            Some(Err(why)) => {
                tracing::warn!(session = %session_handle, "SelectDevices {why}");
                Response::Other
            }
            None => {
                tracing::warn!(session = %session_handle, "SelectDevices on no RemoteDesktop session");
                Response::Other
            }
        };
        request.finish().await;
        Ok(response.reply())
    }

    /// Asks the user whether the application may control the seat, and what to share when it
    /// asked to see the screen; the results name the devices allowed and the streams.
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
        let selection = match sessions.with::<RemoteDesktopSession, _>(&key, RemoteDesktopSession::begin_start) {
            Some(Ok(selection)) => selection,
            Some(Err(why)) => {
                tracing::warn!(session = %key, "Start {why}");
                request.finish().await;
                return Ok(Response::Other.reply());
            }
            None => {
                tracing::warn!(session = %key, "Start on no RemoteDesktop session");
                request.finish().await;
                return Ok(Response::Other.reply());
            }
        };
        let started = request
            .run(start(
                core.media(),
                &self.capabilities,
                &self.dismissals,
                &key,
                &app_id,
                &parent_window,
                &selection,
            ))
            .await;
        let reply = match started {
            Some(Ok(started)) => {
                let recorded = sessions.with::<RemoteDesktopSession, _>(&key, |session| {
                    session.started(started.devices, &started.streams)
                });
                match recorded {
                    Some(Some(live)) => {
                        tracing::info!(
                            session = %key,
                            app_id,
                            "remote control started: {:?}, {} streams",
                            started.devices,
                            live.len()
                        );
                        options::success(results(&started, &live, &selection))
                    }
                    Some(None) => {
                        tracing::warn!(session = %key, "every stream ended before the session could start");
                        // The frontend closes the session after this answer; the remote control
                        // does not wait for it.
                        let _ = core.media().send(MediaCommand::RemoteStop { session: key.clone() });
                        Response::Other.reply()
                    }
                    // Its closing ended the remote control and stopped the streams.
                    None => Response::Cancelled.reply(),
                }
            }
            Some(Err(response)) => {
                sessions.with::<RemoteDesktopSession, _>(&key, RemoteDesktopSession::start_failed);
                response.reply()
            }
            None => {
                tracing::info!(session = %key, "the Start was closed");
                sessions.with::<RemoteDesktopSession, _>(&key, RemoteDesktopSession::start_failed);
                Response::Cancelled.reply()
            }
        };
        request.finish().await;
        Ok(reply)
    }

    /// The pointer moved by a distance, in logical pixels.
    async fn notify_pointer_motion(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| {
            finite(dx, dy).map(|(dx, dy)| RemoteInput::PointerMotion { dx, dy })
        })
    }

    /// The pointer is at a position in the stream of PipeWire node `stream`, in the stream's
    /// logical pixels.
    async fn notify_pointer_motion_absolute(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        stream: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |session| {
            let (x, y) = finite(x, y)?;
            let target = session.target(stream)?;
            Some(RemoteInput::PointerMotionAbsolute { target, x, y })
        })
    }

    /// A pointer button (a Linux input event code) was pressed (1) or released (0).
    async fn notify_pointer_button(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        button: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| {
            let (button, pressed) = code(button).zip(pressed(state))?;
            Some(RemoteInput::PointerButton { button, pressed })
        })
    }

    /// A smooth scroll, as a touchpad scrolls; the option `finish` ends the gesture.
    async fn notify_pointer_axis(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        options: Options,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        let finish = options::get(&options, "finish").unwrap_or(false);
        self.notify(&hdr, &session_handle, |_| {
            finite(dx, dy).map(|(dx, dy)| RemoteInput::PointerAxis { dx, dy, finish })
        })
    }

    /// A wheel turned by whole notches: `axis` 0 is the vertical one, 1 the horizontal.
    async fn notify_pointer_axis_discrete(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        axis: u32,
        steps: i32,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| {
            let horizontal = match axis {
                0 => false,
                1 => true,
                _ => return None,
            };
            Some(RemoteInput::PointerAxisDiscrete { horizontal, steps })
        })
    }

    /// A key (a Linux input event code) was pressed (1) or released (0).
    async fn notify_keyboard_keycode(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        keycode: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| {
            let (keycode, pressed) = code(keycode).zip(pressed(state))?;
            Some(RemoteInput::KeyboardKeycode { keycode, pressed })
        })
    }

    /// The key that types `keysym` was pressed (1) or released (0).
    async fn notify_keyboard_keysym(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        keysym: i32,
        state: u32,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| {
            let (keysym, pressed) = code(keysym).zip(pressed(state))?;
            Some(RemoteInput::KeyboardKeysym { keysym, pressed })
        })
    }

    /// Finger `slot` went down at a position in the stream of PipeWire node `stream`.
    #[allow(clippy::too_many_arguments)]
    async fn notify_touch_down(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        stream: u32,
        slot: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |session| {
            let (x, y) = finite(x, y)?;
            let target = session.target(stream)?;
            Some(RemoteInput::TouchDown { target, slot, x, y })
        })
    }

    /// Finger `slot` moved to a position in the stream of PipeWire node `stream`.
    #[allow(clippy::too_many_arguments)]
    async fn notify_touch_motion(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        stream: u32,
        slot: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |session| {
            let (x, y) = finite(x, y)?;
            let target = session.target(stream)?;
            Some(RemoteInput::TouchMotion { target, slot, x, y })
        })
    }

    /// Finger `slot` was lifted.
    async fn notify_touch_up(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _options: Options,
        slot: u32,
    ) -> fdo::Result<()> {
        self.notify(&hdr, &session_handle, |_| Some(RemoteInput::TouchUp { slot }))
    }

    /// A libei connection to the session: a socket on which Skarn is the EIS server, for the
    /// devices the user allowed. Fails for a session that controls nothing.
    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: Options,
    ) -> fdo::Result<zvariant::OwnedFd> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let devices = core
            .sessions()
            .with::<RemoteDesktopSession, _>(&session_handle, |session| session.devices());
        match devices {
            Some(devices) if !devices.is_empty() => {}
            Some(_) => {
                tracing::warn!(session = %session_handle, "ConnectToEIS on a session that controls nothing");
                return Err(fdo::Error::Failed(format!("{session_handle} controls no device")));
            }
            None => {
                tracing::warn!(session = %session_handle, "ConnectToEIS on no RemoteDesktop session");
                return Err(fdo::Error::Failed(format!(
                    "{session_handle} is no RemoteDesktop session"
                )));
            }
        }
        let session: SessionKey = Arc::from(session_handle.as_str());
        let socket = core
            .media()
            .ask(|reply| MediaCommand::RemoteConnectEis { session, reply })
            .await;
        match socket {
            Ok(Some(socket)) => {
                tracing::info!(session = %session_handle, "handing out a libei connection");
                Ok(socket.into())
            }
            Ok(None) => {
                tracing::warn!(session = %session_handle, "Skarn has no libei connection for the session");
                Err(fdo::Error::Failed("no libei connection could be made".into()))
            }
            Err(MediaGone) => Err(fdo::Error::Failed(MediaGone.to_string())),
        }
    }

    /// The devices Skarn lets a session control: the keyboard (1), the pointer (2) and the
    /// touchscreen (4), or none without Skarn's remote desktop manager.
    #[zbus(property(emits_changed_signal = "const"))]
    fn available_device_types(&self) -> u32 {
        self.capabilities.device_types().bits()
    }

    /// [`VERSION`]; lower-case, as the frontend reads it.
    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// What a Start started.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Started {
    /// The devices the user allowed; none when none were asked for.
    devices: DeviceTypes,
    /// The streams; none when no sources were selected.
    streams: Vec<StreamInfo>,
}

/// Starts the session `session` of `app_id` as `selection` has it: has Skarn ask the user,
/// above `parent_window`, whether the application may control the devices it asked for, then
/// starts the screencast of the sources it selected, if any. Asks nothing of an application
/// whose user just refused it or dismissed its picker (`dismissals`). Returns what was allowed
/// and the streams, or the response the Start fails with; whenever it fails, or is dropped
/// before it is done, remote control that was asked for or allowed meanwhile ends.
async fn start(
    media: &MediaHandle,
    capabilities: &Capabilities,
    dismissals: &Dismissals,
    session: &SessionKey,
    app_id: &str,
    parent_window: &str,
    selection: &Selection,
) -> Result<Started, Response> {
    let asked = selection.device_types();
    if asked.is_empty() && selection.sources.is_none() {
        tracing::warn!(%session, "Start of a session that asks for no device and no source");
        return Err(Response::Other);
    }
    // From the question to the end of the Start, giving up takes the remote control back.
    let undo = Undo::new(
        media,
        MediaCommand::RemoteStop {
            session: session.clone(),
        },
    );
    let mut devices = DeviceTypes::empty();
    if !asked.is_empty() {
        let requester = requester(app_id, session);
        if let Some(Refusal { left, first }) = dismissals.refused(&requester, Instant::now()) {
            if first {
                tracing::info!(
                    %session,
                    app_id,
                    "the user refused this application a moment ago: cancelling without asking for {left:.1?}"
                );
            } else {
                tracing::debug!(%session, app_id, "cancelling without asking for {left:.1?}");
            }
            undo.disarm();
            return Err(Response::Cancelled);
        }
        let request = RemoteRequest {
            app_id: app_id.to_owned(),
            app_name: String::new(),
            parent_window: options::parent_window(parent_window).to_owned(),
            devices: asked,
        };
        let (reply, answer) = oneshot::channel();
        let sent = media.send(MediaCommand::RemoteStart {
            session: session.clone(),
            req: request,
            reply,
        });
        let answer = match sent {
            Ok(()) => answer.await.map_err(|_| MediaGone),
            Err(gone) => Err(gone),
        };
        match answer {
            Ok(RemoteAnswer::Granted(granted)) => {
                dismissals.accepted(&requester);
                // Skarn allows what was asked for; should it name more, it goes no further.
                devices = granted & asked;
            }
            // After either answer there is nothing left to take back.
            Ok(RemoteAnswer::Denied) => {
                tracing::info!(%session, "the user refused the remote control");
                dismissals.dismissed(&requester, Instant::now());
                undo.disarm();
                return Err(Response::Cancelled);
            }
            Ok(RemoteAnswer::Unavailable) => {
                tracing::warn!(%session, "Skarn cannot ask about remote control");
                undo.disarm();
                return Err(Response::Other);
            }
            Err(MediaGone) => {
                tracing::warn!(%session, "no answer about remote control: {MediaGone}");
                return Err(Response::Other);
            }
        }
        if devices.is_empty() {
            tracing::warn!(%session, "Skarn allowed none of the devices asked for");
            return Err(Response::Other);
        }
    }
    let streams = match &selection.sources {
        Some(select) => {
            screencast::start::start(
                media,
                capabilities,
                dismissals,
                session,
                app_id,
                parent_window,
                select,
            )
            .await?
            .streams
        }
        None => Vec::new(),
    };
    undo.disarm();
    Ok(Started { devices, streams })
}

/// The Start results: the devices allowed, the streams that live (`live`) when sources were
/// selected, each as its node and its properties, no clipboard, and `persist_mode` 0 for an
/// application that asked for the choice to be remembered, which it is not.
fn results(started: &Started, live: &[CastId], selection: &Selection) -> Results {
    let mut results = match &selection.sources {
        Some(_) => {
            let streams: Vec<StreamInfo> = started
                .streams
                .iter()
                .filter(|stream| live.contains(&stream.cast))
                .cloned()
                .collect();
            screencast::start::results(&streams, &Persist::NotAsked)
        }
        None => Results::new(),
    };
    options::insert(&mut results, "devices", started.devices.bits());
    options::insert(&mut results, "clipboard_enabled", false);
    if selection.devices.is_some_and(|devices| devices.persist) {
        options::insert(&mut results, "persist_mode", 0u32);
    }
    results
}

/// Skarn ended the remote control of `session` (`MediaEvent::RemoteClosed`): the session
/// closes, and the application hears `Closed`.
pub async fn closed(core: &PortalCore, session: &SessionKey) {
    let open = core
        .sessions()
        .with::<RemoteDesktopSession, _>(session, |_| ())
        .is_some();
    if open {
        tracing::info!(%session, "Skarn ended the remote control: closing the session");
        core.close_session(session, true).await;
    } else {
        tracing::debug!(%session, "the remote control of a closed session ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_codes_and_numbers_are_checked() {
        assert_eq!([0, 1, 2, u32::MAX].map(pressed), [Some(false), Some(true), None, None]);
        assert_eq!([0, 30, 0x110, -1, i32::MIN].map(code), [Some(0), Some(30), Some(0x110), None, None]);
        assert_eq!(finite(1.5, -2.0), Some((1.5, -2.0)));
        assert_eq!(finite(f64::NAN, 0.0), None);
        assert_eq!(finite(0.0, f64::INFINITY), None);
    }
}
