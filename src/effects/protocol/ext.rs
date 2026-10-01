//! `ext-background-effect-v1`, version 1 (contract §7.1).
//!
//! `set_blur_region` copies the region at the request and writes it to the surface's *pending*
//! [`BackgroundEffectSurfaceState`]; the next commit that applies makes it current. A `null` or an
//! empty region asks for nothing, and so does destroying the object (the pending state is cleared,
//! applied at the next commit). The capability is sent when a manager is bound and whenever it
//! changes ([`BackgroundEffectState::set_blur_capability`]); the requests of a surface are kept
//! while it is off.

use smithay::{
    reexports::{
        wayland_protocols::ext::background_effect::v1::server::{
            ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
            ext_background_effect_surface_v1::{self, ExtBackgroundEffectSurfaceV1},
        },
        wayland_server::{
            backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
            GlobalDispatch, New, Resource, Weak,
        },
    },
    wayland::compositor::{get_parent, get_region_attributes, with_states},
};
use tracing::debug;

use super::{may_see, with_objects, BackgroundEffectHandler, BackgroundEffectState};
use crate::effects::client::{BackgroundEffectSurfaceState, BlurShape};

/// User data of an `ext_background_effect_surface_v1`.
#[derive(Debug)]
pub struct SurfaceUserData {
    /// The surface; a dead one makes the object inert.
    pub surface: Weak<WlSurface>,
}

impl<D: BackgroundEffectHandler> GlobalDispatch<ExtBackgroundEffectManagerV1, (), D> for BackgroundEffectState {
    fn bind(
        state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtBackgroundEffectManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        let effects = state.background_effect_state();
        manager.capabilities(effects.flags());
        effects.managers.retain(|other| other.is_alive());
        effects.managers.push(manager);
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        may_see(&client)
    }
}

impl<D: BackgroundEffectHandler> Dispatch<ExtBackgroundEffectManagerV1, (), D> for BackgroundEffectState {
    fn request(
        _state: &mut D,
        _client: &Client,
        manager: &ExtBackgroundEffectManagerV1,
        request: ext_background_effect_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_background_effect_manager_v1::Request::GetBackgroundEffect { id, surface } => {
                let object = data_init.init(
                    id,
                    SurfaceUserData {
                        surface: surface.downgrade(),
                    },
                );
                let exists = with_objects(&surface, |objects| {
                    if objects.ext.as_ref().is_some_and(|other| other.upgrade().is_ok()) {
                        return true;
                    }
                    objects.ext = Some(object.downgrade());
                    false
                });
                if exists {
                    manager.post_error(
                        ext_background_effect_manager_v1::Error::BackgroundEffectExists,
                        "the surface already has a background effect object",
                    );
                }
            }
            ext_background_effect_manager_v1::Request::Destroy => {}
            _ => unreachable!("ext_background_effect_manager_v1 has two requests"),
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, manager: &ExtBackgroundEffectManagerV1, _data: &()) {
        let id = manager.id();
        state
            .background_effect_state()
            .managers
            .retain(|other| other.id() != id);
    }
}

impl<D: BackgroundEffectHandler> Dispatch<ExtBackgroundEffectSurfaceV1, SurfaceUserData, D> for BackgroundEffectState {
    fn request(
        _state: &mut D,
        _client: &Client,
        object: &ExtBackgroundEffectSurfaceV1,
        request: ext_background_effect_surface_v1::Request,
        data: &SurfaceUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_background_effect_surface_v1::Request::SetBlurRegion { region } => {
                let Ok(surface) = data.surface.upgrade() else {
                    object.post_error(
                        ext_background_effect_surface_v1::Error::SurfaceDestroyed,
                        "the surface has been destroyed",
                    );
                    return;
                };
                // Copy semantics: the region is read now, the client may destroy it at once.
                let shape = region
                    .as_ref()
                    .map(|region| BlurShape::from_region(&get_region_attributes(region)))
                    .filter(|shape| !shape.is_empty());
                if get_parent(&surface).is_some() {
                    debug!("background effect on a subsurface is stored and ignored");
                }
                with_states(&surface, |states| {
                    states.cached_state.get::<BackgroundEffectSurfaceState>().pending().ext = shape;
                });
            }
            ext_background_effect_surface_v1::Request::Destroy => {}
            _ => unreachable!("ext_background_effect_surface_v1 has two requests"),
        }
    }

    fn destroyed(_state: &mut D, _client: ClientId, object: &ExtBackgroundEffectSurfaceV1, data: &SurfaceUserData) {
        let Ok(surface) = data.surface.upgrade() else { return };
        let id = object.id();
        // An object that was refused (`background_effect_exists`) never owned the slot.
        let owned = with_objects(&surface, |objects| {
            let owned = objects.ext.as_ref().is_some_and(|slot| slot.id() == id);
            if owned {
                objects.ext = None;
            }
            owned
        });
        if owned {
            with_states(&surface, |states| {
                states.cached_state.get::<BackgroundEffectSurfaceState>().pending().ext = None;
            });
        }
    }
}
