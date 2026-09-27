//! The typist: the IPC's `type` and `send-keys` (02 §13.6).
//!
//! `key` types with the seat's keymap, so it can only type what the user's layout has, and what
//! it types depends on Caps Lock and the active group. `type` and `send-keys` must type any
//! character (`€` on a US layout, an emoji) and mean the same whatever the layout, so they use
//! wtype's method: a keymap generated for the job, uploaded through `zwp_virtual_keyboard_v1`,
//! whose keys each type one of the job's keysyms. Smithay already switches the focused client
//! between a virtual keyboard's keymap and the seat's as keys from either arrive, but only for a
//! real client (its `send_keymap` is crate-private). So Skarn runs a client of its own:
//!
//! * **The client** is inserted over a socket pair with [`ClientRole::Typist`], at the first
//!   job. It sees a virtual keyboard manager of its own ([`may_use_typist_keyboard`]), which
//!   exists whatever `[input] virtual_devices` says, and nothing privileged (it is `Denied` for
//!   capture and the toplevel list). Its keyboard is the core's [`SourceKind::Typist`] source
//!   ([`super::virtual_keyboard`]): gated like any virtual keyboard, but never user activity,
//!   so a script typing neither keeps the session awake nor lights the screens (contract A8).
//! * **The thread** `skarn-typist` speaks Wayland on the other end of the pair with blocking
//!   round trips, which the main loop serves like any client's, and sleeps between keys. The main
//!   thread never waits for it: it sends jobs through an `mpsc` channel and hears back through a
//!   calloop channel (00 §1.1). After a job's last key the thread makes a round trip before it
//!   reports, so every key has been handled by the time the main thread hears the job is done.
//! * **Jobs** queue on the main thread (at most [`MAX_JOBS`], one per connection) and go to the
//!   thread one at a time, so that a job for another `window` moves the keyboard focus exactly
//!   while its keys are typed: the focus goes to the window before the job is sent and comes back
//!   after it is done, unless something else moved it meanwhile.
//! * **Cancelling.** A connection that closes cancels its job; the synthetic-input gate closing
//!   (the session locks, one of Skarn's dialogs opens) cancels every job with `input-blocked`.
//!   The thread notices between two events, releases the key and the modifiers it holds, and
//!   reports; the job is answered then.
//!
//! A job's keymaps ([`plan`]) have the four modifiers on their first keycodes and the job's
//! keysyms in first-use order after them, at most [`KEYS_PER_KEYMAP`] each: X11's keycodes end
//! at 255, and XWayland applies the keymap to X clients. A longer job is typed in chunks, each
//! with its own keymap.
//!
//! Each switch between the typist's keymap and the physical keyboard's makes Smithay send a
//! keymap to the focused client, and XWayland remaps its X keyboard: wtype does the same on
//! every compositor. Two virtual keyboards typing at the same moment interfere, because Smithay
//! keeps one keymap state per seat for all of them (02 §23).

use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::File,
    io::{self, Write as _},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use skarn_ipc::{action::KeySeq, Action, ActionReply, ErrorCode};
use smithay::{
    desktop::Window,
    input::keyboard::{xkb, Keysym},
    reexports::{
        calloop::channel,
        wayland_server::{
            backend::{DisconnectReason, ObjectId},
            Client,
        },
    },
    utils::{IsAlive, SERIAL_COUNTER},
    wayland::virtual_keyboard::VirtualKeyboardManagerState,
};
use tracing::{debug, warn};
use wayland_client::{
    backend::WaylandError,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{
        wl_keyboard::KeymapFormat,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
    },
    Connection, EventQueue, QueueHandle,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

use super::{GateReason, SynthError};
use crate::{
    capture::policy::may_use_typist_keyboard,
    client::{ClientRole, ClientState},
    config::parse_chord,
    ipc::{
        actions::{ActionContext, ActionOrigin, ActionStart, IpcError},
        ConnId, JobId,
    },
    state::{KeyboardFocusTarget, Skarn},
};

#[cfg(test)]
#[path = "typist_tests.rs"]
mod tests;

/// The longest `type` text, in bytes.
pub const MAX_TEXT_BYTES: usize = 4096;
/// The most chords one `send-keys` sends.
pub const MAX_CHORDS: usize = 64;
/// The most jobs waiting for the typist or being typed; one more is `busy`.
pub const MAX_JOBS: usize = 16;
/// The pause after each key event when a request names none, in milliseconds.
pub const DEFAULT_DELAY_MS: u32 = 2;
/// The longest pause a request may ask for, in milliseconds.
pub const MAX_DELAY_MS: u32 = 200;

/// The first and last keycodes of a generated keymap: X11's range (keycode 8 is none).
const FIRST_KEYCODE: u32 = 9;
const LAST_KEYCODE: u32 = 255;

/// Modifier masks of `zwp_virtual_keyboard_v1.modifiers`: xkb's real modifiers, whose bits are
/// the same in every keymap.
pub const MOD_SHIFT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x4;
pub const MOD_ALT: u32 = 0x8;
pub const MOD_SUPER: u32 = 0x40;

/// The modifier keys on the first keycodes of every generated keymap: their keysym and the real
/// modifier they are mapped to.
const MODIFIER_KEYS: [(&str, &str); 4] = [
    ("Shift_L", "Shift"),
    ("Control_L", "Control"),
    ("Alt_L", "Mod1"),
    ("Super_L", "Mod4"),
];

/// The keysyms one generated keymap holds besides its modifiers.
pub const KEYS_PER_KEYMAP: usize = (LAST_KEYCODE - FIRST_KEYCODE + 1) as usize - MODIFIER_KEYS.len();

/// The typist's state in [`super::SyntheticInput`].
#[derive(Debug, Default)]
pub struct Typist {
    /// The thread and its client, once a job needed them.
    link: Option<Link>,
    /// The virtual keyboard manager only the typist sees, created with the first link.
    manager: Option<VirtualKeyboardManagerState>,
    /// Links made so far: the one an event of the thread's channel belongs to.
    generation: u64,
    /// Jobs waiting for the one being typed.
    queue: VecDeque<Queued>,
    /// The job the thread is typing.
    running: Option<Running>,
    /// The typist's `zwp_virtual_keyboard_v1`, once it sent a request: the core's
    /// [`super::SourceKind::Typist`] source.
    pub(crate) keyboard: Option<ObjectId>,
    /// Every job answered, in order, for the tests.
    #[cfg(test)]
    pub(crate) finished: Vec<(JobId, Result<(), IpcError>)>,
}

/// The typist's thread and client.
#[derive(Debug)]
struct Link {
    commands: mpsc::Sender<TypistJob>,
    client: Client,
    generation: u64,
}

/// A job waiting for the typist.
#[derive(Debug)]
struct Queued {
    job: JobId,
    conn: ConnId,
    chunks: Vec<Chunk>,
    delay: Duration,
    /// The window to type into, instead of the one with the keyboard focus.
    window: Option<Window>,
}

/// The job being typed.
#[derive(Debug)]
struct Running {
    job: JobId,
    conn: ConnId,
    cancel: Arc<AtomicBool>,
    /// Why it was cancelled: its answer, whatever the thread reports.
    cancelled: Option<IpcError>,
    focus: Option<FocusSwap>,
}

/// The keyboard focus a job with a `window` moved.
#[derive(Debug)]
struct FocusSwap {
    target: KeyboardFocusTarget,
    previous: Option<KeyboardFocusTarget>,
}

/// One step of a job: a character of `type`, or a chord of `send-keys`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeStep {
    /// A key typing this character (`\n` is Return, `\t` is Tab).
    Char(char),
    /// A key typing `keysym` with the modifiers of `mods` held ([`MOD_SHIFT`], …).
    Chord { mods: u32, keysym: Keysym },
}

impl TypeStep {
    /// The keysym its key types.
    fn keysym(self) -> Keysym {
        match self {
            TypeStep::Char('\n') => Keysym::Return,
            TypeStep::Char('\t') => Keysym::Tab,
            TypeStep::Char(c) => xkb::utf32_to_keysym(u32::from(c)),
            TypeStep::Chord { keysym, .. } => keysym,
        }
    }
}

/// One event the virtual keyboard sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    /// `key` with an evdev code (the keymap's keycode − 8).
    Key { code: u32, pressed: bool },
    /// `modifiers` with this depressed mask.
    Modifiers(u32),
}

/// A keymap and the events typed with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// The keymap in xkb's text format.
    pub keymap: String,
    pub events: Vec<KeyEvent>,
}

/// A job for the thread.
#[derive(Debug)]
struct TypistJob {
    id: JobId,
    chunks: Vec<Chunk>,
    delay: Duration,
    cancel: Arc<AtomicBool>,
}

/// What the thread tells the main thread.
#[derive(Debug)]
enum TypistEvent {
    /// A job is over, every key of it handled.
    Done { id: JobId, cancelled: bool },
    /// The connection failed; the thread has stopped.
    Lost(String),
}

fn invalid(message: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::InvalidParams, message)
}

/// The steps of a `type` text: one per character. Control characters other than newline and
/// tab are refused, as is a text over [`MAX_TEXT_BYTES`].
pub fn text_steps(text: &str) -> Result<Vec<TypeStep>, IpcError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(IpcError::new(
            ErrorCode::TooLarge,
            format!("the text is {} bytes; at most {MAX_TEXT_BYTES} are typed", text.len()),
        ));
    }
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => Ok(TypeStep::Char(c)),
            c if c.is_control() => Err(invalid(format!(
                "the text holds the control character U+{:04X}, which cannot be typed",
                u32::from(c)
            ))),
            c => Ok(TypeStep::Char(c)),
        })
        .collect()
}

/// The steps of `send-keys`: one per chord, in the config's syntax (`"ctrl+shift+t"`).
pub fn key_steps(keys: &KeySeq) -> Result<Vec<TypeStep>, IpcError> {
    let chords = keys.chords();
    if chords.len() > MAX_CHORDS {
        return Err(invalid(format!(
            "{} chords; at most {MAX_CHORDS} are sent at once",
            chords.len()
        )));
    }
    chords
        .iter()
        .map(|chord| {
            let parsed = parse_chord(chord).map_err(invalid)?;
            let mods = [
                (parsed.shift, MOD_SHIFT),
                (parsed.ctrl, MOD_CONTROL),
                (parsed.alt, MOD_ALT),
                (parsed.logo, MOD_SUPER),
            ]
            .into_iter()
            .filter(|(held, _)| *held)
            .fold(0, |mask, (_, bit)| mask | bit);
            Ok(TypeStep::Chord {
                mods,
                keysym: parsed.keysym,
            })
        })
        .collect()
}

/// The keymaps and events that type `steps`: a new keymap whenever the next keysym would not
/// fit in the current one.
pub fn plan(steps: &[TypeStep]) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    let mut keysyms: Vec<Keysym> = Vec::new();
    let mut events = Vec::new();
    for &step in steps {
        let keysym = step.keysym();
        let index = match keysyms.iter().position(|other| *other == keysym) {
            Some(index) => index,
            None => {
                if keysyms.len() == KEYS_PER_KEYMAP {
                    chunks.push(Chunk {
                        keymap: keymap_text(&keysyms),
                        events: std::mem::take(&mut events),
                    });
                    keysyms.clear();
                }
                keysyms.push(keysym);
                keysyms.len() - 1
            }
        };
        let keycode = FIRST_KEYCODE + (MODIFIER_KEYS.len() + index) as u32;
        let code = keycode - 8;
        let mods = match step {
            TypeStep::Chord { mods, .. } => mods,
            TypeStep::Char(_) => 0,
        };
        if mods != 0 {
            events.push(KeyEvent::Modifiers(mods));
        }
        events.push(KeyEvent::Key { code, pressed: true });
        events.push(KeyEvent::Key { code, pressed: false });
        if mods != 0 {
            events.push(KeyEvent::Modifiers(0));
        }
    }
    if !events.is_empty() {
        chunks.push(Chunk {
            keymap: keymap_text(&keysyms),
            events,
        });
    }
    chunks
}

/// A keymap with the four modifiers on keycodes 9–12 and `keysyms` on the keycodes after them.
fn keymap_text(keysyms: &[Keysym]) -> String {
    let count = MODIFIER_KEYS.len() + keysyms.len();
    let mut text = String::from("xkb_keymap {\n");
    let _ = write!(
        text,
        "xkb_keycodes \"skarn-typist\" {{\n  minimum = 8;\n  maximum = {LAST_KEYCODE};\n"
    );
    for index in 0..count {
        let _ = writeln!(text, "  <K{}> = {};", index + 1, FIRST_KEYCODE as usize + index);
    }
    text.push_str("};\n");
    text.push_str("xkb_types \"skarn-typist\" { include \"complete\" };\n");
    text.push_str("xkb_compatibility \"skarn-typist\" { include \"complete\" };\n");
    text.push_str("xkb_symbols \"skarn-typist\" {\n");
    for (index, (keysym, modifier)) in MODIFIER_KEYS.iter().enumerate() {
        let _ = writeln!(text, "  key <K{}> {{ [ {keysym} ] }};", index + 1);
        let _ = writeln!(text, "  modifier_map {modifier} {{ <K{}> }};", index + 1);
    }
    for (index, keysym) in keysyms.iter().enumerate() {
        let name = xkb::keysym_get_name(*keysym);
        // Every keysym `utf32_to_keysym` and `parse_chord` give has a name ("U1F600" at
        // least); a bare number is read as the keysym's value.
        let name = if name.is_empty() {
            format!("{:#x}", keysym.raw())
        } else {
            name
        };
        let _ = writeln!(text, "  key <K{}> {{ [ {name} ] }};", MODIFIER_KEYS.len() + index + 1);
    }
    text.push_str("};\n};\n");
    text
}

impl Skarn {
    /// `type` and `send-keys` for the IPC connection `ctx` names: checked at once, then queued
    /// for the typist and answered when typed (see the [module docs](self)).
    pub fn typist_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart {
        let ActionOrigin::Ipc { conn, .. } = &ctx.origin else {
            return ActionStart::Done(Err(invalid(format!("`{}` is for the IPC only", action.name()))));
        };
        let (steps, window, delay_ms) = match action {
            Action::Type { text, window, delay_ms } => (text_steps(text), window, delay_ms),
            Action::SendKeys { keys, window, delay_ms } => (key_steps(keys), window, delay_ms),
            _ => {
                return ActionStart::Done(Err(IpcError::new(
                    ErrorCode::InternalError,
                    format!("`{}` is not the typist's", action.name()),
                )))
            }
        };
        match self.typist_check(*conn, steps, window.as_deref(), *delay_ms) {
            Ok(Some(queued)) => {
                let job = self.ipc.new_job(*conn);
                debug!(?job, %conn, chunks = queued.chunks.len(), "typist job queued");
                self.synthetic.typist.queue.push_back(Queued { job, ..queued });
                self.typist_start_next();
                ActionStart::Pending(job)
            }
            // Nothing to type.
            Ok(None) => ActionStart::Done(Ok(ActionReply::default())),
            Err(error) => ActionStart::Done(Err(error)),
        }
    }

    /// Checks a request and makes its job (with a placeholder id); `None` when there is nothing
    /// to type.
    fn typist_check(
        &mut self,
        conn: ConnId,
        steps: Result<Vec<TypeStep>, IpcError>,
        window: Option<&str>,
        delay_ms: Option<u32>,
    ) -> Result<Option<Queued>, IpcError> {
        let steps = steps?;
        let delay_ms = delay_ms.unwrap_or(DEFAULT_DELAY_MS);
        if delay_ms > MAX_DELAY_MS {
            return Err(invalid(format!(
                "delay_ms is {delay_ms}; at most {MAX_DELAY_MS} is allowed"
            )));
        }
        let window = match window {
            Some(id) => Some(
                self.capture
                    .toplevel(id)
                    .map(|info| info.window.clone())
                    .ok_or_else(|| IpcError::new(ErrorCode::NoSuchWindow, format!("no window has the id {id:?}")))?,
            ),
            None => None,
        };
        self.synthetic_gate()
            .map_err(|reason| SynthError::Blocked(reason).to_ipc())?;
        let typist = &self.synthetic.typist;
        let jobs = typist.queue.iter().map(|queued| queued.conn);
        if jobs
            .chain(typist.running.as_ref().map(|running| running.conn))
            .any(|other| other == conn)
        {
            return Err(IpcError::new(
                ErrorCode::Busy,
                "this connection is already typing: one job at a time",
            ));
        }
        if typist.queue.len() + usize::from(typist.running.is_some()) >= MAX_JOBS {
            return Err(IpcError::new(
                ErrorCode::Busy,
                format!("the typist has {MAX_JOBS} jobs already"),
            ));
        }
        if steps.is_empty() {
            return Ok(None);
        }
        Ok(Some(Queued {
            job: JobId(0),
            conn,
            chunks: plan(&steps),
            delay: Duration::from_millis(u64::from(delay_ms)),
            window,
        }))
    }

    /// Hands the next queued job to the thread while none is being typed.
    fn typist_start_next(&mut self) {
        while self.synthetic.typist.running.is_none() {
            let Some(queued) = self.synthetic.typist.queue.pop_front() else {
                return;
            };
            if let Err(reason) = self.synthetic_gate() {
                self.typist_answer(queued.job, Err(SynthError::Blocked(reason).to_ipc()));
                continue;
            }
            if queued.window.as_ref().is_some_and(|window| !window.alive()) {
                let error = IpcError::new(ErrorCode::NoSuchWindow, "the window closed before it was typed into");
                self.typist_answer(queued.job, Err(error));
                continue;
            }
            if let Err(error) = self.typist_connect() {
                warn!("the typist could not start: {error}");
                let error = IpcError::new(ErrorCode::IoError, format!("the typist could not start: {error}"));
                self.typist_answer(queued.job, Err(error));
                continue;
            }
            let focus = queued.window.as_ref().and_then(|window| self.typist_focus(window));
            let cancel = Arc::new(AtomicBool::new(false));
            let job = TypistJob {
                id: queued.job,
                chunks: queued.chunks,
                delay: queued.delay,
                cancel: cancel.clone(),
            };
            let sent = self
                .synthetic
                .typist
                .link
                .as_ref()
                .is_some_and(|link| link.commands.send(job).is_ok());
            if !sent {
                // The thread is gone; its channel's `Lost` or close comes next, and the next job
                // starts a new one.
                self.synthetic.typist.link = None;
                if let Some(swap) = focus {
                    self.typist_restore_focus(swap);
                }
                let error = IpcError::new(ErrorCode::IoError, "the typist stopped");
                self.typist_answer(queued.job, Err(error));
                continue;
            }
            self.synthetic.typist.running = Some(Running {
                job: queued.job,
                conn: queued.conn,
                cancel,
                cancelled: None,
                focus,
            });
        }
    }

    /// Starts the thread and inserts its client, unless they run already.
    fn typist_connect(&mut self) -> Result<(), String> {
        if self.synthetic.typist.link.is_some() {
            return Ok(());
        }
        if self.synthetic.typist.manager.is_none() {
            let manager = VirtualKeyboardManagerState::new::<Skarn, _>(&self.display_handle, may_use_typist_keyboard);
            self.synthetic.typist.manager = Some(manager);
        }
        let (server, client_end) = UnixStream::pair().map_err(|err| format!("no socket pair: {err}"))?;
        let data = Arc::new(ClientState {
            program: Some("skarn-typist".into()),
            ..ClientState::with_role(ClientRole::Typist)
        });
        let client = self
            .display_handle
            .insert_client(server, data)
            .map_err(|err| format!("the client was not inserted: {err}"))?;
        let typist = &mut self.synthetic.typist;
        typist.generation += 1;
        let generation = typist.generation;
        let (events, receiver) = channel::channel();
        // The source goes by itself when the thread drops its sender.
        let inserted = self
            .handle
            .insert_source(receiver, move |event, _, state: &mut Skarn| match event {
                channel::Event::Msg(event) => state.typist_event(generation, event),
                channel::Event::Closed => state.typist_lost(generation, "the typist thread stopped".into()),
            });
        let kill = |state: &mut Skarn, client: &Client| {
            state
                .display_handle
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
        };
        if let Err(err) = inserted {
            kill(self, &client);
            return Err(format!("its channel was not added to the loop: {}", err.error));
        }
        let (commands, jobs) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("skarn-typist".into())
            .spawn(move || thread_main(client_end, jobs, events));
        if let Err(err) = spawned {
            kill(self, &client);
            return Err(format!("no thread: {err}"));
        }
        debug!(client = ?client.id(), "typist started");
        self.synthetic.typist.link = Some(Link {
            commands,
            client,
            generation,
        });
        Ok(())
    }

    /// Gives `window` the keyboard focus for a job, without raising or activating it; `None`
    /// when it has it already.
    fn typist_focus(&mut self, window: &Window) -> Option<FocusSwap> {
        let keyboard = self.seat.get_keyboard()?;
        let target = KeyboardFocusTarget::Window(window.clone());
        let previous = keyboard.current_focus();
        if previous.as_ref() == Some(&target) {
            return None;
        }
        keyboard.set_focus(self, Some(target.clone()), SERIAL_COUNTER.next_serial());
        Some(FocusSwap { target, previous })
    }

    /// Puts back the keyboard focus a job moved, if it is still where the job put it.
    fn typist_restore_focus(&mut self, swap: FocusSwap) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus().as_ref() != Some(&swap.target) {
            debug!("the keyboard focus moved while the typist typed: left where it is");
            return;
        }
        let previous = swap.previous.filter(IsAlive::alive);
        let cleared = previous.is_none();
        keyboard.set_focus(self, previous, SERIAL_COUNTER.next_serial());
        // Smithay reports a cleared focus to nobody (L3).
        if cleared {
            self.on_focus_changed(None);
        }
    }

    /// An event of the thread of link `generation`.
    fn typist_event(&mut self, generation: u64, event: TypistEvent) {
        match event {
            TypistEvent::Done { id, cancelled } => {
                let typist = &mut self.synthetic.typist;
                // A job the thread typed is the running one; anything else is stale.
                if !typist.running.as_ref().is_some_and(|running| running.job == id) {
                    return;
                }
                let Some(running) = typist.running.take() else {
                    return;
                };
                if let Some(swap) = running.focus {
                    self.typist_restore_focus(swap);
                }
                let result = match (running.cancelled, cancelled) {
                    (Some(error), _) => Err(error),
                    (None, false) => Ok(()),
                    (None, true) => Err(IpcError::new(ErrorCode::Cancelled, "the typing was cancelled")),
                };
                self.typist_answer(running.job, result);
                self.typist_start_next();
            }
            TypistEvent::Lost(message) => self.typist_lost(generation, message),
        }
    }

    /// The thread of link `generation` stopped: its job fails, and the next job starts a new
    /// one.
    fn typist_lost(&mut self, generation: u64, message: String) {
        let typist = &mut self.synthetic.typist;
        if !typist.link.as_ref().is_some_and(|link| link.generation == generation) {
            return;
        }
        warn!("the typist stopped: {message}");
        if let Some(link) = typist.link.take() {
            self.display_handle
                .backend_handle()
                .kill_client(link.client.id(), DisconnectReason::ConnectionClosed);
        }
        if let Some(running) = self.synthetic.typist.running.take() {
            if let Some(swap) = running.focus {
                self.typist_restore_focus(swap);
            }
            let error = running
                .cancelled
                .unwrap_or_else(|| IpcError::new(ErrorCode::IoError, format!("the typist stopped: {message}")));
            self.typist_answer(running.job, Err(error));
        }
        self.typist_start_next();
    }

    /// The synthetic-input gate closed (`reason`): every job is cancelled with `input-blocked`.
    pub(crate) fn typist_gate_closed(&mut self, reason: GateReason) {
        let error = SynthError::Blocked(reason).to_ipc();
        self.typist_cancel(|_| true, &error);
    }

    /// IPC connection `conn` closed: its job is cancelled (and answered into nothing).
    pub(crate) fn typist_connection_closed(&mut self, conn: ConnId) {
        let error = IpcError::new(ErrorCode::Cancelled, "the connection closed");
        self.typist_cancel(|other| other == conn, &error);
    }

    /// Cancels the jobs of the connections `which` picks with `error`: queued ones are answered
    /// at once, the running one when the thread has let go of its keys.
    fn typist_cancel(&mut self, which: impl Fn(ConnId) -> bool, error: &IpcError) {
        let typist = &mut self.synthetic.typist;
        let (cancelled, kept): (VecDeque<Queued>, VecDeque<Queued>) = std::mem::take(&mut typist.queue)
            .into_iter()
            .partition(|queued| which(queued.conn));
        typist.queue = kept;
        if let Some(running) = typist.running.as_mut().filter(|running| which(running.conn)) {
            if running.cancelled.is_none() {
                debug!(job = ?running.job, "cancelling the typist's job: {}", error.message);
                running.cancel.store(true, Ordering::Relaxed);
                running.cancelled = Some(error.clone());
            }
        }
        for queued in cancelled {
            self.typist_answer(queued.job, Err(error.clone()));
        }
    }

    /// Answers `job`.
    fn typist_answer(&mut self, job: JobId, result: Result<(), IpcError>) {
        debug!(?job, ok = result.is_ok(), "typist job answered");
        #[cfg(test)]
        self.synthetic.typist.finished.push((job, result.clone()));
        self.ipc.complete(job, result.map(|()| ActionReply::default()));
    }
}

/*
 * The thread
 */

/// The client side's state: nothing it is sent matters to it.
struct TypistClient;

impl wayland_client::Dispatch<WlRegistry, GlobalListContents> for TypistClient {
    fn event(
        _state: &mut Self,
        _registry: &WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(TypistClient: ignore WlSeat);
wayland_client::delegate_noop!(TypistClient: ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(TypistClient: ZwpVirtualKeyboardV1);

/// The body of `skarn-typist`: connects, then types jobs until Skarn drops the job channel or
/// the connection fails.
fn thread_main(stream: UnixStream, jobs: mpsc::Receiver<TypistJob>, events: channel::Sender<TypistEvent>) {
    let lost = match Session::connect(stream) {
        Ok(mut session) => session.serve(&jobs, &events),
        Err(err) => Some(err),
    };
    if let Some(message) = lost {
        let _ = events.send(TypistEvent::Lost(message));
    }
}

/// The thread's connection and virtual keyboard.
struct Session {
    conn: Connection,
    queue: EventQueue<TypistClient>,
    keyboard: ZwpVirtualKeyboardV1,
    /// Event times count from here.
    epoch: Instant,
}

fn wayland_error(err: impl std::fmt::Display) -> String {
    format!("wayland: {err}")
}

impl Session {
    /// Binds the seat and the virtual keyboard manager and makes the keyboard.
    fn connect(stream: UnixStream) -> Result<Session, String> {
        let conn = Connection::from_socket(stream).map_err(wayland_error)?;
        let (globals, mut queue) = registry_queue_init::<TypistClient>(&conn).map_err(wayland_error)?;
        let qh = queue.handle();
        let seat: WlSeat = globals.bind(&qh, 1..=1, ()).map_err(wayland_error)?;
        let manager: ZwpVirtualKeyboardManagerV1 = globals.bind(&qh, 1..=1, ()).map_err(wayland_error)?;
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        queue.roundtrip(&mut TypistClient).map_err(wayland_error)?;
        Ok(Session {
            conn,
            queue,
            keyboard,
            epoch: Instant::now(),
        })
    }

    /// Types jobs as they come; `Some` is why the connection is lost.
    fn serve(&mut self, jobs: &mpsc::Receiver<TypistJob>, events: &channel::Sender<TypistEvent>) -> Option<String> {
        loop {
            match jobs.recv_timeout(Duration::from_secs(1)) {
                Ok(job) => {
                    let cancelled = match self.type_job(&job) {
                        Ok(cancelled) => cancelled,
                        Err(err) => return Some(err),
                    };
                    // Every key is handled once the round trip returns: only then may the main
                    // thread put the focus back and answer.
                    if let Err(err) = self.queue.roundtrip(&mut TypistClient) {
                        return Some(wayland_error(err));
                    }
                    if events.send(TypistEvent::Done { id: job.id, cancelled }).is_err() {
                        return None;
                    }
                }
                // Skarn stopped: nothing to report to.
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                // Idle: read what Skarn sent (globals come and go with outputs), so the socket
                // never fills.
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(err) = self.drain() {
                        return Some(err);
                    }
                }
            }
        }
    }

    /// Reads and dispatches what arrived, without waiting.
    fn drain(&mut self) -> Result<(), String> {
        self.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(wayland_error(err)),
            }
        }
        self.queue.dispatch_pending(&mut TypistClient).map_err(wayland_error)?;
        Ok(())
    }

    /// Sends what is queued, waiting while the socket is full (the main loop drains it).
    fn flush(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.conn.flush() {
                Ok(()) => return Ok(()),
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(wayland_error(err)),
            }
        }
    }

    fn time(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    /// Types `job`; `Ok(true)` when it was cancelled (the key and modifiers it held are
    /// released then).
    fn type_job(&mut self, job: &TypistJob) -> Result<bool, String> {
        let mut held: Option<u32> = None;
        let mut mods = 0;
        let mut cancelled = false;
        'chunks: for chunk in &job.chunks {
            if job.cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let (fd, size) = keymap_fd(&chunk.keymap).map_err(|err| format!("the keymap's file: {err}"))?;
            self.keyboard.keymap(KeymapFormat::XkbV1.into(), fd.as_fd(), size);
            for event in &chunk.events {
                if job.cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    break 'chunks;
                }
                match *event {
                    KeyEvent::Key { code, pressed } => {
                        self.keyboard.key(self.time(), code, u32::from(pressed));
                        held = pressed.then_some(code);
                    }
                    KeyEvent::Modifiers(mask) => {
                        self.keyboard.modifiers(mask, 0, 0, 0);
                        mods = mask;
                    }
                }
                self.flush()?;
                if !job.delay.is_zero() {
                    std::thread::sleep(job.delay);
                }
            }
        }
        if cancelled {
            if let Some(code) = held {
                self.keyboard.key(self.time(), code, 0);
            }
            if mods != 0 {
                self.keyboard.modifiers(0, 0, 0, 0);
            }
            self.flush()?;
        }
        Ok(cancelled)
    }
}

/// A sealed memfd holding `keymap` and its NUL, as `zwp_virtual_keyboard_v1.keymap` takes it.
fn keymap_fd(keymap: &str) -> io::Result<(OwnedFd, u32)> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let fd = rustix::fs::memfd_create("skarn-typist-keymap", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let mut file = File::from(fd);
    file.write_all(keymap.as_bytes())?;
    file.write_all(&[0])?;
    rustix::fs::fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    let size = u32::try_from(keymap.len() + 1).map_err(|_| io::Error::other("the keymap is too large"))?;
    Ok((file.into(), size))
}
