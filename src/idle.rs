//! Idle: ext-idle-notify-v1, idle inhibitors and inhibition by the IPC.
//!
//! For now only the queries the rest of Skarn reads, answering as a session without idle
//! tracking does: the IPC's `SessionState.idle_inhibited` and `last_activity_ms`. They exist
//! before idle itself so that their readers do not wait for it; S1.WM.15 replaces their bodies
//! and adds the protocols, the IPC's inhibitors and the activity clock.

// Read by the IPC, which comes after this; idle fills them in (WM.15).
#![allow(dead_code)]

use crate::{capture::toplevels::ToplevelId, state::Skarn};

/// Who holds an IPC idle inhibitor: an IPC connection (one inhibitor per connection), or 0 for
/// the key bindings, which share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdleInhibitOwner(pub u64);

/// One thing keeping the session awake, for the IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleInhibitorInfo {
    /// A visible `zwp_idle_inhibitor_v1` of a client surface: of the listed window with this
    /// identifier, or of no listed window (a layer surface) for `None`.
    Surface { window: Option<ToplevelId> },
    /// An IPC holder (`inhibit-idle`) and the reason it gave.
    Ipc { owner: IdleInhibitOwner, reason: String },
}

impl Skarn {
    /// Whether idle is inhibited (a visible idle inhibitor, or an IPC holder). Placeholder until
    /// WM.15: never.
    pub fn idle_inhibited(&self) -> bool {
        false
    }

    /// What keeps the session awake, for the IPC. Placeholder until WM.15: nothing.
    pub fn idle_inhibitors(&self) -> Vec<IdleInhibitorInfo> {
        Vec::new()
    }

    /// When the last physical or virtual-device input came, in milliseconds on the compositor's
    /// monotonic clock; `None` before the first. Placeholder until WM.15: no activity recorded.
    pub fn last_activity_ms(&self) -> Option<u64> {
        None
    }
}
