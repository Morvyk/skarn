//! The client protocols of blur: `ext-background-effect-v1` ([`ext`]) and KDE's `org_kde_kwin_blur`
//! ([`kde`]), implemented by hand on the bindings Smithay re-exports (contract §7.1, §7.2).
//!
//! # Integration
//!
//! * Implement [`BackgroundEffectHandler`] for the compositor state and invoke
//!   [`crate::delegate_background_effect!`] on it.
//! * Create the globals with [`BackgroundEffectState::new`]; it is given the capability the current
//!   `[blur]` table implies ([`super::client::client_requests_allowed`]).
//! * Call [`BackgroundEffectState::set_blur_capability`] when the configuration is reloaded: it
//!   tells every bound manager when the value changed.
//! * Call [`BackgroundEffectState::commit_surface`] from the compositor's `commit` handler; it
//!   returns `true` when what the surface asks for changed.
//! * Read a surface's committed request with [`super::client::client_blur`].
//!
//! # Who sees what
//!
//! Only [`ClientRole::Regular`] and [`ClientRole::Sandboxed`] clients see the globals: not the
//! typist, not the portal or its dialogs, and XWayland is not a client of it (an X11 window cannot
//! ask). KDE's protocol has no capability event, so its global is always there and what it asks is
//! ignored by whoever decides, while blur is off.

pub mod ext;
pub mod kde;

#[cfg(test)]
mod tests;

use std::sync::Mutex;

use smithay::{
    reexports::{
        wayland_protocols::ext::background_effect::v1::server::{
            ext_background_effect_manager_v1::{Capability, ExtBackgroundEffectManagerV1},
            ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
        },
        wayland_server::{
            backend::GlobalId, protocol::wl_surface::WlSurface, Client, Dispatch, DisplayHandle, GlobalDispatch,
            Resource, Weak,
        },
    },
    wayland::compositor::{with_states, SurfaceData},
};

use wayland_protocols_plasma::blur::server::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};

use super::client::{BackgroundEffectSurfaceState, ClientBlur};
use crate::client::{client_role, ClientRole};

/// Version of both managers (and of every object): each interface has only version 1.
const VERSION: u32 = 1;

/// All the `Dispatch` / `GlobalDispatch` impls the compositor state needs for the two protocols
/// (provided by [`crate::delegate_background_effect!`]), and what they need of it.
pub trait BackgroundEffectHandler:
    GlobalDispatch<ExtBackgroundEffectManagerV1, ()>
    + Dispatch<ExtBackgroundEffectManagerV1, ()>
    + Dispatch<ExtBackgroundEffectSurfaceV1, ext::SurfaceUserData>
    + GlobalDispatch<OrgKdeKwinBlurManager, ()>
    + Dispatch<OrgKdeKwinBlurManager, ()>
    + Dispatch<OrgKdeKwinBlur, kde::BlurUserData>
    + 'static
{
    /// The state of the two protocols.
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState;
}

/// The globals and the managers clients have bound.
#[derive(Debug)]
pub struct BackgroundEffectState {
    ext_global: GlobalId,
    kde_global: GlobalId,
    /// Every live `ext_background_effect_manager_v1`, told when the capability changes.
    managers: Vec<ExtBackgroundEffectManagerV1>,
    /// Whether `blur` is advertised.
    blur: bool,
}

impl BackgroundEffectState {
    /// Creates `ext_background_effect_manager_v1` and `org_kde_kwin_blur_manager`, advertising `blur`
    /// as given.
    pub fn new<D: BackgroundEffectHandler>(dh: &DisplayHandle, blur: bool) -> Self {
        BackgroundEffectState {
            ext_global: dh.create_global::<D, ExtBackgroundEffectManagerV1, _>(VERSION, ()),
            kde_global: dh.create_global::<D, OrgKdeKwinBlurManager, _>(VERSION, ()),
            managers: Vec::new(),
            blur,
        }
    }

    /// The `ext_background_effect_manager_v1` global.
    pub fn ext_global(&self) -> GlobalId {
        self.ext_global.clone()
    }

    /// The `org_kde_kwin_blur_manager` global.
    pub fn kde_global(&self) -> GlobalId {
        self.kde_global.clone()
    }

    /// Whether the `blur` capability is advertised.
    pub fn blur_capability(&self) -> bool {
        self.blur
    }

    /// The capability flags as they go on the wire.
    fn flags(&self) -> Capability {
        if self.blur {
            Capability::Blur
        } else {
            Capability::empty()
        }
    }

    /// Sets the `blur` capability and, when it changed, sends the new flags to every bound manager
    /// ("the capabilities are sent when the global is bound, and every time they change"). Requests
    /// are kept while it is off: nothing is forgotten, so they apply again when it returns.
    /// Returns whether it changed.
    pub fn set_blur_capability(&mut self, blur: bool) -> bool {
        if self.blur == blur {
            return false;
        }
        self.blur = blur;
        self.managers.retain(|manager| manager.is_alive());
        let flags = self.flags();
        for manager in &self.managers {
            manager.capabilities(flags);
        }
        true
    }

    /// Notes what the surface asks for now that a commit applied; `true` when it differs from what
    /// the previous commit left. Called from `CompositorHandler::commit`.
    pub fn commit_surface(surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            let now = states
                .cached_state
                .get::<BackgroundEffectSurfaceState>()
                .current()
                .request();
            let mut data = surface_data(states).lock().unwrap_or_else(|err| err.into_inner());
            let changed = data.applied != now;
            data.applied = now;
            changed
        })
    }
}

/// Per-`wl_surface` bookkeeping in the surface's `data_map`.
#[derive(Debug, Default)]
pub struct SurfaceObjects {
    /// The surface's `ext_background_effect_surface_v1`, if it has one (at most one).
    pub ext: Option<Weak<ExtBackgroundEffectSurfaceV1>>,
    /// The surface's latest `org_kde_kwin_blur`.
    pub kde: Option<Weak<OrgKdeKwinBlur>>,
    /// What the last commit applied, to tell a commit that changed nothing.
    applied: Option<ClientBlur>,
}

/// The surface's [`SurfaceObjects`].
fn surface_data(states: &SurfaceData) -> &Mutex<SurfaceObjects> {
    states
        .data_map
        .get_or_insert_threadsafe(|| Mutex::new(SurfaceObjects::default()))
}

/// Runs `f` on the surface's [`SurfaceObjects`].
fn with_objects<R>(surface: &WlSurface, f: impl FnOnce(&mut SurfaceObjects) -> R) -> R {
    with_states(surface, |states| {
        f(&mut surface_data(states).lock().unwrap_or_else(|err| err.into_inner()))
    })
}

/// Whether `client` may see the globals (see the [module docs](self)).
fn may_see(client: &Client) -> bool {
    matches!(
        client_role(client),
        Some(ClientRole::Regular | ClientRole::Sandboxed(_))
    )
}

/// Delegates the two protocols' objects to [`BackgroundEffectState`].
#[macro_export]
macro_rules! delegate_background_effect {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1: ()
        ] => $crate::effects::protocol::BackgroundEffectState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1: ()
        ] => $crate::effects::protocol::BackgroundEffectState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1: $crate::effects::protocol::ext::SurfaceUserData
        ] => $crate::effects::protocol::BackgroundEffectState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::wayland_protocols_plasma::blur::server::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager: ()
        ] => $crate::effects::protocol::BackgroundEffectState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::wayland_protocols_plasma::blur::server::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager: ()
        ] => $crate::effects::protocol::BackgroundEffectState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::wayland_protocols_plasma::blur::server::org_kde_kwin_blur::OrgKdeKwinBlur: $crate::effects::protocol::kde::BlurUserData
        ] => $crate::effects::protocol::BackgroundEffectState);
    };
}
