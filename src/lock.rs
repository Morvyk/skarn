//! ext-session-lock-v1: the session lock (01 §9).
//!
//! A locker (Quickshell's `WlSessionLock`, swaylock) asks for the lock; from that moment every
//! output shows only its lock surface, or `[lock] color` until the locker has drawn one, with
//! the pointer and the sharing indicator over it, and nothing else of the session: not in the
//! frames the display shows, not in a capture of an output (window captures go on, 01 W35).
//! Input goes to the lock surfaces only; VT switching and binds with `when-locked = true` are
//! all the key filter still acts on ([`crate::input`]). Skarn's dialogs are suspended, not
//! cancelled: they come back at unlock ([`Skarn::ui_suspend`]).
//!
//! # The state machine (01 §9.2)
//!
//! One locker at a time. A lock asked for while another holds the session is refused
//! (`finished`). The screens are blanked at once ([`Skarn::start_lock`]); `locked` is sent once
//! every output has presented a locked frame (with its lock surface in it, or after
//! [`LOCK_SURFACE_WAIT`]), or is off, or belongs to a session another VT has ([`lock_ready`]).
//!
//! A locker that dies leaves the session locked on `[lock] color` (**abandoned**) and starts
//! `[lock] recovery` once; a new locker may take over, and only its `unlock_and_destroy`
//! unlocks. The unlock itself is never taken from [`SessionLockHandler::unlock`] alone: Smithay
//! calls it for a denied locker's `unlock_and_destroy` too, after posting `invalid_unlock`, and
//! does not say which lock asked. The request only sets a flag that [`Skarn::lock_refresh`]
//! resolves against the lock that holds the session ([`unlock_verdict`]): that lock must be gone
//! (it is destroyed by the request) while its client is still connected.
//!
//! # The native lock (S2 CMP.14)
//!
//! With the panel on, Skarn locks by itself too ([`Skarn::lock_internal`], [`LockPhase::Internal`]):
//! the screens are blanked as for a locker, and every output shows the panel's lock screen in its
//! secure band, an overlay no capture contains (`crate::panel::lock_screen`). There is no lock
//! surface and nobody holds the keyboard: the key filter hands a person's keys to the lock
//! screen. Only PAM's `Unlocked` for an attempt of this lock ends it ([`Skarn::unlock_internal`]);
//! a client locker is refused meanwhile, unless skarn-auth can no longer unlock, when one may
//! take over as from a locker that died. A frame counts as locked once it held the lock screen.
//!
//! # Where the rest of Skarn looks
//!
//! Every output carries a [`LockView`] in its user data while the session is locked
//! ([`lock_view`]): the render path draws it instead of the scene, the pointer finds only lock
//! surfaces ([`lock_pointer_target`]), and the backend reports which generation of the lock each
//! presented frame showed. Every path that sets the keyboard focus asks
//! [`Skarn::lock_keeps_keyboard`] first, which records where the focus should go at unlock.

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use smithay::{
    backend::renderer::{utils::with_renderer_surface_state, Color32F},
    desktop::{find_popup_root_surface, utils::under_from_surface_tree, PopupManager, WindowSurfaceType},
    output::Output,
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{
            backend::ClientId,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
            DisplayHandle, Resource,
        },
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER},
    wayland::session_lock::{LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker},
};
use tracing::{debug, error, info, warn};

use crate::{
    capture::policy::{client_class, may_lock},
    config::Command,
    decor::{PointerTarget, Rgba},
    panel::config::ConfigPath,
    power::OutputPower,
    state::{root_surface, KeyboardFocusTarget, Skarn},
};

/// How long `locked` waits for the lock surfaces: after this, an output that presented a locked
/// frame without its lock surface (the compositor's blanking) counts as locked too.
pub const LOCK_SURFACE_WAIT: Duration = Duration::from_millis(500);

/// `[lock]`: what the screens show without a locker, what runs when the locker dies, and how the
/// native panel's lock checks passwords and when it locks by itself (04 §1.4, contract A10).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LockConfig {
    /// What an output shows while locked without a lock surface (the moment the lock begins, and
    /// for as long as no locker is left).
    pub color: Rgba,
    /// Run once when the locker dies while the session is locked (a new locker, say).
    pub recovery: Option<Command>,
    /// The PAM service skarn-auth checks the native lock's passwords with: a file of that name
    /// in `pam_config_dir`, else in the system's PAM directory.
    pub pam_service: PamService,
    /// A private PAM directory (`pam_start_confdir`); unset uses the system's (`pam_start`).
    /// skarn-auth refuses one that [`pam_dir_safe`] refuses, and `--check-config` says so first.
    pub pam_config_dir: Option<ConfigPath>,
    /// Lock before suspend and hibernate (logind's `PrepareForSleep`, held off by a delay
    /// inhibitor until every output shows the lock). With the panel on only.
    pub lock_on_sleep: bool,
    /// Lock on logind's `Lock` signal (`loginctl lock-session`). With the panel on only.
    pub lock_on_logind_request: bool,
}

impl Default for LockConfig {
    fn default() -> Self {
        LockConfig {
            color: Rgba::rgb(0, 0, 0),
            recovery: None,
            pam_service: PamService::default(),
            pam_config_dir: None,
            lock_on_sleep: true,
            lock_on_logind_request: true,
        }
    }
}

/// `[lock] pam_service` when the config does not set one: the `pam_unix`-only stack Skarn ships
/// (contract U6, A10), so a mistyped password never counts towards a faillock.
pub const DEFAULT_PAM_SERVICE: &str = "skarn-lock";

/// A PAM service name: 1 to 64 of `A-Z a-z 0-9 . _ -` (04 §1.4). It names a file in a PAM
/// directory, so it can hold no `/`, and `.` and `..` (a directory, never a stack) are refused
/// too.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct PamService(String);

impl PamService {
    /// The name as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for PamService {
    fn default() -> Self {
        PamService(DEFAULT_PAM_SERVICE.into())
    }
}

impl TryFrom<String> for PamService {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text.is_empty() || text.len() > 64 {
            return Err(format!("pam_service {text:?} must be 1 ... 64 characters long"));
        }
        if let Some(bad) = text
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        {
            return Err(format!(
                "pam_service {text:?} holds {bad:?}: only A-Z, a-z, 0-9, '.', '_' and '-' name a PAM service"
            ));
        }
        if text == "." || text == ".." {
            return Err(format!("pam_service {text:?} names a directory, not a PAM service"));
        }
        Ok(PamService(text))
    }
}

impl fmt::Display for PamService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What [`pam_dir_safe`] judges of a PAM directory or service file: its owner and mode, as
/// `stat` reports them. A plain value, so the check is testable for owners no test can create.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PamPathMeta {
    /// The owner's uid.
    pub uid: u32,
    /// `st_mode` (only the permission bits are looked at).
    pub mode: u32,
}

impl PamPathMeta {
    /// The owner and mode of `meta`.
    pub fn of(meta: &std::fs::Metadata) -> Self {
        PamPathMeta {
            uid: meta.uid(),
            mode: meta.mode(),
        }
    }
}

/// Why [`pam_dir_safe`] refused a directory or file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PamPathUnsafe {
    /// Owned by someone who is neither root nor the user.
    Owner(u32),
    /// Its group may write to it.
    GroupWritable,
    /// Everyone may write to it.
    WorldWritable,
}

impl fmt::Display for PamPathUnsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PamPathUnsafe::Owner(uid) => write!(f, "it is owned by uid {uid}, neither root nor you"),
            PamPathUnsafe::GroupWritable => f.write_str("its group may write to it"),
            PamPathUnsafe::WorldWritable => f.write_str("everyone may write to it"),
        }
    }
}

/// Whether a PAM directory (or a service file in it) may choose how the lock checks passwords
/// (04 §1.4, contract A10): it must belong to root or to `user` and be writable by neither its
/// group nor others. Anyone else who can change the stack can make any password unlock (a
/// `pam_permit` line). skarn-auth keeps its own copy of this check (AUTH.1); this one is
/// `--check-config`'s.
pub fn pam_dir_safe(meta: PamPathMeta, user: u32) -> Result<(), PamPathUnsafe> {
    if meta.uid != 0 && meta.uid != user {
        Err(PamPathUnsafe::Owner(meta.uid))
    } else if meta.mode & 0o020 != 0 {
        Err(PamPathUnsafe::GroupWritable)
    } else if meta.mode & 0o002 != 0 {
        Err(PamPathUnsafe::WorldWritable)
    } else {
        Ok(())
    }
}

/// `--check-config`'s look at a `[lock] pam_config_dir`, with what skarn-auth will do: the
/// directory must be one and pass [`pam_dir_safe`], and so must the service's file in it when
/// there is one (a missing file is not this check's: locking is then refused, contract A11).
/// Blocks on the file system: the CLI's only.
pub fn check_pam_config_dir(dir: &Path, service: &PamService, user: u32) -> Result<(), String> {
    let meta = std::fs::metadata(dir).map_err(|err| format!("{} cannot be read: {err}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    pam_dir_safe(PamPathMeta::of(&meta), user)
        .map_err(|why| format!("skarn-auth will refuse {}: {why}", dir.display()))?;
    let file = dir.join(service.as_str());
    match std::fs::metadata(&file) {
        Ok(meta) => pam_dir_safe(PamPathMeta::of(&meta), user)
            .map_err(|why| format!("skarn-auth will refuse {}: {why}", file.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("{} cannot be read: {err}", file.display())),
    }
}

impl LockConfig {
    /// For `--check-config`.
    pub fn describe(&self) -> String {
        let Rgba { r, g, b, a } = self.color;
        let color = match a {
            255 => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => format!("#{r:02x}{g:02x}{b:02x}{a:02x}"),
        };
        let recovery = match &self.recovery {
            Some(command) => format!("{:?}", command.to_string()),
            None => "unset".into(),
        };
        let pam_config_dir = match &self.pam_config_dir {
            Some(dir) => dir.to_string(),
            None => "unset".into(),
        };
        format!(
            "color={color} recovery={recovery} pam_service={} pam_config_dir={pam_config_dir} lock_on_sleep={} \
             lock_on_logind_request={}",
            self.pam_service, self.lock_on_sleep, self.lock_on_logind_request
        )
    }

    /// Why skarn-auth will refuse `pam_config_dir`, for the running user; `None` when it is unset
    /// or fine. Blocks on the file system: the CLI's only.
    pub fn pam_config_dir_problem(&self) -> Option<String> {
        let dir = self.pam_config_dir.as_ref()?.resolve();
        let user = rustix::process::getuid().as_raw();
        check_pam_config_dir(&dir, &self.pam_service, user).err()
    }
}

/// What `output` shows while the session is locked: the locker's surface for it once that has
/// a buffer, over a solid colour. Kept in every output's user data while locked.
#[derive(Clone, Debug)]
pub struct LockView {
    /// The output's lock surface, once it has a buffer.
    pub surface: Option<WlSurface>,
    /// The colour the output is cleared to (`[lock] color`): all it shows until the locker
    /// draws, and for as long as no locker is left.
    pub color: Color32F,
    /// Which lock this view belongs to: one number per locking.
    pub generation: u64,
}

/// In every [`Output`]'s user data: its [`LockView`] while the session is locked.
#[derive(Debug, Default)]
struct LockedOutput(RefCell<Option<LockView>>);

/// What `output` shows in place of the session while the session is locked; `None` when it is
/// not.
pub fn lock_view(output: &Output) -> Option<LockView> {
    output
        .user_data()
        .get::<LockedOutput>()
        .and_then(|locked| locked.0.borrow().clone())
}

/// Replaces `output`'s [`LockView`].
fn set_lock_view(output: &Output, view: Option<LockView>) {
    let locked = output.user_data().get_or_insert(LockedOutput::default);
    *locked.0.borrow_mut() = view;
}

/// Changes `output`'s view in place, if it has one; whether it changed.
fn update_lock_view(output: &Output, update: impl FnOnce(&mut LockView) -> bool) -> bool {
    let Some(locked) = output.user_data().get::<LockedOutput>() else {
        return false;
    };
    let mut view = locked.0.borrow_mut();
    view.as_mut().is_some_and(update)
}

/// Why the native lock (S2's lock screen, [`LockPhase::Internal`]) locked the session: for the
/// log, and so that each way in is tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockReason {
    /// `Super+L`, the `lock` action.
    User,
    /// `[idle] lock_after` passed without input.
    Idle,
    /// The machine is about to sleep (logind's `PrepareForSleep`, through the panel helper).
    Sleep,
    /// logind's `Lock` (`loginctl lock-session`).
    Logind,
    /// The power grid's Lock tile.
    PowerGrid,
}

impl fmt::Display for LockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LockReason::User => "user",
            LockReason::Idle => "idle",
            LockReason::Sleep => "sleep",
            LockReason::Logind => "logind",
            LockReason::PowerGrid => "power grid",
        })
    }
}

/// What [`Skarn::lock_internal`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockStart {
    /// The session was unlocked and is locked now.
    Locked,
    /// Someone holds the session locked already: nothing changed.
    Already,
    /// skarn-auth could not unlock it (contract A11): the session stays unlocked.
    Refused,
}

/// Where the lock is (01 §9.2).
#[derive(Debug, Default)]
pub enum LockPhase {
    /// No lock.
    #[default]
    Unlocked,
    /// Blanked; `locked` not sent yet.
    Locking {
        locker: SessionLocker,
        client: ClientId,
        since: Instant,
        generation: u64,
    },
    /// `locked` sent; `lock` is the client's object.
    Locked {
        lock: ExtSessionLockV1,
        client: ClientId,
        generation: u64,
    },
    /// The locker died while locked (or while locking): the session stays locked until a new
    /// locker unlocks it.
    Abandoned { generation: u64 },
    /// The panel's own lock screen holds the session (S2 CMP.14): no client, no lock surface,
    /// the UI is the panel's secure band, and only PAM's `Unlocked` for this generation ends it
    /// ([`Skarn::unlock_internal`]).
    Internal {
        generation: u64,
        since: Instant,
        reason: LockReason,
    },
}

/// [`LockPhase`] without its objects, for the pure decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseKind {
    Unlocked,
    Locking,
    Locked,
    Abandoned,
    Internal,
}

impl LockPhase {
    /// Which phase this is.
    pub fn kind(&self) -> PhaseKind {
        match self {
            LockPhase::Unlocked => PhaseKind::Unlocked,
            LockPhase::Locking { .. } => PhaseKind::Locking,
            LockPhase::Locked { .. } => PhaseKind::Locked,
            LockPhase::Abandoned { .. } => PhaseKind::Abandoned,
            LockPhase::Internal { .. } => PhaseKind::Internal,
        }
    }

    /// The client of the locker holding the session, if one does.
    fn client(&self) -> Option<&ClientId> {
        match self {
            LockPhase::Locking { client, .. } | LockPhase::Locked { client, .. } => Some(client),
            LockPhase::Unlocked | LockPhase::Abandoned { .. } | LockPhase::Internal { .. } => None,
        }
    }

    /// Whether the locker holding the session still has its lock object.
    fn locker_alive(&self) -> bool {
        match self {
            LockPhase::Locking { locker, .. } => locker.ext_session_lock().is_alive(),
            LockPhase::Locked { lock, .. } => lock.is_alive(),
            LockPhase::Unlocked | LockPhase::Abandoned { .. } | LockPhase::Internal { .. } => false,
        }
    }
}

/// What a new lock request does in phase `phase` (01 §9.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockRequest {
    /// Blank the screens and start locking, with a new generation.
    Start,
    /// A new locker takes over an abandoned lock (the screens are blanked already).
    TakeOver,
    /// Another locker holds the session: `finished`.
    Refuse,
}

/// What a lock request does in phase `phase`, once a locker that died was noticed. The native
/// lock refuses a client locker unless `auth_failed` (skarn-auth can no longer unlock it: its
/// binary is missing, it was given up on, or its PAM is unavailable): then a locker may take
/// over, as from a locker that died (03 §6.11.1).
pub fn lock_request(phase: PhaseKind, auth_failed: bool) -> LockRequest {
    match phase {
        PhaseKind::Unlocked => LockRequest::Start,
        PhaseKind::Abandoned => LockRequest::TakeOver,
        PhaseKind::Internal if auth_failed => LockRequest::TakeOver,
        PhaseKind::Locking | PhaseKind::Locked | PhaseKind::Internal => LockRequest::Refuse,
    }
}

/// What an `unlock` Smithay reported means, looked at in the loop turn it came in (01 §9.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnlockVerdict {
    /// The lock holding the session was destroyed by its connected client: unlock.
    Unlock,
    /// The lock's client is gone (a protocol error killed it): the session stays locked,
    /// abandoned.
    Abandon,
    /// The lock holding the session is alive: another client asked, and is refused.
    Refuse,
}

/// The verdict on an `unlock` while `Locked`: `lock_alive` says whether the lock object holding
/// the session still exists, `client_connected` whether its client does.
pub fn unlock_verdict(lock_alive: bool, client_connected: bool) -> UnlockVerdict {
    match (lock_alive, client_connected) {
        (true, _) => UnlockVerdict::Refuse,
        (false, true) => UnlockVerdict::Unlock,
        (false, false) => UnlockVerdict::Abandon,
    }
}

/// What one output says for the `locked` check (01 §9.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputLockStatus {
    /// It is off, or has nothing to show with (no backend state): it shows nothing.
    pub dark: bool,
    /// The generation of the last locked frame it presented, and whether that frame had the
    /// output's lock surface in it.
    pub presented: (u64, bool),
}

/// Whether `locked` may be sent for lock `generation`: every output is dark, or belongs to a
/// session another VT has (`session_active` false), or presented a locked frame of this
/// generation that had its lock surface in it, or any such frame once `waited` (the
/// [`LOCK_SURFACE_WAIT`] has passed).
pub fn lock_ready(
    generation: u64,
    session_active: bool,
    waited: bool,
    outputs: impl IntoIterator<Item = OutputLockStatus>,
) -> bool {
    outputs.into_iter().all(|output| {
        let (presented, with_surface) = output.presented;
        output.dark || !session_active || (presented >= generation && (with_surface || waited))
    })
}

/// The session lock: Smithay's global, the phase and the lock surfaces (see the
/// [module docs](self)).
#[derive(Debug)]
pub struct LockState {
    manager: SessionLockManagerState,
    phase: LockPhase,
    /// Lock surfaces by output name.
    surfaces: HashMap<String, LockSurface>,
    /// The keyboard focus to give back at unlock (updated by focus requests while locked).
    restore_focus: Option<KeyboardFocusTarget>,
    /// One number per locking, so that a frame of an earlier lock never counts for this one.
    generation: u64,
    /// Re-checks `locked` while locking ([`LOCK_SURFACE_WAIT`]).
    wait_timer: Option<RegistrationToken>,
    /// [`SessionLockHandler::unlock`] was called; [`Skarn::lock_refresh`] resolves it.
    unlock_pending: bool,
    /// The keyboard focus went to a non-lock surface while locked; [`Skarn::lock_refresh`]
    /// gives it back to a lock surface.
    refocus: bool,
}

impl LockState {
    /// Creates `ext_session_lock_manager_v1`, visible to the clients [`may_lock`] lets through.
    pub fn new(dh: &DisplayHandle) -> LockState {
        LockState {
            manager: SessionLockManagerState::new::<Skarn, _>(dh, |client| may_lock(client_class(client))),
            phase: LockPhase::Unlocked,
            surfaces: HashMap::new(),
            restore_focus: None,
            generation: 0,
            wait_timer: None,
            unlock_pending: false,
            refocus: false,
        }
    }

    /// The phase, for the tests and the log.
    pub fn phase(&self) -> PhaseKind {
        self.phase.kind()
    }

    /// The generation of the current (or last) lock: the native lock screen's attempts belong
    /// to it.
    pub fn generation(&self) -> u64 {
        self.current_generation()
    }

    /// The generation of the current (or last) lock.
    fn current_generation(&self) -> u64 {
        match &self.phase {
            LockPhase::Locking { generation, .. }
            | LockPhase::Locked { generation, .. }
            | LockPhase::Abandoned { generation }
            | LockPhase::Internal { generation, .. } => *generation,
            LockPhase::Unlocked => self.generation,
        }
    }
}

/// Whether `surface` has a buffer.
fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// While the session is locked, what the pointer at `pos` (global) is over: the lock surface of
/// the output under it, or nothing. `None` when the session is not locked: the caller looks as
/// usual.
pub fn lock_pointer_target(state: &Skarn, pos: Point<f64, Logical>) -> Option<Option<PointerTarget>> {
    if !state.is_locked() {
        return None;
    }
    let Some(output) = state.space.output_under(pos).next() else {
        return Some(None);
    };
    let Some(origin) = state.space.output_geometry(output).map(|geometry| geometry.loc) else {
        return Some(None);
    };
    let surface = lock_view(output).and_then(|view| view.surface).filter(IsAlive::alive);
    Some(surface.and_then(|surface| {
        under_from_surface_tree(&surface, pos, origin, WindowSurfaceType::ALL)
            .map(|(found, at)| PointerTarget::Surface(found, at.to_f64()))
    }))
}

/// Handles a commit of a lock surface (or one of its subsurfaces): the output shows the surface
/// once it has a buffer, and the first one to map gets the keyboard. Returns whether `surface`
/// was one.
pub fn handle_commit(state: &mut Skarn, surface: &WlSurface) -> bool {
    let root = root_surface(surface);
    let Some(name) = state
        .lock
        .surfaces
        .iter()
        .find(|(_, lock_surface)| *lock_surface.wl_surface() == root)
        .map(|(name, _)| name.clone())
    else {
        return false;
    };
    let Some(output) = state.space.outputs().find(|output| output.name() == name).cloned() else {
        return true;
    };
    let shown = has_buffer(&root).then(|| root.clone());
    update_lock_view(&output, |view| {
        let changed = view.surface != shown;
        view.surface = shown.clone();
        changed
    });
    state.schedule_repaint_output(&output);
    if shown.is_some() {
        state.lock_give_keyboard();
    }
    true
}

impl Skarn {
    /// Whether the session is locked: from the moment a locker asks and the screens are blanked
    /// until it unlocks, abandoned locks included.
    pub fn is_locked(&self) -> bool {
        self.lock.phase.kind() != PhaseKind::Unlocked
    }

    /// The generation of the lock the session is under, `None` while it is not locked: what a
    /// frame must show to be a frame of the lock ([`crate::backend::render_elements::OutputContent::lock`]).
    pub(crate) fn lock_generation(&self) -> Option<u64> {
        self.is_locked().then(|| self.lock.current_generation())
    }

    /// While the session is locked, records `focus` as where the keyboard goes at unlock and
    /// returns true: the caller, a path that sets the keyboard focus, leaves it alone. `None`
    /// keeps the focus recorded so far. False when the session is not locked.
    pub fn lock_keeps_keyboard(&mut self, focus: Option<KeyboardFocusTarget>) -> bool {
        if !self.is_locked() {
            return false;
        }
        if let Some(focus) = focus.filter(|focus| !matches!(focus, KeyboardFocusTarget::Lock(_))) {
            self.lock.restore_focus = Some(focus);
        }
        true
    }

    /// The keyboard focus moved to `focus` (from `SeatHandler::focus_changed`): while the session
    /// is locked only a lock surface may have it, and under the native lock nothing may (its keys
    /// come through the key filter, contract A10). Anything else is a path that forgot to ask
    /// [`Skarn::lock_keeps_keyboard`]: logged, and corrected by [`Skarn::lock_refresh`] in the
    /// same loop turn (not from here: Smithay calls this from `set_focus`).
    pub(crate) fn lock_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        if !self.is_locked() {
            return;
        }
        let internal = self.lock.phase.kind() == PhaseKind::Internal;
        if let Some(focus) = focus.filter(|focus| internal || !matches!(focus, KeyboardFocusTarget::Lock(_))) {
            error!(?focus, "the keyboard focus left the lock screen; taking it back");
            if !matches!(focus, KeyboardFocusTarget::Lock(_)) {
                self.lock.restore_focus = Some(focus.clone());
            }
            self.lock.refocus = true;
        }
    }

    /// Blanks the screens and takes the seat from the session (01 §9.3): every output shows
    /// `[lock] color`, what the user was doing ends, the keyboard focus is kept for the unlock.
    fn start_lock(&mut self) {
        let generation = self.lock.current_generation();
        let color = self.config.lock.color.to_color32f();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in &outputs {
            set_lock_view(
                output,
                Some(LockView {
                    surface: None,
                    color,
                    generation,
                }),
            );
            // The next frame is drawn in full.
            self.backend.reset_buffers(output);
        }
        self.schedule_repaint_all();

        // Dialogs, menus, grabs, drags, global shortcuts.
        self.ui_suspend();
        let focus = self.keyboard_focus();
        let focus = match focus {
            // A menu closes: the focus comes back to its window or layer surface.
            Some(KeyboardFocusTarget::Popup(popup)) => {
                let root = find_popup_root_surface(&popup).ok();
                if let Some(root) = &root {
                    let popups: Vec<_> = PopupManager::popups_for_surface(root).map(|(popup, _)| popup).collect();
                    for popup in popups {
                        // Children of a popup dismissed before are dismissed already.
                        let _ = PopupManager::dismiss_popup(root, &popup);
                    }
                }
                root.and_then(|root| {
                    self.window_for_surface(&root)
                        .map(KeyboardFocusTarget::Window)
                        .or_else(|| {
                            self.layer_for_surface(&root)
                                .map(|(_, layer)| KeyboardFocusTarget::Layer(layer))
                        })
                })
            }
            focus => focus,
        };
        // The fingers that are down are no longer anyone's ([`crate::touch`]).
        self.touch_cancel_all();
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.clock.now().as_millis();
        let pointer = self.pointer.clone();
        pointer.unset_grab(self, serial, smithay::backend::input::InputTime::from_millis(time));
        self.interactive = None;
        self.dnd_icon = None;
        self.portal.grabs.release_all(self.clock.now().into());

        // The keyboard: nobody has it until a lock surface maps.
        if focus.is_some() {
            self.lock.restore_focus = focus;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            // A menu's grab would keep the keyboard for its popup.
            keyboard.unset_grab(self);
            let had_focus = keyboard.current_focus().is_some();
            keyboard.set_focus(self, None, serial);
            // Smithay reports a new focus through `SeatHandler::focus_changed`, not a cleared
            // one.
            if had_focus {
                self.on_focus_changed(None);
            }
        }
        // The pointer: only lock surfaces are under it now (pointer constraints end with the
        // focus of their surface).
        self.refresh_pointer_focus();

        match &self.lock.phase {
            LockPhase::Internal { reason, .. } => {
                info!(generation, outputs = outputs.len(), %reason, "session locked by the lock screen")
            }
            _ => {
                self.arm_lock_timer();
                info!(generation, outputs = outputs.len(), "session locking");
            }
        }
        self.on_lock_changed(true);
        self.lock_check();
    }

    /// Locks the session with the panel's own lock screen (S2 CMP.14, 03 §6.11.1): `Super+L` and
    /// the `lock` action, the idle lock, the sleep lock, logind's `Lock`, the power grid's tile.
    /// An unlocked session is blanked at once as for a locker ([`Skarn::start_lock`]), and every
    /// output shows the lock screen in the panel's secure band from its next frame; a session
    /// someone holds locked already is left as it is. Refused, the session staying unlocked with
    /// one log line and a notification, when skarn-auth could not unlock it (contract A11).
    pub fn lock_internal(&mut self, reason: LockReason) -> LockStart {
        if self.is_locked() {
            debug!(%reason, phase = ?self.lock.phase.kind(), "locked already");
            return LockStart::Already;
        }
        if !self.panel_can_lock() {
            self.panel_lock_refused(reason);
            return LockStart::Refused;
        }
        self.lock.generation += 1;
        self.lock.phase = LockPhase::Internal {
            generation: self.lock.generation,
            since: Instant::now(),
            reason,
        };
        self.start_lock();
        self.panel_lock_sync();
        LockStart::Locked
    }

    /// Ends the native lock of `generation`: only the lock screen calls this, when PAM said
    /// `Unlocked` for an attempt of this lock (03 §6.11.1). Nothing else ends a native lock: no
    /// action, bind, client or logind `Unlock`. False (and nothing changes) when `generation`
    /// does not hold the session.
    pub fn unlock_internal(&mut self, generation: u64) -> bool {
        match &self.lock.phase {
            LockPhase::Internal {
                generation: holding, ..
            } if *holding == generation => {}
            phase => {
                warn!(generation, phase = ?phase.kind(), "an unlock for a lock that does not hold the session");
                return false;
            }
        }
        self.finish_unlock();
        true
    }

    /// Re-checks `locked` every [`LOCK_SURFACE_WAIT`] while locking: the wait for the lock
    /// surfaces ends with the first, and a session that another VT took meanwhile is seen by a
    /// later one.
    fn arm_lock_timer(&mut self) {
        if let Some(token) = self.lock.wait_timer.take() {
            self.handle.remove(token);
        }
        let timer = Timer::from_duration(LOCK_SURFACE_WAIT);
        let inserted = self.handle.insert_source(timer, |_, _, state| {
            if state.lock.phase.kind() != PhaseKind::Locking {
                state.lock.wait_timer = None;
                return TimeoutAction::Drop;
            }
            state.lock_check();
            if state.lock.phase.kind() == PhaseKind::Locking {
                TimeoutAction::ToDuration(LOCK_SURFACE_WAIT)
            } else {
                state.lock.wait_timer = None;
                TimeoutAction::Drop
            }
        });
        match inserted {
            Ok(token) => self.lock.wait_timer = Some(token),
            Err(err) => error!("the lock cannot wait for its surfaces: {}", err.error),
        }
    }

    fn disarm_lock_timer(&mut self) {
        if let Some(token) = self.lock.wait_timer.take() {
            self.handle.remove(token);
        }
    }

    /// What `output` says for the `locked` check. Under the native lock a frame counts as one
    /// "with its lock surface" when it held the lock screen, the panel's secure band (A10).
    fn output_lock_status(&self, output: &Output) -> OutputLockStatus {
        let internal = self.lock.phase.kind() == PhaseKind::Internal;
        match self.lock_presented(output) {
            Some((generation, with_surface)) => OutputLockStatus {
                dark: self.output_power(output) == OutputPower::Off,
                presented: (
                    generation,
                    // A mirror shows the lock screen of the output it mirrors.
                    with_surface
                        || (internal
                            && self
                                .panel
                                .host
                                .secure_drawn(&self.mirror_of(&output.name()).unwrap_or_else(|| output.name()))),
                ),
            },
            // No backend state: it shows nothing.
            None => OutputLockStatus {
                dark: true,
                presented: (0, false),
            },
        }
    }

    /// Sends `locked` if every output shows the lock now (01 §9.4). Called at every presented
    /// frame of a locked output, when an output is powered off, by the wait timer and once per
    /// loop turn while locking (an output that went away). Nothing unless locking.
    pub(crate) fn lock_check(&mut self) {
        if self.lock.phase.kind() == PhaseKind::Internal {
            // No `locked` to send: a sleep lock waiting for the lock screen to show is looked at.
            self.panel_sleep_lock_check();
            return;
        }
        let LockPhase::Locking { since, generation, .. } = &self.lock.phase else {
            return;
        };
        let (since, generation) = (*since, *generation);
        let waited = since.elapsed() >= LOCK_SURFACE_WAIT;
        let statuses: Vec<OutputLockStatus> = self
            .space
            .outputs()
            .cloned()
            .chain(self.mirror_outputs())
            .map(|output| self.output_lock_status(&output))
            .collect();
        if !lock_ready(generation, self.backend.is_active(), waited, statuses) {
            return;
        }
        let LockPhase::Locking { locker, client, .. } = std::mem::take(&mut self.lock.phase) else {
            unreachable!("the phase was checked above");
        };
        let lock = locker.ext_session_lock().clone();
        locker.lock();
        self.lock.phase = LockPhase::Locked {
            lock,
            client,
            generation,
        };
        self.disarm_lock_timer();
        info!(generation, waited = ?since.elapsed(), "session locked");
        // A sleep lock waiting for the lock to show is answered now (S2 CORE.5).
        self.panel_sleep_lock_check();
    }

    /// Whether [`lock_ready`] holds now for the current (or last) lock's generation, the wait
    /// for the lock surfaces counted as over: every output presented a locked frame of it or is
    /// dark. For the sleep lock (S2 CORE.5), which asks for an abandoned lock too, where no
    /// `locked` event says so. Under the native lock a frame counts once it held the lock
    /// screen, or any locked frame once [`LOCK_SURFACE_WAIT`] passed since it locked, as for a
    /// locker.
    pub fn lock_ready_now(&self) -> bool {
        let statuses: Vec<OutputLockStatus> = self
            .space
            .outputs()
            .cloned()
            .chain(self.mirror_outputs())
            .map(|output| self.output_lock_status(&output))
            .collect();
        let waited = match &self.lock.phase {
            LockPhase::Internal { since, .. } => since.elapsed() >= LOCK_SURFACE_WAIT,
            _ => true,
        };
        lock_ready(
            self.lock.current_generation(),
            self.backend.is_active(),
            waited,
            statuses,
        )
    }

    /// The per-turn step of the lock (01 §16.1): an unlock asked for is resolved, a locker that
    /// died leaves the session abandoned, and the keyboard goes back to a lock surface if it
    /// left. Nothing when the session is not locked.
    pub fn lock_refresh(&mut self) {
        let unlock_pending = std::mem::take(&mut self.lock.unlock_pending);
        match self.lock.phase.kind() {
            PhaseKind::Unlocked | PhaseKind::Abandoned | PhaseKind::Internal => {}
            PhaseKind::Locking => {
                if !self.lock.phase.locker_alive() {
                    self.lock_abandon("the locker went away before the session was locked");
                } else {
                    self.lock_check();
                }
            }
            PhaseKind::Locked => {
                let connected = self.lock.phase.client().is_some_and(|client| {
                    self.display_handle
                        .backend_handle()
                        .get_client_data(client.clone())
                        .is_ok()
                });
                let alive = self.lock.phase.locker_alive();
                if unlock_pending {
                    match unlock_verdict(alive, connected) {
                        UnlockVerdict::Unlock => {
                            self.finish_unlock();
                            return;
                        }
                        UnlockVerdict::Abandon => self.lock_abandon("the locker went away while unlocking"),
                        UnlockVerdict::Refuse => warn!("a client that does not hold the lock asked to unlock"),
                    }
                } else if !alive {
                    self.lock_abandon("the locker went away");
                }
            }
        }
        if self.is_locked() {
            self.lock_give_keyboard();
        }
    }

    /// The locker died: the session stays locked on `[lock] color` and `[lock] recovery` runs.
    fn lock_abandon(&mut self, why: &str) {
        let generation = self.lock.current_generation();
        // Dropping a locker that never sent `locked` sends `finished` to an object that is gone.
        self.lock.phase = LockPhase::Abandoned { generation };
        self.lock.surfaces.clear();
        self.disarm_lock_timer();
        let color = self.config.lock.color.to_color32f();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in &outputs {
            set_lock_view(
                output,
                Some(LockView {
                    surface: None,
                    color,
                    generation,
                }),
            );
        }
        self.schedule_repaint_all();
        error!(
            generation,
            "{why}: the session stays locked until a new locker unlocks it"
        );
        if let Some(recovery) = self.config.lock.recovery.clone() {
            info!(command = %recovery, "starting [lock] recovery");
            self.spawn(&recovery);
        }
    }

    /// The locker unlocked (01 §9.7): the outputs show the session again, the dialogs come back
    /// and the keyboard goes where it was, or to where it was asked to go meanwhile.
    fn finish_unlock(&mut self) {
        let generation = self.lock.current_generation();
        self.lock.phase = LockPhase::Unlocked;
        self.lock.surfaces.clear();
        self.lock.refocus = false;
        self.disarm_lock_timer();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in &outputs {
            set_lock_view(output, None);
            self.backend.reset_buffers(output);
        }
        self.schedule_repaint_all();
        info!(generation, "session unlocked");

        self.ui_resume();
        let restore = self
            .lock
            .restore_focus
            .take()
            .filter(|focus| focus.alive() && self.ui_focus_shown(focus));
        let serial = SERIAL_COUNTER.next_serial();
        if self.ui.is_modal() {
            // The dialogs have the keyboard again; the focus goes there when they close.
            self.ui.focus_requested(restore);
        } else {
            match restore {
                Some(KeyboardFocusTarget::Window(window)) => self.focus_window(&window, serial),
                Some(KeyboardFocusTarget::Layer(layer)) => self.focus_layer(&layer, serial),
                Some(focus) => {
                    if let Some(keyboard) = self.seat.get_keyboard() {
                        keyboard.set_focus(self, Some(focus), serial);
                    }
                }
                None => self.refocus_topmost(serial),
            }
            // A lock surface that is still alive does not keep the keyboard.
            let lock_focused = self
                .keyboard_focus()
                .is_some_and(|focus| matches!(focus, KeyboardFocusTarget::Lock(_)));
            if lock_focused {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
                }
                self.on_focus_changed(None);
            }
        }
        self.refresh_pointer_focus();
        self.on_lock_changed(false);
        // `[general] panel = false` read while the lock screen held the session (S2 CMP.14).
        self.panel_lock_apply_deferred();
    }

    /// Gives the keyboard to a lock surface if no live lock surface has it (or the safety net
    /// of [`Skarn::lock_focus_changed`] asked): the one on the focused output, else any that has
    /// a buffer. With none to give it to, nobody has it.
    fn lock_give_keyboard(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let refocus = std::mem::take(&mut self.lock.refocus);
        let focus = keyboard.current_focus();
        if self.lock.phase.kind() == PhaseKind::Internal {
            // The native lock has no lock surface: nobody has the keyboard, and its keys reach
            // the lock screen through the key filter (contract A10). A `None` focus is right.
            if focus.is_some() {
                keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
                // Smithay does not report a cleared focus.
                self.on_focus_changed(None);
            }
            return;
        }
        let has_lock = matches!(&focus, Some(KeyboardFocusTarget::Lock(surface)) if surface.alive());
        if has_lock && !refocus {
            return;
        }
        let focused_output = self.focused_output().map(|output| output.name());
        let mapped = |surface: &&LockSurface| surface.alive() && has_buffer(surface.wl_surface());
        let target = focused_output
            .and_then(|name| self.lock.surfaces.get(&name).filter(mapped))
            .or_else(|| {
                let mut names: Vec<&String> = self.lock.surfaces.keys().collect();
                names.sort();
                names
                    .into_iter()
                    .find_map(|name| self.lock.surfaces.get(name).filter(mapped))
            })
            .map(|surface| KeyboardFocusTarget::Lock(surface.wl_surface().clone()));
        if target == focus {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        match target {
            Some(target) => {
                debug!("a lock surface takes the keyboard");
                keyboard.set_focus(self, Some(target), serial);
            }
            None => {
                keyboard.set_focus(self, None, serial);
                // Smithay does not report a cleared focus.
                self.on_focus_changed(None);
            }
        }
    }

    /// A click at `location` while the session is locked (`update_keyboard_focus`): a click on a
    /// lock surface gives it the keyboard (so a click on another output's lock surface moves the
    /// keyboard there); any other click leaves the focus alone.
    pub(crate) fn lock_click(&mut self, location: Point<f64, Logical>) {
        let Some(Some(PointerTarget::Surface(surface, _))) = lock_pointer_target(self, location) else {
            return;
        };
        let root = root_surface(&surface);
        if !self.lock.surfaces.values().any(|lock| *lock.wl_surface() == root) {
            return;
        }
        let target = KeyboardFocusTarget::Lock(root);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus().as_ref() != Some(&target) {
            keyboard.set_focus(self, Some(target), SERIAL_COUNTER.next_serial());
        }
    }

    /// A new output while locked shows `[lock] color` until the locker gives it a surface
    /// (the body of [`Skarn::on_output_added`]).
    pub(crate) fn lock_output_added(&mut self, output: &Output) {
        if !self.is_locked() {
            return;
        }
        set_lock_view(
            output,
            Some(LockView {
                surface: None,
                color: self.config.lock.color.to_color32f(),
                generation: self.lock.current_generation(),
            }),
        );
        self.schedule_repaint_output(output);
    }

    /// Whether `surface` is a lock surface of the lock that holds the session, which is not
    /// being unlocked: whether its commits are checked as a lock surface's (see
    /// [`crate::dead_roles`]). Smithay does not say whether a lock surface's object is alive; one
    /// the locker destroyed is no longer the lock's once the locker made another for its output,
    /// the output went away or the lock ended, and after `unlock_and_destroy` the locker's
    /// surfaces are on their way out.
    pub(crate) fn lock_holds_surface(&self, surface: &WlSurface) -> bool {
        matches!(self.lock.phase.kind(), PhaseKind::Locking | PhaseKind::Locked)
            && !self.lock.unlock_pending
            && self.lock.surfaces.values().any(|lock| lock.wl_surface() == surface)
    }

    /// An output is going away (the body of [`Skarn::on_output_removed`]): its lock surface is
    /// forgotten; the next loop turn checks `locked` without it.
    pub(crate) fn lock_output_removed(&mut self, output: &Output) {
        self.lock.surfaces.remove(&output.name());
        set_lock_view(output, None);
    }

    /// The outputs' sizes may have changed (a mode, scale or transform): every lock surface is
    /// told its output's size (a configure only when it changed).
    pub(crate) fn lock_outputs_changed(&mut self) {
        if !self.is_locked() {
            return;
        }
        for (name, surface) in &self.lock.surfaces {
            let Some(output) = self.space.outputs().find(|output| output.name() == *name) else {
                continue;
            };
            let Some(geometry) = self.space.output_geometry(output) else {
                continue;
            };
            let size = (geometry.size.w.max(0) as u32, geometry.size.h.max(0) as u32);
            surface.with_pending_state(|state| state.size = Some(size.into()));
            surface.send_configure();
        }
    }
}

impl SessionLockHandler for Skarn {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        let Some(client) = confirmation.ext_session_lock().client().map(|client| client.id()) else {
            return;
        };
        // A locker that died but was not noticed yet does not hold the session any more.
        if matches!(self.lock.phase.kind(), PhaseKind::Locking | PhaseKind::Locked) && !self.lock.phase.locker_alive() {
            self.lock_abandon("the locker went away");
        }
        // A native lock that skarn-auth can no longer open gives way to a locker (03 §6.11.1).
        let auth_failed = self.lock.phase.kind() == PhaseKind::Internal && !self.panel_can_lock();
        match lock_request(self.lock.phase.kind(), auth_failed) {
            LockRequest::Start => {
                self.lock.generation += 1;
                self.lock.phase = LockPhase::Locking {
                    locker: confirmation,
                    client,
                    since: Instant::now(),
                    generation: self.lock.generation,
                };
                self.start_lock();
            }
            LockRequest::TakeOver => {
                let generation = self.lock.current_generation();
                let internal = self.lock.phase.kind() == PhaseKind::Internal;
                if internal {
                    warn!(
                        generation,
                        "skarn-auth cannot open the lock screen: a locker takes over"
                    );
                } else {
                    info!(generation, "a new locker takes over the abandoned lock");
                }
                self.lock.surfaces.clear();
                self.lock.phase = LockPhase::Locking {
                    locker: confirmation,
                    client,
                    since: Instant::now(),
                    generation,
                };
                if internal {
                    // The lock screen goes: the locker's surfaces show instead.
                    self.panel_lock_sync();
                }
                self.arm_lock_timer();
                self.lock_check();
            }
            LockRequest::Refuse => {
                warn!("the session is locked already; the new lock is refused");
                // Dropping it sends `finished`.
                drop(confirmation);
            }
        }
    }

    fn unlock(&mut self) {
        // Decided in `lock_refresh`, against the lock that holds the session (see the module
        // docs): Smithay does not say which lock asked.
        if self.lock.phase.kind() == PhaseKind::Locked {
            self.lock.unlock_pending = true;
        } else {
            debug!(phase = ?self.lock.phase.kind(), "unlock ignored");
        }
    }

    fn new_surface(&mut self, surface: LockSurface, wl_output: WlOutput) {
        let Some(output) = Output::from_resource(&wl_output) else {
            debug!("a lock surface for an output that is gone; never shown");
            return;
        };
        let owner = surface.wl_surface().client().map(|client| client.id());
        if owner.is_none() || self.lock.phase.client() != owner.as_ref() {
            debug!(
                output = output.name(),
                "a lock surface of a lock that does not hold the session; never shown"
            );
            return;
        }
        if let Some(geometry) = self.space.output_geometry(&output) {
            let size = (geometry.size.w.max(0) as u32, geometry.size.h.max(0) as u32);
            // Smithay sends the initial configure once this returns.
            surface.with_pending_state(|state| state.size = Some(size.into()));
        }
        debug!(output = output.name(), "lock surface created");
        self.lock.surfaces.insert(output.name(), surface);
    }
}
crate::dispatch::delegate_session_lock!(Skarn);

/// A lock phase set directly, for the tests of what the rest of Skarn does while the session is
/// locked (the panel's auth glue, S2 CORE.5): no locker and no frames are needed.
#[cfg(test)]
impl Skarn {
    /// Locks the session as a locker that died would leave it: `Abandoned`, a new generation.
    pub(crate) fn lock_abandoned_for_test(&mut self) {
        self.lock.generation += 1;
        self.lock.phase = LockPhase::Abandoned {
            generation: self.lock.generation,
        };
        self.on_lock_changed(true);
    }

    /// Unlocks a session locked by [`Skarn::lock_abandoned_for_test`].
    pub(crate) fn unlock_for_test(&mut self) {
        self.lock.phase = LockPhase::Unlocked;
        self.on_lock_changed(false);
    }
}

#[cfg(test)]
mod tests;
