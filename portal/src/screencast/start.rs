//! Start: ask the user what to share, or find again what they shared before, start the
//! streams, and answer with their PipeWire nodes.
//!
//! The user chooses in Skarn's picker, which the media thread shows (`MediaCommand::Pick`); a
//! development build with `SKARN_PORTAL_AUTOPICK` set shares that output without asking. The
//! answer maps to the response as the frontend documents it for the user's and the system's
//! reasons: the user cancelled is 1; the requesting window went away, no picker to show (a
//! Skarn without one answers `cancelled(unavailable)`), or no answer at all is 2. Then the media
//! thread starts one stream per chosen source (`MediaCommand::StartCasts`) and answers once
//! every one has its node, or with why it could not (2).
//!
//! The picker offers what SelectSources allowed: monitors, with "All monitors" (the workspace)
//! beside them when Skarn's workspace sources work, and windows; several at once when the
//! application asked for several. Every source the user chose becomes one stream, numbered in
//! the order they were chosen (the `id` of the results). The streams show the cursor as the
//! application asked, unless the user turned the picker's switch the other way: off hides it,
//! on shows it, beside the frames for an application that asked for metadata and embedded for
//! any other.
//!
//! Restore data (`restore.rs`) that SelectSources was handed stands for the user's answer when
//! it is this portal's and was issued to the same application. The media thread looks for its
//! sources among the monitors and windows there are now (`MediaCommand::ResolveRestore`, by the
//! rules of `media/restore_match.rs`). When it finds every one, the application asks for no
//! source type it did not ask for then, and it may share as many as there are, Start shares
//! them again without asking: each stream under the id it had, the cursor as the user left the
//! switch. Otherwise the picker opens with what was found selected. Data of another portal, or
//! issued to another application, is ignored, and the picker opens as without.
//!
//! An application that asks for its choice to be remembered (`persist_mode` 1 or 2) gets the
//! picker's Remember switch, on to begin with ([`REMEMBER_DEFAULT`]). Left on, the results carry
//! the mode it asked for and restore data describing the streams as they are now; turned off,
//! `persist_mode` 0, said explicitly, since the frontend reads a missing key as the mode that was
//! asked for (D27). A restore without the picker is remembered again, with new data: the
//! frontend forgot the old when it handed it over.
//!
//! The Start runs inside its request ([`RequestGuard::run`]): closing the request, or its
//! session, drops it wherever it waits, and what it asked for goes too: an open picker is
//! closed, streams that were starting are stopped.
//!
//! The picker is system-modal, and Skarn shows the next one as soon as one ends: an application
//! that answers every dismissal with another Start would leave the user nothing but VT switching
//! and the exit binding. So once the user dismissed an application's picker, its Starts that
//! would ask are cancelled (response 1) without asking for a while ([`Dismissals`]):
//! [`DISMISSAL_COOLDOWN`] at first, twice that for each dismissal that follows soon, up to
//! [`MAX_DISMISSAL_COOLDOWN`], time enough to close the application. Sharing something through
//! the picker forgets its dismissals, and a restore that needs no picker is not held back.
//!
//! [`RequestGuard::run`]: crate::dbus::request::RequestGuard::run

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::oneshot;

use super::restore::{self, CursorChoice, RestoreV1, RestoredSource};
use super::session::SelectOpts;
use crate::dbus::options::{self, Response, Results};
use crate::dbus::session::application_of;
use crate::media::api::{
    Capabilities, CastError, CastRequest, CursorMode, MediaCommand, MediaGone, MediaHandle, OpId, PersistMode,
    PickOutcome, PickRequest, PickerCancel, PickerTypes, SessionKey, SourceRef, SourceTypes, StreamInfo,
};

/// Where the picker's Remember switch starts (D27, as the user answered Q2): on, since the
/// switch shows only when the application asked for the choice to be remembered.
pub const REMEMBER_DEFAULT: bool = true;

/// How long an application's Starts are cancelled without asking after its user dismissed its
/// picker, the first time: long enough to close the application, short enough that a user who
/// changed their mind is hardly held up.
pub const DISMISSAL_COOLDOWN: Duration = Duration::from_secs(3);

/// The longest the cooldown grows when the dismissals go on.
pub const MAX_DISMISSAL_COOLDOWN: Duration = Duration::from_secs(60);

/// A dismissal this soon after the previous cooldown ended is a repeat, and doubles the
/// cooldown; a later one starts again from the first.
const REPEAT_WINDOW: Duration = Duration::from_secs(60);

/// The numbers of the pickers, which close them again.
static NEXT_PICKER: AtomicU64 = AtomicU64::new(1);

/// The applications whose user dismissed their picker lately, by [`requester`]; their Starts
/// that would ask are cancelled until their cooldown ends (see the module documentation).
#[derive(Debug)]
pub struct Dismissals {
    /// The first cooldown; zero never refuses.
    first: Duration,
    recent: Mutex<HashMap<String, Dismissal>>,
}

/// An application's last dismissal.
#[derive(Clone, Copy, Debug)]
struct Dismissal {
    /// When its Starts may ask again.
    until: Instant,
    /// How long the cooldown is, which the next repeat doubles.
    cooldown: Duration,
    /// A cancelled Start said so at info level already: an application that keeps asking would
    /// flood the log.
    told: bool,
}

/// A Start that is not to ask: how much longer the cooldown lasts, and whether it is the first
/// refused since the dismissal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Refusal {
    left: Duration,
    first: bool,
}

impl Dismissals {
    /// No dismissals yet; the first one refuses for `first`.
    pub fn new(first: Duration) -> Self {
        Dismissals {
            first,
            recent: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Dismissal>> {
        // Nothing panics while it is held; should it, the map is still whole.
        self.recent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a Start of `requester` is refused at `now`, its cooldown not over.
    fn refused(&self, requester: &str, now: Instant) -> Option<Refusal> {
        let mut recent = self.lock();
        let dismissal = recent.get_mut(requester).filter(|dismissal| now < dismissal.until)?;
        let first = !dismissal.told;
        dismissal.told = true;
        Some(Refusal {
            left: dismissal.until - now,
            first,
        })
    }

    /// The user dismissed a picker of `requester` at `now`: its cooldown starts, twice the last
    /// one when that ended less than [`REPEAT_WINDOW`] ago. Dismissals too old to matter go.
    fn dismissed(&self, requester: &str, now: Instant) {
        if self.first.is_zero() {
            return;
        }
        let mut recent = self.lock();
        recent.retain(|_, dismissal| now < dismissal.until + REPEAT_WINDOW);
        let cooldown = match recent.get(requester) {
            Some(last) => (last.cooldown * 2).min(MAX_DISMISSAL_COOLDOWN.max(self.first)),
            None => self.first,
        };
        let dismissal = Dismissal {
            until: now + cooldown,
            cooldown,
            told: false,
        };
        recent.insert(requester.to_owned(), dismissal);
    }

    /// The user shared through a picker of `requester`: its next dismissal is a first again.
    fn shared(&self, requester: &str) {
        self.lock().remove(requester);
    }
}

/// Whose dismissals count together: an application by its id, which a sandboxed one cannot
/// change; a host application, which has none, by its connection to the bus, as the path of its
/// `session` names it, so that dismissing one host application's picker holds back no other.
/// A host application could reconnect and be asked at once, but it is not confined anyway.
fn requester(app_id: &str, session: &str) -> String {
    if !app_id.is_empty() {
        return app_id.to_owned();
    }
    application_of(session).map_or_else(String::new, |name| name.to_string())
}

/// Sends `undo` to the media thread if dropped before it is disarmed: what a Start asked for
/// goes when the Start is dropped before the answer came.
struct Undo<'a> {
    media: &'a MediaHandle,
    undo: Option<MediaCommand>,
}

impl<'a> Undo<'a> {
    fn new(media: &'a MediaHandle, undo: MediaCommand) -> Self {
        Undo {
            media,
            undo: Some(undo),
        }
    }

    /// The answer came: nothing to undo.
    fn disarm(mut self) {
        self.undo = None;
    }
}

impl Drop for Undo<'_> {
    fn drop(&mut self) {
        if let Some(undo) = self.undo.take() {
            tracing::debug!("the Start was dropped: {undo:?}");
            // The media thread is gone when it cannot be told; it took everything with it.
            let _ = self.media.send(undo);
        }
    }
}

/// What is shared, as the picker or restore data has it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Choice {
    /// The streams to start, in order.
    casts: Vec<CastRequest>,
    cursor: CursorChoice,
    /// The Remember switch; a restore is remembered again.
    remember: bool,
}

/// Whether and how the choice is remembered, which the results say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Persist {
    /// The application did not ask: the results say nothing.
    NotAsked,
    /// The user turned Remember off: `persist_mode` 0.
    Declined,
    /// Remembered for `mode`: restore data describing the streams, issued to `app_id`, which
    /// asked for `types`, with the cursor switch as `cursor` has it.
    Remember {
        mode: PersistMode,
        app_id: String,
        types: SourceTypes,
        cursor: CursorChoice,
    },
}

/// A started screencast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub streams: Vec<StreamInfo>,
    pub persist: Persist,
}

/// Starts the session `session` of `app_id`, whose SelectSources chose `select`: restores it, or
/// asks the user above `parent_window` among what the compositor's `capabilities` offer, unless
/// the user just dismissed a picker of the application (`dismissals`). A parent window too long
/// to be one is left out ([`options::parent_window`]). Returns the streams and how they are
/// remembered, or the response the Start fails with.
pub(super) async fn start(
    media: &MediaHandle,
    capabilities: &Capabilities,
    dismissals: &Dismissals,
    session: &SessionKey,
    app_id: &str,
    parent_window: &str,
    select: &SelectOpts,
) -> Result<Started, Response> {
    let types = PickerTypes::for_request(select.types, capabilities.workspace_source);
    let mut restored = None;
    let mut preselect = Vec::new();
    if let Some(restore) = restorable(select, app_id) {
        let found = match resolve(media, &restore, select.types).await {
            Ok(found) => found,
            Err(MediaGone) => {
                tracing::warn!(%session, "cannot restore the screencast: {MediaGone}");
                return Err(Response::Other);
            }
        };
        match restored_choice(&restore, select, found) {
            Ok(choice) => {
                tracing::info!(%session, app_id, "restoring the screencast without asking");
                restored = Some(choice);
            }
            Err(found) => preselect = found,
        }
    }
    let choice = match restored {
        Some(choice) => choice,
        None => {
            let requester = requester(app_id, session);
            if let Some(Refusal { left, first }) = dismissals.refused(&requester, Instant::now()) {
                if first {
                    tracing::info!(
                        %session,
                        app_id,
                        "the user dismissed this application's picker a moment ago: cancelling without asking \
                         for {left:.1?}"
                    );
                } else {
                    tracing::debug!(%session, app_id, "cancelling without asking for {left:.1?}");
                }
                return Err(Response::Cancelled);
            }
            let asked = ask(media, session, app_id, parent_window, select, types, preselect).await;
            // Cancelled is the user's dismissal; the other failures are no answer of theirs.
            match &asked {
                Ok(_) => dismissals.shared(&requester),
                Err(Response::Cancelled) => dismissals.dismissed(&requester, Instant::now()),
                Err(_) => {}
            }
            asked?
        }
    };
    let cursor = effective_cursor(select.cursor_mode, choice.cursor.visible_for(select.cursor_mode));
    let streams = match start_casts(media, session, choice.casts, cursor).await {
        Ok(Ok(streams)) => streams,
        Ok(Err(err)) => {
            tracing::warn!(%session, "cannot start the screencast: {err}");
            return Err(Response::Other);
        }
        Err(MediaGone) => {
            tracing::warn!(%session, "the screencast did not start: {MediaGone}");
            return Err(Response::Other);
        }
    };
    let persist = match (select.persist_mode, choice.remember) {
        (PersistMode::None, _) => Persist::NotAsked,
        (_, false) => {
            tracing::info!(%session, "the user chose not to remember the choice");
            Persist::Declined
        }
        (mode, true) => Persist::Remember {
            mode,
            app_id: app_id.to_owned(),
            types: select.types,
            cursor: choice.cursor,
        },
    };
    Ok(Started { streams, persist })
}

/// The restore data of `select` that may stand for the answer of the user of `app_id`: this
/// portal's, readable, and issued to that application.
fn restorable(select: &SelectOpts, app_id: &str) -> Option<RestoreV1> {
    let restore = restore::decode(select.restore_data.as_ref()?)?;
    if restore.app_id != app_id {
        tracing::warn!(app_id, "ignoring restore data issued to another application");
        return None;
    }
    Some(restore)
}

/// Asks the media thread for the live sources `restore` describes, of the `types` the
/// application may share.
async fn resolve(
    media: &MediaHandle,
    restore: &RestoreV1,
    types: SourceTypes,
) -> Result<Vec<Option<SourceRef>>, MediaGone> {
    let sources = restore.sources.iter().map(|saved| saved.source.clone()).collect();
    media
        .ask(|reply| MediaCommand::ResolveRestore { sources, types, reply })
        .await
}

/// What `restore` stands for, now that the media thread `found` its sources for the application
/// that chose `select`: the choice, when every source was found and the application asks for
/// nothing it did not ask for then; else, as the error, the sources that were found, for the
/// picker to preselect.
fn restored_choice(
    restore: &RestoreV1,
    select: &SelectOpts,
    found: Vec<Option<SourceRef>>,
) -> Result<Choice, Vec<SourceRef>> {
    let missing = found.len() != restore.sources.len() || found.iter().any(Option::is_none);
    let new_types = !restore.types.contains(select.types);
    let too_many = !select.multiple && found.len() > 1;
    if missing || new_types || too_many {
        let why = if missing {
            "not every source is there"
        } else if new_types {
            "the application asks for more source types"
        } else {
            "the application asks for one source"
        };
        let found: Vec<SourceRef> = found.into_iter().flatten().collect();
        tracing::info!(
            "asking in spite of the restore data ({why}), with {} sources preselected",
            found.len()
        );
        return Err(found);
    }
    let casts = restore
        .sources
        .iter()
        .zip(found.into_iter().flatten())
        .map(|(RestoredSource { id, .. }, source)| CastRequest {
            source,
            stream_id: id.clone(),
            // The media thread asks Skarn for a window's.
            logical_size: None,
        })
        .collect();
    Ok(Choice {
        casts,
        cursor: restore.cursor,
        remember: true,
    })
}

/// Asks the user with Skarn's picker what to share of `types`, with `preselect` selected. Fails
/// with [`Response::Cancelled`] only when the user dismissed the picker.
async fn ask(
    media: &MediaHandle,
    session: &SessionKey,
    app_id: &str,
    parent_window: &str,
    select: &SelectOpts,
    types: PickerTypes,
    preselect: Vec<SourceRef>,
) -> Result<Choice, Response> {
    let request = PickRequest {
        app_id: app_id.to_owned(),
        app_name: String::new(),
        parent_window: options::parent_window(parent_window).to_owned(),
        types,
        multiple: select.multiple,
        persist_mode: select.persist_mode,
        cursor_default_visible: CursorChoice::starts_visible(select.cursor_mode),
        remember_default: REMEMBER_DEFAULT,
        preselect,
    };
    let (sources, cursor_visible, remember) = match pick(media, request).await {
        Ok(PickOutcome::Selected {
            sources,
            cursor_visible,
            remember,
        }) => (sources, cursor_visible, remember),
        Ok(PickOutcome::Cancelled {
            reason: PickerCancel::Dismissed,
        }) => {
            tracing::info!(%session, "the user cancelled the screencast");
            return Err(Response::Cancelled);
        }
        Ok(PickOutcome::Cancelled {
            reason: PickerCancel::ParentClosed,
        }) => {
            tracing::info!(%session, "the requesting window went away while the picker was up");
            return Err(Response::Other);
        }
        Ok(PickOutcome::Unavailable) => {
            tracing::warn!(%session, "Skarn cannot show a screencast picker");
            return Err(Response::Other);
        }
        Err(MediaGone) => {
            tracing::warn!(%session, "no answer from the picker: {MediaGone}");
            return Err(Response::Other);
        }
    };
    let sources = offered(sources, types, select.multiple);
    if sources.is_empty() {
        tracing::warn!(%session, "the picker chose nothing the application may share");
        return Err(Response::Other);
    }
    let casts = sources
        .into_iter()
        .enumerate()
        .map(|(index, (source, logical_size))| CastRequest {
            source,
            stream_id: index.to_string(),
            logical_size,
        })
        .collect();
    Ok(Choice {
        casts,
        cursor: CursorChoice {
            visible: cursor_visible,
            asked: select.cursor_mode,
        },
        remember,
    })
}

/// Shows a picker for `request` and waits for its answer. Dropped before, it closes the picker.
async fn pick(media: &MediaHandle, request: PickRequest) -> Result<PickOutcome, MediaGone> {
    let id: OpId = NEXT_PICKER.fetch_add(1, Ordering::Relaxed);
    let (reply, answer) = oneshot::channel();
    media.send(MediaCommand::Pick {
        id,
        req: request,
        reply,
    })?;
    let undo = Undo::new(media, MediaCommand::CancelPick { id });
    let outcome = answer.await.map_err(|_| MediaGone);
    undo.disarm();
    outcome
}

/// Starts `casts` for `session` and waits for their nodes. Dropped before, it stops them.
async fn start_casts(
    media: &MediaHandle,
    session: &SessionKey,
    casts: Vec<CastRequest>,
    cursor: CursorMode,
) -> Result<Result<Vec<StreamInfo>, CastError>, MediaGone> {
    let (reply, answer) = oneshot::channel();
    media.send(MediaCommand::StartCasts {
        session: session.clone(),
        casts,
        cursor,
        reply,
    })?;
    let undo = Undo::new(
        media,
        MediaCommand::StopCasts {
            session: session.clone(),
        },
    );
    let streams = answer.await.map_err(|_| MediaGone);
    undo.disarm();
    streams
}

/// What of the picker's answer `sources` is shared: the sources of the `types` it offered, and
/// only the first unless `multiple`. Skarn's picker keeps to both; should it not, a source goes
/// no further than the log rather than to an application that did not ask for it.
fn offered(
    sources: Vec<(SourceRef, Option<(i32, i32)>)>,
    types: PickerTypes,
    multiple: bool,
) -> Vec<(SourceRef, Option<(i32, i32)>)> {
    let mut offered: Vec<_> = sources
        .into_iter()
        .filter(|(source, _)| {
            let kind = match source {
                SourceRef::Output { .. } => PickerTypes::MONITOR,
                SourceRef::Toplevel { .. } => PickerTypes::WINDOW,
                SourceRef::Workspace => PickerTypes::WORKSPACE,
            };
            let allowed = types.contains(kind);
            if !allowed {
                tracing::warn!("the picker chose {source:?}, which it did not offer; leaving it out");
            }
            allowed
        })
        .collect();
    if !multiple && offered.len() > 1 {
        tracing::warn!(
            "the picker chose {} sources where one was asked for; sharing the first",
            offered.len()
        );
        offered.truncate(1);
    }
    offered
}

/// The cursor mode of the streams: what the application asked for (`requested`), after the
/// picker's Show cursor switch (`visible`, which starts on unless the application asked for
/// Hidden): off hides the cursor, on shows it the way the application asked, or embedded when
/// it had asked for it hidden.
pub fn effective_cursor(requested: CursorMode, visible: bool) -> CursorMode {
    match (visible, requested) {
        (false, _) => CursorMode::Hidden,
        (true, CursorMode::Metadata) => CursorMode::Metadata,
        (true, _) => CursorMode::Embedded,
    }
}

/// The Start results: `streams`, each as its node and its properties, and, when the application
/// asked for its choice to be remembered, `persist_mode` with the restore data of the streams,
/// or 0 when the user said no.
pub fn results(streams: &[StreamInfo], persist: &Persist) -> Results {
    let listed: Vec<(u32, Results)> = streams
        .iter()
        .map(|stream| (stream.node_id, stream_properties(stream)))
        .collect();
    let mut results = Results::new();
    options::insert(&mut results, "streams", listed);
    match persist {
        Persist::NotAsked => {}
        Persist::Declined => options::insert(&mut results, "persist_mode", PersistMode::None as u32),
        Persist::Remember {
            mode,
            app_id,
            types,
            cursor,
        } => {
            let restore = RestoreV1 {
                app_id: app_id.clone(),
                types: *types,
                cursor: *cursor,
                sources: streams
                    .iter()
                    .map(|stream| RestoredSource {
                        id: stream.stream_id.clone(),
                        source: stream.persisted.clone(),
                    })
                    .collect(),
                issued: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            };
            match restore::encode(&restore) {
                Some(data) => {
                    options::insert(&mut results, "persist_mode", *mode as u32);
                    options::insert(&mut results, "restore_data", data);
                }
                None => {
                    tracing::warn!(
                        "{} streams are more than restore data holds: the choice is not remembered",
                        streams.len()
                    );
                    options::insert(&mut results, "persist_mode", PersistMode::None as u32);
                }
            }
        }
    }
    results
}

/// The properties of one stream in the Start results.
fn stream_properties(stream: &StreamInfo) -> Results {
    let mut properties = Results::new();
    options::insert(&mut properties, "id", stream.stream_id.as_str());
    options::insert(&mut properties, "source_type", stream.source_type.bits());
    // "Only available for monitor streams."
    if let Some(position) = stream.position {
        options::insert(&mut properties, "position", position);
    }
    options::insert(&mut properties, "size", stream.size);
    options::insert(&mut properties, "mapping_id", stream.mapping_id.as_str());
    if let Some(serial) = stream.serial {
        options::insert(&mut properties, "pipewire-serial", serial);
    }
    properties
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::options::Options;
    use crate::media::api::PersistedSource;
    use crate::screencast::restore::MAX_SOURCES;
    use crate::screencast::session::RestoreData;
    use std::collections::HashMap;
    use zbus::zvariant::{OwnedValue, Value};

    const SECOND: Duration = Duration::from_secs(1);

    /// A dismissal refuses the application's pickers for the first cooldown, and no other
    /// application's; the first Start refused says so, the next ones do not.
    #[test]
    fn a_dismissal_holds_back_the_applications_pickers_for_a_while() {
        let dismissals = Dismissals::new(3 * SECOND);
        let start = Instant::now();
        assert_eq!(dismissals.refused(APP, start), None);
        dismissals.dismissed(APP, start);
        assert_eq!(
            dismissals.refused(APP, start + SECOND),
            Some(Refusal {
                left: 2 * SECOND,
                first: true
            })
        );
        assert_eq!(
            dismissals.refused(APP, start + 2 * SECOND),
            Some(Refusal {
                left: SECOND,
                first: false
            })
        );
        assert_eq!(dismissals.refused(APP, start + 3 * SECOND), None);
        assert_eq!(dismissals.refused("org.example.Other", start + SECOND), None);
    }

    /// Each dismissal soon after the last cooldown doubles it, up to the most; after a quiet
    /// [`REPEAT_WINDOW`] the first cooldown applies again.
    #[test]
    fn dismissals_that_go_on_hold_back_longer() {
        let dismissals = Dismissals::new(3 * SECOND);
        let mut now = Instant::now();
        let mut cooldowns = Vec::new();
        for _ in 0..8 {
            dismissals.dismissed(APP, now);
            let left = dismissals.refused(APP, now).unwrap().left;
            cooldowns.push(left.as_secs());
            // The picker comes back when the cooldown ends, and the user takes a while.
            now += left + 10 * SECOND;
        }
        assert_eq!(cooldowns, [3, 6, 12, 24, 48, 60, 60, 60]);
        // Dismissed at the very end of the window: still a repeat.
        now += REPEAT_WINDOW - 10 * SECOND - Duration::from_millis(1);
        dismissals.dismissed(APP, now);
        assert_eq!(dismissals.refused(APP, now).unwrap().left, MAX_DISMISSAL_COOLDOWN);
        now += MAX_DISMISSAL_COOLDOWN + REPEAT_WINDOW;
        dismissals.dismissed(APP, now);
        assert_eq!(dismissals.refused(APP, now).unwrap().left, 3 * SECOND);
    }

    /// Sharing through the picker forgets the application's dismissals: the next is a first.
    #[test]
    fn a_share_forgets_the_dismissals() {
        let dismissals = Dismissals::new(3 * SECOND);
        let start = Instant::now();
        dismissals.dismissed(APP, start);
        dismissals.dismissed(APP, start + 4 * SECOND);
        assert_eq!(dismissals.refused(APP, start + 4 * SECOND).unwrap().left, 6 * SECOND);
        dismissals.shared(APP);
        assert_eq!(dismissals.refused(APP, start + 5 * SECOND), None);
        dismissals.dismissed(APP, start + 11 * SECOND);
        assert_eq!(dismissals.refused(APP, start + 11 * SECOND).unwrap().left, 3 * SECOND);
    }

    /// Without a cooldown nothing is held back; and dismissals too old to double the next are
    /// not kept.
    #[test]
    fn dismissals_are_kept_only_while_they_matter() {
        let never = Dismissals::new(Duration::ZERO);
        let start = Instant::now();
        never.dismissed(APP, start);
        assert_eq!(never.refused(APP, start), None);
        assert!(never.lock().is_empty());

        let dismissals = Dismissals::new(3 * SECOND);
        dismissals.dismissed(APP, start);
        dismissals.dismissed("org.example.Other", start + 3 * SECOND + REPEAT_WINDOW);
        assert_eq!(dismissals.lock().keys().collect::<Vec<_>>(), ["org.example.Other"]);
    }

    /// Applications are told apart by their ids, host applications by their connections.
    #[test]
    fn dismissals_count_per_application() {
        let session = |sender: &str| format!("/org/freedesktop/portal/desktop/session/{sender}/t1");
        assert_eq!(requester(APP, &session("1_42")), APP);
        // Whatever connection a sandboxed one comes back on.
        assert_eq!(requester(APP, &session("1_43")), APP);
        assert_eq!(requester("", &session("1_42")), ":1.42");
        assert_eq!(requester("", &session("1_43")), ":1.43");
        assert_eq!(requester("", "/elsewhere"), "");
    }

    #[test]
    fn the_picker_switch_decides_on_the_cursor() {
        for requested in [CursorMode::Hidden, CursorMode::Embedded, CursorMode::Metadata] {
            assert_eq!(effective_cursor(requested, false), CursorMode::Hidden);
        }
        assert_eq!(effective_cursor(CursorMode::Hidden, true), CursorMode::Embedded);
        assert_eq!(effective_cursor(CursorMode::Embedded, true), CursorMode::Embedded);
        assert_eq!(effective_cursor(CursorMode::Metadata, true), CursorMode::Metadata);
    }

    fn monitor() -> StreamInfo {
        StreamInfo {
            cast: 3,
            node_id: 42,
            serial: Some(1234),
            source_type: SourceTypes::MONITOR,
            position: Some((1920, 0)),
            size: (2560, 1440),
            mapping_id: "DP-1".into(),
            stream_id: "0".into(),
            persisted: PersistedSource::Output {
                connector: "DP-1".into(),
                make: "DEL".into(),
                model: "DELL U2723QE".into(),
                serial: "7XK2F83".into(),
                unique: true,
            },
        }
    }

    fn window() -> StreamInfo {
        StreamInfo {
            node_id: 43,
            serial: None,
            source_type: SourceTypes::WINDOW,
            position: None,
            size: (800, 600),
            mapping_id: "window:f3a9".into(),
            stream_id: "1".into(),
            persisted: PersistedSource::Window {
                app_id: "org.gnome.Nautilus".into(),
                title: "Home".into(),
                identifier: "f3a9".into(),
            },
            ..monitor()
        }
    }

    #[test]
    fn results_list_the_streams_as_the_frontend_reads_them() {
        let results = results(&[monitor(), window()], &Persist::NotAsked);
        assert_eq!(results.len(), 1, "no persist_mode for an application that did not ask");
        assert_eq!(results["streams"].value_signature(), "a(ua{sv})");
        let streams =
            <Vec<(u32, HashMap<String, OwnedValue>)>>::try_from(results["streams"].try_clone().unwrap()).unwrap();
        let [(node, properties), (window_node, window)] = &streams[..] else {
            panic!("two streams expected: {streams:?}");
        };
        assert_eq!((*node, *window_node), (42, 43));
        let value =
            |properties: &HashMap<String, OwnedValue>, key: &str| Value::from(properties[key].try_clone().unwrap());
        assert_eq!(value(properties, "id"), Value::from("0"));
        assert_eq!(value(properties, "source_type"), Value::from(1u32));
        assert_eq!(value(properties, "position"), Value::from((1920, 0)));
        assert_eq!(value(properties, "size"), Value::from((2560, 1440)));
        assert_eq!(value(properties, "mapping_id"), Value::from("DP-1"));
        assert_eq!(value(properties, "pipewire-serial"), Value::from(1234u64));
        assert_eq!(value(window, "source_type"), Value::from(2u32));
        assert!(!window.contains_key("position"), "only monitors have a position");
        assert!(!window.contains_key("pipewire-serial"));
    }

    /// The restore data of `results`, as SelectSources is handed it back.
    fn handed_back(results: &Results) -> RestoreV1 {
        let value = results["restore_data"].try_clone().unwrap();
        let options: Options = HashMap::from([("restore_data".to_owned(), value)]);
        let select = SelectOpts::parse(&options, &Capabilities::default());
        restore::decode(select.restore_data.as_ref().unwrap()).unwrap()
    }

    fn remember(mode: PersistMode) -> Persist {
        Persist::Remember {
            mode,
            app_id: "com.obsproject.Studio".into(),
            types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor: CursorChoice {
                visible: false,
                asked: CursorMode::Embedded,
            },
        }
    }

    #[test]
    fn a_remembered_choice_gives_the_mode_and_restore_data_of_the_streams() {
        for mode in [PersistMode::Transient, PersistMode::Persistent] {
            let results = results(&[monitor(), window()], &remember(mode));
            assert_eq!(u32::try_from(&results["persist_mode"]), Ok(mode as u32));
            assert_eq!(results["restore_data"].value_signature(), "(suv)");
            let restore = handed_back(&results);
            assert_eq!(restore.app_id, "com.obsproject.Studio");
            assert_eq!(restore.types, SourceTypes::MONITOR | SourceTypes::WINDOW);
            assert_eq!(
                restore.cursor,
                CursorChoice {
                    visible: false,
                    asked: CursorMode::Embedded
                }
            );
            let sources: Vec<(&str, &PersistedSource)> = restore
                .sources
                .iter()
                .map(|saved| (saved.id.as_str(), &saved.source))
                .collect();
            assert_eq!(sources, [("0", &monitor().persisted), ("1", &window().persisted)]);
            assert!(restore.issued > 1_700_000_000, "seconds since the epoch");
        }
    }

    #[test]
    fn a_declined_choice_is_persist_mode_0_without_restore_data() {
        let declined = results(&[monitor()], &Persist::Declined);
        assert_eq!(u32::try_from(&declined["persist_mode"]), Ok(0));
        assert!(!declined.contains_key("restore_data"));
        // As when there are more streams than restore data holds.
        let many: Vec<StreamInfo> = (0..=MAX_SOURCES)
            .map(|index| StreamInfo {
                stream_id: index.to_string(),
                ..monitor()
            })
            .collect();
        let too_many = results(&many, &remember(PersistMode::Persistent));
        assert_eq!(u32::try_from(&too_many["persist_mode"]), Ok(0));
        assert!(!too_many.contains_key("restore_data"));
    }

    #[test]
    fn only_what_the_picker_offered_is_shared() {
        let window = (
            SourceRef::Toplevel {
                identifier: "f3a9".into(),
            },
            Some((800, 600)),
        );
        let monitor = (SourceRef::Output { name: "DP-1".into() }, None);
        let workspace = (SourceRef::Workspace, None);
        let chosen = vec![window.clone(), monitor.clone(), workspace.clone()];
        assert_eq!(offered(chosen.clone(), PickerTypes::all(), true), chosen);
        // Without Skarn's workspace sources the picker was not offered the workspace.
        let without_workspace = PickerTypes::MONITOR | PickerTypes::WINDOW;
        assert_eq!(
            offered(chosen.clone(), without_workspace, true),
            [window.clone(), monitor.clone()]
        );
        assert_eq!(
            offered(chosen.clone(), PickerTypes::WINDOW, true),
            std::slice::from_ref(&window)
        );
        // One source was asked for: the first the user chose.
        assert_eq!(offered(chosen.clone(), PickerTypes::all(), false), [window]);
        assert_eq!(offered(chosen, PickerTypes::MONITOR, false), [monitor]);
        assert_eq!(offered(vec![workspace], PickerTypes::MONITOR, true), []);
    }

    const APP: &str = "com.obsproject.Studio";

    /// What SelectSources chose: `types`, several sources or one, the cursor embedded, to be
    /// remembered, with `restore` as the restore data.
    fn select(types: SourceTypes, multiple: bool, restore: Option<&RestoreV1>) -> SelectOpts {
        let restore_data = restore.map(|restore| {
            let (vendor, version, data) =
                <(String, u32, OwnedValue)>::try_from(restore::encode(restore).unwrap()).unwrap();
            RestoreData { vendor, version, data }
        });
        SelectOpts {
            types,
            multiple,
            cursor_mode: CursorMode::Embedded,
            persist_mode: PersistMode::Persistent,
            restore_data,
        }
    }

    /// Restore data of [`APP`] for a monitor and a window, issued for monitors and windows.
    fn two_sources() -> RestoreV1 {
        RestoreV1 {
            app_id: APP.into(),
            types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor: CursorChoice {
                visible: true,
                asked: CursorMode::Embedded,
            },
            sources: [monitor(), window()]
                .into_iter()
                .map(|stream| RestoredSource {
                    id: stream.stream_id,
                    source: stream.persisted,
                })
                .collect(),
            issued: 0,
        }
    }

    fn monitor_found() -> SourceRef {
        SourceRef::Output { name: "DP-2".into() }
    }

    fn window_found() -> SourceRef {
        SourceRef::Toplevel {
            identifier: "b7c1".into(),
        }
    }

    #[test]
    fn restore_data_of_this_application_is_restored() {
        let restore = two_sources();
        let both = SourceTypes::MONITOR | SourceTypes::WINDOW;
        let select = select(both, true, Some(&restore));
        assert_eq!(restorable(&select, APP), Some(restore.clone()));
        // Data of another application is not: the picker opens as without.
        assert_eq!(restorable(&select, "org.example.Other"), None);
        let foreign = SelectOpts {
            restore_data: Some(RestoreData {
                vendor: "GNOME".into(),
                ..select.restore_data.unwrap()
            }),
            ..self::select(both, true, None)
        };
        assert_eq!(restorable(&foreign, APP), None);
    }

    #[test]
    fn a_restore_that_finds_everything_is_the_choice() {
        let restore = two_sources();
        let both = SourceTypes::MONITOR | SourceTypes::WINDOW;
        let choice = restored_choice(
            &restore,
            &select(both, true, None),
            vec![Some(monitor_found()), Some(window_found())],
        )
        .unwrap();
        assert_eq!(
            choice,
            Choice {
                casts: vec![
                    CastRequest {
                        source: monitor_found(),
                        stream_id: "0".into(),
                        logical_size: None,
                    },
                    CastRequest {
                        source: window_found(),
                        stream_id: "1".into(),
                        logical_size: None,
                    },
                ],
                cursor: restore.cursor,
                remember: true,
            }
        );
        // Fewer types than the data was issued for are fine.
        let mut monitor_only = restore.clone();
        monitor_only.sources.truncate(1);
        assert!(
            restored_choice(
                &monitor_only,
                &select(SourceTypes::MONITOR, false, None),
                vec![Some(monitor_found())]
            )
            .is_ok()
        );
    }

    #[test]
    fn a_restore_that_does_not_do_preselects_what_it_found() {
        let restore = two_sources();
        let both = SourceTypes::MONITOR | SourceTypes::WINDOW;
        // The window is gone.
        assert_eq!(
            restored_choice(&restore, &select(both, true, None), vec![Some(monitor_found()), None]),
            Err(vec![monitor_found()])
        );
        // One source is asked for now.
        assert_eq!(
            restored_choice(
                &restore,
                &select(both, false, None),
                vec![Some(monitor_found()), Some(window_found())]
            ),
            Err(vec![monitor_found(), window_found()])
        );
        // The application asks for windows too, where it asked for monitors only.
        let mut monitors = restore.clone();
        monitors.types = SourceTypes::MONITOR;
        monitors.sources.truncate(1);
        assert_eq!(
            restored_choice(&monitors, &select(both, true, None), vec![Some(monitor_found())]),
            Err(vec![monitor_found()])
        );
        // An answer that does not fit the data is no answer.
        assert_eq!(
            restored_choice(&restore, &select(both, true, None), vec![Some(monitor_found())]),
            Err(vec![monitor_found()])
        );
    }
}
