//! KDE's `org_kde_kwin_blur` (`blur.xml` of `wayland-protocols-plasma`, contract §7.2).
//!
//! `create(id, surface)` makes the object; `set_region(region | null)` stages a region on the
//! object (`null`, the initial value, means the whole surface: KDE's meaning); `commit` makes the
//! staged region the surface's *pending* KDE request, applied by the surface's next commit; the
//! manager's `unset(surface)` and the object's `release` remove it. The protocol has no capability
//! event, so the global is always advertised and the request is ignored by whoever decides while
//! blur is off. Contrast and slide requests are not part of `blur.xml` v1 and nothing else is
//! implemented.

use std::sync::Mutex;

use smithay::{
    reexports::wayland_server::{
        backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
        GlobalDispatch, New, Resource, Weak,
    },
    wayland::compositor::{get_parent, get_region_attributes, with_states},
};
use tracing::debug;
use wayland_protocols_plasma::blur::server::{
    org_kde_kwin_blur::{self, OrgKdeKwinBlur},
    org_kde_kwin_blur_manager::{self, OrgKdeKwinBlurManager},
};

use super::{may_see, with_objects, BackgroundEffectHandler, BackgroundEffectState};
use crate::effects::client::{BackgroundEffectSurfaceState, BlurShape};

/// User data of an `org_kde_kwin_blur`.
#[derive(Debug)]
pub struct BlurUserData {
    /// The surface; a dead one makes the object inert.
    pub surface: Weak<WlSurface>,
    /// The region staged by `set_region` (the whole surface until one is set), copied at the
    /// request.
    pub staged: Mutex<BlurShape>,
}

impl<D: BackgroundEffectHandler> GlobalDispatch<OrgKdeKwinBlurManager, (), D> for BackgroundEffectState {
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<OrgKdeKwinBlurManager>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        may_see(&client)
    }
}

/// Writes the surface's pending KDE request.
fn set_pending(surface: &WlSurface, shape: Option<BlurShape>) {
    with_states(surface, |states| {
        states.cached_state.get::<BackgroundEffectSurfaceState>().pending().kde = shape;
    });
}

impl<D: BackgroundEffectHandler> Dispatch<OrgKdeKwinBlurManager, (), D> for BackgroundEffectState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _manager: &OrgKdeKwinBlurManager,
        request: org_kde_kwin_blur_manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            org_kde_kwin_blur_manager::Request::Create { id, surface } => {
                let object = data_init.init(
                    id,
                    BlurUserData {
                        surface: surface.downgrade(),
                        staged: Mutex::new(BlurShape::Whole),
                    },
                );
                // A newer object replaces the surface's earlier one.
                with_objects(&surface, |objects| objects.kde = Some(object.downgrade()));
            }
            org_kde_kwin_blur_manager::Request::Unset { surface } => {
                with_objects(&surface, |objects| objects.kde = None);
                set_pending(&surface, None);
            }
            _ => unreachable!("org_kde_kwin_blur_manager has two requests"),
        }
    }
}

impl<D: BackgroundEffectHandler> Dispatch<OrgKdeKwinBlur, BlurUserData, D> for BackgroundEffectState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _object: &OrgKdeKwinBlur,
        request: org_kde_kwin_blur::Request,
        data: &BlurUserData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let mut staged = data.staged.lock().unwrap_or_else(|err| err.into_inner());
        match request {
            org_kde_kwin_blur::Request::SetRegion { region } => {
                *staged = match region {
                    Some(region) => BlurShape::from_region(&get_region_attributes(&region)),
                    None => BlurShape::Whole,
                };
            }
            org_kde_kwin_blur::Request::Commit => {
                // A surface that is gone has nothing to ask for.
                if let Ok(surface) = data.surface.upgrade() {
                    if get_parent(&surface).is_some() {
                        debug!("KDE blur on a subsurface is stored and ignored");
                    }
                    set_pending(&surface, Some(staged.clone()).filter(|shape| !shape.is_empty()));
                }
            }
            org_kde_kwin_blur::Request::Release => {}
            _ => unreachable!("org_kde_kwin_blur has three requests"),
        }
    }

    fn destroyed(_state: &mut D, _client: ClientId, object: &OrgKdeKwinBlur, data: &BlurUserData) {
        let Ok(surface) = data.surface.upgrade() else { return };
        let id = object.id();
        // Only the surface's current object takes the request with it: an older one, replaced by a
        // `create`, must not remove what the newer one asked for.
        let owned = with_objects(&surface, |objects| {
            let owned = objects.kde.as_ref().is_some_and(|slot| slot.id() == id);
            if owned {
                objects.kde = None;
            }
            owned
        });
        if owned {
            set_pending(&surface, None);
        }
    }
}
