//! `skarn_notifier_v1`: desktop notifications on Skarn's behalf (03 §13.2–13.3, contract A29).
//!
//! Skarn has no D-Bus connection of its own, and wants none: a blocking bus call has no place on
//! the compositor loop, and the portal already sits on the session bus. So Skarn hands each
//! notification to the portal as a `notify` event, and the portal shows it through
//! `org.freedesktop.Notifications` and carries out the actions the user invokes. The global is
//! the protocol's third, shown to exactly the clients that see the manager
//! ([`ManagerGlobalData`]); its presence is the capability, and a Skarn without a portal simply
//! has nobody to notify ([`NotifyUnavailable`]).
//!
//! # Serials
//!
//! Every bound object counts its own serials from 1, and the portal answers each one exactly once
//! with `sent` or `failed`. An answer for a serial the object never sent, or one already answered,
//! is the `invalid_serial` error. Notifications go to the newest bind: a restarted portal binds
//! again before the old connection is necessarily gone, and the old object may still answer what
//! it was sent.
//!
//! # Limits
//!
//! Skarn clips what it sends so that a `notify` event always fits in the 4096-byte message the
//! portal reads (§13.2): the summary to [`MAX_SUMMARY`] bytes, the body to [`MAX_BODY`], and the
//! application name and icon to [`MAX_NAME`] each (the XML leaves those two to Skarn); strings are
//! cut on a character boundary. A path is never cut, since a cut path names another file: one
//! longer than [`MAX_PATH`] bytes, relative or not UTF-8 goes as the empty string, and for `file`
//! the actions go with it.

use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
    sync::Mutex,
};

use skarn_protocols::portal::v1::server::skarn_notifier_v1::{self, SkarnNotifierV1};
pub use skarn_protocols::portal::v1::server::skarn_notifier_v1::{Action as NotifyActions, Urgency};
use smithay::reexports::wayland_server::{
    backend::{ClientId, GlobalId},
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use tracing::{debug, error, warn};

use super::{
    protocol::{strings_fit, ManagerGlobalData, PortalHandler},
    PortalState, ALLOW_UNPRIVILEGED_ENV,
};
use crate::{
    client::{is_portal_client, ClientState},
    state::Skarn,
};

/// Version of `skarn_notifier_v1`, which stays 1 like every interface of the protocol.
const VERSION: u32 = 1;

/// The longest summary, in bytes.
pub const MAX_SUMMARY: usize = 256;

/// The longest body, in bytes.
pub const MAX_BODY: usize = 1024;

/// The longest path (`image`, `file`), in bytes.
pub const MAX_PATH: usize = 1024;

/// The longest application name and icon name, in bytes: with the limits above, a `notify` event
/// takes at most 3912 of its 4096 bytes.
pub const MAX_NAME: usize = 256;

/// One desktop notification, as `org.freedesktop.Notifications.Notify` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub app_name: String,
    /// An icon name from the icon theme, or empty.
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    /// An image to show (the `image-path` hint): an absolute path.
    pub image: Option<PathBuf>,
    /// The file the actions act on: an absolute path. Without one there are no actions.
    pub file: Option<PathBuf>,
    pub actions: NotifyActions,
    pub urgency: Urgency,
    /// Milliseconds; -1 leaves it to the server, 0 never expires.
    pub timeout_ms: i32,
}

/// No portal has bound `skarn_notifier_v1`: the portal is off (`[general] portal = false`), not
/// started yet, restarting, or too old to know the global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotifyUnavailable;

impl fmt::Display for NotifyUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no portal has bound skarn_notifier_v1")
    }
}

impl std::error::Error for NotifyUnavailable {}

/// The bound `skarn_notifier_v1` objects, oldest first; notifications go to the last.
#[derive(Debug, Default)]
pub struct Notifier {
    bound: Vec<SkarnNotifierV1>,
}

/// User data of a `skarn_notifier_v1`: its serials.
#[derive(Debug, Default)]
pub struct NotifierData {
    serials: Mutex<Serials>,
}

/// The serials an object sent, and those not answered yet.
#[derive(Debug, Default)]
struct Serials {
    /// The last serial sent; 0 before the first.
    last: u32,
    /// Sent and not answered.
    pending: BTreeSet<u32>,
}

impl Serials {
    /// The next serial, from 1, never 0 (after four billion notifications it wraps to 1).
    fn next(&mut self) -> u32 {
        self.last = self.last.checked_add(1).unwrap_or(1);
        self.pending.insert(self.last);
        self.last
    }

    /// Takes the answer for `serial`: `false` when it was never sent or was answered already.
    fn answer(&mut self, serial: u32) -> bool {
        self.pending.remove(&serial)
    }
}

impl NotifierData {
    fn serials(&self) -> std::sync::MutexGuard<'_, Serials> {
        // Nothing panics while it is held, but a poisoned count is still a count.
        self.serials.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Creates the `skarn_notifier_v1` global, for the clients that see the manager.
/// `allow_unprivileged` is the development switch ([`super::allow_unprivileged_portal`]).
pub fn create_notifier_global<D: PortalHandler>(dh: &DisplayHandle, allow_unprivileged: bool) -> GlobalId {
    dh.create_global::<D, SkarnNotifierV1, _>(VERSION, ManagerGlobalData { allow_unprivileged })
}

/// Sends `notification` to the newest bound notifier, clipped to the limits (see the
/// [module docs](self)), and returns its serial. Never blocks: whether it was shown is only
/// logged, when the portal answers.
pub fn send(portal: &mut PortalState, notification: Notification) -> Result<u32, NotifyUnavailable> {
    let notifier = portal.notifier.bound.last().ok_or(NotifyUnavailable)?;
    let Some(data) = notifier.data::<NotifierData>() else {
        return Err(NotifyUnavailable);
    };
    let serial = data.serials().next();
    let image = path_arg(notification.image.as_deref(), "image");
    let (file, actions) = match path_arg(notification.file.as_deref(), "file") {
        file if file.is_empty() => (file, NotifyActions::empty()),
        file => (file, notification.actions),
    };
    notifier.notify(
        serial,
        clip(notification.app_name, MAX_NAME),
        clip(notification.app_icon, MAX_NAME),
        clip(notification.summary, MAX_SUMMARY),
        clip(notification.body, MAX_BODY),
        image,
        file,
        actions,
        notification.urgency,
        notification.timeout_ms,
    );
    debug!(notifier = ?notifier.id(), serial, "notification sent to the portal");
    Ok(serial)
}

/// `text` cut to at most `max` bytes, on a character boundary.
pub fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// `path` as a `notify` argument: the empty string for none, and for one that is relative, not
/// UTF-8 or longer than [`MAX_PATH`] bytes (logged; `what` names the argument).
fn path_arg(path: Option<&Path>, what: &str) -> String {
    let Some(path) = path else {
        return String::new();
    };
    match path.to_str() {
        Some(text) if path.is_absolute() && text.len() <= MAX_PATH => text.to_owned(),
        _ => {
            debug!(
                path = %path.display(),
                "the notification's {what} is left out: it must be an absolute UTF-8 path of at most \
                 {MAX_PATH} bytes"
            );
            String::new()
        }
    }
}

impl Skarn {
    /// Sends `notification` to the portal's notifier (the newest bind), clipped to the protocol's
    /// limits; returns its serial. Never blocks.
    pub fn notify(&mut self, notification: Notification) -> Result<u32, NotifyUnavailable> {
        send(&mut self.portal, notification)
    }
}

/*
 * skarn_notifier_v1
 */

impl<D: PortalHandler> GlobalDispatch<SkarnNotifierV1, ManagerGlobalData, D> for PortalState {
    fn bind(
        state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<SkarnNotifierV1>,
        _global_data: &ManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        let notifier = data_init.init(resource, NotifierData::default());
        if is_portal_client(client) {
            debug!(client = ?client.id(), notifier = ?notifier.id(), "notifier bound");
        } else {
            let program = client
                .get_data::<ClientState>()
                .and_then(|data| data.program.as_deref());
            error!(
                client = ?client.id(),
                program,
                "{ALLOW_UNPRIVILEGED_ENV}=1: a client other than the portal bound the notifier"
            );
        }
        state.portal_state().notifier.bound.push(notifier);
    }

    fn can_view(client: Client, global_data: &ManagerGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: PortalHandler> Dispatch<SkarnNotifierV1, NotifierData, D> for PortalState {
    fn request(
        _state: &mut D,
        _client: &Client,
        notifier: &SkarnNotifierV1,
        request: skarn_notifier_v1::Request,
        data: &NotifierData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use skarn_notifier_v1::{Error, Request};
        let (serial, reason) = match request {
            Request::Sent { serial } => (serial, None),
            Request::Failed { serial, reason } => {
                if !strings_fit(notifier, Error::InvalidString, &[("reason", &reason)]) {
                    return;
                }
                (serial, Some(reason))
            }
            // `destroy`: the object goes in `destroyed`, which a disconnect reaches as well.
            _ => return,
        };
        if !data.serials().answer(serial) {
            notifier.post_error(
                Error::InvalidSerial,
                format!("serial {serial} was never notified or was answered already"),
            );
            return;
        }
        match reason {
            None => debug!(notifier = ?notifier.id(), serial, "the notification was shown"),
            Some(reason) => warn!(notifier = ?notifier.id(), serial, "the notification could not be shown: {reason}"),
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, notifier: &SkarnNotifierV1, _data: &NotifierData) {
        state
            .portal_state()
            .notifier
            .bound
            .retain(|bound| bound.id() != notifier.id());
    }
}
