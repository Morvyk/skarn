//! Session objects: one per ScreenCast, GlobalShortcuts or RemoteDesktop session, from
//! CreateSession until it closes.
//!
//! The frontend creates its proxy of `org.freedesktop.impl.portal.Session` at `session_handle`
//! before it calls CreateSession, calls `Close` on it when the application closes the session or
//! goes away, and forwards the backend's `Closed` signal to the application. It calls `Close`
//! synchronously, so the portal answers at once and tears the session down on a task of its own.
//! A session the portal ends itself (its last stream ended, the portal shuts down) emits `Closed`
//! first. Both paths run [`PortalCore::close_session`]: it cancels the session's pending requests
//! and lets the interface release what the session holds ([`SessionState::close`]). The object
//! is served and removed through the portal's object tree (`dbus::tree`), which leaves a session
//! the frontend nested below this one in place.
//!
//! The [`SessionTable`] knows nothing of the interfaces: each keeps its own [`SessionState`] in
//! it. Every change of the table rewrites the session record ([`crate::runtime_state`]), so that
//! the next instance can close what a crashed one left open. A portal that shuts down closes
//! every session with `Closed` and opens none after that: a CreateSession that came meanwhile
//! fails, rather than leave a session nobody would ever close, and that the record, removed at
//! the end, would not name either.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio_util::sync::CancellationToken;
use zbus::message::Header;
use zbus::names::OwnedUniqueName;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::ObjectPath;
use zbus::{fdo, interface};

use super::{PORTAL_PATH, PortalCore};
use crate::media::api::SessionKey;
use crate::runtime_state::SessionRecords;

/// The D-Bus name of the Session interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Session";

/// What an interface keeps for one of its sessions (a ScreenCast session's state machine and
/// streams, a GlobalShortcuts session's bound shortcuts).
pub trait SessionState: Any + Send {
    /// Releases what the session holds (streams, shortcut grabs), whoever closed it. Runs once,
    /// after the session left the table and its requests were cancelled; it must not block.
    fn close(self: Box<Self>, key: &SessionKey);
}

/// One open session.
struct SessionEntry {
    app_id: String,
    /// Cancelled when the session closes; the requests of the session hold child tokens.
    cancel: CancellationToken,
    state: Box<dyn SessionState>,
}

/// The open sessions of all interfaces, by object path, and their record.
pub struct SessionTable {
    /// Only ever locked for short, synchronous work: never across an `await`.
    inner: Mutex<Inner>,
}

struct Inner {
    entries: HashMap<SessionKey, SessionEntry>,
    records: SessionRecords,
    /// The portal is shutting down: no session opens any more.
    shut: bool,
}

/// Why a session was not added to the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// A session exists at its path.
    Taken,
    /// The portal is shutting down.
    Shut,
}

impl Inner {
    /// The open sessions, sorted so that the record reads well.
    fn sorted_keys(entries: &HashMap<SessionKey, SessionEntry>) -> Vec<&str> {
        let mut keys: Vec<&str> = entries.keys().map(|key| &**key).collect();
        keys.sort_unstable();
        keys
    }

    /// Rewrites the record with the open sessions.
    fn record(&mut self) {
        self.records.record(Self::sorted_keys(&self.entries));
    }
}

impl SessionTable {
    /// An empty table, recording its sessions in `records`.
    pub fn new(records: SessionRecords) -> Self {
        SessionTable {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                records,
                shut: false,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic inside `with` leaves the map intact; keep serving.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a session, unless `key` is taken or the table was shut.
    fn insert(&self, key: SessionKey, entry: SessionEntry) -> Result<(), Refused> {
        let mut inner = self.lock();
        if inner.shut {
            return Err(Refused::Shut);
        }
        if inner.entries.contains_key(&key) {
            return Err(Refused::Taken);
        }
        inner.entries.insert(key, entry);
        inner.record();
        Ok(())
    }

    /// Opens no session any more, and returns the open ones: the portal is shutting down.
    fn shut(&self) -> Vec<SessionKey> {
        let mut inner = self.lock();
        inner.shut = true;
        inner.entries.keys().cloned().collect()
    }

    /// Takes a session out of the table.
    fn remove(&self, key: &str) -> Option<SessionEntry> {
        let mut inner = self.lock();
        let entry = inner.entries.remove(key)?;
        inner.record();
        Some(entry)
    }

    /// Whether the session `key` is open.
    pub fn contains(&self, key: &str) -> bool {
        self.lock().entries.contains_key(key)
    }

    /// The number of open sessions.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no session is open.
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// The open sessions.
    pub fn keys(&self) -> Vec<SessionKey> {
        self.lock().entries.keys().cloned().collect()
    }

    /// The application of session `key`.
    pub fn app_id(&self, key: &str) -> Option<String> {
        self.lock().entries.get(key).map(|entry| entry.app_id.clone())
    }

    /// The cancellation of session `key`, cancelled when it closes.
    pub fn token(&self, key: &str) -> Option<CancellationToken> {
        self.lock().entries.get(key).map(|entry| entry.cancel.clone())
    }

    /// Runs `f` on the state of session `key`: `None` when there is no such session or it
    /// belongs to another interface (its state is not an `S`). The table is locked meanwhile, so
    /// `f` must be short and must not block.
    pub fn with<S: SessionState, R>(&self, key: &str, f: impl FnOnce(&mut S) -> R) -> Option<R> {
        let mut inner = self.lock();
        let state: &mut dyn Any = inner.entries.get_mut(key)?.state.as_mut();
        state.downcast_mut::<S>().map(f)
    }

    /// Takes over the session record (see [`SessionRecords::take_over`]).
    fn take_over_records(&self) -> Vec<String> {
        self.lock().records.take_over()
    }

    /// Records the open sessions alone, after the stale ones were closed.
    fn forget_stale_records(&self) {
        let inner = &mut *self.lock();
        inner.records.forget_stale(Inner::sorted_keys(&inner.entries));
    }

    /// Removes the record at a clean exit.
    pub(super) fn remove_records(&self) {
        self.lock().records.remove();
    }
}

/// The object at a session's `session_handle`.
pub struct SessionObject {
    key: SessionKey,
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    /// Closes the session. Answers at once, since the frontend waits for the answer, and tears
    /// the session down afterwards.
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        let Some(core) = self.core.upgrade() else {
            return Ok(());
        };
        core.check_sender(&hdr)?;
        let key = self.key.clone();
        tokio::spawn(async move { core.close_session(&key, false).await });
        Ok(())
    }

    /// The portal ended the session.
    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// The unique name of the application a session path names. The frontend names sessions
/// `…/session/SENDER/TOKEN`, and nests `/RANDOM` below a taken one; SENDER is the application's
/// unique name without the colon, with `_` for `.`.
pub fn application_of(path: &str) -> Option<OwnedUniqueName> {
    let sender = path
        .strip_prefix(PORTAL_PATH)?
        .strip_prefix("/session/")?
        .split('/')
        .next()?;
    OwnedUniqueName::try_from(format!(":{}", sender.replace('_', "."))).ok()
}

/// Emits `Session.Closed` on `path`, whether or not an object is there.
async fn send_closed(core: &PortalCore, path: &str) {
    let emitted = match SignalEmitter::new(core.connection(), path) {
        Ok(emitter) => SessionObject::closed(&emitter).await,
        Err(err) => Err(err),
    };
    if let Err(err) = emitted {
        tracing::warn!(session = path, "cannot emit Closed: {err}");
    }
}

impl PortalCore {
    /// Opens the session `handle` of `app_id`, whose interface keeps `state` for it: adds it to
    /// the table (and the record), then serves its Session object. Returns the session's key.
    ///
    /// Fails with a D-Bus error when a session or another object already exists at `handle`:
    /// the frontend makes a fresh handle for every session, so this is a malformed call. Fails
    /// too, and closes the session again, when the application left the bus meanwhile
    /// ([`PortalCore::departed`]).
    pub async fn create_session(
        self: &Arc<Self>,
        handle: &ObjectPath<'_>,
        app_id: &str,
        state: impl SessionState,
    ) -> fdo::Result<SessionKey> {
        let key: SessionKey = Arc::from(handle.as_str());
        let entry = SessionEntry {
            app_id: app_id.to_owned(),
            cancel: CancellationToken::new(),
            state: Box::new(state),
        };
        // In the table before the object exists, so that the Close of a session whose object is
        // served finds it.
        match self.sessions().insert(key.clone(), entry) {
            Ok(()) => {}
            Err(Refused::Taken) => {
                tracing::warn!(session = %key, "a session already exists at this handle");
                return Err(fdo::Error::InvalidArgs(format!("a session already exists at {key}")));
            }
            Err(Refused::Shut) => {
                tracing::info!(session = %key, app_id, "no session opens while the portal shuts down");
                return Err(fdo::Error::Failed("the portal is shutting down".into()));
            }
        }
        let object = SessionObject {
            key: key.clone(),
            core: Arc::downgrade(self),
        };
        let served = match self.objects.serve(handle, object).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(fdo::Error::InvalidArgs(format!("an object already exists at {key}"))),
            Err(err) => Err(err.into()),
        };
        if let Err(err) = served {
            tracing::warn!(session = %key, "cannot serve the session: {err}");
            // Without an object there is nothing to close; the state is released all the same.
            if let Some(entry) = self.sessions().remove(&key) {
                entry.state.close(&key);
            }
            return Err(err);
        }
        if let Some(app) = self.departed(&key).await {
            tracing::info!(session = %key, app_id, "{app} left the bus while its session was created");
            self.close_session(&key, false).await;
            return Err(fdo::Error::Failed(format!("{app} left the bus")));
        }
        tracing::info!(session = %key, app_id, "session created");
        Ok(key)
    }

    /// The application whose session `key` is ([`application_of`]), if it has left the bus.
    ///
    /// The frontend closes a session when its application leaves the bus, also while
    /// CreateSession runs: zbus dispatches a call by its object path, so that Close, made before
    /// the object was served, found nothing, and the frontend forgot the session. Once the object
    /// is served, a Close finds it, so an application still on the bus now cannot leave the
    /// session behind. None when the path names no application, or when any sender is allowed
    /// (tests without a frontend make paths up).
    async fn departed(&self, key: &str) -> Option<OwnedUniqueName> {
        if self.sender_check().allows_any() {
            return None;
        }
        let app = application_of(key)?;
        let bus = fdo::DBusProxy::new(self.connection()).await.ok()?;
        match bus.name_has_owner(app.as_ref().into()).await {
            Ok(present) => (!present).then_some(app),
            Err(err) => {
                tracing::debug!(session = key, "cannot tell whether {app} is still there: {err}");
                None
            }
        }
    }

    /// Closes the session `key`: takes it out of the table (and the record), cancels its pending
    /// requests, lets its interface release what it holds, emits `Closed` when `emit_closed`
    /// (the portal ended it, rather than the frontend) and removes its object. A session that is
    /// already closed is left alone, so both sides may race to close it.
    pub async fn close_session(&self, key: &str, emit_closed: bool) {
        let Some(entry) = self.sessions().remove(key) else {
            return;
        };
        let key: SessionKey = Arc::from(key);
        entry.cancel.cancel();
        entry.state.close(&key);
        if emit_closed {
            send_closed(self, &key).await;
        }
        let path = ObjectPath::from_str_unchecked(&key);
        if let Err(err) = self.objects.remove::<SessionObject>(&path).await {
            tracing::debug!(session = %key, "the session object was already gone: {err}");
        }
        let by = if emit_closed { "the portal" } else { "the frontend" };
        tracing::info!(session = %key, app_id = entry.app_id, "session closed by {by}");
    }

    /// Closes every open session, emitting `Closed` for each, and opens none after that: the
    /// portal is shutting down.
    pub async fn close_all_sessions(&self) {
        for key in self.sessions().shut() {
            self.close_session(&key, true).await;
        }
    }

    /// Takes over the session record once the portal owns its bus name, and emits `Closed` for
    /// every session a previous instance left open there: that instance died without closing
    /// them, and their applications would otherwise wait forever.
    pub async fn reap_stale_sessions(&self) {
        let stale = self.sessions().take_over_records();
        for path in &stale {
            send_closed(self, path).await;
        }
        self.sessions().forget_stale_records();
        if !stale.is_empty() {
            tracing::info!("closed {} sessions a previous instance left open", stale.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_path_names_its_application() {
        let app = |path: &str| application_of(path).map(|name| name.to_string());
        let session = format!("{PORTAL_PATH}/session");
        assert_eq!(app(&format!("{session}/1_42/s1")).as_deref(), Some(":1.42"));
        assert_eq!(app(&format!("{session}/1_42/tok/abc")).as_deref(), Some(":1.42"));
        assert_eq!(app(&format!("{PORTAL_PATH}/request/1_42/t")), None);
        assert_eq!(app("/r/1"), None);
        assert_eq!(app(&format!("{session}/")), None);
    }
}
