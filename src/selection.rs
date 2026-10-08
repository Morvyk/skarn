//! Selections: the clipboard and the primary selection, whoever owns them.
//!
//! Three kinds of owner share one selection per target, kept by Smithay in the seat:
//!
//! * a **Wayland client** (`wl_data_device`, `zwp_primary_selection_device_v1`, or a
//!   data-control device): Smithay relays reads to the client itself;
//! * an **X client**: the XWM tells Skarn, which sets a compositor selection marked
//!   [`SkarnSelection::X11`] and relays reads to the XWM ([`crate::xwayland`]);
//! * **Skarn** (a screenshot, OCR text): [`Skarn::set_owned_selection`] sets a compositor selection
//!   marked [`SkarnSelection::Owned`] and serves reads from memory.
//!
//! Skarn serves its own selections without ever waiting for the reader: a PNG of a 4K screenshot is
//! several megabytes and a pipe holds 64 KiB, so each read gets a [`SelectionWriters`] entry, a
//! non-blocking fd in the event loop that writes as the reader drains it and is removed when it is
//! done, when the reader goes away, or after [`WRITE_TIMEOUT`].
//!
//! Clipboard managers (cliphist through `wl-paste --watch`, `wl-clip-persist`) use ext- and
//! wlr-data-control, which read every selection in the background: only regular clients see
//! those globals ([`may_control_selection`]). The primary selection is focus-bound like the
//! clipboard, so every client gets it, and both targets are bridged to X clients.
//!
//! Every new owner of the clipboard, whoever it is, is reported to
//! [`Skarn::on_clipboard_changed`] (the panel's clipboard history). Smithay does not say which
//! client set a selection: `wl_data_device` requires the keyboard focus, so it is the focused
//! client, and the two data-control devices are dispatched through [`persist::SelectionHooks`], which
//! notes the client whose request is being handled.
//!
//! The panel's text fields paste from the clipboard without waiting for its owner either
//! ([`Skarn::read_selection_text`]): a client's or an X client's text comes through a pipe that a
//! non-blocking fd in the event loop reads, up to a limit and a timeout, and the text is queued
//! for the field's surface ([`Skarn::take_pastes`]). The text is never logged.

use std::{
    cell::Cell,
    collections::HashMap,
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use rustix::pipe::{pipe_with, PipeFlags};
use smithay::{
    input::{Seat, SeatHandler},
    reexports::{
        calloop::{
            generic::Generic,
            timer::{TimeoutAction, Timer},
            Interest, LoopHandle, Mode, PostAction, RegistrationToken,
        },
        wayland_protocols::{
            ext::data_control::v1::server::{
                ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
                ext_data_control_manager_v1::ExtDataControlManagerV1,
                ext_data_control_source_v1::ExtDataControlSourceV1,
            },
            wp::primary_selection::zv1::server::{
                zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
                zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
                zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
            },
        },
        wayland_protocols_wlr::data_control::v1::server::{
            zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
            zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
            zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        },
        wayland_server::{
            protocol::{
                wl_data_device::{self, WlDataDevice},
                wl_data_source::WlDataSource,
            },
            Client, DisplayHandle, GlobalDispatch, Resource,
        },
    },
    wayland::selection::{
        data_device::{
            clear_data_device_selection, current_data_device_selection_userdata, request_data_device_client_selection,
            set_data_device_focus, set_data_device_selection, DataDeviceHandler, DataDeviceState, DataDeviceUserData,
            DataSourceUserData, SelectionRequestError,
        },
        ext_data_control::{
            DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
            ExtDataControlDeviceUserData, ExtDataControlManagerGlobalData,
            ExtDataControlSourceUserData,
        },
        primary_selection::{
            clear_primary_selection, current_primary_selection_userdata, request_primary_client_selection,
            set_primary_focus, set_primary_selection, PrimaryDeviceManagerGlobalData, PrimaryDeviceUserData,
            PrimarySelectionHandler, PrimarySelectionState, PrimarySourceUserData,
        },
        wlr_data_control::{
            DataControlDeviceUserData, DataControlHandler as WlrDataControlHandler, DataControlManagerGlobalData,
            DataControlSourceUserData, DataControlState as WlrDataControlState,
        },
        SelectionHandler, SelectionSource, SelectionTarget,
    },
};
use tracing::{debug, warn};

use crate::{
    capture::policy::{client_class, may_control_selection},
    hooks::ClipboardOwner,
    panel::host::ShellId,
    state::Skarn,
};

pub mod persist;
#[cfg(test)]
mod tests;

/// The mime types a text selection is offered as: the Wayland ones and the X11 target names
/// Smithay's XWM passes through as they are.
pub const TEXT_MIME_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// The mime type of an image selection.
pub const PNG_MIME_TYPE: &str = "image/png";

/// The largest selection Skarn offers, in bytes: larger offers are refused (and logged).
pub const MAX_OWNED_BYTES: usize = 256 << 20;

/// The most reads served at once. A further read gets an empty answer (the reader sees EOF): a
/// client asking again and again cannot make Skarn hold an unbounded number of fds.
pub const MAX_WRITERS: usize = 32;

/// How long a read may take before Skarn gives up on it. A reader that stops reading keeps its
/// fd and its copy of the bytes alive until then.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How much a writer writes per wake-up, so one large read does not hold up the loop.
const WRITE_CHUNK: usize = 64 << 10;

/// The most a paste into a panel field reads (02 §12.10): more is cut off.
#[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
pub const PASTE_LIMIT: usize = 64 << 10;

/// How long a paste waits for the clipboard's owner before it gives up and pastes nothing.
#[cfg_attr(not(test), allow(dead_code))]
pub const PASTE_TIMEOUT: Duration = Duration::from_secs(2);

/// The user data of a compositor selection: which of Skarn's owners it stands for.
#[derive(Clone, Debug)]
pub enum SkarnSelection {
    /// An X client owns it; Skarn relays reads to the XWM.
    X11,
    /// Skarn owns it (a screenshot, OCR text).
    Owned(Arc<OwnedSelection>),
}

/// A selection Skarn owns and serves from memory.
#[derive(Debug)]
pub struct OwnedSelection {
    /// Set by [`Skarn::set_owned_selection`]; `0` until then.
    pub id: u64,
    /// (mime types, bytes): every mime type of an entry reads the same bytes.
    pub entries: Vec<(Vec<String>, Arc<[u8]>)>,
}

impl OwnedSelection {
    /// A text selection, offered as every one of [`TEXT_MIME_TYPES`] in UTF-8.
    pub fn text(text: &str) -> Self {
        let mime_types = TEXT_MIME_TYPES.iter().map(|mime| mime.to_string()).collect();
        OwnedSelection {
            id: 0,
            entries: vec![(mime_types, Arc::from(text.as_bytes()))],
        }
    }

    /// A PNG image, offered as `image/png`.
    pub fn png(bytes: Arc<[u8]>) -> Self {
        OwnedSelection {
            id: 0,
            entries: vec![(vec![PNG_MIME_TYPE.to_string()], bytes)],
        }
    }

    /// Every mime type offered, in entry order.
    pub fn mime_types(&self) -> Vec<String> {
        self.entries
            .iter()
            .flat_map(|(mimes, _)| mimes.iter().cloned())
            .collect()
    }

    /// The bytes a read of `mime_type` gets.
    pub fn bytes(&self, mime_type: &str) -> Option<&Arc<[u8]>> {
        self.entries
            .iter()
            .find(|(mimes, _)| mimes.iter().any(|mime| mime == mime_type))
            .map(|(_, bytes)| bytes)
    }

    /// The bytes held, each entry counted once.
    pub fn len(&self) -> usize {
        self.entries.iter().map(|(_, bytes)| bytes.len()).sum()
    }
}

/// What the screenshot tool puts on the clipboard (`03-screenshot.md` §11).
#[derive(Clone, Debug)]
pub enum CompositorSelection {
    /// Offered as `image/png`.
    Png(Arc<[u8]>),
    /// Offered as [`TEXT_MIME_TYPES`].
    Text(Arc<str>),
}

/// The selection globals and the reads being served.
pub struct SelectionState {
    primary: PrimarySelectionState,
    ext_control: ExtDataControlState,
    wlr_control: WlrDataControlState,
    writers: SelectionWriters,
    next_owned: u64,
    /// The selections kept when their owners go away ([`persist`]).
    persist: persist::Persist,
    /// The panel's pastes being read, and those read.
    pastes: Pastes,
}

/// The pastes into the panel's fields ([`Skarn::read_selection_text`]).
#[derive(Debug, Default)]
struct Pastes {
    /// Numbers the reads, so that a read overtaken by a newer one for the same surface is
    /// dropped.
    serial: u64,
    /// The read in progress for each surface.
    reading: HashMap<ShellId, PasteRead>,
    /// The texts read, for their surfaces' owners, in the order they arrived.
    done: Vec<(ShellId, String)>,
}

/// A paste being read: the pipe's source and its timeout.
#[derive(Debug)]
struct PasteRead {
    serial: u64,
    source: RegistrationToken,
    timer: Option<RegistrationToken>,
}

impl SelectionState {
    /// Creates the primary selection global (every client) and the two data-control globals
    /// (regular clients only, [`may_control_selection`]); data-control serves both targets.
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwpPrimarySelectionDeviceManagerV1, PrimaryDeviceManagerGlobalData>
            + GlobalDispatch<ExtDataControlManagerV1, ExtDataControlManagerGlobalData>
            + GlobalDispatch<ZwlrDataControlManagerV1, DataControlManagerGlobalData>
            + PrimarySelectionHandler
            + 'static,
    {
        let primary = PrimarySelectionState::new::<D>(dh);
        let ext_control = ExtDataControlState::new::<D, _>(dh, Some(&primary), may_control);
        // Version 2 (with the primary selection), which Qt's clipboard requires.
        let wlr_control = WlrDataControlState::new::<D, _>(dh, Some(&primary), may_control);
        SelectionState {
            primary,
            ext_control,
            wlr_control,
            writers: SelectionWriters::new(WRITE_TIMEOUT),
            next_owned: 1,
            persist: persist::Persist::default(),
            pastes: Pastes::default(),
        }
    }

    /// The primary selection's state, for [`PrimarySelectionHandler`].
    pub fn primary(&self) -> &PrimarySelectionState {
        &self.primary
    }

    /// The reads being served.
    pub fn writers(&self) -> &SelectionWriters {
        &self.writers
    }

    /// Gives `selection` the next id (never `0`), or refuses it (`None`, logged) when it is larger
    /// than [`MAX_OWNED_BYTES`].
    pub fn admit(&mut self, selection: OwnedSelection) -> Option<Arc<OwnedSelection>> {
        self.admit_within(selection, MAX_OWNED_BYTES)
    }

    /// [`SelectionState::admit`] with a limit of `max_bytes`.
    fn admit_within(&mut self, mut selection: OwnedSelection, max_bytes: usize) -> Option<Arc<OwnedSelection>> {
        if selection.len() > max_bytes {
            warn!(bytes = selection.len(), "a selection too large to offer was refused");
            return None;
        }
        selection.id = self.next_owned;
        self.next_owned += 1;
        Some(Arc::new(selection))
    }
}

/// The bounds of the selection helpers: a seat with both focus-bound selections, whose compositor
/// selections carry a [`SkarnSelection`].
pub trait SelectionSeat:
    SeatHandler
    + DataDeviceHandler
    + PrimarySelectionHandler
    + SelectionHandler<SelectionUserData = SkarnSelection>
    + 'static
{
}

impl<D> SelectionSeat for D where
    D: SeatHandler
        + DataDeviceHandler
        + PrimarySelectionHandler
        + SelectionHandler<SelectionUserData = SkarnSelection>
        + 'static
{
}

/// Makes `selection` the compositor selection of `target` on `seat`. Wayland and data-control
/// clients are offered it; X clients are the caller's business.
pub fn offer_owned<D: SelectionSeat>(
    dh: &DisplayHandle,
    seat: &Seat<D>,
    target: SelectionTarget,
    selection: Arc<OwnedSelection>,
) {
    let mime_types = selection.mime_types();
    let data = SkarnSelection::Owned(selection);
    match target {
        SelectionTarget::Clipboard => set_data_device_selection(dh, seat, mime_types, data),
        SelectionTarget::Primary => set_primary_selection(dh, seat, mime_types, data),
    }
}

/// Skarn's own selection of `target` on `seat`, if Skarn owns it.
pub fn current_owned<D: SelectionSeat>(seat: &Seat<D>, target: SelectionTarget) -> Option<Arc<OwnedSelection>> {
    let owned = |data: &SkarnSelection| match data {
        SkarnSelection::Owned(selection) => Some(selection.clone()),
        SkarnSelection::X11 => None,
    };
    match target {
        SelectionTarget::Clipboard => current_data_device_selection_userdata(seat).and_then(|data| owned(&data)),
        SelectionTarget::Primary => current_primary_selection_userdata(seat).and_then(|data| owned(&data)),
    }
}

/// Clears `target` on `seat` if Skarn still owns it with the selection `id`; returns whether it did.
pub fn clear_owned<D: SelectionSeat>(dh: &DisplayHandle, seat: &Seat<D>, target: SelectionTarget, id: u64) -> bool {
    if current_owned(seat, target).map(|selection| selection.id) != Some(id) {
        return false;
    }
    match target {
        SelectionTarget::Clipboard => clear_data_device_selection(dh, seat),
        SelectionTarget::Primary => clear_primary_selection(dh, seat),
    }
    true
}

/// The data-control globals' filter.
fn may_control(client: &Client) -> bool {
    may_control_selection(client_class(client))
}

/// Gives both selections to `client`, the one with the keyboard focus (`None`: nobody).
pub fn set_selection_focus<D>(dh: &DisplayHandle, seat: &Seat<D>, client: Option<Client>)
where
    D: SeatHandler + DataDeviceHandler + PrimarySelectionHandler + 'static,
{
    set_data_device_focus(dh, seat, client.clone());
    set_primary_focus(dh, seat, client);
}

/// Answers a read of Skarn's own `selection` in `mime_type` on `fd`: the reader sees EOF when the
/// selection has no such type.
pub fn serve_owned<D: 'static>(
    writers: &SelectionWriters,
    handle: &LoopHandle<'static, D>,
    selection: &OwnedSelection,
    mime_type: &str,
    fd: OwnedFd,
) {
    match selection.bytes(mime_type) {
        Some(bytes) => {
            writers.spawn(handle, fd, bytes.clone());
        }
        None => debug!(mime_type, "a read of a type the owned selection does not offer"),
    }
}

/// Writes `bytes` to `fd` from the event loop (a read of a selection Skarn has the bytes of).
fn serve_owned_bytes<D: 'static>(writers: &SelectionWriters, handle: &LoopHandle<'static, D>, bytes: Arc<[u8]>, fd: OwnedFd) {
    writers.spawn(handle, fd, bytes);
}

/*
 * Writers
 */

/// The reads of Skarn's own selections in progress, each a non-blocking fd in the event loop.
#[derive(Debug)]
pub struct SelectionWriters {
    live: Rc<Cell<usize>>,
    timeout: Duration,
}

impl SelectionWriters {
    /// No writers, each given `timeout` to finish.
    pub fn new(timeout: Duration) -> Self {
        SelectionWriters {
            live: Rc::new(Cell::new(0)),
            timeout,
        }
    }

    /// How many reads are being served.
    pub fn live(&self) -> usize {
        self.live.get()
    }

    /// Writes `bytes` to `fd` from the event loop, a chunk each time the reader has room.
    /// Returns whether the write was started: with [`MAX_WRITERS`] running, or an fd the loop
    /// cannot poll, `fd` is closed at once and the reader sees EOF.
    pub fn spawn<D: 'static>(&self, handle: &LoopHandle<'static, D>, fd: OwnedFd, bytes: Arc<[u8]>) -> bool {
        self.spawn_then(handle, fd, bytes, None)
    }

    /// [`SelectionWriters::spawn`], calling `done` once the write is over: with whether all of
    /// `bytes` was written (not when the reader went away or it took too long). Not called when
    /// the write did not start.
    pub fn spawn_then<D: 'static>(
        &self,
        handle: &LoopHandle<'static, D>,
        fd: OwnedFd,
        bytes: Arc<[u8]>,
        done: Option<WriteDone<D>>,
    ) -> bool {
        if self.live.get() >= MAX_WRITERS {
            warn!("too many selection reads at once; one gets nothing");
            return false;
        }
        if let Err(err) = set_nonblocking(fd.as_fd()) {
            debug!("cannot make a selection fd non-blocking: {err}");
            return false;
        }

        let guard = LiveWriter::new(&self.live);
        let mut writer = Writer { bytes, written: 0 };
        let timer: Rc<Cell<Option<RegistrationToken>>> = Rc::new(Cell::new(None));
        let done: Rc<Cell<Option<WriteDone<D>>>> = Rc::new(Cell::new(done));
        let source = Generic::new(fd, Interest::WRITE, Mode::Level);
        let inserted = handle.insert_source(source, {
            let handle = handle.clone();
            let timer = timer.clone();
            let done = done.clone();
            move |_, fd, state| {
                // Dropped with the source, which counts the writer out.
                let _live = &guard;
                match writer.write_some(fd.as_fd()) {
                    Ok(false) => Ok(PostAction::Continue),
                    result => {
                        let complete = matches!(result, Ok(true));
                        if let Err(err) = result {
                            debug!(written = writer.written, "a selection read ended early: {err}");
                        }
                        if let Some(timer) = timer.take() {
                            handle.remove(timer);
                        }
                        if let Some(done) = done.take() {
                            done(state, complete);
                        }
                        Ok(PostAction::Remove)
                    }
                }
            }
        });
        let source = match inserted {
            Ok(token) => token,
            Err(err) => {
                // A regular file, for example: epoll cannot wait on it.
                debug!("cannot serve a selection read: {}", err.error);
                return false;
            }
        };
        let expiry = handle.insert_source(Timer::from_duration(self.timeout), {
            let handle = handle.clone();
            move |_, _, state| {
                debug!("a selection read took too long and was dropped");
                handle.remove(source);
                if let Some(done) = done.take() {
                    done(state, false);
                }
                TimeoutAction::Drop
            }
        });
        match expiry {
            Ok(token) => timer.set(Some(token)),
            Err(err) => {
                debug!("cannot time a selection read: {}", err.error);
                handle.remove(source);
                return false;
            }
        }
        true
    }
}

/// What [`SelectionWriters::spawn_then`] calls when the write is over.
pub type WriteDone<D> = Box<dyn FnOnce(&mut D, bool)>;

/// Counts one writer as live for as long as it is held.
#[derive(Debug)]
struct LiveWriter(Rc<Cell<usize>>);

impl LiveWriter {
    fn new(live: &Rc<Cell<usize>>) -> Self {
        live.set(live.get() + 1);
        LiveWriter(live.clone())
    }
}

impl Drop for LiveWriter {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// One read being served.
struct Writer {
    bytes: Arc<[u8]>,
    written: usize,
}

impl Writer {
    /// Writes up to [`WRITE_CHUNK`] bytes, stopping early when the fd is full. `Ok(true)` once
    /// everything is written; an error (`EPIPE`: the reader went away) ends the read.
    fn write_some(&mut self, fd: BorrowedFd<'_>) -> io::Result<bool> {
        let end = self.bytes.len().min(self.written + WRITE_CHUNK);
        while self.written < end {
            match rustix::io::write(fd, &self.bytes[self.written..end]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => self.written += written,
                Err(rustix::io::Errno::AGAIN) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(self.written == self.bytes.len())
    }
}

/// `bytes` read from an X selection without the size of an INCR announcement Smithay's XWM leaves at
/// the head of a transfer that used INCR: four bytes (the owner's size, in the host's byte order)
/// that equal the number of bytes after them, in a transfer too large to have gone in one piece.
/// Anything else is returned as it is.
pub fn strip_incr_header(mut bytes: Vec<u8>) -> Vec<u8> {
    let Some(head) = bytes.first_chunk::<4>() else {
        return bytes;
    };
    let announced = u32::from_ne_bytes(*head) as usize;
    if bytes.len() - 4 > INCR_MIN && announced == bytes.len() - 4 {
        bytes.drain(..4);
    }
    bytes
}

/// The smallest transfer from an X client that is taken to have used INCR.
const INCR_MIN: usize = 64 << 10;

/// The text of `bytes` read from a selection: UTF-8, with a sequence the read cut off at the
/// limit dropped and anything else invalid replaced.
fn paste_text(mut bytes: Vec<u8>) -> String {
    if let Err(err) = std::str::from_utf8(&bytes) {
        if err.error_len().is_none() {
            bytes.truncate(err.valid_up_to());
        }
    }
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

/// Adds `O_NONBLOCK` to `fd`'s flags.
fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(fd)?;
    rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)?;
    Ok(())
}

/*
 * Skarn
 */

impl Skarn {
    /// Makes `data` the clipboard selection (not the primary selection), replacing whatever a
    /// client or Skarn set, until a client sets another. Returns the selection's id (see
    /// [`Skarn::clear_owned_selection`]).
    pub fn set_compositor_clipboard(&mut self, data: CompositorSelection) -> u64 {
        let selection = match data {
            CompositorSelection::Png(bytes) => OwnedSelection::png(bytes),
            CompositorSelection::Text(text) => OwnedSelection::text(&text),
        };
        self.set_owned_selection(SelectionTarget::Clipboard, selection)
    }

    /// Makes Skarn the owner of `target` (clipboard or primary) with `selection`, for Wayland,
    /// data-control and X clients alike. Returns its id, or `0` when it is larger than
    /// [`MAX_OWNED_BYTES`] and was refused (the selection is then left as it was).
    pub fn set_owned_selection(&mut self, target: SelectionTarget, selection: OwnedSelection) -> u64 {
        self.take_selection(target, selection, false)
    }

    /// [`Skarn::set_owned_selection`] of the clipboard with an entry of the panel's clipboard
    /// history, which the history then does not record again.
    pub fn restore_owned_selection(&mut self, selection: OwnedSelection) -> u64 {
        self.take_selection(SelectionTarget::Clipboard, selection, true)
    }

    fn take_selection(&mut self, target: SelectionTarget, selection: OwnedSelection, from_history: bool) -> u64 {
        let Some(selection) = self.selection.admit(selection) else {
            return 0;
        };
        let (id, mime_types) = (selection.id, selection.mime_types());
        // Whoever owned the target has been replaced.
        persist::forget(self, target);
        offer_owned(&self.display_handle, &self.seat, target, selection.clone());
        // Smithay only tells the handler about client selections, so the X clients are told here.
        crate::xwayland::wayland_selection_changed(self, target, Some(mime_types));
        if target == SelectionTarget::Clipboard {
            self.on_clipboard_changed(&ClipboardOwner::Skarn {
                selection,
                from_history,
            });
        }
        id
    }

    /// Clears `target` if Skarn still owns it with the selection `id` (a newer selection, a
    /// client's or Skarn's, is left alone).
    #[allow(dead_code)] // No caller yet: a screenshot stays on the clipboard until replaced.
    pub fn clear_owned_selection(&mut self, target: SelectionTarget, id: u64) {
        if clear_owned(&self.display_handle, &self.seat, target, id) {
            persist::forget(self, target);
            crate::xwayland::wayland_selection_changed(self, target, None);
            if target == SelectionTarget::Clipboard {
                self.on_clipboard_changed(&ClipboardOwner::None);
            }
        }
    }

    /// Skarn's own selection of `target`, if it owns it.
    pub fn owned_selection(&self, target: SelectionTarget) -> Option<Arc<OwnedSelection>> {
        current_owned(&self.seat, target)
    }

    /// Serves a read of Skarn's own `selection` without blocking the loop.
    pub fn write_owned_selection(&mut self, selection: &OwnedSelection, mime_type: &str, fd: OwnedFd) {
        serve_owned(&self.selection.writers, &self.handle, selection, mime_type, fd);
    }

    /// Reads an X selection from `read` (the XWM writes the other end) in the event loop, up to
    /// [`MAX_OWNED_BYTES`] and [`WRITE_TIMEOUT`], then writes it to `dest` as a selection of Skarn's
    /// own is written, without the INCR size ([`strip_incr_header`]). A transfer that fails or goes
    /// over a limit ends `dest`, which its reader sees as the end of the data.
    pub fn relay_read(&mut self, read: OwnedFd, dest: OwnedFd, from_x11: bool) {
        if let Err(err) = set_nonblocking(read.as_fd()) {
            debug!("cannot relay an X selection: {err}");
            return;
        }
        let timer: Rc<Cell<Option<RegistrationToken>>> = Rc::new(Cell::new(None));
        let mut bytes: Vec<u8> = Vec::new();
        let mut chunk = vec![0; WRITE_CHUNK];
        let mut dest = Some(dest);
        let source = Generic::new(read, Interest::READ, Mode::Level);
        let inserted = self.handle.insert_source(source, {
            let timer = timer.clone();
            move |_, fd, state: &mut Skarn| {
                loop {
                    match rustix::io::read(fd.as_fd(), &mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            bytes.extend_from_slice(&chunk[..read]);
                            if bytes.len() > MAX_OWNED_BYTES {
                                warn!("an X selection too large to relay was dropped");
                                bytes.clear();
                                dest = None;
                                break;
                            }
                        }
                        Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                        Err(rustix::io::Errno::INTR) => {}
                        Err(err) => {
                            debug!("an X selection read ended early: {err}");
                            dest = None;
                            break;
                        }
                    }
                }
                if let Some(timer) = timer.take() {
                    state.handle.remove(timer);
                }
                if let Some(dest) = dest.take() {
                    let bytes = std::mem::take(&mut bytes);
                    let data: Arc<[u8]> = Arc::from(if from_x11 { strip_incr_header(bytes) } else { bytes });
                    serve_owned_bytes(&state.selection.writers, &state.handle, data, dest);
                }
                Ok(PostAction::Remove)
            }
        });
        let source = match inserted {
            Ok(token) => token,
            Err(err) => {
                debug!("cannot relay an X selection: {}", err.error);
                return;
            }
        };
        let expiry = self.handle.insert_source(Timer::from_duration(WRITE_TIMEOUT), move |_, _, state: &mut Skarn| {
            debug!("an X selection took too long to relay");
            state.handle.remove(source);
            TimeoutAction::Drop
        });
        match expiry {
            Ok(token) => timer.set(Some(token)),
            Err(err) => {
                debug!("cannot time an X selection relay: {}", err.error);
                self.handle.remove(source);
            }
        }
    }

    /// Reads the clipboard's text for the panel's surface `then` (a paste, 02 §12.10) without
    /// waiting for its owner: at most `limit` bytes of `text/plain;charset=utf-8` (or the first
    /// other text type the owner offers), given up after `timeout`. The text arrives in
    /// [`Skarn::take_pastes`] once read (Skarn's own clipboard at once); an empty or failed read
    /// arrives as nothing. A newer paste for `then` replaces one still being read. Returns whether
    /// a read started (false: the clipboard is empty or holds no text).
    #[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
    pub fn read_selection_text(&mut self, limit: usize, timeout: Duration, then: ShellId) -> bool {
        self.cancel_paste(then);
        if let Some(owned) = self.owned_selection(SelectionTarget::Clipboard) {
            let Some(bytes) = TEXT_MIME_TYPES.iter().find_map(|mime| owned.bytes(mime)) else {
                return false;
            };
            let bytes = bytes[..bytes.len().min(limit)].to_vec();
            self.paste_done(then, None, bytes);
            return true;
        }
        let x11 = matches!(
            current_data_device_selection_userdata(&self.seat).as_deref(),
            Some(SkarnSelection::X11)
        );
        let pipe = || match pipe_with(PipeFlags::CLOEXEC) {
            Ok(pipe) => Some(pipe),
            Err(err) => {
                warn!("cannot make a pipe to paste through: {err}");
                None
            }
        };
        let read = if x11 {
            let Some((read, write)) = pipe() else {
                return false;
            };
            let seat = self.seat.clone();
            let mime_type = TEXT_MIME_TYPES[0].to_owned();
            crate::xwayland::wayland_selection_requested(self, SelectionTarget::Clipboard, mime_type, write, seat);
            read
        } else {
            // The first text type the client offers: Smithay says which it does not by refusing
            // the request, which takes the fd with it.
            let mut read = None;
            for mime_type in TEXT_MIME_TYPES {
                let Some((reader, write)) = pipe() else {
                    return false;
                };
                match request_data_device_client_selection(&self.seat, mime_type.to_owned(), write) {
                    Ok(()) => {
                        read = Some(reader);
                        break;
                    }
                    Err(SelectionRequestError::InvalidMimetype) => continue,
                    Err(err) => {
                        debug!("nothing to paste: {err}");
                        return false;
                    }
                }
            }
            let Some(read) = read else {
                debug!("nothing to paste: the clipboard holds no text");
                return false;
            };
            read
        };
        self.read_paste(read, limit, timeout, then)
    }

    /// Reads a paste for `then` from `fd` (the pipe's read end) in the event loop, as
    /// [`Skarn::read_selection_text`] says.
    fn read_paste(&mut self, fd: OwnedFd, limit: usize, timeout: Duration, then: ShellId) -> bool {
        if let Err(err) = set_nonblocking(fd.as_fd()) {
            debug!("cannot paste: {err}");
            return false;
        }
        let pastes = &mut self.selection.pastes;
        pastes.serial += 1;
        let serial = pastes.serial;
        let mut bytes = Vec::new();
        let mut chunk = vec![0; WRITE_CHUNK.min(limit.max(1))];
        let source = Generic::new(fd, Interest::READ, Mode::Level);
        let inserted = self.handle.insert_source(source, move |_, fd, state: &mut Skarn| {
            loop {
                let room = (limit - bytes.len()).min(chunk.len());
                if room == 0 {
                    break;
                }
                match rustix::io::read(fd.as_fd(), &mut chunk[..room]) {
                    Ok(0) => break,
                    Ok(read) => bytes.extend_from_slice(&chunk[..read]),
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => {
                        debug!("a paste ended early: {err}");
                        bytes.clear();
                        break;
                    }
                }
            }
            state.paste_done(then, Some(serial), std::mem::take(&mut bytes));
            Ok(PostAction::Remove)
        });
        let source = match inserted {
            Ok(token) => token,
            Err(err) => {
                debug!("cannot paste: {}", err.error);
                return false;
            }
        };
        let timer = self
            .handle
            .insert_source(Timer::from_duration(timeout), move |_, _, state: &mut Skarn| {
                let pastes = &mut state.selection.pastes;
                if pastes.reading.get(&then).is_some_and(|read| read.serial == serial) {
                    debug!("the clipboard's owner took too long to paste");
                    // The timer drops itself as it returns; only the reader is left.
                    if let Some(read) = pastes.reading.remove(&then) {
                        state.handle.remove(read.source);
                    }
                }
                TimeoutAction::Drop
            });
        let timer = match timer {
            Ok(token) => Some(token),
            Err(err) => {
                debug!("cannot time a paste: {}", err.error);
                None
            }
        };
        let read = PasteRead { serial, source, timer };
        self.selection.pastes.reading.insert(then, read);
        true
    }

    /// Ends the paste being read for `then`, if any, without a text.
    fn cancel_paste(&mut self, then: ShellId) {
        if let Some(read) = self.selection.pastes.reading.remove(&then) {
            self.handle.remove(read.source);
            if let Some(timer) = read.timer {
                self.handle.remove(timer);
            }
        }
    }

    /// A paste for `then` was read (`serial`: the read's, `None`: served at once): its text is
    /// queued unless a newer read for `then` overtook it.
    fn paste_done(&mut self, then: ShellId, serial: Option<u64>, bytes: Vec<u8>) {
        if let Some(serial) = serial {
            let pastes = &mut self.selection.pastes;
            if pastes.reading.get(&then).map(|read| read.serial) != Some(serial) {
                return;
            }
            // The source removes itself as it returns; only the timer is left.
            if let Some(timer) = pastes.reading.remove(&then).and_then(|read| read.timer) {
                self.handle.remove(timer);
            }
        }
        let text = paste_text(bytes);
        if !text.is_empty() {
            self.selection.pastes.done.push((then, text));
        }
    }

    /// The texts pasted since the last call, for their surfaces' owners, oldest first.
    #[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
    pub fn take_pastes(&mut self) -> Vec<(ShellId, String)> {
        std::mem::take(&mut self.selection.pastes.done)
    }
}

impl SelectionHandler for Skarn {
    type SelectionUserData = SkarnSelection;

    /// A Wayland client took a selection: offer it to the X clients too. Smithay calls this for
    /// `wl_data_device` and both data-control devices, before the seat has the new selection.
    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        persist::selection_changed(self, ty, source.clone());
        crate::xwayland::wayland_selection_changed(self, ty, source.as_ref().map(|source| source.mime_types()));
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let owner = match source {
            Some(source) => {
                // A data-control client noted by its dispatch, else `wl_data_device`'s, which
                // Smithay lets set the selection only while it has the keyboard focus.
                let client = self.selection.persist.setter().or_else(|| {
                    self.keyboard_focus()
                        .and_then(|focus| focus.surface())
                        .and_then(|surface| surface.client())
                });
                ClipboardOwner::Client { source, client }
            }
            None => ClipboardOwner::None,
        };
        self.on_clipboard_changed(&owner);
    }

    /// A Wayland client reads a selection that is not a client's: an X client's or Skarn's.
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        seat: Seat<Self>,
        user_data: &SkarnSelection,
    ) {
        match user_data {
            SkarnSelection::X11 => crate::xwayland::wayland_selection_requested(self, ty, mime_type, fd, seat),
            SkarnSelection::Owned(selection) => self.write_owned_selection(selection, &mime_type, fd),
        }
    }
}

impl PrimarySelectionHandler for Skarn {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        self.selection.primary()
    }
}

impl ExtDataControlHandler for Skarn {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.selection.ext_control
    }
}

impl WlrDataControlHandler for Skarn {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.selection.wlr_control
    }
}

/// Smithay's `delegate_data_device!`, `delegate_primary_selection!`, `delegate_ext_data_control!`
/// and `delegate_data_control!` for `$state`, except for the devices and the sources, which go
/// through [`SelectionHooks`] (the source a selection is, and its destruction: [`persist`]).
macro_rules! delegate_selections {
    ($state:ty) => {
        const _: () = {
        use $crate::selection::persist::SelectionHooks;
        use ::smithay::reexports::{wayland_protocols as wp, wayland_protocols_wlr as wlr, wayland_server as ws};
        use ::smithay::wayland::selection as sel;
        ws::delegate_global_dispatch!($state: [ws::protocol::wl_data_device_manager::WlDataDeviceManager: ()] => sel::data_device::DataDeviceState);
        ws::delegate_dispatch!($state: [ws::protocol::wl_data_device_manager::WlDataDeviceManager: ()] => sel::data_device::DataDeviceState);
        ws::delegate_dispatch!($state: [ws::protocol::wl_data_device::WlDataDevice: sel::data_device::DataDeviceUserData] => SelectionHooks);
        ws::delegate_dispatch!($state: [ws::protocol::wl_data_source::WlDataSource: sel::data_device::DataSourceUserData] => SelectionHooks);
        ws::delegate_global_dispatch!($state: [wp::wp::primary_selection::zv1::server::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1: sel::primary_selection::PrimaryDeviceManagerGlobalData] => sel::primary_selection::PrimarySelectionState);
        ws::delegate_dispatch!($state: [wp::wp::primary_selection::zv1::server::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1: ()] => sel::primary_selection::PrimarySelectionState);
        ws::delegate_dispatch!($state: [wp::wp::primary_selection::zv1::server::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1: sel::primary_selection::PrimaryDeviceUserData] => SelectionHooks);
        ws::delegate_dispatch!($state: [wp::wp::primary_selection::zv1::server::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1: sel::primary_selection::PrimarySourceUserData] => SelectionHooks);
        ws::delegate_global_dispatch!($state: [wp::ext::data_control::v1::server::ext_data_control_manager_v1::ExtDataControlManagerV1: sel::ext_data_control::ExtDataControlManagerGlobalData] => sel::ext_data_control::DataControlState);
        ws::delegate_dispatch!($state: [wp::ext::data_control::v1::server::ext_data_control_manager_v1::ExtDataControlManagerV1: sel::ext_data_control::ExtDataControlManagerUserData] => sel::ext_data_control::DataControlState);
        ws::delegate_dispatch!($state: [wp::ext::data_control::v1::server::ext_data_control_device_v1::ExtDataControlDeviceV1: sel::ext_data_control::ExtDataControlDeviceUserData] => SelectionHooks);
        ws::delegate_dispatch!($state: [wp::ext::data_control::v1::server::ext_data_control_source_v1::ExtDataControlSourceV1: sel::ext_data_control::ExtDataControlSourceUserData] => SelectionHooks);
        ws::delegate_global_dispatch!($state: [wlr::data_control::v1::server::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1: sel::wlr_data_control::DataControlManagerGlobalData] => sel::wlr_data_control::DataControlState);
        ws::delegate_dispatch!($state: [wlr::data_control::v1::server::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1: sel::wlr_data_control::DataControlManagerUserData] => sel::wlr_data_control::DataControlState);
        ws::delegate_dispatch!($state: [wlr::data_control::v1::server::zwlr_data_control_device_v1::ZwlrDataControlDeviceV1: sel::wlr_data_control::DataControlDeviceUserData] => SelectionHooks);
        ws::delegate_dispatch!($state: [wlr::data_control::v1::server::zwlr_data_control_source_v1::ZwlrDataControlSourceV1: sel::wlr_data_control::DataControlSourceUserData] => SelectionHooks);
        };
    };
}
#[cfg(test)]
pub(crate) use delegate_selections;

delegate_selections!(Skarn);

persist::device_hooks!(WlDataDevice, DataDeviceUserData, DataDeviceState, |request| match request {
    wl_data_device::Request::SetSelection { source, .. } => {
        Some((SelectionTarget::Clipboard, source.as_ref().map(Resource::id)))
    }
    _ => None,
});
persist::device_hooks!(
    ZwpPrimarySelectionDeviceV1,
    PrimaryDeviceUserData,
    PrimarySelectionState,
    |request| match request {
        zwp_primary_selection_device_v1::Request::SetSelection { source, .. } => {
            Some((SelectionTarget::Primary, source.as_ref().map(Resource::id)))
        }
        _ => None,
    }
);
persist::device_hooks!(
    ExtDataControlDeviceV1,
    ExtDataControlDeviceUserData,
    ExtDataControlState,
    |request| match request {
        ext_data_control_device_v1::Request::SetSelection { source } => {
            Some((SelectionTarget::Clipboard, source.as_ref().map(Resource::id)))
        }
        ext_data_control_device_v1::Request::SetPrimarySelection { source } => {
            Some((SelectionTarget::Primary, source.as_ref().map(Resource::id)))
        }
        _ => None,
    }
);
persist::device_hooks!(
    ZwlrDataControlDeviceV1,
    DataControlDeviceUserData,
    WlrDataControlState,
    |request| match request {
        zwlr_data_control_device_v1::Request::SetSelection { source } => {
            Some((SelectionTarget::Clipboard, source.as_ref().map(Resource::id)))
        }
        zwlr_data_control_device_v1::Request::SetPrimarySelection { source } => {
            Some((SelectionTarget::Primary, source.as_ref().map(Resource::id)))
        }
        _ => None,
    }
);
persist::source_hooks!(WlDataSource, DataSourceUserData, DataDeviceState);
persist::source_hooks!(ZwpPrimarySelectionSourceV1, PrimarySourceUserData, PrimarySelectionState);
persist::source_hooks!(ExtDataControlSourceV1, ExtDataControlSourceUserData, ExtDataControlState);
persist::source_hooks!(ZwlrDataControlSourceV1, DataControlSourceUserData, WlrDataControlState);

impl persist::PersistHost for Skarn {
    fn persist(&mut self) -> &mut persist::Persist {
        &mut self.selection.persist
    }

    fn persist_handle(&self) -> LoopHandle<'static, Skarn> {
        self.handle.clone()
    }

    fn persist_limits(&self, target: SelectionTarget) -> Option<persist::Limits> {
        let config = &self.panel.config.clipboard;
        let kept = config.persist_max_mib > 0 && (target == SelectionTarget::Clipboard || config.persist_primary);
        kept.then_some(persist::Limits {
            max_bytes: (config.persist_max_mib as usize) << 20,
            timeout: persist::READ_TIMEOUT,
        })
    }

    fn persist_wanted(&self, _target: SelectionTarget, owner: &persist::PersistOwner, mime_types: &[String]) -> bool {
        let app_id = match owner {
            persist::PersistOwner::Client { client, .. } => self.clip_source(client.as_ref()).app_id,
            persist::PersistOwner::X11 { .. } => self.focused_x11_app_id(),
        };
        persist::persistable(mime_types, app_id.as_deref(), &self.panel.config.clipboard.ignore_apps)
    }

    fn persist_request(
        &mut self,
        target: SelectionTarget,
        owner: &persist::PersistOwner,
        mime_type: &str,
        fd: OwnedFd,
    ) -> bool {
        match owner {
            persist::PersistOwner::Client { .. } => {
                let requested = match target {
                    SelectionTarget::Clipboard => {
                        request_data_device_client_selection(&self.seat, mime_type.to_owned(), fd).map_err(|_| ())
                    }
                    SelectionTarget::Primary => {
                        request_primary_client_selection(&self.seat, mime_type.to_owned(), fd).map_err(|_| ())
                    }
                };
                requested.is_ok()
            }
            persist::PersistOwner::X11 { .. } => {
                let seat = self.seat.clone();
                crate::xwayland::wayland_selection_requested(self, target, mime_type.to_owned(), fd, seat);
                true
            }
        }
    }

    fn persist_take(&mut self, target: SelectionTarget, selection: OwnedSelection) {
        self.take_selection(target, selection, true);
    }

    fn persist_lost(&mut self, target: SelectionTarget) {
        match target {
            SelectionTarget::Clipboard => clear_data_device_selection(&self.display_handle, &self.seat),
            SelectionTarget::Primary => clear_primary_selection(&self.display_handle, &self.seat),
        }
        crate::xwayland::wayland_selection_changed(self, target, None);
        if target == SelectionTarget::Clipboard {
            self.on_clipboard_changed(&ClipboardOwner::None);
        }
    }
}
