//! Session objects: one per ScreenCast or GlobalShortcuts session, from CreateSession until it
//! closes.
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
//! the next instance can close what a crashed one left open.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio_util::sync::CancellationToken;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::ObjectPath;
use zbus::{fdo, interface};

use super::PortalCore;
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
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic inside `with` leaves the map intact; keep serving.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a session; false when `key` is taken.
    fn insert(&self, key: SessionKey, entry: SessionEntry) -> bool {
        let mut inner = self.lock();
        if inner.entries.contains_key(&key) {
            return false;
        }
        inner.entries.insert(key, entry);
        inner.record();
        true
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
    /// the frontend makes a fresh handle for every session, so this is a malformed call.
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
        // In the table before the object exists: a Close finds the session as soon as it can be
        // called.
        if !self.sessions().insert(key.clone(), entry) {
            tracing::warn!(session = %key, "a session already exists at this handle");
            return Err(fdo::Error::InvalidArgs(format!("a session already exists at {key}")));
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
        tracing::info!(session = %key, app_id, "session created");
        Ok(key)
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

    /// Closes every open session, emitting `Closed` for each: the portal is shutting down.
    pub async fn close_all_sessions(&self) {
        for key in self.sessions().keys() {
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
