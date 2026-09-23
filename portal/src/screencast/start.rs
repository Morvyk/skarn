//! Start: ask the user what to share, start the streams, and answer with their PipeWire nodes.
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
//! on embeds it. The choice is not remembered yet.
//!
//! The Start runs inside its request ([`RequestGuard::run`]): closing the request, or its
//! session, drops it wherever it waits, and what it asked for goes too: an open picker is
//! closed, streams that were starting are stopped.
//!
//! [`RequestGuard::run`]: crate::dbus::request::RequestGuard::run

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::oneshot;

use super::session::SelectOpts;
use crate::dbus::options::{self, Response, Results};
use crate::media::api::{
    Capabilities, CastError, CastRequest, CursorMode, MediaCommand, MediaGone, MediaHandle, OpId, PersistMode,
    PickOutcome, PickRequest, PickerCancel, PickerTypes, SessionKey, SourceRef, StreamInfo,
};

/// The numbers of the pickers, which close them again.
static NEXT_PICKER: AtomicU64 = AtomicU64::new(1);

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

/// Starts the session `session` of `app_id`, whose SelectSources chose `select`, asking the
/// user above `parent_window` among what the compositor's `capabilities` offer. A parent window
/// too long to be one is left out ([`options::parent_window`]). Returns the streams, or the
/// response the Start fails with.
pub(super) async fn start(
    media: &MediaHandle,
    capabilities: &Capabilities,
    session: &SessionKey,
    app_id: &str,
    parent_window: &str,
    select: &SelectOpts,
) -> Result<Vec<StreamInfo>, Response> {
    let types = PickerTypes::for_request(select.types, capabilities.workspace_source);
    let request = PickRequest {
        app_id: app_id.to_owned(),
        app_name: String::new(),
        parent_window: options::parent_window(parent_window).to_owned(),
        types,
        multiple: select.multiple,
        persist_mode: PersistMode::None,
        cursor_default_visible: select.cursor_mode != CursorMode::Hidden,
        remember_default: false,
        preselect: Vec::new(),
    };
    let (sources, cursor_visible) = match pick(media, request).await {
        Ok(PickOutcome::Selected {
            sources,
            cursor_visible,
            remember: _,
        }) => (sources, cursor_visible),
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
    let cursor = effective_cursor(select.cursor_mode, cursor_visible);
    match start_casts(media, session, casts, cursor).await {
        Ok(Ok(streams)) => Ok(streams),
        Ok(Err(err)) => {
            tracing::warn!(%session, "cannot start the screencast: {err}");
            Err(Response::Other)
        }
        Err(MediaGone) => {
            tracing::warn!(%session, "the screencast did not start: {MediaGone}");
            Err(Response::Other)
        }
    }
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

/// The Start results: `streams`, each as its node and its properties. An application that
/// asked for its choice to be remembered hears `persist_mode` 0: the portal does not remember
/// choices yet, and without the key the frontend would assume the mode it asked for.
pub fn results(streams: &[StreamInfo], persist_mode: PersistMode) -> Results {
    let streams: Vec<(u32, Results)> = streams
        .iter()
        .map(|stream| (stream.node_id, stream_properties(stream)))
        .collect();
    let mut results = Results::new();
    options::insert(&mut results, "streams", streams);
    if persist_mode != PersistMode::None {
        options::insert(&mut results, "persist_mode", PersistMode::None as u32);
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
    use crate::media::api::{PersistedSource, SourceTypes};
    use zbus::zvariant::{OwnedValue, Value};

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
            persisted: PersistedSource::Workspace,
        }
    }

    #[test]
    fn results_list_the_streams_as_the_frontend_reads_them() {
        let window = StreamInfo {
            node_id: 43,
            serial: None,
            source_type: SourceTypes::WINDOW,
            position: None,
            size: (800, 600),
            mapping_id: "window:f3a9".into(),
            stream_id: "1".into(),
            ..monitor()
        };
        let results = results(&[monitor(), window], PersistMode::None);
        assert_eq!(results.len(), 1, "no persist_mode for an application that did not ask");
        assert_eq!(results["streams"].value_signature(), "a(ua{sv})");
        let streams = <Vec<(u32, std::collections::HashMap<String, OwnedValue>)>>::try_from(
            results["streams"].try_clone().unwrap(),
        )
        .unwrap();
        let [(node, properties), (window_node, window)] = &streams[..] else {
            panic!("two streams expected: {streams:?}");
        };
        assert_eq!((*node, *window_node), (42, 43));
        let value = |properties: &std::collections::HashMap<String, OwnedValue>, key: &str| {
            Value::from(properties[key].try_clone().unwrap())
        };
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

    #[test]
    fn an_application_that_asked_to_persist_hears_that_nothing_is() {
        for mode in [PersistMode::Transient, PersistMode::Persistent] {
            let results = results(&[monitor()], mode);
            assert_eq!(u32::try_from(&results["persist_mode"]), Ok(0));
            assert!(!results.contains_key("restore_data"));
        }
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
}
