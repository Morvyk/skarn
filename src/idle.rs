//! Idle: ext-idle-notify-v1, idle inhibitors and inhibition by the IPC (01 §10).
//!
//! # Activity
//!
//! A person's input reaches [`Skarn::idle_activity`] through the hook
//! [`Skarn::on_user_activity`]: physical input (the test socket's too, on a headless seat) and
//! the virtual keyboard and pointer, never the IPC's input actions or Skarn's typist, so that a
//! script neither keeps the session awake nor tells an idle daemon someone is there (contract
//! A8). Every activity is recorded on the compositor's clock for the IPC's
//! `SessionState.last_activity_ms` (A36); the notifier hears of it at most every
//! [`ACTIVITY_INTERVAL`], because each call re-arms the timer of every notification, which a
//! 1000 Hz mouse would otherwise do a thousand times a second. Activity that comes inside the
//! interval is not lost: it is handed on when the interval is over (a trailing call), so that
//! no notification idles early and no `idled` goes without its `resumed`.
//!
//! # Inhibition
//!
//! Idle is inhibited ([`inhibits`]) while the session is not locked and either an IPC holder
//! (`inhibit-idle`) or a *visible* `zwp_idle_inhibitor_v1` exists: one whose surface belongs to
//! a window in the space (its workspace is shown, it is not minimized) on an output that is lit,
//! to a layer surface mapped on a lit output, or to a popup of either. An inhibitor of a video
//! player on a hidden workspace, or on a screen that was switched off, keeps nothing awake.
//! [`Skarn::idle_refresh`] applies the rule once per main-loop turn, since visibility changes
//! with workspaces, minimizing, output power and the lock; it hands the result to the notifier
//! (which only honours it for notifications that asked for it: `get_idle_notification`, what
//! Quickshell's `respectInhibitors` uses) and keeps each window's `idle_inhibiting` fact current
//! for the IPC.
//!
//! IPC holders are one per connection ([`IdleInhibitOwner`] = the connection's id), released
//! when their connection closes, so that a crashed script cannot keep the screen on for ever;
//! the key bindings share owner 0 (a caffeine toggle).
//!
//! Both globals are offered to every client: Smithay's constructors take no filter, and they
//! reveal only idleness (01 §15).

use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap},
    time::{Duration, Instant},
};

use skarn_ipc::{action::Toggle, ActionReply, ErrorBody};
use smithay::{
    delegate_idle_inhibit, delegate_idle_notify,
    desktop::{find_popup_root_surface, layer_map_for_output, Window, WindowSurfaceType},
    output::Output,
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            LoopHandle, RegistrationToken,
        },
        wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle, Resource},
    },
    utils::IsAlive,
    wayland::{
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
        seat::WaylandFocus,
    },
};
use tracing::{debug, info};

use crate::{
    capture::toplevels::{clip, ToplevelId},
    hooks::WindowChange,
    ipc::{actions::ActionOrigin, ConnId},
    power::OutputPower,
    state::{root_surface, Skarn},
    window as win,
};

/// The notifier hears of activity at most this often (01 §10): a `resumed` is late by at most
/// this much.
pub const ACTIVITY_INTERVAL: Duration = Duration::from_millis(16);

/// Who holds an IPC idle inhibitor: an IPC connection (one inhibitor per connection), or 0 for
/// the key bindings, which share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdleInhibitOwner(pub u64);

impl IdleInhibitOwner {
    /// The key bindings' shared inhibitor.
    pub const BINDS: IdleInhibitOwner = IdleInhibitOwner(0);
}

/// One thing keeping the session awake, for the IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleInhibitorInfo {
    /// A visible `zwp_idle_inhibitor_v1` of a client surface: of the listed window with this
    /// identifier, or of no listed window (a layer surface) for `None`.
    Surface { window: Option<ToplevelId> },
    /// An IPC holder (`inhibit-idle`) and the reason it gave.
    Ipc { owner: IdleInhibitOwner, reason: String },
}

/// Idle notifications, inhibitors and the activity clock: the Skarn field `idle`.
pub struct IdleState {
    notifier: IdleNotifierState<Skarn>,
    _inhibit: IdleInhibitManagerState,
    /// The surfaces with idle inhibitors, and how many each has: Smithay reports each
    /// inhibitor's creation and destruction, and a surface may have several.
    inhibitors: HashMap<WlSurface, usize>,
    /// The IPC's holders and their reasons.
    ipc: BTreeMap<IdleInhibitOwner, String>,
    throttle: Throttle,
    /// The timer that hands deferred activity on ([`Throttle`]).
    flush: Option<RegistrationToken>,
    /// When the last activity came, on the compositor's clock.
    last_activity: Option<Duration>,
    /// What the notifier was last told.
    inhibited: bool,
    /// The windows last marked as holding the session awake.
    inhibiting: Vec<Window>,
}

impl IdleState {
    /// Creates `ext_idle_notifier_v1` (version 2) and `zwp_idle_inhibit_manager_v1` for every
    /// client.
    pub fn new(dh: &DisplayHandle, handle: LoopHandle<'static, Skarn>) -> IdleState {
        IdleState {
            notifier: IdleNotifierState::new(dh, handle),
            _inhibit: IdleInhibitManagerState::new::<Skarn>(dh),
            inhibitors: HashMap::new(),
            ipc: BTreeMap::new(),
            throttle: Throttle::default(),
            flush: None,
            last_activity: None,
            inhibited: false,
            inhibiting: Vec::new(),
        }
    }
}

/// What to do with one activity ([`Throttle::activity`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// Tell the notifier now.
    Notify,
    /// Tell it at this instant: the interval is not over. The first activity deferred in an
    /// interval asks for a timer.
    Defer(Instant),
    /// Already deferred: the timer asked for covers it.
    Deferred,
}

/// At most one notification of activity per [`ACTIVITY_INTERVAL`], with a trailing one for
/// activity that came inside the interval.
#[derive(Debug, Default)]
struct Throttle {
    /// When the notifier was last told.
    last: Option<Instant>,
    /// Activity came since, and a flush is due.
    deferred: bool,
}

impl Throttle {
    fn activity(&mut self, now: Instant) -> Pass {
        if self.deferred {
            return Pass::Deferred;
        }
        match self.last {
            Some(last) if now.saturating_duration_since(last) < ACTIVITY_INTERVAL => {
                self.deferred = true;
                Pass::Defer(last + ACTIVITY_INTERVAL)
            }
            _ => {
                self.last = Some(now);
                Pass::Notify
            }
        }
    }

    /// The deferred activity's time has come: whether to tell the notifier.
    fn flush(&mut self, now: Instant) -> bool {
        if !std::mem::take(&mut self.deferred) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Where an inhibiting surface is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// Nowhere: on a hidden workspace, minimized, not mapped (or no longer a window or layer).
    Nowhere,
    /// Only on outputs that are switched off.
    Dark,
    /// On at least one lit output.
    Lit,
}

/// The rule of 01 §10: idle is inhibited while the session is unlocked and an IPC holder or an
/// inhibitor on a lit output exists.
fn inhibits(locked: bool, ipc_holders: usize, surfaces: impl IntoIterator<Item = Shown>) -> bool {
    !locked && (ipc_holders > 0 || surfaces.into_iter().any(|shown| shown == Shown::Lit))
}

impl Skarn {
    /// A person used the keyboard or the pointer (the idle line of
    /// [`Skarn::on_user_activity`]): records the time and resets the idle timers.
    pub(crate) fn idle_activity(&mut self) {
        self.idle.last_activity = Some(self.clock.now().into());
        self.notify_activity();
    }

    /// Resets the idle timers of every notification, at most every [`ACTIVITY_INTERVAL`];
    /// activity inside the interval is handed on when it is over.
    pub(crate) fn notify_activity(&mut self) {
        match self.idle.throttle.activity(Instant::now()) {
            Pass::Notify => self.idle.notifier.notify_activity(&self.seat),
            Pass::Deferred => {}
            Pass::Defer(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                let token = self.handle.insert_source(Timer::from_duration(wait), |_, _, state| {
                    state.idle.flush = None;
                    if state.idle.throttle.flush(Instant::now()) {
                        state.idle.notifier.notify_activity(&state.seat);
                    }
                    TimeoutAction::Drop
                });
                match token {
                    Ok(token) => self.idle.flush = Some(token),
                    // Without a timer the next activity is told at once instead.
                    Err(_) => self.idle.throttle.deferred = false,
                }
            }
        }
    }

    /// Holds (`Some(reason)`) or releases (`None`) `owner`'s IPC idle inhibitor. Holding again
    /// replaces the reason.
    pub fn set_ipc_idle_inhibit(&mut self, owner: IdleInhibitOwner, reason: Option<String>) {
        match reason {
            Some(reason) => {
                self.idle.ipc.insert(owner, clip(reason));
            }
            None => {
                if self.idle.ipc.remove(&owner).is_none() {
                    return;
                }
            }
        }
        // At once, so that a `session` asked for next in the same batch sees it.
        self.idle_refresh();
    }

    /// Whether idle is inhibited (a visible idle inhibitor, or an IPC holder, while the session
    /// is not locked), as the notifier was last told.
    pub fn idle_inhibited(&self) -> bool {
        self.idle.inhibited
    }

    /// What holds the session awake, for the IPC: the visible idle inhibitors (one entry per
    /// window, one per layer surface) and the IPC's holders, in the order of their owners.
    /// While the session is locked these are listed still, though none of them counts then
    /// ([`Skarn::idle_inhibited`]).
    pub fn idle_inhibitors(&self) -> Vec<IdleInhibitorInfo> {
        let mut list = Vec::new();
        for surface in self.idle.inhibitors.keys().filter(|surface| surface.is_alive()) {
            let (shown, window) = self.inhibitor_shown(surface);
            if shown != Shown::Lit {
                continue;
            }
            let id = window.and_then(|window| {
                self.capture
                    .toplevels()
                    .find(|info| *info.window == window)
                    .map(|info| info.identifier.clone())
            });
            let info = IdleInhibitorInfo::Surface { window: id };
            if !matches!(&info, IdleInhibitorInfo::Surface { window: Some(_) }) || !list.contains(&info) {
                list.push(info);
            }
        }
        list.extend(self.idle.ipc.iter().map(|(owner, reason)| IdleInhibitorInfo::Ipc {
            owner: *owner,
            reason: reason.clone(),
        }));
        list
    }

    /// When the last physical or virtual-device input came, in milliseconds on the compositor's
    /// monotonic clock (the clock of the IPC's `last_focused_ms`); `None` before the first.
    pub fn last_activity_ms(&self) -> Option<u64> {
        self.idle.last_activity.map(|time| time.as_millis() as u64)
    }

    /// The `inhibit-idle` action (contract A20): a key binding's toggles the bindings' shared
    /// inhibitor, an IPC connection's its own (as does a binding a connection's `key` fired,
    /// which goes with the connection). Without a `reason`, the log line's description of the
    /// origin is kept as one.
    pub fn inhibit_idle_action(
        &mut self,
        state: Toggle,
        reason: Option<&str>,
        origin: &ActionOrigin,
    ) -> Result<ActionReply, ErrorBody> {
        let owner = match origin {
            ActionOrigin::Bind => IdleInhibitOwner::BINDS,
            ActionOrigin::Ipc { conn, .. } | ActionOrigin::SyntheticBind { conn } => IdleInhibitOwner(conn.0),
        };
        let hold = state.apply(self.idle.ipc.contains_key(&owner));
        info!(state = state.as_str(), hold, "idle inhibitor requested by {origin}");
        let reason = hold.then(|| reason.map_or_else(|| origin.to_string(), str::to_owned));
        self.set_ipc_idle_inhibit(owner, reason);
        Ok(ActionReply::default())
    }

    /// IPC connection `conn` closed: its inhibitor goes with it (the hook
    /// [`Skarn::on_ipc_connection_closed`]).
    pub(crate) fn idle_ipc_closed(&mut self, conn: ConnId) {
        self.set_ipc_idle_inhibit(IdleInhibitOwner(conn.0), None);
    }

    /// Applies the inhibition rule, once per main-loop turn after everything that changes what
    /// is shown (01 §16.1): prunes dead surfaces, tells the notifier and the hook
    /// [`Skarn::on_idle_inhibit_changed`] of a change, and keeps the windows' `idle_inhibiting`
    /// current. Cheap when no surface has an inhibitor.
    pub(crate) fn idle_refresh(&mut self) {
        self.idle.inhibitors.retain(|surface, _| surface.is_alive());
        let locked = self.is_locked();
        let places: Vec<(Shown, Option<Window>)> = self
            .idle
            .inhibitors
            .keys()
            .map(|surface| self.inhibitor_shown(surface))
            .collect();
        let inhibited = inhibits(locked, self.idle.ipc.len(), places.iter().map(|(shown, _)| *shown));

        let mut windows: Vec<Window> = Vec::new();
        if !locked {
            for (shown, window) in places {
                if let (Shown::Lit, Some(window)) = (shown, window) {
                    if !windows.contains(&window) {
                        windows.push(window);
                    }
                }
            }
        }
        let previous = std::mem::replace(&mut self.idle.inhibiting, windows.clone());
        for window in previous.iter().filter(|window| !windows.contains(window)) {
            if win::set_inhibits_idle(window, false) && window.alive() {
                self.on_window_changed(window, WindowChange::empty());
            }
        }
        for window in &windows {
            if win::set_inhibits_idle(window, true) {
                self.on_window_changed(window, WindowChange::empty());
            }
        }

        if inhibited != self.idle.inhibited {
            self.idle.inhibited = inhibited;
            self.idle.notifier.set_is_inhibited(inhibited);
            debug!(inhibited, holders = self.idle.ipc.len(), "idle inhibition changed");
            self.on_idle_inhibit_changed(inhibited);
        }
    }

    /// Where the inhibiting `surface` is shown, and the window it belongs to, if any.
    fn inhibitor_shown(&self, surface: &WlSurface) -> (Shown, Option<Window>) {
        let mut root = root_surface(surface);
        if let Some(popup) = self.popups.find_popup(&root) {
            match find_popup_root_surface(&popup) {
                Ok(parent) => root = root_surface(&parent),
                Err(_) => return (Shown::Nowhere, None),
            }
        }
        let window = self
            .space
            .elements()
            .find(|window| window.wl_surface().as_deref() == Some(&root));
        if let Some(window) = window {
            let outputs = self.space.outputs_for_element(window);
            return (self.shown_on(outputs.iter()), Some(window.clone()));
        }
        let layer_output = self.space.outputs().find(|output| {
            layer_map_for_output(output)
                .layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)
                .is_some()
        });
        (self.shown_on(layer_output), None)
    }

    fn shown_on<'a>(&self, outputs: impl IntoIterator<Item = &'a Output>) -> Shown {
        let mut shown = Shown::Nowhere;
        for output in outputs {
            if self.output_power(output) == OutputPower::On {
                return Shown::Lit;
            }
            shown = Shown::Dark;
        }
        shown
    }
}

impl IdleNotifierHandler for Skarn {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle.notifier
    }
}

impl IdleInhibitHandler for Skarn {
    fn inhibit(&mut self, surface: WlSurface) {
        *self.idle.inhibitors.entry(surface).or_default() += 1;
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Entry::Occupied(mut entry) = self.idle.inhibitors.entry(surface) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

delegate_idle_notify!(Skarn);
delegate_idle_inhibit!(Skarn);

#[cfg(test)]
mod tests;
