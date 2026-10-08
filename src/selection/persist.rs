//! Selection persistence: the clipboard outlives the application that copied it
//! (`wl-clip-persist`, built in).
//!
//! A Wayland selection is a promise by its owner to produce the bytes when asked, so when the
//! owner goes away the selection goes with it. Skarn keeps a copy while the owner is alive and
//! makes itself the owner when it goes away:
//!
//! * **Reading.** When a client (`wl_data_device`, primary selection, ext- or wlr-data-control) or
//!   an X client takes a selection that is not to be ignored, Skarn asks the owner for every mime
//!   type it offers, each through a pipe that a non-blocking fd in the event loop drains: never
//!   more than `persist_max_mib` in all (a type that would go over the limit is dropped, not
//!   cut), never longer than [`READ_TIMEOUT`] (a type still being written then is dropped), and
//!   never blocking the loop. Offers a password manager marks secret and apps of
//!   `[panel.clipboard] ignore_apps` are not read at all.
//! * **Owner gone.** A source that is destroyed while it is the selection (the application
//!   exited, crashed, or let the source go) makes Skarn the owner with what was read
//!   ([`PersistHost::persist_take`]): every type read, served from memory like a screenshot, for
//!   Wayland, data-control and X clients alike, until another application copies. When nothing was
//!   kept the selection is cleared instead ([`PersistHost::persist_lost`]), as the owner's going
//!   would otherwise leave a dangling one.
//! * **Not gone.** A client that clears the selection on purpose (`set_selection(null)`) or
//!   replaces it while it runs is the selection's owner doing what it likes: that is
//!   [`selection_changed`], which forgets the copy. Clipboard managers that set selections are
//!   owners like any other.
//!
//! Which source is the selection is learnt from the requests that set it: Smithay does not say
//! (and does not tell the handler when a source dies), so the devices and the sources go through
//! [`SelectionHooks`], which notes the source a `set_selection` names and hears of its
//! destruction. X clients cannot be told apart this way: the XWM reports an owner that went away
//! and one that cleared the selection the same, so an X owner that clears on purpose is taken to
//! have exited.
//!
//! The bytes are never logged.

use std::{
    os::fd::{AsFd, OwnedFd},
    sync::Arc,
    time::Duration,
};

use rustix::pipe::{pipe_with, PipeFlags};
use smithay::{
    reexports::{
        calloop::{
            generic::Generic,
            timer::{TimeoutAction, Timer},
            Interest, LoopHandle, Mode, PostAction, RegistrationToken,
        },
        wayland_server::{backend::ObjectId, Client},
    },
    wayland::selection::{SelectionSource, SelectionTarget},
};
use tracing::{debug, warn};

use super::OwnedSelection;

/// How long all the reads of one selection may take: types still being written then are dropped.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The most mime types read of one selection: an offer of more is cut to the first of them.
pub const MAX_TYPES: usize = 16;

/// How much a read takes from its pipe per wake-up, so that one large selection does not hold up
/// the loop.
const READ_CHUNK: usize = 64 << 10;

/// The mime type a password manager (KeePassXC) adds to a selection that holds a secret.
pub const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";

/// X targets that name no data: asking for them gets nothing worth keeping.
const NON_DATA_TYPES: [&str; 6] = [
    "TARGETS",
    "TIMESTAMP",
    "MULTIPLE",
    "SAVE_TARGETS",
    "DELETE",
    "INSERT_SELECTION",
];

/// What Skarn keeps of a selection: `max_bytes` for all its types together (and so for each), and
/// `timeout` to read them in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: usize,
    pub timeout: Duration,
}

/// Who owns the selection being kept.
#[derive(Clone, Debug)]
pub enum PersistOwner {
    /// A Wayland client's source.
    Client {
        source: SelectionSource,
        /// The client that set it, when known.
        client: Option<Client>,
        /// The source's object, to hear of its destruction; `None` when it was not seen.
        id: Option<ObjectId>,
    },
    /// An X client, through the XWM, offering these mime types.
    X11 { mime_types: Vec<String> },
}

impl PersistOwner {
    /// The mime types the owner offers.
    pub fn mime_types(&self) -> Vec<String> {
        match self {
            PersistOwner::Client { source, .. } => source.mime_types(),
            PersistOwner::X11 { mime_types } => mime_types.clone(),
        }
    }
}

/// What a compositor must offer for selections to persist.
pub trait PersistHost: Sized + 'static {
    /// The state of the persistence.
    fn persist(&mut self) -> &mut Persist;

    /// The event loop that drains the pipes.
    fn persist_handle(&self) -> LoopHandle<'static, Self>;

    /// What is kept of `target`'s selections, `None` when nothing is.
    fn persist_limits(&self, target: SelectionTarget) -> Option<Limits>;

    /// Whether the selection of `owner` offering `mime_types` may be kept (a secret may not).
    fn persist_wanted(
        &self,
        target: SelectionTarget,
        owner: &PersistOwner,
        mime_types: &[String],
    ) -> bool;

    /// Asks `owner` for `mime_type` of the selection `target` now has, to be written to `fd`
    /// (which is consumed). Whether it was asked.
    fn persist_request(
        &mut self,
        target: SelectionTarget,
        owner: &PersistOwner,
        mime_type: &str,
        fd: OwnedFd,
    ) -> bool;

    /// Makes Skarn the owner of `target` with the selection kept; the owner has gone.
    fn persist_take(&mut self, target: SelectionTarget, selection: OwnedSelection);

    /// Clears `target`: the owner has gone and nothing was kept.
    fn persist_lost(&mut self, target: SelectionTarget);

    /// The client that sent the request being handled, when it is not the keyboard focus' and
    /// known (data-control).
    fn persist_client(&self) -> Option<Client> {
        None
    }
}

/*
 * What was read
 */

/// The types of one selection being read, and the limit they share.
#[derive(Debug)]
pub struct Collect {
    parts: Vec<Part>,
    used: usize,
    max: usize,
}

#[derive(Debug)]
struct Part {
    mime_type: String,
    bytes: Vec<u8>,
    state: PartState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartState {
    Reading,
    /// Read to its end.
    Done,
    /// Over the limit, failed, or timed out.
    Dropped,
}

impl Collect {
    /// Reading `mime_types`, `max` bytes in all.
    pub fn new(mime_types: Vec<String>, max: usize) -> Self {
        Collect {
            parts: mime_types
                .into_iter()
                .map(|mime_type| Part {
                    mime_type,
                    bytes: Vec::new(),
                    state: PartState::Reading,
                })
                .collect(),
            used: 0,
            max,
        }
    }

    /// `chunk` was read of type `index`. False when the type went over the limit and was dropped
    /// (its bytes freed), or was not being read.
    pub fn feed(&mut self, index: usize, chunk: &[u8]) -> bool {
        let used = self.used;
        let Some(part) = self
            .parts
            .get_mut(index)
            .filter(|part| part.state == PartState::Reading)
        else {
            return false;
        };
        if used + chunk.len() > self.max {
            self.used -= part.bytes.len();
            part.bytes = Vec::new();
            part.state = PartState::Dropped;
            return false;
        }
        part.bytes.extend_from_slice(chunk);
        self.used += chunk.len();
        true
    }

    /// Type `index` was read to its end.
    pub fn end(&mut self, index: usize) {
        if let Some(part) = self
            .parts
            .get_mut(index)
            .filter(|part| part.state == PartState::Reading)
        {
            part.state = PartState::Done;
        }
    }

    /// Type `index` failed: its bytes are dropped.
    pub fn fail(&mut self, index: usize) {
        if let Some(part) = self
            .parts
            .get_mut(index)
            .filter(|part| part.state == PartState::Reading)
        {
            self.used -= part.bytes.len();
            part.bytes = Vec::new();
            part.state = PartState::Dropped;
        }
    }

    /// How many types are still being read.
    pub fn pending(&self) -> usize {
        self.parts
            .iter()
            .filter(|part| part.state == PartState::Reading)
            .count()
    }

    /// The bytes held.
    #[cfg(test)]
    pub fn used(&self) -> usize {
        self.used
    }

    /// The selection of the types read to their end and not empty (the others are left out),
    /// types with the same bytes sharing one copy. `None` when no type is left.
    pub fn selection(self) -> Option<OwnedSelection> {
        let mut entries: Vec<(Vec<String>, Arc<[u8]>)> = Vec::new();
        for part in self.parts {
            if part.state != PartState::Done || part.bytes.is_empty() {
                continue;
            }
            match entries
                .iter_mut()
                .find(|(_, bytes)| bytes[..] == part.bytes[..])
            {
                Some((mime_types, _)) => mime_types.push(part.mime_type),
                None => entries.push((vec![part.mime_type], Arc::from(part.bytes))),
            }
        }
        (!entries.is_empty()).then_some(OwnedSelection { id: 0, entries })
    }
}

/// The types worth reading of an offer: no secret's (returns none for an offer that carries
/// [`PASSWORD_HINT`]), no X target that names no data, each once, at most [`MAX_TYPES`], the
/// text and images first (the types a paste asks for).
pub fn choose_types(mime_types: Vec<String>) -> Vec<String> {
    if mime_types
        .iter()
        .any(|mime| mime.eq_ignore_ascii_case(PASSWORD_HINT))
    {
        return Vec::new();
    }
    let mut chosen: Vec<String> = Vec::new();
    for mime in mime_types {
        if mime.is_empty() || NON_DATA_TYPES.contains(&mime.as_str()) || chosen.contains(&mime) {
            continue;
        }
        chosen.push(mime);
    }
    let first = |mime: &String| {
        mime.starts_with("text/") || mime.starts_with("image/") || mime == "UTF8_STRING"
    };
    let (mut first_types, rest): (Vec<String>, Vec<String>) = chosen.into_iter().partition(first);
    first_types.extend(rest);
    first_types.truncate(MAX_TYPES);
    first_types
}

/// Whether the offer `mime_types` of the app `app_id` may be kept: the app is not one of
/// `ignore_apps` (compared without regard to ASCII case) and the offer is not a secret.
pub fn persistable(mime_types: &[String], app_id: Option<&str>, ignore_apps: &[String]) -> bool {
    if mime_types
        .iter()
        .any(|mime| mime.eq_ignore_ascii_case(PASSWORD_HINT))
    {
        return false;
    }
    !app_id.is_some_and(|app_id| {
        ignore_apps
            .iter()
            .any(|ignored| ignored.eq_ignore_ascii_case(app_id))
    })
}

/*
 * The state
 */

/// What is known of one target's selection.
#[derive(Debug, Default)]
struct Slot {
    /// Counts the selections, so that reads and timers of an older one do nothing.
    generation: u64,
    owner: Option<PersistOwner>,
    /// The owner's source was destroyed.
    gone: bool,
    /// Reads of `owner` are due (the seat has the selection now).
    begin: bool,
    held: Held,
    /// The fds being drained and the timer, by the part (the timer last).
    readers: Vec<(usize, RegistrationToken)>,
    timer: Option<RegistrationToken>,
}

#[derive(Debug, Default)]
enum Held {
    /// Nothing is being kept (not wanted, nothing read, or nobody owns the selection).
    #[default]
    Nothing,
    Reading(Collect),
    Ready(OwnedSelection),
}

/// The persistence of both targets.
#[derive(Debug, Default)]
pub struct Persist {
    clipboard: Slot,
    primary: Slot,
    /// The source (and the target) a `set_selection` request being handled names.
    pub(crate) pending: Option<(SelectionTarget, Option<ObjectId>)>,
    /// The client whose request is being handled.
    pub(crate) setter: Option<Client>,
}

impl Persist {
    fn slot(&mut self, target: SelectionTarget) -> &mut Slot {
        match target {
            SelectionTarget::Clipboard => &mut self.clipboard,
            SelectionTarget::Primary => &mut self.primary,
        }
    }

    /// The client whose data-control request is being handled, if any.
    pub fn setter(&self) -> Option<Client> {
        self.setter.clone()
    }

    /// What is held for `target`, for tests: (owner tracked, reads in progress, selection ready).
    #[cfg(test)]
    pub fn state(&self, target: SelectionTarget) -> (bool, bool, bool) {
        let slot = match target {
            SelectionTarget::Clipboard => &self.clipboard,
            SelectionTarget::Primary => &self.primary,
        };
        (
            slot.owner.is_some(),
            matches!(slot.held, Held::Reading(_)),
            matches!(slot.held, Held::Ready(_)),
        )
    }
}

impl Slot {
    /// Forgets the selection: its reads and timer end, its copy is freed.
    fn reset<D: 'static>(&mut self, handle: &LoopHandle<'static, D>) {
        for (_, token) in self.readers.drain(..) {
            handle.remove(token);
        }
        if let Some(timer) = self.timer.take() {
            handle.remove(timer);
        }
        self.generation += 1;
        self.owner = None;
        self.gone = false;
        self.begin = false;
        self.held = Held::Nothing;
    }
}

/*
 * The events
 */

/// Skarn (or a client of Skarn's own) took `target`'s selection from its owner: the copy of the old
/// one goes.
pub fn forget<D: PersistHost>(state: &mut D, target: SelectionTarget) {
    let handle = state.persist_handle();
    state.persist().slot(target).reset(&handle);
}

/// A client took `target`'s selection (`source`), or cleared it (`None`): the old copy goes and,
/// when a source is set and `target` is kept, the new one is tracked. Called from the selection
/// handler's `new_selection`, in the middle of the request, before the seat has the selection:
/// [`SelectionHooks`] starts the reads once the request is done.
pub fn selection_changed<D: PersistHost>(
    state: &mut D,
    target: SelectionTarget,
    source: Option<SelectionSource>,
) {
    let handle = state.persist_handle();
    let limits = state.persist_limits(target);
    let client = state
        .persist()
        .setter
        .clone()
        .or_else(|| state.persist_client());
    let persist = state.persist();
    let id = persist
        .pending
        .take()
        .filter(|(pending, _)| *pending == target)
        .and_then(|(_, id)| id);
    let slot = persist.slot(target);
    slot.reset(&handle);
    let (Some(source), Some(_)) = (source, limits) else {
        return;
    };
    slot.owner = Some(PersistOwner::Client { source, client, id });
    slot.begin = true;
}

/// An X client took `target`'s selection offering `mime_types`; called once the seat has it.
pub fn x11_selection_changed<D: PersistHost>(
    state: &mut D,
    target: SelectionTarget,
    mime_types: Vec<String>,
) {
    let handle = state.persist_handle();
    let limits = state.persist_limits(target);
    let slot = state.persist().slot(target);
    slot.reset(&handle);
    if limits.is_none() {
        return;
    }
    slot.owner = Some(PersistOwner::X11 { mime_types });
    slot.begin = true;
    begin_due(state);
}

/// The X owner of `target`'s selection went away (or cleared it): Skarn takes over with the copy
/// when there is one. Whether it did; false: nothing was kept, the caller clears the selection.
pub fn x11_cleared<D: PersistHost>(state: &mut D, target: SelectionTarget) -> bool {
    let slot = state.persist().slot(target);
    if !matches!(slot.owner, Some(PersistOwner::X11 { .. })) {
        return false;
    }
    take_over(state, target)
}

/// XWayland exited: the X owners of both selections went with it.
pub fn xwayland_gone<D: PersistHost>(state: &mut D) {
    for target in [SelectionTarget::Clipboard, SelectionTarget::Primary] {
        if matches!(
            state.persist().slot(target).owner,
            Some(PersistOwner::X11 { .. })
        ) && !take_over(state, target)
        {
            state.persist_lost(target);
        }
    }
}

/// A selection source was destroyed. If it is the owner of a selection kept, Skarn takes over
/// once the requests being handled are done.
pub fn source_destroyed<D: PersistHost>(state: &mut D, id: ObjectId) {
    for target in [SelectionTarget::Clipboard, SelectionTarget::Primary] {
        let slot = state.persist().slot(target);
        let tracked = matches!(&slot.owner, Some(PersistOwner::Client { id: Some(owner), .. }) if *owner == id);
        if !tracked || slot.gone {
            continue;
        }
        slot.gone = true;
        let generation = slot.generation;
        state
            .persist_handle()
            .insert_idle(move |state: &mut D| owner_gone(state, target, generation));
    }
}

/// The owner of `target`'s selection `generation` is gone: Skarn takes over, with the copy when
/// there is one, with nothing (the selection cleared) when there is none.
fn owner_gone<D: PersistHost>(state: &mut D, target: SelectionTarget, generation: u64) {
    let slot = state.persist().slot(target);
    if slot.generation != generation || !slot.gone {
        return;
    }
    if !take_over(state, target) {
        state.persist_lost(target);
    }
}

/// Ends the tracking of `target` and makes Skarn the owner with what was kept (the types read to
/// their end, when the owner went away before the others were). Whether it did.
fn take_over<D: PersistHost>(state: &mut D, target: SelectionTarget) -> bool {
    let handle = state.persist_handle();
    let slot = state.persist().slot(target);
    let held = std::mem::take(&mut slot.held);
    slot.reset(&handle);
    let selection = match held {
        Held::Ready(selection) => Some(selection),
        // The types that reached their end before the owner went away.
        Held::Reading(collect) => collect.selection(),
        Held::Nothing => None,
    };
    match selection {
        Some(selection) => {
            debug!(
                ?target,
                bytes = selection.len(),
                "the owner of a selection went away; Skarn keeps it"
            );
            state.persist_take(target, selection);
            true
        }
        None => false,
    }
}

/// Starts the reads of every selection whose owner was just noted.
pub fn begin_due<D: PersistHost>(state: &mut D) {
    for target in [SelectionTarget::Clipboard, SelectionTarget::Primary] {
        let slot = state.persist().slot(target);
        if std::mem::take(&mut slot.begin) {
            begin(state, target);
        }
    }
}

/// Asks the owner of `target`'s selection for its types.
fn begin<D: PersistHost>(state: &mut D, target: SelectionTarget) {
    let Some(limits) = state.persist_limits(target) else {
        return;
    };
    let slot = state.persist().slot(target);
    let generation = slot.generation;
    let Some(owner) = slot.owner.clone() else {
        return;
    };
    let offered = owner.mime_types();
    if !state.persist_wanted(target, &owner, &offered) {
        debug!(?target, "a selection not to be kept is not read");
        return;
    }
    let mime_types = choose_types(offered);
    if mime_types.is_empty() {
        return;
    }
    let handle = state.persist_handle();
    let mut collect = Collect::new(mime_types.clone(), limits.max_bytes);
    let mut readers = Vec::new();
    for (index, mime_type) in mime_types.iter().enumerate() {
        let (read, write) = match pipe_with(PipeFlags::CLOEXEC) {
            Ok(pipe) => pipe,
            Err(err) => {
                warn!("cannot make a pipe to keep a selection: {err}");
                collect.fail(index);
                continue;
            }
        };
        if !state.persist_request(target, &owner, mime_type, write) {
            collect.fail(index);
            continue;
        }
        if let Err(err) = super::set_nonblocking(read.as_fd()) {
            debug!("cannot keep a selection type: {err}");
            collect.fail(index);
            continue;
        }
        let mut chunk = vec![0; READ_CHUNK];
        let source = Generic::new(read, Interest::READ, Mode::Level);
        let inserted = handle.insert_source(source, move |_, fd, state: &mut D| {
            Ok(drain(
                state,
                target,
                generation,
                index,
                fd.as_fd(),
                &mut chunk,
            ))
        });
        match inserted {
            Ok(token) => readers.push((index, token)),
            Err(err) => {
                debug!("cannot keep a selection type: {}", err.error);
                collect.fail(index);
            }
        }
    }
    let timer = handle.insert_source(
        Timer::from_duration(limits.timeout),
        move |_, _, state: &mut D| {
            timed_out(state, target, generation);
            TimeoutAction::Drop
        },
    );
    let slot = state.persist().slot(target);
    slot.readers = readers;
    slot.timer = timer.ok();
    slot.held = Held::Reading(collect);
    if slot.held_pending() == 0 {
        finish(state, target);
    }
}

impl Slot {
    fn held_pending(&self) -> usize {
        match &self.held {
            Held::Reading(collect) => collect.pending(),
            _ => 0,
        }
    }
}

/// Reads what is in type `index`'s pipe, as much as the pipe has.
fn drain<D: PersistHost>(
    state: &mut D,
    target: SelectionTarget,
    generation: u64,
    index: usize,
    fd: std::os::fd::BorrowedFd<'_>,
    chunk: &mut [u8],
) -> PostAction {
    let slot = state.persist().slot(target);
    if slot.generation != generation {
        return PostAction::Remove;
    }
    let Held::Reading(collect) = &mut slot.held else {
        return PostAction::Remove;
    };
    loop {
        match rustix::io::read(fd, &mut *chunk) {
            Ok(0) => {
                collect.end(index);
                break;
            }
            Ok(read) => {
                if !collect.feed(index, &chunk[..read]) {
                    debug!("a selection type went over the limit and was dropped");
                    break;
                }
            }
            Err(rustix::io::Errno::AGAIN) => return PostAction::Continue,
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => {
                debug!("a selection type could not be read: {err}");
                collect.fail(index);
                break;
            }
        }
    }
    slot.readers.retain(|(reader, _)| *reader != index);
    if collect.pending() == 0 {
        finish(state, target);
    }
    PostAction::Remove
}

/// The reads of `target`'s selection `generation` took too long: the types still being written
/// are dropped.
fn timed_out<D: PersistHost>(state: &mut D, target: SelectionTarget, generation: u64) {
    let handle = state.persist_handle();
    let slot = state.persist().slot(target);
    slot.timer = None;
    if slot.generation != generation {
        return;
    }
    debug!(
        ?target,
        "the owner of a selection took too long to give it up"
    );
    if let Held::Reading(collect) = &mut slot.held {
        for (index, token) in slot.readers.drain(..) {
            collect.fail(index);
            handle.remove(token);
        }
    }
    finish(state, target);
}

/// Every type was read or dropped: what was read is kept (Ready), or nothing.
fn finish<D: PersistHost>(state: &mut D, target: SelectionTarget) {
    let handle = state.persist_handle();
    let slot = state.persist().slot(target);
    if let Some(timer) = slot.timer.take() {
        handle.remove(timer);
    }
    slot.held = match std::mem::take(&mut slot.held) {
        Held::Reading(collect) => match collect.selection() {
            Some(selection) => Held::Ready(selection),
            None => Held::Nothing,
        },
        held => held,
    };
}

/*
 * The hooks
 */

/// Dispatches the selection devices and sources as Smithay does, noting which source a
/// `set_selection` names (and the client that asks), starting the reads once the seat has the
/// new selection, and hearing of a source's destruction.
pub struct SelectionHooks;

/// `SelectionHooks`' `Dispatch` of the device `$device` (user data `$data`), which Smithay's
/// `$state` handles; `$note` says which selection a request sets and with which source.
macro_rules! device_hooks {
    ($device:ty, $data:ty, $state:ty, $note:expr) => {
        impl<D> ::smithay::reexports::wayland_server::Dispatch<$device, $data, D> for $crate::selection::persist::SelectionHooks
        where
            D: $crate::selection::persist::PersistHost + ::smithay::reexports::wayland_server::Dispatch<$device, $data> + 'static,
            $state: ::smithay::reexports::wayland_server::Dispatch<$device, $data, D>,
        {
            fn request(
                state: &mut D,
                client: &::smithay::reexports::wayland_server::Client,
                resource: &$device,
                request: <$device as ::smithay::reexports::wayland_server::Resource>::Request,
                data: &$data,
                dh: &::smithay::reexports::wayland_server::DisplayHandle,
                init: &mut ::smithay::reexports::wayland_server::DataInit<'_, D>,
            ) {
                let note: fn(&<$device as ::smithay::reexports::wayland_server::Resource>::Request) -> Option<(::smithay::wayland::selection::SelectionTarget, Option<::smithay::reexports::wayland_server::backend::ObjectId>)> = $note;
                let noted = note(&request);
                let persist = $crate::selection::persist::PersistHost::persist(state);
                let (outer_setter, outer_pending) = (persist.setter.replace(client.clone()), persist.pending.take());
                persist.pending = noted;
                <$state as ::smithay::reexports::wayland_server::Dispatch<$device, $data, D>>::request(state, client, resource, request, data, dh, init);
                let persist = $crate::selection::persist::PersistHost::persist(state);
                persist.setter = outer_setter;
                persist.pending = outer_pending;
                // The seat has the selection now, if the request set one.
                $crate::selection::persist::begin_due(state);
            }

            fn destroyed(state: &mut D, client: ::smithay::reexports::wayland_server::backend::ClientId, resource: &$device, data: &$data) {
                <$state as ::smithay::reexports::wayland_server::Dispatch<$device, $data, D>>::destroyed(state, client, resource, data);
            }
        }
    };
}

/// `SelectionHooks`' `Dispatch` of the source `$source`, which Smithay's `$state` handles.
macro_rules! source_hooks {
    ($source:ty, $data:ty, $state:ty) => {
        impl<D> ::smithay::reexports::wayland_server::Dispatch<$source, $data, D> for $crate::selection::persist::SelectionHooks
        where
            D: $crate::selection::persist::PersistHost + ::smithay::reexports::wayland_server::Dispatch<$source, $data> + 'static,
            $state: ::smithay::reexports::wayland_server::Dispatch<$source, $data, D>,
        {
            fn request(
                state: &mut D,
                client: &::smithay::reexports::wayland_server::Client,
                resource: &$source,
                request: <$source as ::smithay::reexports::wayland_server::Resource>::Request,
                data: &$data,
                dh: &::smithay::reexports::wayland_server::DisplayHandle,
                init: &mut ::smithay::reexports::wayland_server::DataInit<'_, D>,
            ) {
                <$state as ::smithay::reexports::wayland_server::Dispatch<$source, $data, D>>::request(state, client, resource, request, data, dh, init);
            }

            fn destroyed(state: &mut D, client: ::smithay::reexports::wayland_server::backend::ClientId, resource: &$source, data: &$data) {
                <$state as ::smithay::reexports::wayland_server::Dispatch<$source, $data, D>>::destroyed(state, client, resource, data);
                $crate::selection::persist::source_destroyed(state, ::smithay::reexports::wayland_server::Resource::id(resource));
            }
        }
    };
}

pub(super) use {device_hooks, source_hooks};
