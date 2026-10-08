//! The clipboard history over the IPC (the `clipboard` class): `clipboard-history`,
//! `clipboard-entry`, `clipboard-copy`, `clipboard-delete`, `clipboard-clear`, `clipboard-set`,
//! and the `clipboard` topic.
//!
//! The history lives in the panel helper's store; Skarn keeps a replica of its entries (what the
//! popup draws) in the panel's model. The listing and the topic are built from that replica and
//! never carry contents: a listing has a text preview and the first paths of a file list, the
//! events only the kind, the size, the application and the time. The contents are fetched from
//! the helper on demand (`ClipboardRead`, which changes nothing) and handed over as text in the
//! reply or, for anything else, written to the file descriptor that came with the request, like a
//! screenshot. Putting an entry back (`clipboard-copy`) is the popup's restore, and deleting or
//! clearing asks the helper to forget; each of these answers when the helper has.
//!
//! With `[general] panel = false` (or `[panel.clipboard] enable = false`) there is no store, and
//! the methods that need it answer `unsupported` with `data.feature = "clipboard-history"`.
//! `clipboard-set` needs none: it makes Skarn the owner of the clipboard, as a calculator result
//! is.

use std::{collections::HashMap, os::fd::OwnedFd, sync::Arc};

use serde_json::{json, Value};
use skarn_ipc::{
    model::{ClipboardEntry, ClipboardKind},
    request::{
        ClipboardEntryParams, ClipboardEntryReply, ClipboardHistoryParams, ClipboardHistoryReply,
        ClipboardSetParams, EmptyReply,
    },
    ErrorBody, ErrorCode,
};
use skarn_panel_proto::panel::{Answer, ClipEntry, ClipId, ClipKind, Failure, Req};
use smithay::wayland::selection::SelectionTarget;

use super::{actions::IpcError, server::Handled, ConnId, JobId};
use crate::{
    panel::core::{
        images::{Copied, CopyError},
        requests::ReplyTarget,
        PanelEvent,
    },
    selection::{OwnedSelection, MAX_OWNED_BYTES},
    state::Skarn,
};

/// The feature the methods that need the store name when it is not there.
const FEATURE: &str = "clipboard-history";

/// A preview is at most this many characters.
const PREVIEW_CHARS: usize = 256;

/// What the IPC keeps of the requests waiting for the helper.
#[derive(Debug, Default)]
pub struct IpcClipboard {
    jobs: HashMap<JobId, ClipJob>,
    /// The panel's clipboard generation the topic was last built from.
    pub(crate) seen: u64,
}

/// A request waiting for the helper's answer.
#[derive(Debug)]
enum ClipJob {
    /// `clipboard-entry`: the entry's facts, the form wanted, and where to write it.
    Read {
        info: ClipboardEntry,
        mime: Option<String>,
        fd: Option<OwnedFd>,
    },
    /// `clipboard-copy`: the entry put back on the clipboard once its content arrived.
    Copy { id: u64 },
    /// `clipboard-delete` (`id`) and `clipboard-clear`: done when the helper says so.
    Forget { id: Option<u64> },
}

/// The mime type an entry's main form is offered as.
fn main_mime(kind: &ClipKind) -> &'static str {
    match kind {
        ClipKind::Image { .. } => "image/png",
        ClipKind::Files { .. } => "text/uri-list",
        ClipKind::Text { .. } | ClipKind::Color { .. } | ClipKind::Link { .. } => {
            "text/plain;charset=utf-8"
        }
    }
}

/// The IPC's view of a history entry. `full`: with the preview and the paths, which the events
/// do not carry.
pub fn entry_info(entry: &ClipEntry, full: bool) -> ClipboardEntry {
    let mut info = ClipboardEntry {
        id: entry.id.0,
        mime: main_mime(&entry.kind).into(),
        app_id: entry.source_app.clone(),
        copied_unix_ms: entry.copied_unix_ms,
        ..ClipboardEntry::default()
    };
    let preview = |text: &str| text.chars().take(PREVIEW_CHARS).collect::<String>();
    match &entry.kind {
        ClipKind::Text {
            preview: text,
            bytes,
        } => {
            info.kind = ClipboardKind::Text;
            info.bytes = *bytes;
            info.preview = full.then(|| preview(text));
        }
        ClipKind::Image {
            width,
            height,
            bytes,
            ..
        } => {
            info.kind = ClipboardKind::Image;
            info.bytes = *bytes;
            info.width = Some(*width);
            info.height = Some(*height);
        }
        ClipKind::Files { items, more } => {
            info.kind = ClipboardKind::Files;
            info.count = Some(
                u32::try_from(items.len())
                    .unwrap_or(u32::MAX)
                    .saturating_add(*more),
            );
            if full {
                info.files = items.iter().map(|item| item.path.clone()).collect();
            }
        }
        ClipKind::Color { text, .. } => {
            info.kind = ClipboardKind::Colour;
            info.bytes = text.len() as u64;
            info.preview = full.then(|| preview(text));
        }
        ClipKind::Link { url } => {
            info.kind = ClipboardKind::Link;
            info.bytes = url.len() as u64;
            info.preview = full.then(|| preview(url));
        }
    }
    info
}

/// Whether `entry` matches `kind` and the lower-case `needle` (its text, file names, paths and
/// application).
fn matches(
    entry: &ClipEntry,
    info: &ClipboardEntry,
    kind: Option<ClipboardKind>,
    needle: Option<&str>,
) -> bool {
    if kind.is_some_and(|kind| kind != info.kind) {
        return false;
    }
    needle.map_or(true, |needle| {
        entry.search_text.contains(needle)
            || entry
                .source_app
                .as_deref()
                .is_some_and(|app| app.to_lowercase().contains(needle))
    })
}

/// Whether `mime` is text, which a reply may carry inline.
fn is_text(mime: &str) -> bool {
    mime.starts_with("text/") || matches!(mime, "UTF8_STRING" | "STRING" | "TEXT")
}

fn unavailable(reason: &str) -> IpcError {
    ErrorBody::new(
        ErrorCode::Unsupported,
        format!("the clipboard history is not available: {reason}"),
    )
    .with_data(json!({ "feature": FEATURE, "reason": reason }))
}

fn no_such_entry(id: u64) -> IpcError {
    ErrorBody::new(
        ErrorCode::NoSuchClipboardEntry,
        format!("no clipboard entry {id}"),
    )
    .with_data(json!({ "id": id }))
}

fn invalid(message: impl Into<String>, field: &str) -> IpcError {
    ErrorBody::new(ErrorCode::InvalidParams, message).with_data(json!({ "field": field }))
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, IpcError> {
    serde_json::to_value(value).map_err(|err| {
        ErrorBody::new(
            ErrorCode::InternalError,
            format!("cannot serialise the reply: {err}"),
        )
    })
}

/// What a helper's failure is to an IPC client.
fn failure(entry: Option<u64>, failure: &Failure) -> IpcError {
    match failure {
        Failure::Gone => no_such_entry(entry.unwrap_or(0)),
        Failure::Timeout => ErrorBody::new(
            ErrorCode::Timeout,
            "the panel helper did not answer in time",
        ),
        Failure::HelperGone | Failure::Unavailable(_) => {
            unavailable("the panel helper is not running")
        }
        Failure::Busy => ErrorBody::new(ErrorCode::Busy, "the panel helper is busy"),
        Failure::Denied | Failure::Invalid(_) | Failure::Failed(_) => ErrorBody::new(
            ErrorCode::IoError,
            format!("the panel helper failed: {failure:?}"),
        ),
    }
}

impl Skarn {
    /// Whether the history exists in this session (`clipboard-history` in the features).
    pub(crate) fn ipc_clipboard_enabled(&self) -> bool {
        self.panel.enabled && self.panel.config.clipboard.enable
    }

    /// The store is there to be asked: the panel is on, the history is recorded and, with
    /// `connected`, the helper is running.
    fn ipc_clipboard_ready(&self, connected: bool) -> Result<(), IpcError> {
        if !self.panel.enabled {
            return Err(unavailable(
                "[general] panel is false, and the history lives in the panel helper",
            ));
        }
        if !self.panel.config.clipboard.enable {
            return Err(unavailable("[panel.clipboard] enable is false"));
        }
        if connected && !self.panel.core.connected() {
            return Err(unavailable("the panel helper is not running"));
        }
        Ok(())
    }

    /// The history as the topic carries it, newest first, without contents.
    pub(crate) fn ipc_clipboard_entries(&self) -> Vec<ClipboardEntry> {
        if !self.ipc_clipboard_enabled() {
            return Vec::new();
        }
        let mut entries: Vec<&ClipEntry> = self.panel.core.model.clip_entries().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.id));
        entries
            .into_iter()
            .map(|entry| entry_info(entry, false))
            .collect()
    }

    /// `clipboard-history`.
    pub(crate) fn ipc_clipboard_history(
        &self,
        params: &ClipboardHistoryParams,
    ) -> Result<Value, IpcError> {
        params.validate()?;
        self.ipc_clipboard_ready(false)?;
        let needle = params.text.as_ref().map(|text| text.to_lowercase());
        let mut entries: Vec<&ClipEntry> = self.panel.core.model.clip_entries().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.id));
        let matching: Vec<ClipboardEntry> = entries
            .into_iter()
            .filter_map(|entry| {
                let info = entry_info(entry, true);
                matches(entry, &info, params.kind, needle.as_deref()).then_some(info)
            })
            .collect();
        let total = u32::try_from(matching.len()).unwrap_or(u32::MAX);
        let page = matching
            .into_iter()
            .skip(params.offset as usize)
            .take(params.limit as usize)
            .collect();
        to_value(&ClipboardHistoryReply {
            entries: page,
            total,
            offset: params.offset,
        })
    }

    /// An entry's info for a request about it, or why there is none.
    fn ipc_clipboard_find(&self, id: u64) -> Result<ClipboardEntry, IpcError> {
        self.ipc_clipboard_ready(true)?;
        self.panel
            .core
            .model
            .clip_entry(&ClipId(id))
            .map(|entry| entry_info(entry, true))
            .ok_or_else(|| no_such_entry(id))
    }

    /// Asks the helper `body` for `job`; whatever goes wrong completes the job with an error.
    fn ipc_clipboard_ask(&mut self, job: JobId, body: Req, wait: ClipJob) {
        match self.panel_request(body, ReplyTarget::IpcClipboard { job }) {
            Ok(_) => {
                self.ipc.clipboard.jobs.insert(job, wait);
            }
            Err(_) => self
                .ipc
                .complete::<EmptyReply>(job, Err(unavailable("the panel helper is not running"))),
        }
    }

    /// `clipboard-entry`: answered when the helper has given the content.
    pub(crate) fn ipc_clipboard_entry(
        &mut self,
        conn: ConnId,
        params: &ClipboardEntryParams,
        fd: Option<OwnedFd>,
    ) -> Handled {
        let info = match self.ipc_clipboard_find(params.id) {
            Ok(info) => info,
            Err(error) => return Handled::Done(Err(error)),
        };
        // A picture is not text: caught before the helper is asked.
        let image = info.kind == ClipboardKind::Image;
        if !params.fd && image && params.mime.as_deref().map_or(true, |mime| !is_text(mime)) {
            return Handled::Done(Err(invalid(
                "this entry is a picture: ask with `fd: true` and a file descriptor to write it to",
                "params.fd",
            )));
        }
        let job = self.ipc.new_job(conn);
        let wait = ClipJob::Read {
            info,
            mime: params.mime.clone(),
            fd,
        };
        self.ipc_clipboard_ask(
            job,
            Req::ClipboardRead {
                entry: ClipId(params.id),
            },
            wait,
        );
        Handled::Pending(job)
    }

    /// `clipboard-copy`: the entry is put back on the clipboard (and moves to the top).
    pub(crate) fn ipc_clipboard_copy(&mut self, conn: ConnId, id: u64) -> Handled {
        if let Err(error) = self.ipc_clipboard_find(id) {
            return Handled::Done(Err(error));
        }
        let job = self.ipc.new_job(conn);
        self.ipc_clipboard_ask(
            job,
            Req::ClipboardRestore { entry: ClipId(id) },
            ClipJob::Copy { id },
        );
        Handled::Pending(job)
    }

    /// `clipboard-delete`.
    pub(crate) fn ipc_clipboard_delete(&mut self, conn: ConnId, id: u64) -> Handled {
        if let Err(error) = self.ipc_clipboard_find(id) {
            return Handled::Done(Err(error));
        }
        let job = self.ipc.new_job(conn);
        self.ipc_clipboard_ask(
            job,
            Req::ClipboardDelete { entry: ClipId(id) },
            ClipJob::Forget { id: Some(id) },
        );
        Handled::Pending(job)
    }

    /// `clipboard-clear`: the whole history, kept on disk or not.
    pub(crate) fn ipc_clipboard_clear(&mut self, conn: ConnId) -> Handled {
        if let Err(error) = self.ipc_clipboard_ready(true) {
            return Handled::Done(Err(error));
        }
        let job = self.ipc.new_job(conn);
        self.ipc_clipboard_ask(job, Req::ClipboardWipe, ClipJob::Forget { id: None });
        Handled::Pending(job)
    }

    /// `clipboard-set`: Skarn owns the clipboard with `text`, until another application copies.
    /// The history records it like any copy.
    pub(crate) fn ipc_clipboard_set(
        &mut self,
        params: &ClipboardSetParams,
    ) -> Result<Value, IpcError> {
        if params.text.len() > ClipboardSetParams::MAX_BYTES {
            return Err(
                ErrorBody::new(ErrorCode::TooLarge, "the text is over 48 KiB")
                    .with_data(json!({ "limit": ClipboardSetParams::MAX_BYTES })),
            );
        }
        if self.set_owned_selection(
            SelectionTarget::Clipboard,
            OwnedSelection::text(&params.text),
        ) == 0
        {
            return Err(ErrorBody::new(
                ErrorCode::TooLarge,
                "the clipboard refused the text",
            ));
        }
        to_value(&EmptyReply {})
    }

    /// The helper's content for the job `job` (a read or a copy) arrived: the forms it has, one
    /// sealed memfd each.
    pub(crate) fn ipc_clipboard_content(
        &mut self,
        job: JobId,
        entries: Vec<Vec<String>>,
        fds: Vec<OwnedFd>,
    ) {
        match self.ipc.clipboard.jobs.remove(&job) {
            Some(ClipJob::Read { info, mime, fd }) => {
                self.panel_copy_memfds(
                    fds,
                    MAX_OWNED_BYTES as u64,
                    move |state: &mut Skarn, copied| {
                        state.ipc_clipboard_read_copied(job, info, mime, fd, entries, copied);
                    },
                );
            }
            Some(ClipJob::Copy { .. }) => self.panel_clipboard_content(entries, fds, Some(job)),
            Some(ClipJob::Forget { .. }) | None => {}
        }
    }

    /// A read's forms were copied out of the helper's memfds: the one wanted is delivered.
    fn ipc_clipboard_read_copied(
        &mut self,
        job: JobId,
        info: ClipboardEntry,
        mime: Option<String>,
        fd: Option<OwnedFd>,
        forms: Vec<Vec<String>>,
        copied: Copied,
    ) {
        let bytes = match copied {
            Ok(bytes) => bytes,
            Err(CopyError::TooLarge(limit)) => {
                let error =
                    ErrorBody::new(ErrorCode::TooLarge, "the entry is too large to hand over")
                        .with_data(json!({ "limit": limit }));
                return self.ipc.complete::<EmptyReply>(job, Err(error));
            }
            Err(err) => {
                let error =
                    ErrorBody::new(ErrorCode::IoError, format!("cannot read the entry: {err}"));
                return self.ipc.complete::<EmptyReply>(job, Err(error));
            }
        };
        let mimes: Vec<String> = forms.iter().flatten().cloned().collect();
        let wanted = mime.as_deref().unwrap_or(&info.mime);
        // The form that offers `wanted`; the entry's own mime type is its first.
        let Some((mime_type, content)) = forms
            .iter()
            .zip(bytes)
            .find(|(offered, _)| offered.iter().any(|offered| offered == wanted))
            .map(|(_, content)| (wanted.to_owned(), content))
        else {
            let error = invalid(
                format!(
                    "the entry has no form `{wanted}` (it has: {})",
                    mimes.join(", ")
                ),
                "params.mime",
            );
            return self.ipc.complete::<EmptyReply>(job, Err(error));
        };
        let mut reply = ClipboardEntryReply {
            entry: info,
            mime: mime_type.clone(),
            mimes,
            bytes: content.len() as u64,
            text: None,
        };
        match fd {
            Some(fd) => self.ipc_clipboard_write(job, fd, content, reply),
            None if !is_text(&mime_type) => {
                let error = invalid("this form is not text: ask with `fd: true`", "params.fd");
                self.ipc.complete::<EmptyReply>(job, Err(error));
            }
            None if content.len() > ClipboardEntryParams::INLINE_MAX => {
                let error = ErrorBody::new(
                    ErrorCode::TooLarge,
                    "the text is over 1 MiB: ask with `fd: true`",
                )
                .with_data(
                    json!({ "limit": ClipboardEntryParams::INLINE_MAX, "field": "params.fd" }),
                );
                self.ipc.complete::<EmptyReply>(job, Err(error));
            }
            None => {
                reply.text = Some(String::from_utf8_lossy(&content).into_owned());
                self.ipc.complete(job, Ok(reply));
            }
        }
    }

    /// Writes `content` to `fd` from the event loop; the job completes with `reply` when it is
    /// all written, and with an error when the reader went away or took too long.
    fn ipc_clipboard_write(
        &mut self,
        job: JobId,
        fd: OwnedFd,
        content: Arc<[u8]>,
        reply: ClipboardEntryReply,
    ) {
        let done: crate::selection::WriteDone<Skarn> = Box::new(move |state, written| {
            if written {
                state.ipc.complete(job, Ok(reply));
            } else {
                let error = ErrorBody::new(
                    ErrorCode::FdWriteFailed,
                    "the file descriptor closed or stalled",
                );
                state.ipc.complete::<EmptyReply>(job, Err(error));
            }
        });
        let started = self
            .selection
            .writers()
            .spawn_then(&self.handle, fd, content, Some(done));
        if !started {
            let error = ErrorBody::new(
                ErrorCode::FdWriteFailed,
                "cannot write to the file descriptor",
            );
            self.ipc.complete::<EmptyReply>(job, Err(error));
        }
    }

    /// Completes the `clipboard-copy` job `job` (the entry is on the clipboard, or why not).
    pub(crate) fn ipc_clipboard_copied(&mut self, job: JobId, result: Result<(), IpcError>) {
        match result {
            Ok(()) => self.ipc.complete(job, Ok(EmptyReply {})),
            Err(error) => self.ipc.complete::<EmptyReply>(job, Err(error)),
        }
    }

    /// The step of `panel_refresh` that answers the IPC's requests to the helper: its replies
    /// are the IPC's, not the UI's.
    pub(crate) fn ipc_clipboard_replies(&mut self) {
        if self.ipc.clipboard.jobs.is_empty() {
            return;
        }
        let replies = self.panel_take_events(|event| {
            matches!(
                event,
                PanelEvent::Reply {
                    target: ReplyTarget::IpcClipboard { .. },
                    ..
                }
            )
        });
        for event in replies {
            let PanelEvent::Reply {
                target: ReplyTarget::IpcClipboard { job },
                result,
            } = event
            else {
                continue;
            };
            let Some(waiting) = self.ipc.clipboard.jobs.remove(&job) else {
                continue;
            };
            let entry = match &waiting {
                ClipJob::Read { info, .. } => Some(info.id),
                ClipJob::Copy { id } => Some(*id),
                ClipJob::Forget { id } => *id,
            };
            match result {
                Ok(Answer::Ok) => self.ipc.complete(job, Ok(EmptyReply {})),
                Ok(_) => {
                    let error = ErrorBody::new(
                        ErrorCode::InternalError,
                        "the panel helper answered something else",
                    );
                    self.ipc.complete::<EmptyReply>(job, Err(error));
                }
                Err(fail) => self
                    .ipc
                    .complete::<EmptyReply>(job, Err(failure(entry, &fail))),
            }
        }
    }
}
