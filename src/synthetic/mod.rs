//! Synthetic input: key presses, pointer motion, buttons and scrolling that no person made on a
//! device of the seat.
//!
//! Every such event reaches the seat through the one seat pipeline of [`crate::input`]
//! ([`Skarn::keyboard_key`] and the pointer functions beside it), marked
//! [`InputSource::Synthetic`] with the id of the source that made it, so that binds, the dialogs'
//! filter, popup grabs and focus changes treat it as they treat a device's, and so that what
//! differs is decided in one place: a synthetic event is no user activity, switches no virtual
//! terminal, reaches `[binds]` only when asked and never reaches Skarn's dialogs (contract A8, A9;
//! 02 §13).
//!
//! # The core
//!
//! [`SyntheticInput`] is the one policy point for every producer (02 §13.1): each registers a
//! *source* ([`Skarn::synthetic_register`]), and the core
//!
//! * keeps the **gate**: closed while the session is locked (recorded from the hook
//!   [`Skarn::on_lock_changed`]) or one of Skarn's dialogs holds the seat
//!   ([`crate::ui::Ui::is_modal`], followed through [`Skarn::on_modal_changed`]). While it is
//!   closed every press, motion and scroll is refused (the IPC answers `input-blocked`); a release
//!   of what a source holds always goes through, because the seat's own state needs it and a
//!   release cannot type;
//! * remembers the keys and buttons each source pressed and has not released, so that a gate
//!   that closes, a connection that goes and `release-input` release exactly those: a Ctrl held
//!   through the IPC must not reach the lock screen's password field, and a script that dies with
//!   a button down must not leave a drag running;
//! * meters IPC connections with a token bucket ([`IPC_RATE`], [`IPC_BURST`]): a request that
//!   does not fit is refused whole (`rate-limited` with `retry_ms`), so that a tap never loses its
//!   release. Virtual devices get no bucket (wtype sends a whole string at once) but a flood guard
//!   ([`FLOOD_LIMIT`]), whose client is disconnected.
//!
//! A source only ever releases what it pressed itself: a release of a key or button it does not
//! hold is ignored, so that no script can lift a key a person is holding.
//!
//! The IPC's input actions (`pointer-move`, `pointer-move-relative`, `pointer-button`,
//! `pointer-scroll`, `key`, `release-input`) are [`Skarn::synthetic_ipc_action`]: each connection
//! is a source from its first input action until it closes
//! ([`Skarn::on_ipc_connection_closed`]). A `key` with `binds: true` may fire a `[binds]` entry,
//! which then runs with that connection's classes ([`ActionOrigin::SyntheticBind`]), never with
//! a bind's.
//!
//! # Virtual devices
//!
//! `zwp_virtual_keyboard_v1` ([`virtual_keyboard`]) and `zwlr_virtual_pointer_v1`
//! ([`virtual_pointer`]) let unsandboxed programs (wtype, wlrctl, wayvnc, lan-mouse, fcitx5) type
//! and point. Each object is a source of the core, so the gate, the release of what it holds
//! and the flood guard apply to them as to the IPC; unlike the IPC's input they are user
//! activity (someone at a remote desktop is a user, contract A8). Their managers are offered
//! only to regular clients, and only while `[input] virtual_devices` is on
//! ([`Skarn::synthetic_set_virtual_devices`]): turning it off removes the globals, so clients
//! that listed them are told they are gone.
//!
//! # The typist
//!
//! `type` and `send-keys` ([`typist`]) are typed by a Wayland client of Skarn's own, on a thread,
//! through a virtual keyboard with a keymap it generates, so that any character can be typed
//! whatever the user's layout. Its keyboard is a [`SourceKind::Typist`] source: gated and
//! released like the others, but never user activity. A closing gate or a closing connection
//! cancels its jobs.
//!
//! [`keymap`] finds the keys that type a keysym in the seat's keymap, for the `key` action and
//! the headless test control socket.

pub mod keymap;
#[cfg(test)]
mod tests;
pub mod typist;
pub mod virtual_keyboard;
pub mod virtual_pointer;
#[cfg(test)]
pub(crate) mod virtual_tests;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::json;
use skarn_ipc::{
    action::{ButtonState as IpcButtonState, KeyState as IpcKeyState, ScrollSource},
    Action, ActionReply, ClassSet, ErrorCode,
};
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState, TouchSlot},
    input::{
        keyboard::{KeyboardSource, Keycode, SerializedMods},
        pointer::AxisFrame,
    },
    reexports::wayland_server::{
        backend::{ClientId, DisconnectReason, GlobalId, ObjectId},
        Client,
    },
    utils::{Logical, Point},
    wayland::virtual_keyboard::VirtualKeyboardManagerState,
};
use tracing::{debug, info, trace, warn};

use crate::{
    client::{client_role, ClientRole},
    config::parse_chord,
    input::InputSource,
    ipc::{
        actions::{ActionContext, ActionOrigin, ActionStart, IpcError},
        ConnId,
    },
    state::Skarn,
};

/// Identifies a producer of synthetic input (an IPC connection, a virtual keyboard or pointer,
/// Skarn's typist), as the core hands them out.
pub type SyntheticId = u32;

/// Events per second an IPC connection may send through the seat, sustained (02 §13.3)…
pub const IPC_RATE: f64 = 1000.0;
/// …and in a burst. A click is 2 events, a tapped chord 2 × its keys.
pub const IPC_BURST: f64 = 200.0;
/// A virtual keyboard or pointer that sends more events than this within one second is a flood,
/// and its client is disconnected (02 §13.3).
pub const FLOOD_LIMIT: f64 = 20_000.0;
/// The fingers one source may have down at a time.
pub const MAX_TOUCHES: u32 = 16;

/// What produces a source's input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// An IPC connection (`pointer-*`, `key`, `release-input`).
    Ipc(ConnId),
    /// A `zwp_virtual_keyboard_v1` object (wtype, fcitx5, wayvnc, lan-mouse).
    VirtualKeyboard(ObjectId),
    /// A `zwlr_virtual_pointer_v1` object (wlrctl, wayvnc, lan-mouse).
    VirtualPointer(ObjectId),
    /// Skarn's own typist client (`type`, `send-keys`).
    Typist,
    /// A remote desktop session the user allowed (`skarn_remote_session_v1`,
    /// [`crate::portal::remote`]): what the portal's RemoteDesktop sends, and its libei
    /// connections.
    Remote(ObjectId),
    /// One libei connection of such a session (`skarn_remote_session_v1.connect_eis`), by the
    /// session and the connection's number: what one connection holds is released when it goes,
    /// whatever the session's others hold.
    RemoteEis(ObjectId, u32),
}

/// Why the gate is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateReason {
    /// The session is locked.
    Locked,
    /// One of Skarn's dialogs holds the seat (a picker, the screenshot editor, …).
    Dialog,
}

impl GateReason {
    /// The name the IPC reports in `input-blocked`'s `data.reason`.
    pub fn as_str(self) -> &'static str {
        match self {
            GateReason::Locked => "locked",
            GateReason::Dialog => "dialog",
        }
    }
}

/// Why synthetic input was not delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynthError {
    /// The gate is closed.
    Blocked(GateReason),
    /// The source's bucket is empty; it may try again after `retry_ms`.
    RateLimited { retry_ms: u32 },
    /// A client holds the pointer locked: only relative motion reaches it.
    PointerLocked,
    /// No source has this id (it was unregistered).
    NoSuchSource,
}

impl SynthError {
    /// The IPC's answer for it (02 §4.5).
    pub fn to_ipc(self) -> IpcError {
        match self {
            SynthError::Blocked(reason) => {
                let why = match reason {
                    GateReason::Locked => "the session is locked",
                    GateReason::Dialog => "one of Skarn's dialogs is up",
                };
                IpcError::new(ErrorCode::InputBlocked, format!("synthetic input is blocked: {why}"))
                    .with_data(json!({ "reason": reason.as_str() }))
            }
            SynthError::RateLimited { retry_ms } => IpcError::new(
                ErrorCode::RateLimited,
                format!("too much synthetic input: try again in {retry_ms} ms"),
            )
            .with_data(json!({ "retry_ms": retry_ms })),
            SynthError::PointerLocked => IpcError::new(
                ErrorCode::PointerLocked,
                "a client holds the pointer locked: only relative motion moves it",
            ),
            SynthError::NoSuchSource => IpcError::new(ErrorCode::InternalError, "the synthetic input source is gone"),
        }
    }
}

/// A token bucket on an explicit clock: `rate` tokens a second up to `burst`, full at first.
#[derive(Clone, Debug)]
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64, now: Instant) -> TokenBucket {
        TokenBucket {
            rate,
            burst,
            tokens: burst,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.last = now;
    }

    /// Takes `n` tokens at `now`, all or none: `Err` is how long until they are there, in whole
    /// milliseconds (at least 1). More than a burst is taken as a whole burst, so that a request
    /// can always pass once the bucket is full.
    pub fn take(&mut self, n: u32, now: Instant) -> Result<(), u32> {
        self.refill(now);
        let wanted = f64::from(n).min(self.burst);
        if self.tokens >= wanted {
            self.tokens -= wanted;
            return Ok(());
        }
        let wait = (wanted - self.tokens) / self.rate * 1000.0;
        Err((wait.ceil() as u32).max(1))
    }
}

/// Counts a virtual device's events: more than [`FLOOD_LIMIT`] within one second is a flood.
#[derive(Clone, Debug)]
pub struct FloodGuard {
    bucket: Option<TokenBucket>,
}

impl FloodGuard {
    pub fn new() -> FloodGuard {
        FloodGuard { bucket: None }
    }

    /// One event at `now`: `true` when it is one too many.
    pub fn note(&mut self, now: Instant) -> bool {
        let bucket = self
            .bucket
            .get_or_insert_with(|| TokenBucket::new(FLOOD_LIMIT, FLOOD_LIMIT, now));
        bucket.take(1, now).is_err()
    }
}

/// One producer of synthetic input.
#[derive(Debug)]
struct Source {
    kind: SourceKind,
    /// Keys it pressed through the seat and has not released, in the order they went down.
    keys: Vec<Keycode>,
    /// Pointer buttons likewise.
    buttons: Vec<u32>,
    /// The fingers it has down, by its own numbers for them.
    touches: Vec<u32>,
    /// A virtual keyboard's keys that are down (its own key codes).
    vk_keys: Vec<u32>,
    /// A virtual keyboard's modifier mask is not empty (depressed or latched modifiers).
    vk_mods: bool,
    /// Its input is being dropped (the gate is closed): logged once per burst.
    dropping: bool,
    /// IPC connections only.
    bucket: Option<TokenBucket>,
    /// Virtual devices only.
    flood: FloodGuard,
    /// When it last sent something.
    last_event: Option<Instant>,
    /// The classes of the IPC connection at its last request: what a bind its keys fire may use.
    allowed: ClassSet,
}

/// The synthetic-input core in [`Skarn`] (see the [module docs](self)).
#[derive(Debug)]
pub struct SyntheticInput {
    sources: BTreeMap<SyntheticId, Source>,
    next_id: SyntheticId,
    /// The session is locked, as [`Skarn::on_lock_changed`] last said.
    locked: bool,
    /// The gate as [`Skarn::synthetic_refresh`] last saw it: a change to closed releases.
    gate: Result<(), GateReason>,
    /// The seat's keyboard sources of the virtual keyboards, by device id: the keys each holds.
    keyboard_sources: HashMap<String, KeyboardSource>,
    /// The virtual keyboard keymap the seat's keyboard has instead of the configured one.
    active_keymap: Option<ActiveKeymap>,
    /// The virtual-device managers, while `[input] virtual_devices` is on.
    virtual_globals: Option<VirtualGlobals>,
    /// The typist's thread, client and jobs.
    pub(crate) typist: typist::Typist,
}

/// The globals of the virtual keyboard and pointer managers offered to regular clients.
#[derive(Debug)]
struct VirtualGlobals {
    keyboard: VirtualKeyboardManagerState,
    pointer: GlobalId,
}

/// A virtual keyboard's keymap on the seat's keyboard ([`virtual_keyboard`]).
#[derive(Debug)]
struct ActiveKeymap {
    keymap: Arc<str>,
    /// The configured keymap's modifiers when it was replaced: its lock modifiers and layout
    /// group come back with it.
    seat_mods: SerializedMods,
}

impl Source {
    /// A virtual keyboard holds keys or modifiers.
    fn vk_held(&self) -> bool {
        !self.vk_keys.is_empty() || self.vk_mods
    }
}

/// Whether `client` may see the virtual keyboard and pointer managers (while
/// `[input] virtual_devices` is on): regular clients only. Sandboxed applications, the portal's
/// dialogs, the portal and XWayland (whose X clients reach the seat through it) never get them;
/// sway, niri and Hyprland hide them from sandboxed clients too.
pub fn may_use_virtual_devices(client: &Client) -> bool {
    matches!(client_role(client), Some(ClientRole::Regular))
}

impl Default for SyntheticInput {
    fn default() -> SyntheticInput {
        SyntheticInput {
            sources: BTreeMap::new(),
            next_id: 1,
            locked: false,
            gate: Ok(()),
            keyboard_sources: HashMap::new(),
            active_keymap: None,
            virtual_globals: None,
            typist: typist::Typist::default(),
        }
    }
}

impl SyntheticInput {
    /// The source of IPC connection `conn`, if it sent input.
    fn ipc_source(&self, conn: ConnId) -> Option<SyntheticId> {
        self.source_of(&SourceKind::Ipc(conn))
    }

    /// The source registered for `kind`, if there is one.
    pub(crate) fn source_of(&self, kind: &SourceKind) -> Option<SyntheticId> {
        self.sources
            .iter()
            .find(|(_, source)| source.kind == *kind)
            .map(|(id, _)| *id)
    }

    /// Forgets the virtual keyboard keymap on the seat: the configured one was just installed.
    pub(crate) fn forget_virtual_keymap(&mut self) {
        self.active_keymap = None;
    }

    /// The seat's keyboard source of virtual keyboard `device` (its device id).
    fn keyboard_source(&mut self, device: String) -> KeyboardSource {
        *self.keyboard_sources.entry(device).or_insert_with(KeyboardSource::new_auxiliary)
    }

    /// Whether the virtual-device managers are offered now.
    pub(crate) fn virtual_devices(&self) -> bool {
        self.virtual_globals.is_some()
    }

    /// What `id` holds: its keys and buttons.
    #[cfg(test)]
    pub(crate) fn held(&self, id: SyntheticId) -> Option<(Vec<Keycode>, Vec<u32>)> {
        self.sources
            .get(&id)
            .map(|source| (source.keys.clone(), source.buttons.clone()))
    }

    /// Whether `id` holds the key `keycode`.
    pub(crate) fn holds_key(&self, id: SyntheticId, keycode: Keycode) -> bool {
        self.sources.get(&id).is_some_and(|source| source.keys.contains(&keycode))
    }

    /// How many sources there are.
    #[cfg(test)]
    pub(crate) fn sources(&self) -> usize {
        self.sources.len()
    }

    /// Whether finger `slot` of `id` is down.
    pub(crate) fn holds_touch(&self, id: SyntheticId, slot: u32) -> bool {
        self.sources.get(&id).is_some_and(|source| source.touches.contains(&slot))
    }
}

/// The seat's slot of finger `slot` of source `id`: apart from every touchscreen's fingers
/// (libinput numbers them from 0) and from every other source's.
fn seat_slot(id: SyntheticId, slot: u32) -> TouchSlot {
    Some(0x4000_0000 | ((id & 0x00ff_ffff) << 4) | (slot % MAX_TOUCHES)).into()
}

/// The key events of a stroke: its modifiers, then its key.
struct Stroke {
    keycode: Keycode,
    mods: Vec<Keycode>,
}

impl Skarn {
    /// Registers a producer of synthetic input.
    pub fn synthetic_register(&mut self, kind: SourceKind) -> SyntheticId {
        let core = &mut self.synthetic;
        let id = core.next_id;
        core.next_id = core.next_id.wrapping_add(1).max(1);
        let bucket = matches!(kind, SourceKind::Ipc(_)).then(|| TokenBucket::new(IPC_RATE, IPC_BURST, Instant::now()));
        debug!(id, ?kind, "synthetic input source registered");
        core.sources.insert(
            id,
            Source {
                kind,
                keys: Vec::new(),
                buttons: Vec::new(),
                touches: Vec::new(),
                vk_keys: Vec::new(),
                vk_mods: false,
                dropping: false,
                bucket,
                flood: FloodGuard::new(),
                last_event: None,
                allowed: ClassSet::NONE,
            },
        );
        id
    }

    /// Releases what the source holds, then forgets it.
    pub fn synthetic_unregister(&mut self, id: SyntheticId) {
        self.synthetic_release_all(id);
        if let Some(source) = self.synthetic.sources.remove(&id) {
            debug!(id, kind = ?source.kind, "synthetic input source gone");
        }
    }

    /// Why the gate is closed now, if it is: the session is locked, or one of Skarn's dialogs
    /// holds the seat (the screenshot editor is one).
    pub fn synthetic_gate(&self) -> Result<(), GateReason> {
        if self.synthetic.locked || self.is_locked() {
            Err(GateReason::Locked)
        } else if self.ui.is_modal() {
            Err(GateReason::Dialog)
        } else {
            Ok(())
        }
    }

    /// Checks the source exists and the gate is open for a press, motion or scroll of it.
    fn synthetic_admit(&mut self, id: SyntheticId) -> Result<(), SynthError> {
        let source = self.synthetic.sources.get_mut(&id).ok_or(SynthError::NoSuchSource)?;
        source.last_event = Some(Instant::now());
        self.synthetic_gate().map_err(SynthError::Blocked)
    }

    /// The milliseconds clients are given as an event's time.
    fn synthetic_time_msec(&self) -> u32 {
        self.clock.now().as_millis()
    }

    /// A key of source `id` goes down or up through the seat. A press is refused while the gate
    /// is closed; a release goes through only for a key the source holds, and is then always
    /// delivered. `binds` lets the key filter match `[binds]` and global shortcuts.
    pub fn synthetic_key(
        &mut self,
        id: SyntheticId,
        keycode: Keycode,
        pressed: bool,
        binds: bool,
    ) -> Result<(), SynthError> {
        let time = self.synthetic_time_msec();
        let source = InputSource::Synthetic(id);
        if pressed {
            self.synthetic_admit(id)?;
            let held = &mut self
                .synthetic
                .sources
                .get_mut(&id)
                .ok_or(SynthError::NoSuchSource)?
                .keys;
            if held.contains(&keycode) {
                return Ok(());
            }
            held.push(keycode);
            self.keyboard_key(keycode, KeyState::Pressed, time, None, source, binds);
        } else {
            let held = &mut self
                .synthetic
                .sources
                .get_mut(&id)
                .ok_or(SynthError::NoSuchSource)?
                .keys;
            let Some(index) = held.iter().position(|key| *key == keycode) else {
                trace!(
                    id,
                    ?keycode,
                    "synthetic release of a key the source does not hold: ignored"
                );
                return Ok(());
            };
            held.remove(index);
            self.keyboard_key(keycode, KeyState::Released, time, None, source, binds);
        }
        Ok(())
    }

    /// Relative pointer motion of source `id` (relative-pointer clients get it too).
    pub fn synthetic_motion(&mut self, id: SyntheticId, delta: Point<f64, Logical>) -> Result<(), SynthError> {
        self.synthetic_admit(id)?;
        let time_usec = Duration::from(self.clock.now()).as_micros() as u64;
        self.pointer_motion_relative(delta, delta, time_usec, InputSource::Synthetic(id));
        Ok(())
    }

    /// Puts the pointer at `to` (global logical coordinates; off every output it goes to the
    /// nearest point on one). `PointerLocked` while a client holds the pointer locked.
    pub fn synthetic_motion_absolute(&mut self, id: SyntheticId, to: Point<f64, Logical>) -> Result<(), SynthError> {
        self.synthetic_admit(id)?;
        if self
            .active_pointer_constraint()
            .is_some_and(|constraint| constraint.locked)
        {
            return Err(SynthError::PointerLocked);
        }
        let time = self.synthetic_time_msec();
        self.pointer_motion_to(to, time, InputSource::Synthetic(id));
        Ok(())
    }

    /// A pointer button (a Linux input code) of source `id` goes down or up, with the same rules
    /// as keys ([`Skarn::synthetic_key`]).
    pub fn synthetic_button(&mut self, id: SyntheticId, button: u32, pressed: bool) -> Result<(), SynthError> {
        let time = self.synthetic_time_msec();
        if pressed {
            self.synthetic_admit(id)?;
            let held = &mut self
                .synthetic
                .sources
                .get_mut(&id)
                .ok_or(SynthError::NoSuchSource)?
                .buttons;
            if held.contains(&button) {
                return Ok(());
            }
            held.push(button);
            self.pointer_button(button, ButtonState::Pressed, time, InputSource::Synthetic(id));
        } else {
            let held = &mut self
                .synthetic
                .sources
                .get_mut(&id)
                .ok_or(SynthError::NoSuchSource)?
                .buttons;
            let Some(index) = held.iter().position(|held| *held == button) else {
                trace!(
                    id,
                    button,
                    "synthetic release of a button the source does not hold: ignored"
                );
                return Ok(());
            };
            held.remove(index);
            self.pointer_button(button, ButtonState::Released, time, InputSource::Synthetic(id));
        }
        Ok(())
    }

    /// A scroll of source `id` for the client under the pointer.
    pub fn synthetic_axis(&mut self, id: SyntheticId, frame: AxisFrame) -> Result<(), SynthError> {
        self.synthetic_admit(id)?;
        self.pointer_axis(frame, InputSource::Synthetic(id));
        Ok(())
    }

    /// Finger `slot` of source `id` goes down at `at` (global logical coordinates), or moves
    /// there when it is down already. The seat must have a touchscreen
    /// ([`Skarn::touch_set_virtual`]); a `slot` past [`MAX_TOUCHES`] is ignored.
    pub fn synthetic_touch(&mut self, id: SyntheticId, slot: u32, at: Point<f64, Logical>) -> Result<(), SynthError> {
        self.synthetic_admit(id)?;
        if slot >= MAX_TOUCHES {
            trace!(id, slot, "synthetic finger past the last slot: ignored");
            return Ok(());
        }
        let time = self.synthetic_time_msec();
        let touches = &mut self
            .synthetic
            .sources
            .get_mut(&id)
            .ok_or(SynthError::NoSuchSource)?
            .touches;
        if touches.contains(&slot) {
            self.touch_motion(seat_slot(id, slot), at, time, InputSource::Synthetic(id));
        } else {
            touches.push(slot);
            self.touch_down(seat_slot(id, slot), at, time, InputSource::Synthetic(id));
        }
        Ok(())
    }

    /// Finger `slot` of source `id` lifts: always delivered for a finger the source has down,
    /// ignored for any other.
    pub fn synthetic_touch_up(&mut self, id: SyntheticId, slot: u32) -> Result<(), SynthError> {
        self.synthetic_touch_end(id, slot, false)
    }

    /// Finger `slot` of source `id` was no touch after all (the sender took it back): the
    /// application is told so, under the rules of [`Skarn::synthetic_touch_up`].
    pub fn synthetic_touch_cancel(&mut self, id: SyntheticId, slot: u32) -> Result<(), SynthError> {
        self.synthetic_touch_end(id, slot, true)
    }

    fn synthetic_touch_end(&mut self, id: SyntheticId, slot: u32, cancelled: bool) -> Result<(), SynthError> {
        let touches = &mut self
            .synthetic
            .sources
            .get_mut(&id)
            .ok_or(SynthError::NoSuchSource)?
            .touches;
        let Some(index) = touches.iter().position(|held| *held == slot) else {
            return Ok(());
        };
        touches.remove(index);
        let time = self.synthetic_time_msec();
        if cancelled {
            self.touch_cancel(seat_slot(id, slot), time, InputSource::Synthetic(id));
        } else {
            self.touch_up(seat_slot(id, slot), time, InputSource::Synthetic(id));
        }
        Ok(())
    }

    /// A scroll of source `id` by `dx` and `dy`: with `discrete` the notches of a wheel (1.0 is
    /// one notch down or right), otherwise the logical pixels a finger moved on a touchpad.
    pub(crate) fn synthetic_scroll(&mut self, id: SyntheticId, dx: f64, dy: f64, discrete: bool) -> Result<(), SynthError> {
        let source = if discrete { ScrollSource::Wheel } else { ScrollSource::Finger };
        let frame = scroll_frame(self.synthetic_time_msec(), dx, dy, discrete, source);
        self.synthetic_axis(id, frame)
    }

    /// The fingers of source `id` left the touchpad: its scroll ends on both axes, and what was
    /// scrolled may go on by itself (kinetic scrolling).
    pub(crate) fn synthetic_scroll_stop(&mut self, id: SyntheticId) -> Result<(), SynthError> {
        let time = smithay::backend::input::InputTime::from_millis(self.synthetic_time_msec());
        let frame = AxisFrame::new(time)
            .source(AxisSource::Finger)
            .stop(Axis::Horizontal)
            .stop(Axis::Vertical);
        self.synthetic_axis(id, frame)
    }

    /// Releases every key (last pressed first) and button source `id` holds.
    pub fn synthetic_release_all(&mut self, id: SyntheticId) {
        // Forced cleanup is cancellation, never a user-requested release action.
        self.release_binds.retain(|(_, _, owner, _)| *owner != InputSource::Synthetic(id));
        let Some(source) = self.synthetic.sources.get_mut(&id) else {
            return;
        };
        let keys = std::mem::take(&mut source.keys);
        let buttons = std::mem::take(&mut source.buttons);
        let touches = std::mem::take(&mut source.touches);
        if keys.is_empty() && buttons.is_empty() && touches.is_empty() {
            return;
        }
        debug!(
            id,
            keys = keys.len(),
            buttons = buttons.len(),
            touches = touches.len(),
            "releasing synthetic input"
        );
        let time = self.synthetic_time_msec();
        // A finger nobody lifted is no tap: the application hears it was none.
        for slot in touches {
            self.touch_cancel(seat_slot(id, slot), time, InputSource::Synthetic(id));
        }
        self.touch_frame();
        for keycode in keys.into_iter().rev() {
            self.keyboard_key(
                keycode,
                KeyState::Released,
                time,
                None,
                InputSource::Synthetic(id),
                false,
            );
        }
        for button in buttons.into_iter().rev() {
            self.pointer_button(button, ButtonState::Released, time, InputSource::Synthetic(id));
        }
    }

    /// Once per loop turn (from [`Skarn::ipc_refresh`]) and from the hooks of the lock and the
    /// dialogs: when the gate went from open to closed, every source's keys and buttons are
    /// released, and the keys and modifiers of the virtual keyboards. Nothing else happens while
    /// the gate stays as it was.
    pub fn synthetic_refresh(&mut self) {
        let gate = self.synthetic_gate();
        let was = std::mem::replace(&mut self.synthetic.gate, gate);
        if let (Ok(()), Err(reason)) = (was, gate) {
            debug!(
                ?reason,
                "the synthetic-input gate closed: releasing what the sources hold"
            );
            let mut virtual_held = false;
            let ids: Vec<SyntheticId> = self.synthetic.sources.keys().copied().collect();
            for id in ids {
                if let Some(source) = self.synthetic.sources.get_mut(&id) {
                    // The virtual keyboard's own releases, when they come, are of keys it no
                    // longer holds.
                    virtual_held |= source.vk_held();
                    source.vk_keys.clear();
                    source.vk_mods = false;
                }
                self.synthetic_release_all(id);
            }
            if virtual_held {
                self.synthetic_release_virtual_keyboards();
            }
            self.typist_gate_closed(reason);
        }
    }

    /// Releases the keys the virtual keyboards hold on the seat, and drops the modifiers they set
    /// with the configured keymap's return.
    fn synthetic_release_virtual_keyboards(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let sources: Vec<KeyboardSource> = self.synthetic.keyboard_sources.values().copied().collect();
        for source in sources {
            keyboard.release_source(self, source);
        }
        self.synthetic_restore_keymap();
    }

    /// Offers or withdraws the virtual keyboard and pointer managers (`[input] virtual_devices`).
    /// Withdrawn globals are removed, so clients that listed them are told they are gone; the
    /// devices clients made already keep working until they are destroyed.
    pub fn synthetic_set_virtual_devices(&mut self, enabled: bool) {
        match (&self.synthetic.virtual_globals, enabled) {
            (None, true) => {
                let dh = &self.display_handle;
                let keyboard = VirtualKeyboardManagerState::new::<Skarn, _>(dh, may_use_virtual_devices);
                let pointer = virtual_pointer::create_manager(dh);
                self.synthetic.virtual_globals = Some(VirtualGlobals { keyboard, pointer });
                info!("virtual keyboards and pointers are offered to unsandboxed clients");
            }
            (Some(_), false) => {
                if let Some(globals) = self.synthetic.virtual_globals.take() {
                    self.display_handle.remove_global::<Skarn>(globals.keyboard.global());
                    self.display_handle.remove_global::<Skarn>(globals.pointer);
                }
                info!("virtual keyboards and pointers are no longer offered");
            }
            _ => {}
        }
    }

    /// Counts one request of virtual device `id` against its flood guard. A flood (more than
    /// [`FLOOD_LIMIT`] within one second) disconnects `client` and answers `true`: the request
    /// is not to be handled.
    pub(crate) fn synthetic_flood(&mut self, id: SyntheticId, client: ClientId) -> bool {
        if !self.synthetic_flooded(id) {
            return false;
        }
        warn!(
            ?client,
            id,
            "a virtual input device sent more than {FLOOD_LIMIT} events within a second: disconnecting its client"
        );
        self.display_handle
            .backend_handle()
            .kill_client(client, DisconnectReason::ConnectionClosed);
        true
    }

    /// Counts one event of source `id` against its flood guard, and says whether it is one too
    /// many (more than [`FLOOD_LIMIT`] within one second). What then happens to the sender is the
    /// caller's: a remote desktop session is ended, not the portal that carries it.
    pub(crate) fn synthetic_flooded(&mut self, id: SyntheticId) -> bool {
        self.synthetic
            .sources
            .get_mut(&id)
            .is_some_and(|source| source.flood.note(Instant::now()))
    }

    /// Input of virtual device `id` was dropped (`reason`): logged once per burst.
    pub(crate) fn synthetic_dropped(&mut self, id: SyntheticId, reason: SynthError) {
        let Some(source) = self.synthetic.sources.get_mut(&id) else {
            return;
        };
        source.last_event = Some(Instant::now());
        if !std::mem::replace(&mut source.dropping, true) {
            debug!(id, kind = ?source.kind, ?reason, "dropping a virtual device's input");
        }
    }

    /// Input of virtual device `id` was delivered: the next drop starts a new burst.
    pub(crate) fn synthetic_delivered(&mut self, id: SyntheticId) {
        if let Some(source) = self.synthetic.sources.get_mut(&id) {
            source.dropping = false;
        }
    }

    /// Records the session lock for the gate (the hook [`Skarn::on_lock_changed`]) and releases
    /// what the sources hold if that closed it.
    pub(crate) fn synthetic_lock_changed(&mut self, locked: bool) {
        self.synthetic.locked = locked;
        self.synthetic_refresh();
    }

    /// IPC connection `conn` closed: what it held is released and its source forgotten, and its
    /// typist job is cancelled.
    pub(crate) fn synthetic_ipc_closed(&mut self, conn: ConnId) {
        if let Some(id) = self.synthetic.ipc_source(conn) {
            self.synthetic_unregister(id);
        }
        self.typist_connection_closed(conn);
    }

    /// Who runs a `[binds]` entry a key of `source` fired, and what it may use: a bind pressed on
    /// a keyboard may use everything, one an IPC key fired only what its connection may
    /// (02 §13.2 rule 6). The other kinds of source never reach the binds (the key filter is not
    /// on their path); if one did, it would get nothing. An id the core never handed out comes
    /// from Skarn's own code driving the seat functions directly (their tests), which is trusted
    /// as a bind is.
    pub(crate) fn bind_context(&self, source: InputSource) -> ActionContext {
        let InputSource::Synthetic(id) = source else {
            return ActionContext::bind();
        };
        match self.synthetic.sources.get(&id) {
            Some(Source {
                kind: SourceKind::Ipc(conn),
                allowed,
                ..
            }) => ActionContext {
                origin: ActionOrigin::SyntheticBind { conn: *conn },
                allowed: *allowed,
            },
            Some(_) => ActionContext {
                origin: ActionOrigin::Bind,
                allowed: ClassSet::NONE,
            },
            None => ActionContext::bind(),
        }
    }

    /// Takes `events` from source `id`'s bucket, all or none (IPC sources; others have none).
    fn synthetic_charge(&mut self, id: SyntheticId, events: u32, now: Instant) -> Result<(), SynthError> {
        let source = self.synthetic.sources.get_mut(&id).ok_or(SynthError::NoSuchSource)?;
        match source.bucket.as_mut() {
            Some(bucket) if events > 0 => bucket
                .take(events, now)
                .map_err(|retry_ms| SynthError::RateLimited { retry_ms }),
            _ => Ok(()),
        }
    }

    /// The IPC's synthetic-input actions (`pointer-move`, `pointer-move-relative`,
    /// `pointer-button`, `pointer-scroll`, `key`, `release-input`; 02 §9.3) for the connection
    /// `ctx` names. A request is checked whole before any of it is delivered: the gate for
    /// presses, motion and scrolling, then the connection's bucket.
    pub fn synthetic_ipc_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart {
        let ActionOrigin::Ipc { conn, .. } = &ctx.origin else {
            return ActionStart::Done(Err(IpcError::new(
                ErrorCode::InvalidParams,
                format!("`{}` is for the IPC only", action.name()),
            )));
        };
        let id = match self.synthetic.ipc_source(*conn) {
            Some(id) => id,
            None => self.synthetic_register(SourceKind::Ipc(*conn)),
        };
        if let Some(source) = self.synthetic.sources.get_mut(&id) {
            // A reload applies to the next request, as the server's class check does.
            source.allowed = ctx.allowed;
        }
        ActionStart::Done(self.synthetic_ipc_input(id, action).map(|()| ActionReply::default()))
    }

    fn synthetic_ipc_input(&mut self, id: SyntheticId, action: &Action) -> Result<(), IpcError> {
        let now = Instant::now();
        let finite = |values: &[f64]| {
            if values.iter().all(|value| value.is_finite()) {
                Ok(())
            } else {
                Err(IpcError::new(
                    ErrorCode::InvalidParams,
                    "coordinates must be finite numbers",
                ))
            }
        };
        let blocked = |this: &Skarn| {
            this.synthetic_gate()
                .map_err(|reason| SynthError::Blocked(reason).to_ipc())
        };
        match action {
            Action::PointerMove { x, y } => {
                finite(&[*x, *y])?;
                blocked(self)?;
                self.synthetic_charge(id, 1, now).map_err(SynthError::to_ipc)?;
                self.synthetic_motion_absolute(id, (*x, *y).into())
                    .map_err(SynthError::to_ipc)
            }
            Action::PointerMoveRelative { dx, dy } => {
                finite(&[*dx, *dy])?;
                blocked(self)?;
                self.synthetic_charge(id, 1, now).map_err(SynthError::to_ipc)?;
                self.synthetic_motion(id, (*dx, *dy).into()).map_err(SynthError::to_ipc)
            }
            Action::PointerButton { button, state } => {
                let code = button.code();
                let events = match state {
                    IpcButtonState::Press => 1,
                    IpcButtonState::Click => 2,
                    IpcButtonState::Release => 0,
                };
                if events > 0 {
                    blocked(self)?;
                }
                self.synthetic_charge(id, events, now).map_err(SynthError::to_ipc)?;
                match state {
                    IpcButtonState::Press => self.synthetic_button(id, code, true),
                    IpcButtonState::Release => self.synthetic_button(id, code, false),
                    IpcButtonState::Click => self
                        .synthetic_button(id, code, true)
                        .and_then(|()| self.synthetic_button(id, code, false)),
                }
                .map_err(SynthError::to_ipc)
            }
            Action::PointerScroll {
                dx,
                dy,
                discrete,
                source,
            } => {
                finite(&[*dx, *dy])?;
                blocked(self)?;
                self.synthetic_charge(id, 1, now).map_err(SynthError::to_ipc)?;
                let frame = scroll_frame(self.synthetic_time_msec(), *dx, *dy, *discrete, *source);
                self.synthetic_axis(id, frame).map_err(SynthError::to_ipc)
            }
            Action::Key {
                key,
                code,
                state,
                binds,
            } => {
                if *state != IpcKeyState::Release {
                    blocked(self)?;
                }
                let stroke = self.synthetic_stroke(key.as_deref(), *code)?;
                self.synthetic_ipc_key(id, &stroke, *state, *binds, now)
            }
            Action::ReleaseInput {} => {
                self.synthetic_release_all(id);
                Ok(())
            }
            _ => Err(IpcError::new(
                ErrorCode::InternalError,
                format!("`{}` is not a synthetic-input action", action.name()),
            )),
        }
    }

    /// The keys a `key` action names: `code` (an evdev code) alone, or `key` (a chord or keysym
    /// name) as the seat's current keymap and layout type it (02 §13.5).
    fn synthetic_stroke(&mut self, key: Option<&str>, code: Option<u32>) -> Result<Stroke, IpcError> {
        if let Some(code) = code {
            let keycode = code
                .checked_add(8)
                .ok_or_else(|| IpcError::new(ErrorCode::InvalidParams, format!("no key has the code {code}")))?;
            return Ok(Stroke {
                keycode: Keycode::new(keycode),
                mods: Vec::new(),
            });
        }
        let key = key.ok_or_else(|| IpcError::new(ErrorCode::InvalidParams, "key needs `key` or `code`"))?;
        let chord = parse_chord(key).map_err(|err| IpcError::new(ErrorCode::InvalidParams, err))?;
        let resolved = self
            .with_seat_keymap(|keymap, layout| keymap::resolve_chord(keymap, layout, &chord))
            .ok_or_else(|| IpcError::new(ErrorCode::UnmappedKey, "the seat has no keyboard"))?;
        let stroke = resolved.map_err(|unmapped| {
            IpcError::new(
                ErrorCode::UnmappedKey,
                format!("{unmapped} (`send-keys` types keys with a keymap of its own)"),
            )
        })?;
        Ok(Stroke {
            keycode: stroke.keycode,
            mods: stroke.mods,
        })
    }

    /// Sends `stroke` as `state` asks: `tap` is the modifiers down, the key down and up, the
    /// modifiers up in reverse order; `press` leaves the modifiers and the key held; `release`
    /// lifts the key, then the stroke's modifiers the source holds. Modifiers the source holds
    /// already are neither pressed again nor lifted by a tap.
    fn synthetic_ipc_key(
        &mut self,
        id: SyntheticId,
        stroke: &Stroke,
        state: IpcKeyState,
        binds: bool,
        now: Instant,
    ) -> Result<(), IpcError> {
        let held = self
            .synthetic
            .sources
            .get(&id)
            .map(|source| source.keys.clone())
            .unwrap_or_default();
        let fresh: Vec<Keycode> = stroke.mods.iter().copied().filter(|key| !held.contains(key)).collect();
        let presses = fresh.len() as u32 + 1;
        let events = match state {
            IpcKeyState::Tap => 2 * presses,
            IpcKeyState::Press => presses,
            IpcKeyState::Release => 0,
        };
        self.synthetic_charge(id, events, now).map_err(SynthError::to_ipc)?;
        let mut result = Ok(());
        let mut note = |step: Result<(), SynthError>| {
            if let (Ok(()), Err(err)) = (&result, step) {
                result = Err(err);
            }
        };
        match state {
            IpcKeyState::Tap => {
                for &key in &fresh {
                    note(self.synthetic_key(id, key, true, binds));
                }
                note(self.synthetic_key(id, stroke.keycode, true, binds));
                // Releases go through whatever the press did (a bind may have closed the gate).
                note(self.synthetic_key(id, stroke.keycode, false, binds));
                for &key in fresh.iter().rev() {
                    note(self.synthetic_key(id, key, false, binds));
                }
            }
            IpcKeyState::Press => {
                for &key in &fresh {
                    note(self.synthetic_key(id, key, true, binds));
                }
                note(self.synthetic_key(id, stroke.keycode, true, binds));
            }
            IpcKeyState::Release => {
                note(self.synthetic_key(id, stroke.keycode, false, binds));
                for &key in stroke.mods.iter().rev() {
                    note(self.synthetic_key(id, key, false, binds));
                }
            }
        }
        result.map_err(SynthError::to_ipc)
    }
}

/// The scroll of `pointer-scroll`: with `discrete`, `dx` and `dy` count notches (1.0 = one notch
/// down or right = 15 logical pixels and v120 120, as libinput's wheels are mapped,
/// [`crate::input`]); otherwise logical pixels.
fn scroll_frame(time: u32, dx: f64, dy: f64, discrete: bool, source: ScrollSource) -> AxisFrame {
    let source = match source {
        ScrollSource::Wheel => AxisSource::Wheel,
        ScrollSource::Finger => AxisSource::Finger,
        ScrollSource::Continuous => AxisSource::Continuous,
    };
    let mut frame = AxisFrame::new(smithay::backend::input::InputTime::from_millis(time)).source(source);
    for (axis, amount) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
        if amount == 0.0 {
            continue;
        }
        if discrete {
            frame = frame.value(axis, amount * 15.0);
            frame = frame.v120(axis, (amount * 120.0).round() as i32);
        } else {
            frame = frame.value(axis, amount);
        }
    }
    frame
}
