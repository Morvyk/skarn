//! GlobalShortcuts: `org.freedesktop.impl.portal.GlobalShortcuts` (version 2), which
//! xdg-desktop-portal calls for an application's `org.freedesktop.portal.GlobalShortcuts`.
//!
//! An application opens a session (CreateSession) and binds the shortcuts it wants
//! (BindShortcuts), each with an id, a description and perhaps a trigger it suggests. The first
//! time an application asks for a shortcut, the user decides in Skarn's shortcuts dialog
//! (`MediaCommand::ShortcutsDialog`, drawn by Skarn): Allow with the triggers the dialog shows,
//! a trigger changed or cleared, or Cancel (response 1). The answer is stored ([`store`]), so
//! that later sessions bind the same shortcuts without asking: when every shortcut an
//! application binds is known, no dialog opens. Unassigned shortcuts are stored too, as
//! declined, and are not asked for again; ConfigureShortcuts opens the dialog to change any of
//! them. The dialog is system-modal, like the screencast picker, so an application whose user
//! dismissed its dialog is not shown another for a while ([`crate::dismissals`]): its
//! BindShortcuts that would ask are cancelled (response 1) without asking, and its
//! ConfigureShortcuts show nothing.
//!
//! Skarn delivers a trigger to the application through a grab, one per shortcut of an
//! application however many of its sessions bound it ([`registry`]); pressing the trigger
//! activates the shortcut in every session that bound it (`Activated`, then `Deactivated` on
//! release, with the key's CLOCK_MONOTONIC time in milliseconds). Skarn does not deactivate a
//! grab the portal releases while its trigger is held down, so the portal does, at the time it
//! lets go: the sessions of a grab whose trigger changed or was cleared, and a session that binds
//! another list without the shortcut, hear `Deactivated` then. BindShortcuts and
//! ConfigureShortcuts bring the grabs in line with the store (C6: changed and cleared grabs are
//! released before new triggers are registered), wait up to a second for Skarn's answers and
//! report what Skarn actually grabbed: a shortcut whose trigger Skarn refused (taken by another
//! application, reserved for Skarn's own bindings) is listed with an empty
//! `trigger_description` and stays, inactive, in the store. When a grab changes later (Skarn
//! takes it back after a configuration reload, the user reassigns it, the store was edited by
//! hand), every session that bound the shortcut hears `ShortcutsChanged` with its whole list.
//!
//! The portal never registers a trigger that could type text ([`trigger::is_safe`], the rule
//! Skarn enforces as well), never suggests one in the dialog, and registers only triggers the
//! user assigned in a dialog, now or in an earlier session.
//!
//! The interface is served whatever Skarn can do, since the frontend copies `version` once and
//! routes GlobalShortcuts to this portal for good. Without Skarn's `shortcuts` capability (a
//! Skarn that neither grabs shortcuts nor shows the dialog, or `--dev` without Skarn's portal
//! protocol) BindShortcuts answers 2 and binds nothing, ConfigureShortcuts shows nothing, and
//! ListShortcuts lists what the store holds.

pub mod registry;
pub mod store;
pub mod trigger;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{fdo, interface};

use crate::capture::frame::monotonic_now;
use crate::dbus::options::{self, Options, Reply, Response, Results};
use crate::dbus::session::SessionState;
use crate::dbus::{PORTAL_PATH, PortalCore};
use crate::dismissals::{self, Dismissals, Refusal};
use crate::media::api::{
    Assignment, DialogMode, MediaCommand, MediaEvent, MediaGone, MediaHandle, OpId, Registration, RejectReason,
    SessionKey, ShortcutKey, ShortcutRow, ShortcutsDialogOutcome, ShortcutsDialogRequest,
};
use registry::{Bound, Deactivation, Listed, Registry};
use store::Store;

/// The D-Bus name of the interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.GlobalShortcuts";

/// The version of the interface: 2 brought ConfigureShortcuts.
pub const VERSION: u32 = 2;

/// Shortcuts beyond this many in one BindShortcuts are ignored.
pub const MAX_SHORTCUTS: usize = 64;

/// The longest shortcut id, in bytes; a longer one is ignored.
pub const MAX_ID: usize = 256;

/// Descriptions are cut to this many bytes: they are labels in a dialog.
pub const MAX_DESCRIPTION: usize = 1024;

/// How long a method waits for Skarn to answer the grabs it asked for. An answer that comes
/// later still counts: the sessions hear of it through `ShortcutsChanged`.
pub const REGISTER_PATIENCE: Duration = Duration::from_secs(1);

/// The numbers of the shortcuts dialogs, which close them again.
static NEXT_DIALOG: AtomicU64 = AtomicU64::new(1);

/// One shortcut an application asks for in BindShortcuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requested {
    pub id: String,
    /// What it does; the id when the application did not say.
    pub description: String,
    /// The trigger the application suggests, in Skarn's spelling; `None` when it suggested none
    /// or one that cannot be used ([`trigger::convert`]).
    pub preferred_trigger: Option<String>,
}

/// Reads BindShortcuts' `shortcuts` leniently: at most [`MAX_SHORTCUTS`], each with an id of
/// 1 to [`MAX_ID`] bytes that is not there already, its description cut to
/// [`MAX_DESCRIPTION`] bytes. Anything else is skipped with a warning.
pub fn parse_requested(shortcuts: Vec<(String, Options)>) -> Vec<Requested> {
    if shortcuts.len() > MAX_SHORTCUTS {
        tracing::warn!(
            "{} shortcuts asked for; only the first {MAX_SHORTCUTS} are bound",
            shortcuts.len()
        );
    }
    let mut requested: Vec<Requested> = Vec::new();
    for (id, options) in shortcuts.into_iter().take(MAX_SHORTCUTS) {
        if id.is_empty() || id.len() > MAX_ID {
            tracing::warn!("ignoring a shortcut with an id of {} bytes", id.len());
            continue;
        }
        if requested.iter().any(|known| known.id == id) {
            tracing::warn!(id, "ignoring a shortcut asked for twice");
            continue;
        }
        let mut description = options::get::<String>(&options, "description").unwrap_or_else(|| id.clone());
        truncate(&mut description, MAX_DESCRIPTION);
        let preferred_trigger = options::get::<String>(&options, "preferred_trigger")
            .as_deref()
            .and_then(trigger::convert);
        requested.push(Requested {
            id,
            description,
            preferred_trigger,
        });
    }
    requested
}

/// Cuts `text` to at most `max` bytes, at a character boundary.
fn truncate(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

/// The value of a `shortcuts` result or `ShortcutsChanged` argument (`a(sa{sv})`).
fn shortcuts_value(listed: Vec<Listed>) -> Vec<(String, Results)> {
    listed
        .into_iter()
        .map(|shortcut| {
            let mut properties = Results::new();
            options::insert(&mut properties, "description", shortcut.description);
            options::insert(&mut properties, "trigger_description", shortcut.trigger_description);
            (shortcut.id, properties)
        })
        .collect()
}

/// The trigger the store gives the shortcut `key`, if a grab should hold one: assigned, and
/// one an application may hold.
fn wanted(store: &Store, key: &ShortcutKey) -> Option<String> {
    let entry = store.entry(&key.app_id, &key.shortcut_id)?;
    if entry.trigger.is_empty() {
        return None;
    }
    if !trigger::is_safe(&entry.trigger) {
        tracing::warn!(
            app_id = &*key.app_id,
            id = &*key.shortcut_id,
            "the stored trigger could type text or is a modifier key: it is not grabbed"
        );
        return None;
    }
    Some(entry.trigger.clone())
}

/// A shortcuts dialog Skarn was asked for, closed when dropped before its answer came: what a
/// method asked for goes when the method is dropped (its request or session was closed).
struct OpenDialog {
    media: MediaHandle,
    id: Option<OpId>,
}

impl OpenDialog {
    /// The answer came: nothing to close.
    fn answered(mut self) {
        self.id = None;
    }
}

impl Drop for OpenDialog {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            tracing::debug!(dialog = id, "closing the shortcuts dialog: nobody waits for it");
            // The media thread is gone when it cannot be told; it took the dialog with it.
            let _ = self.media.send(MediaCommand::CancelShortcutsDialog { id });
        }
    }
}

/// What the interface's sessions share: the store, the registry and the way to Skarn.
///
/// The store and the registry are locked for short synchronous work only, never across an
/// `await`; whoever needs both locks the store first.
pub struct Shortcuts {
    /// Weak: the core holds the connection, which holds the interface, which holds this.
    core: Weak<PortalCore>,
    media: MediaHandle,
    /// Skarn grabs shortcuts and shows the dialog (its `shortcuts` capability).
    available: bool,
    store: Mutex<Store>,
    registry: Mutex<Registry>,
    /// Told whenever Skarn answered a grab, for the methods that wait for answers.
    answers: watch::Sender<()>,
    /// The applications whose user dismissed their shortcuts dialog lately, which are not asked
    /// again for a while.
    dismissals: Dismissals,
}

impl Shortcuts {
    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The shared state of the interface `core` serves.
    pub async fn of(core: &PortalCore) -> Option<Arc<Shortcuts>> {
        let interface = core
            .connection()
            .object_server()
            .interface::<_, GlobalShortcuts>(PORTAL_PATH)
            .await
            .ok()?;
        Some(interface.get().await.shortcuts.clone())
    }

    /// Adds the session `session` of `app_id`; false when it exists.
    fn open_session(&self, session: &SessionKey, app_id: &str) -> bool {
        self.registry().open(session.clone(), app_id)
    }

    /// The session `session` is gone: its shortcuts go with it, and the grabs no other session
    /// holds are released.
    fn session_closed(&self, session: &SessionKey) {
        let mut registry = self.registry();
        for key in registry.close(session) {
            self.release(&key);
        }
    }

    /// Tells the media thread to release the grab of `key`. Called with the registry locked, so
    /// that commands go out in the order the registry changed.
    fn release(&self, key: &ShortcutKey) {
        tracing::debug!(app_id = &*key.app_id, id = &*key.shortcut_id, "releasing the grab");
        // The media thread is gone when it cannot be told; it took the grab with it.
        let _ = self.media.send(MediaCommand::UnregisterShortcut { key: key.clone() });
    }

    /// Reads the store again if it was edited, and brings the grabs in line with the edit.
    async fn refresh(self: &Arc<Self>) {
        let reloaded = {
            let mut store = self.store();
            store.reload_if_changed();
            store.take_reloaded()
        };
        if reloaded && self.registry().has_bindings() {
            tracing::info!("the global shortcuts were edited: updating the grabs");
            let before = self.registry().listings();
            self.sync(Vec::new()).await;
            self.notify(before, None).await;
        }
    }

    /// Brings Skarn's grabs in line with the store for every bound shortcut (C6: first the
    /// grabs whose trigger changed or was cleared are released, then the new triggers
    /// registered), and waits, [`REGISTER_PATIENCE`] at most, until Skarn has answered them and
    /// the grabs of `wait_for`. The sessions of a grab released while its trigger is held down
    /// hear `Deactivated`.
    async fn sync(self: &Arc<Self>, mut wait_for: Vec<ShortcutKey>) {
        let deadline = Instant::now() + REGISTER_PATIENCE;
        let (asked, deactivations) = {
            let store = self.store();
            let mut registry = self.registry();
            let plan = registry.plan(|key| wanted(&store, key));
            for key in &plan.unregister {
                self.release(key);
            }
            let mut asked = Vec::new();
            for (key, trigger, serial) in plan.register {
                tracing::debug!(app_id = &*key.app_id, id = &*key.shortcut_id, trigger, "grabbing");
                let (reply, answer) = oneshot::channel();
                // Without the media thread the answer is none at once.
                let _ = self.media.send(MediaCommand::RegisterShortcut {
                    key: key.clone(),
                    trigger,
                    reply,
                });
                wait_for.push(key.clone());
                asked.push((key, serial, answer));
            }
            (asked, registry.take_deactivations())
        };
        self.deactivate(deactivations).await;
        for (key, serial, answer) in asked {
            let shortcuts = self.clone();
            tokio::spawn(async move {
                let answer = answer.await.ok();
                shortcuts.answered(key, serial, answer, deadline).await;
            });
        }
        let mut answers = self.answers.subscribe();
        while self.registry().is_pending(&wait_for) {
            match tokio::time::timeout_at(deadline, answers.changed()).await {
                Ok(Ok(())) => {}
                // The sender lives as long as `self`.
                Ok(Err(_)) => break,
                Err(_) => {
                    tracing::warn!("Skarn did not answer every grab within {REGISTER_PATIENCE:?}");
                    break;
                }
            }
        }
    }

    /// Applies Skarn's answer to grab `serial` of `key` and keeps the store in line: Skarn's
    /// canonical trigger and its description when registered, no description when rejected.
    /// An answer after `deadline` came after the methods that waited for it answered without
    /// it: the sessions that bound the shortcut hear of it.
    async fn answered(&self, key: ShortcutKey, serial: u64, answer: Option<Registration>, deadline: Instant) {
        let late = Instant::now() > deadline;
        let before = if late {
            self.registry().listings_of(&key)
        } else {
            HashMap::new()
        };
        {
            let mut store = self.store();
            let asked = self.registry().answered(&key, serial, answer.clone());
            let Some(asked) = asked else {
                return;
            };
            let (app_id, id) = (&*key.app_id, &*key.shortcut_id);
            let stored = match answer {
                Some(Registration::Registered {
                    trigger,
                    trigger_description,
                }) => {
                    tracing::info!(app_id, id, "Skarn grabbed the shortcut");
                    tracing::debug!(app_id, id, trigger, trigger_description, "grabbed");
                    Some((trigger, trigger_description))
                }
                Some(Registration::Rejected(reason)) => {
                    tracing::info!(app_id, id, "Skarn refused the grab: {}", reject_reason(reason));
                    Some((asked.clone(), String::new()))
                }
                None => {
                    tracing::warn!(app_id, id, "no answer to the grab: the media thread is gone");
                    None
                }
            };
            if let Some((trigger, trigger_description)) = stored {
                store_answer(&mut store, &key, &asked, trigger, trigger_description);
            }
        }
        self.answers.send_replace(());
        if late {
            self.notify(before, None).await;
        }
    }

    /// Emits `ShortcutsChanged` with its whole list to every session of `before` whose list
    /// changed since, but `skip` (the session whose method answers with it).
    async fn notify(&self, before: HashMap<SessionKey, Vec<Listed>>, skip: Option<&SessionKey>) {
        let mut changed: Vec<(SessionKey, Vec<Listed>)> = {
            let registry = self.registry();
            before
                .into_iter()
                .filter(|(session, _)| Some(session) != skip)
                .filter_map(|(session, old)| {
                    let new = registry.listing(&session)?;
                    (new != old).then_some((session, new))
                })
                .collect()
        };
        if changed.is_empty() {
            return;
        }
        changed.sort_by(|(a, _), (b, _)| a.cmp(b));
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let emitter = match SignalEmitter::new(core.connection(), PORTAL_PATH) {
            Ok(emitter) => emitter,
            Err(err) => {
                tracing::warn!("cannot emit ShortcutsChanged: {err}");
                return;
            }
        };
        for (session, listed) in changed {
            let Ok(path) = ObjectPath::try_from(&*session) else {
                continue;
            };
            tracing::info!(%session, "the session's shortcuts changed");
            if let Err(err) = GlobalShortcuts::shortcuts_changed(&emitter, path, shortcuts_value(listed)).await {
                tracing::warn!(%session, "cannot emit ShortcutsChanged: {err}");
            }
        }
    }

    /// Asks the media thread for a shortcuts dialog as `req` describes it. Returns the dialog,
    /// which closes when dropped unanswered, and where its answer comes (nothing when the media
    /// thread is gone).
    fn show_dialog(&self, req: ShortcutsDialogRequest) -> (OpenDialog, oneshot::Receiver<ShortcutsDialogOutcome>) {
        let id = NEXT_DIALOG.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(dialog = id, app_id = req.app_id, "asking Skarn for a shortcuts dialog");
        let (reply, answer) = oneshot::channel();
        // Without the media thread the answer is none at once.
        let _ = self.media.send(MediaCommand::ShortcutsDialog { id, req, reply });
        let dialog = OpenDialog {
            media: self.media.clone(),
            id: Some(id),
        };
        (dialog, answer)
    }

    /// Shows a shortcuts dialog as `req` describes it and waits for its answer; dropped while it
    /// waits, it closes the dialog.
    async fn ask(&self, req: ShortcutsDialogRequest) -> Result<ShortcutsDialogOutcome, MediaGone> {
        let (dialog, answer) = self.show_dialog(req);
        let outcome = answer.await.map_err(|_| MediaGone);
        dialog.answered();
        outcome
    }

    /// Whether a dialog for `requester` ([`dismissals::requester`]) of `session` is held back:
    /// its user dismissed one a moment ago ([`Dismissals`]). Says so once per dismissal at info
    /// level, then at debug level.
    fn held_back(&self, requester: &str, session: &SessionKey, method: &str) -> bool {
        let Some(Refusal { left, first }) = self.dismissals.refused(requester, std::time::Instant::now()) else {
            return false;
        };
        if first {
            tracing::info!(
                %session,
                "{method}: the user dismissed this application's shortcuts dialog a moment ago: not asking for \
                 {left:.1?}"
            );
        } else {
            tracing::debug!(%session, "{method}: not asking for {left:.1?}");
        }
        true
    }

    /// Remembers how a dialog of `requester` ended: dismissed, it holds the next ones back for a
    /// while; answered, the earlier dismissals are forgotten.
    fn dialog_ended(&self, requester: &str, outcome: &Result<ShortcutsDialogOutcome, MediaGone>) {
        match outcome {
            Ok(ShortcutsDialogOutcome::Done(_)) => self.dismissals.accepted(requester),
            Ok(ShortcutsDialogOutcome::Cancelled) => self.dismissals.dismissed(requester, std::time::Instant::now()),
            Ok(ShortcutsDialogOutcome::Unavailable) | Err(MediaGone) => {}
        }
    }

    /// BindShortcuts of `session` (of `app_id`) for `requested`, the dialog above
    /// `parent_window` when the application asks for a shortcut for the first time.
    async fn bind(
        self: &Arc<Self>,
        session: &SessionKey,
        app_id: &str,
        requested: Vec<Requested>,
        parent_window: &str,
    ) -> Reply {
        if !self.available {
            tracing::warn!(%session, "BindShortcuts: Skarn does not grab global shortcuts (no shortcuts capability)");
            return Response::Other.reply();
        }
        self.refresh().await;
        let rows: Option<Vec<ShortcutRow>> = {
            let store = self.store();
            let known = |id: &str| store.entry(app_id, id);
            requested.iter().any(|shortcut| known(&shortcut.id).is_none()).then(|| {
                requested
                    .iter()
                    .map(|shortcut| match known(&shortcut.id) {
                        // A known shortcut shows its trigger, and an unassigned one stays so.
                        Some(entry) => ShortcutRow {
                            id: shortcut.id.clone(),
                            description: shortcut.description.clone(),
                            preferred_trigger: None,
                            current_trigger: (!entry.trigger.is_empty()).then(|| entry.trigger.clone()),
                            new: false,
                        },
                        None => ShortcutRow {
                            id: shortcut.id.clone(),
                            description: shortcut.description.clone(),
                            preferred_trigger: shortcut.preferred_trigger.clone(),
                            current_trigger: None,
                            new: true,
                        },
                    })
                    .collect()
            })
        };
        let assignments = match rows {
            None => Vec::new(),
            Some(rows) => {
                let requester = dismissals::requester(app_id, session);
                if self.held_back(&requester, session, "BindShortcuts") {
                    return Response::Cancelled.reply();
                }
                tracing::info!(%session, app_id, "BindShortcuts: asking the user");
                let req = ShortcutsDialogRequest {
                    app_id: app_id.to_owned(),
                    app_name: String::new(),
                    parent_window: options::parent_window(parent_window).to_owned(),
                    mode: DialogMode::Bind,
                    rows,
                };
                let outcome = self.ask(req).await;
                self.dialog_ended(&requester, &outcome);
                match outcome {
                    Ok(ShortcutsDialogOutcome::Done(assignments)) => assignments,
                    Ok(ShortcutsDialogOutcome::Cancelled) => {
                        tracing::info!(%session, "BindShortcuts: the user cancelled");
                        return Response::Cancelled.reply();
                    }
                    Ok(ShortcutsDialogOutcome::Unavailable) => {
                        tracing::warn!(%session, "BindShortcuts: Skarn cannot show the shortcuts dialog");
                        return Response::Other.reply();
                    }
                    Err(MediaGone) => {
                        tracing::warn!(%session, "BindShortcuts: {MediaGone}");
                        return Response::Other.reply();
                    }
                }
            }
        };
        // What the user assigned (a new shortcut left out is declined), and the descriptions as
        // the application gives them now.
        self.store().update(|stored| {
            let app = stored.entry(app_id.to_owned()).or_default();
            let mut changed = false;
            for shortcut in &requested {
                let entry = app.entry(shortcut.id.clone()).or_insert_with(|| {
                    changed = true;
                    store::Entry::default()
                });
                if entry.description != shortcut.description {
                    entry.description = shortcut.description.clone();
                    changed = true;
                }
                if let Some(assigned) = assignments.iter().find(|assigned| assigned.id == shortcut.id) {
                    changed |= assign(entry, assigned);
                }
            }
            changed
        });

        let before = self.registry().listings();
        let bound = requested
            .iter()
            .map(|shortcut| Bound {
                id: Arc::from(shortcut.id.as_str()),
                description: shortcut.description.clone(),
            })
            .collect();
        let (keys, deactivations) = {
            let mut registry = self.registry();
            for key in registry.bind(session, bound) {
                self.release(&key);
            }
            (registry.keys(session), registry.take_deactivations())
        };
        // Shortcuts held down that the session no longer binds: it would not hear their release.
        self.deactivate(deactivations).await;
        self.sync(keys).await;
        self.notify(before, Some(session)).await;
        let Some(listed) = self.registry().listing(session) else {
            // The session closed meanwhile.
            return Response::Cancelled.reply();
        };
        let active = listed
            .iter()
            .filter(|shortcut| !shortcut.trigger_description.is_empty())
            .count();
        tracing::info!(%session, app_id, "BindShortcuts: {} shortcuts bound, {active} active", listed.len());
        let mut results = Results::new();
        options::insert(&mut results, "shortcuts", shortcuts_value(listed));
        options::success(results)
    }

    /// ListShortcuts of `session`: what it bound, else what the store assigns its application.
    fn list(&self, session: &SessionKey) -> Reply {
        let (app_id, listing) = {
            let registry = self.registry();
            (registry.app_id(session), registry.listing(session))
        };
        let Some(app_id) = app_id else {
            tracing::warn!(%session, "ListShortcuts on no GlobalShortcuts session");
            return Response::Other.reply();
        };
        let listed = listing.unwrap_or_else(|| {
            self.store()
                .app(&app_id)
                .into_iter()
                .flatten()
                .filter(|(_, entry)| !entry.trigger.is_empty())
                .map(|(id, entry)| Listed {
                    id: id.clone(),
                    description: entry.description.clone(),
                    trigger_description: entry.trigger_description.clone(),
                })
                .collect()
        });
        let mut results = Results::new();
        options::insert(&mut results, "shortcuts", shortcuts_value(listed));
        options::success(results)
    }

    /// The rows ConfigureShortcuts shows for `session` of `app_id`: what it bound, else every
    /// shortcut the store has for its application.
    fn configure_rows(&self, session: &SessionKey, app_id: &str) -> Vec<ShortcutRow> {
        let store = self.store();
        let registry = self.registry();
        let current = |id: &str| {
            store
                .entry(app_id, id)
                .map(|entry| entry.trigger.clone())
                .filter(|trigger| !trigger.is_empty())
        };
        let row = |id: &str, description: &str| ShortcutRow {
            id: id.to_owned(),
            description: description.to_owned(),
            // An unassigned shortcut stays unassigned unless the user assigns it.
            preferred_trigger: None,
            current_trigger: current(id),
            new: false,
        };
        match registry.bound(session) {
            Some(bound) => bound.iter().map(|bound| row(&bound.id, &bound.description)).collect(),
            None => store
                .app(app_id)
                .into_iter()
                .flatten()
                .map(|(id, entry)| row(id, &entry.description))
                .collect(),
        }
    }

    /// Stores the assignments a ConfigureShortcuts dialog confirmed for `app_id`, brings the
    /// grabs in line and tells the sessions whose shortcuts changed.
    async fn configured(self: &Arc<Self>, app_id: &str, assignments: Vec<Assignment>) {
        let before = self.registry().listings();
        self.store().update(|stored| {
            let Some(app) = stored.get_mut(app_id) else {
                return false;
            };
            let mut changed = false;
            for assigned in &assignments {
                if let Some(entry) = app.get_mut(&assigned.id) {
                    changed |= assign(entry, assigned);
                }
            }
            changed
        });
        let keys = assignments
            .iter()
            .map(|assigned| ShortcutKey {
                app_id: Arc::from(app_id),
                shortcut_id: Arc::from(assigned.id.as_str()),
            })
            .collect();
        self.sync(keys).await;
        self.notify(before, None).await;
    }

    /// Delivers a shortcut event of the media thread to the sessions it concerns.
    async fn event(&self, event: MediaEvent) {
        match event {
            MediaEvent::ShortcutActivated {
                key,
                time_ms,
                activation_token,
            } => self.activation(&key, true, time_ms, activation_token).await,
            MediaEvent::ShortcutDeactivated { key, time_ms } => self.activation(&key, false, time_ms, None).await,
            MediaEvent::ShortcutRejected { key, reason } => {
                let before = self.registry().listings_of(&key);
                let (taken_back, deactivations) = {
                    let mut store = self.store();
                    let (taken_back, deactivations) = {
                        let mut registry = self.registry();
                        (registry.rejected(&key, reason), registry.take_deactivations())
                    };
                    if let Some(trigger) = &taken_back {
                        // The trigger stays assigned, inactive.
                        store.update(|stored| {
                            let entry = stored
                                .get_mut(&*key.app_id)
                                .and_then(|app| app.get_mut(&*key.shortcut_id));
                            match entry {
                                Some(entry) if entry.trigger == *trigger && !entry.trigger_description.is_empty() => {
                                    entry.trigger_description.clear();
                                    true
                                }
                                _ => false,
                            }
                        });
                    }
                    (taken_back.is_some(), deactivations)
                };
                self.deactivate(deactivations).await;
                if taken_back {
                    tracing::info!(
                        app_id = &*key.app_id,
                        id = &*key.shortcut_id,
                        "Skarn took the grab back: {}",
                        reject_reason(reason)
                    );
                    self.notify(before, None).await;
                }
            }
            event => tracing::debug!("not a shortcut event: {event:?}"),
        }
    }

    /// Emits `Activated` (or `Deactivated`) of `key` to every session that bound it.
    async fn activation(&self, key: &ShortcutKey, activated: bool, time_ms: u64, activation_token: Option<String>) {
        let sessions = self.registry().activation(key, activated);
        if sessions.is_empty() {
            tracing::debug!(
                app_id = &*key.app_id,
                id = &*key.shortcut_id,
                "an activation nobody holds"
            );
            return;
        }
        let token = activation_token.as_deref();
        self.emit_activation(&sessions, &key.shortcut_id, activated, time_ms, token)
            .await;
    }

    /// Emits `Deactivated` of each of `deactivations` as of now: the grab of a shortcut held
    /// down went, and Skarn tells nothing of it, or the session no longer binds the shortcut
    /// ([`registry`]). Called without the locks, once the registry changed.
    async fn deactivate(&self, deactivations: Vec<Deactivation>) {
        if deactivations.is_empty() {
            return;
        }
        // CLOCK_MONOTONIC in milliseconds, as Skarn gives the time of a key.
        let time_ms = u64::try_from(monotonic_now().as_millis()).unwrap_or(u64::MAX);
        for Deactivation { session, id } in deactivations {
            tracing::debug!(%session, id = &*id, "the shortcut held down no longer reaches the session");
            self.emit_activation(&[session], &id, false, time_ms, None).await;
        }
    }

    /// Emits `Activated` (or `Deactivated`) of shortcut `id` at `time_ms` to `sessions`.
    async fn emit_activation(
        &self,
        sessions: &[SessionKey],
        id: &str,
        activated: bool,
        time_ms: u64,
        activation_token: Option<&str>,
    ) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let emitter = match SignalEmitter::new(core.connection(), PORTAL_PATH) {
            Ok(emitter) => emitter,
            Err(err) => {
                tracing::warn!("cannot emit the activation: {err}");
                return;
            }
        };
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        if let Some(token) = activation_token {
            options.insert("activation_token", Value::from(token));
        }
        for session in sessions {
            let Ok(path) = ObjectPath::try_from(&**session) else {
                continue;
            };
            let emitted = if activated {
                GlobalShortcuts::activated(&emitter, path, id, time_ms, &options).await
            } else {
                GlobalShortcuts::deactivated(&emitter, path, id, time_ms, &options).await
            };
            if let Err(err) = emitted {
                tracing::warn!(%session, "cannot emit the activation: {err}");
            }
        }
    }
}

/// Puts what the dialog `assigned` into `entry`; returns whether that changed it.
fn assign(entry: &mut store::Entry, assigned: &Assignment) -> bool {
    let trigger_description = if assigned.trigger.is_empty() {
        String::new()
    } else {
        assigned.trigger_description.clone()
    };
    if entry.trigger == assigned.trigger && entry.trigger_description == trigger_description {
        return false;
    }
    entry.trigger = assigned.trigger.clone();
    entry.trigger_description = trigger_description;
    true
}

/// Why Skarn refused a grab, for the log.
fn reject_reason(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::Invalid => "the trigger is invalid",
        RejectReason::Unsafe => "the trigger could type text or is a modifier key",
        RejectReason::Reserved => "one of Skarn's bindings uses the trigger",
        RejectReason::Taken => "another shortcut uses the trigger",
        RejectReason::Unavailable => "Skarn cannot grab it",
    }
}

/// Keeps the store in line with Skarn's answer to a grab of `key` for the trigger `asked`: the
/// canonical `trigger` and its description when registered, `asked` without a description when
/// refused. A store that assigns another trigger by now is left alone: that one is grabbed next.
fn store_answer(store: &mut Store, key: &ShortcutKey, asked: &str, trigger: String, trigger_description: String) {
    store.update(|assignments| {
        let Some(entry) = assignments
            .get_mut(&*key.app_id)
            .and_then(|app| app.get_mut(&*key.shortcut_id))
        else {
            return false;
        };
        if entry.trigger != asked || (entry.trigger == trigger && entry.trigger_description == trigger_description) {
            return false;
        }
        entry.trigger = trigger;
        entry.trigger_description = trigger_description;
        true
    });
}

/// A GlobalShortcuts session: its shortcuts live in the [`Registry`], and go with it.
pub struct ShortcutsSession {
    shortcuts: Arc<Shortcuts>,
}

impl SessionState for ShortcutsSession {
    /// Releases the grabs no other session holds.
    fn close(self: Box<Self>, key: &SessionKey) {
        self.shortcuts.session_closed(key);
    }
}

/// The GlobalShortcuts interface at the portal's path.
pub struct GlobalShortcuts {
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
    shortcuts: Arc<Shortcuts>,
}

impl GlobalShortcuts {
    /// The interface of `core`, keeping the assignments in the file its configuration names
    /// (read when first needed; `global-shortcuts.toml` in Skarn's config directory for the
    /// portal).
    pub fn new(core: &Arc<PortalCore>) -> Self {
        let file = core.shortcuts_store().map(Path::to_path_buf);
        let (answers, _) = watch::channel(());
        let shortcuts = Shortcuts {
            core: Arc::downgrade(core),
            media: core.media().clone(),
            available: core.capabilities().shortcuts,
            store: Mutex::new(Store::new(file)),
            registry: Mutex::new(Registry::default()),
            answers,
            dismissals: Dismissals::new(core.dismissal_cooldown()),
        };
        GlobalShortcuts {
            core: Arc::downgrade(core),
            shortcuts: Arc::new(shortcuts),
        }
    }

    /// The core, while the portal runs.
    fn core(&self) -> fdo::Result<Arc<PortalCore>> {
        self.core
            .upgrade()
            .ok_or_else(|| fdo::Error::Failed("the portal is shutting down".into()))
    }
}

#[interface(name = "org.freedesktop.impl.portal.GlobalShortcuts")]
impl GlobalShortcuts {
    /// Opens a session.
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
        self.shortcuts.refresh().await;
        let key: SessionKey = Arc::from(session_handle.as_str());
        if !self.shortcuts.open_session(&key, &app_id) {
            tracing::warn!(session = %key, "a session already exists at this handle");
            return Err(fdo::Error::InvalidArgs(format!("a session already exists at {key}")));
        }
        let session = ShortcutsSession {
            shortcuts: self.shortcuts.clone(),
        };
        if let Err(err) = core.create_session(&session_handle, &app_id, session).await {
            // Released already when the session was refused after it was added.
            self.shortcuts.session_closed(&key);
            return Err(err);
        }
        request.finish().await;
        Ok(Response::Success.reply())
    }

    /// Binds the session's shortcuts, asking the user for those the application asks for the
    /// first time; the results list them with how to press them.
    #[zbus(out_args("response", "results"))]
    async fn bind_shortcuts(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        shortcuts: Vec<(String, Options)>,
        parent_window: String,
        _options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, Some(session_handle.as_str())).await?;
        let key: SessionKey = Arc::from(session_handle.as_str());
        let app_id = self.shortcuts.registry().app_id(&key);
        let Some(app_id) = app_id else {
            tracing::warn!(session = %key, "BindShortcuts on no GlobalShortcuts session");
            request.finish().await;
            return Ok(Response::Other.reply());
        };
        let requested = parse_requested(shortcuts);
        let bound = request
            .run(self.shortcuts.bind(&key, &app_id, requested, &parent_window))
            .await;
        let reply = bound.unwrap_or_else(|| {
            tracing::info!(session = %key, "the BindShortcuts was closed");
            Response::Cancelled.reply()
        });
        request.finish().await;
        Ok(reply)
    }

    /// Lists the session's shortcuts: those it bound, else those its application was assigned.
    #[zbus(out_args("response", "results"))]
    async fn list_shortcuts(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, Some(session_handle.as_str())).await?;
        let reply = match request.run(self.shortcuts.refresh()).await {
            Some(()) => self.shortcuts.list(&Arc::from(session_handle.as_str())),
            None => Response::Cancelled.reply(),
        };
        request.finish().await;
        Ok(reply)
    }

    /// Opens the dialog for the user to change the session's shortcuts, and returns: the
    /// application does not wait for the user. What the user saves reaches the sessions as
    /// `ShortcutsChanged`.
    async fn configure_shortcuts(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        session_handle: OwnedObjectPath,
        parent_window: String,
        _options: Options,
    ) -> fdo::Result<()> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let key: SessionKey = Arc::from(session_handle.as_str());
        let app_id = self.shortcuts.registry().app_id(&key);
        let Some(app_id) = app_id else {
            tracing::warn!(session = %key, "ConfigureShortcuts on no GlobalShortcuts session");
            return Ok(());
        };
        if !self.shortcuts.available {
            tracing::warn!(session = %key, "ConfigureShortcuts: Skarn does not show the shortcuts dialog");
            return Ok(());
        }
        let Some(closed) = core.sessions().token(&key) else {
            return Ok(());
        };
        self.shortcuts.refresh().await;
        let rows = self.shortcuts.configure_rows(&key, &app_id);
        if rows.is_empty() {
            tracing::info!(session = %key, app_id = &*app_id, "ConfigureShortcuts: no shortcuts to configure");
            return Ok(());
        }
        let requester = dismissals::requester(&app_id, &key);
        if self.shortcuts.held_back(&requester, &key, "ConfigureShortcuts") {
            return Ok(());
        }
        tracing::info!(session = %key, app_id = &*app_id, "ConfigureShortcuts: asking the user");
        let req = ShortcutsDialogRequest {
            app_id: app_id.to_string(),
            app_name: String::new(),
            parent_window: options::parent_window(&parent_window).to_owned(),
            mode: DialogMode::Configure,
            rows,
        };
        let shortcuts = self.shortcuts.clone();
        let (dialog, answer) = shortcuts.show_dialog(req);
        // The dialog is up to the user; the session's closing closes it.
        tokio::spawn(async move {
            let outcome = tokio::select! {
                () = closed.cancelled() => return,
                outcome = answer => outcome.map_err(|_| MediaGone),
            };
            dialog.answered();
            shortcuts.dialog_ended(&requester, &outcome);
            match outcome {
                Ok(ShortcutsDialogOutcome::Done(assignments)) => {
                    tracing::info!(session = %key, "ConfigureShortcuts: the user saved");
                    shortcuts.configured(&app_id, assignments).await;
                }
                Ok(ShortcutsDialogOutcome::Cancelled) => {
                    tracing::info!(session = %key, "ConfigureShortcuts: cancelled")
                }
                Ok(ShortcutsDialogOutcome::Unavailable) => {
                    tracing::warn!(session = %key, "ConfigureShortcuts: Skarn cannot show the shortcuts dialog")
                }
                Err(MediaGone) => tracing::warn!(session = %key, "ConfigureShortcuts: {MediaGone}"),
            }
        });
        Ok(())
    }

    /// A shortcut's trigger was pressed; the time is in milliseconds.
    #[zbus(signal)]
    async fn activated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: &HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;

    /// A shortcut's trigger was released, or Skarn stopped delivering it while it was held.
    #[zbus(signal)]
    async fn deactivated(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcut_id: &str,
        timestamp: u64,
        options: &HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;

    /// The shortcuts of a session changed: its whole list.
    #[zbus(signal)]
    async fn shortcuts_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        shortcuts: Vec<(String, Results)>,
    ) -> zbus::Result<()>;

    /// [`VERSION`]; lower-case, as the frontend reads it.
    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// A shortcut event of the media thread (activated, deactivated, a grab taken back): to the
/// sessions it concerns.
pub async fn shortcut_event(core: &PortalCore, event: MediaEvent) {
    match Shortcuts::of(core).await {
        Some(shortcuts) => shortcuts.event(event).await,
        None => tracing::debug!("GlobalShortcuts is not served: dropping {event:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::OwnedValue;

    fn shortcut(id: &str, entries: Vec<(&str, Value<'static>)>) -> (String, Options) {
        let options = entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect();
        (id.to_owned(), options)
    }

    #[test]
    fn requested_shortcuts_are_read_leniently() {
        let requested = parse_requested(vec![
            shortcut(
                "record",
                vec![
                    ("description", Value::from("Start recording")),
                    ("preferred_trigger", Value::from("LOGO+SHIFT+r")),
                ],
            ),
            shortcut("bare", Vec::new()),
            shortcut("typing", vec![("preferred_trigger", Value::from("SHIFT+a"))]),
            shortcut("wrong", vec![("description", Value::from(7u32))]),
            shortcut("", Vec::new()),
            shortcut(&"x".repeat(MAX_ID + 1), Vec::new()),
            shortcut("record", vec![("description", Value::from("Twice"))]),
            shortcut("long", vec![("description", Value::from("é".repeat(MAX_DESCRIPTION)))]),
        ]);
        let ids: Vec<&str> = requested.iter().map(|shortcut| shortcut.id.as_str()).collect();
        assert_eq!(ids, ["record", "bare", "typing", "wrong", "long"]);
        assert_eq!(
            requested[0],
            Requested {
                id: "record".into(),
                description: "Start recording".into(),
                preferred_trigger: Some("Super+Shift+r".into()),
            }
        );
        assert_eq!(requested[1].description, "bare", "the id stands in");
        assert_eq!(requested[1].preferred_trigger, None);
        assert_eq!(requested[2].preferred_trigger, None, "Shift alone is not enough");
        assert_eq!(requested[3].description, "wrong");
        assert_eq!(requested[4].description.len(), MAX_DESCRIPTION, "cut at a character");

        let many = (0..MAX_SHORTCUTS + 5)
            .map(|n| shortcut(&n.to_string(), Vec::new()))
            .collect();
        assert_eq!(parse_requested(many).len(), MAX_SHORTCUTS);
    }

    #[test]
    fn results_list_the_shortcuts() {
        let value = shortcuts_value(vec![Listed {
            id: "record".into(),
            description: "Start recording".into(),
            trigger_description: "Super+Shift+R".into(),
        }]);
        let mut results = Results::new();
        options::insert(&mut results, "shortcuts", value);
        assert_eq!(results["shortcuts"].value_signature(), "a(sa{sv})");
    }

    #[test]
    fn assignments_replace_the_trigger() {
        let mut entry = store::Entry {
            description: "Record".into(),
            trigger: "Ctrl+a".into(),
            trigger_description: "Ctrl+A".into(),
        };
        let assigned = |trigger: &str, description: &str| Assignment {
            id: "record".into(),
            trigger: trigger.into(),
            trigger_description: description.into(),
        };
        assert!(!assign(&mut entry, &assigned("Ctrl+a", "Ctrl+A")));
        assert!(assign(&mut entry, &assigned("Ctrl+b", "Ctrl+B")));
        assert_eq!(
            (entry.trigger.as_str(), entry.trigger_description.as_str()),
            ("Ctrl+b", "Ctrl+B")
        );
        // Unassigned has no description, whatever came with it.
        assert!(assign(&mut entry, &assigned("", "stray")));
        assert_eq!(entry.trigger_description, "");
        assert_eq!(entry.description, "Record");
    }
}
