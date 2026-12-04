//! Tearing: frames shown without waiting for the vertical blank.
//!
//! A new frame normally replaces the old one between two scans of the display. A game may
//! prefer its newest frame on screen at once, from wherever the scan is: less delay, at the
//! price of a visible tear line. It says so with wp-tearing-control-v1 (`async` presentation
//! hint), which XWayland also uses for X11 games that turn vertical sync off.
//!
//! **It is opt-in.** Nothing tears unless `[outputs] tearing = true` for the output, and then
//! only while a window that asks for it is fullscreen there ([`wanted`]). The hint alone, on an
//! output that has not been opted in, changes nothing.
//!
//! What tears is decided frame by frame, in the vendored Smithay's `DrmCompositor`
//! (`use_tearing`): the kernel takes an asynchronous flip only when nothing but the primary
//! plane's buffer changes, so a frame that also moves a hardware cursor or brings an overlay is
//! shown at the vertical blank like any other, and so is every frame on a driver or kernel
//! without such flips (Linux before 6.8).

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

use smithay::{
    reexports::{
        wayland_protocols::wp::tearing_control::v1::server::{
            wp_tearing_control_manager_v1::{self, WpTearingControlManagerV1},
            wp_tearing_control_v1::{self, PresentationHint, WpTearingControlV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            protocol::wl_surface::WlSurface,
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
        },
    },
    wayland::compositor::{self, Cacheable},
};

use crate::{backend::surface::SkarnDrmOutput, state::Skarn};

const MANAGER_VERSION: u32 = 1;

/// Whether the driver of `drm_output` has page flips that do not wait for the vertical blank,
/// in the interface the output is driven through (atomic, or legacy).
pub fn supported(drm_output: &SkarnDrmOutput) -> bool {
    use smithay::reexports::drm::{Device, DriverCapability};
    drm_output.with_compositor(|compositor| {
        let surface = compositor.surface();
        let capability = if surface.is_legacy() {
            DriverCapability::ASyncPageFlip
        } else {
            DriverCapability::AtomicASyncPageFlip
        };
        matches!(surface.get_driver_capability(capability), Ok(1))
    })
}

/// The tearing-control global.
#[derive(Debug)]
pub struct TearingControlState {
    #[allow(dead_code)] // Kept for the global's lifetime; never removed.
    global: GlobalId,
}

impl TearingControlState {
    pub fn new(dh: &DisplayHandle) -> TearingControlState {
        TearingControlState {
            global: dh.create_global::<Skarn, WpTearingControlManagerV1, ()>(MANAGER_VERSION, ()),
        }
    }
}

/// A surface's presentation hint: double-buffered, so it applies with the commit after
/// `set_presentation_hint`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TearingSurfaceCachedState {
    /// The surface prefers its frames shown at once over shown whole.
    pub tearing: bool,
}

impl Cacheable for TearingSurfaceCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// Whether the surface has a `wp_tearing_control_v1` (it may have one at a time).
#[derive(Debug, Default)]
struct TearingSurfaceData {
    attached: AtomicBool,
}

/// What a `wp_tearing_control_v1` carries: its surface.
#[derive(Debug)]
pub struct TearingControlData(Mutex<Weak<WlSurface>>);

impl TearingControlData {
    fn surface(&self) -> Option<WlSurface> {
        self.0.lock().unwrap().upgrade().ok()
    }
}

/// Whether `surface`, as committed, asks for tearing.
pub fn surface_hint(surface: &WlSurface) -> bool {
    compositor::with_states(surface, |states| {
        states.cached_state.get::<TearingSurfaceCachedState>().current().tearing
    })
}

/// Whether the frames of an output are to tear: the output is opted in (`allowed`), its driver
/// has tearing page flips, and the window that is fullscreen on it asks for them (`None`: no
/// window is fullscreen).
pub fn wanted(allowed: bool, supported: bool, fullscreen_hint: Option<bool>) -> bool {
    allowed && supported && fullscreen_hint == Some(true)
}

impl GlobalDispatch<WpTearingControlManagerV1, ()> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpTearingControlManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Skarn>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<WpTearingControlManagerV1, ()> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        manager: &WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        let wp_tearing_control_manager_v1::Request::GetTearingControl { id, surface } = request else {
            return;
        };
        let taken = compositor::with_states(&surface, |states| {
            states.data_map.insert_if_missing_threadsafe(TearingSurfaceData::default);
            let data = states.data_map.get::<TearingSurfaceData>().unwrap();
            data.attached.swap(true, Ordering::AcqRel)
        });
        if taken {
            manager.post_error(
                wp_tearing_control_manager_v1::Error::TearingControlExists,
                "the surface already has a tearing control",
            );
            return;
        }
        init.init(id, TearingControlData(Mutex::new(surface.downgrade())));
    }
}

impl Dispatch<WpTearingControlV1, TearingControlData> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        _object: &WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        data: &TearingControlData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        let wp_tearing_control_v1::Request::SetPresentationHint { hint } = request else {
            // `destroy`: see `destroyed`.
            return;
        };
        let Some(surface) = data.surface() else {
            return;
        };
        let tearing = matches!(hint, WEnum::Value(PresentationHint::Async));
        compositor::with_states(&surface, |states| {
            states.cached_state.get::<TearingSurfaceCachedState>().pending().tearing = tearing;
        });
    }

    /// The control is gone (destroyed, or its client is): the surface is back to vertical sync
    /// with its next commit, and may have a control again.
    fn destroyed(_state: &mut Skarn, _client: ClientId, _object: &WpTearingControlV1, data: &TearingControlData) {
        let Some(surface) = data.surface() else {
            return;
        };
        compositor::with_states(&surface, |states| {
            if let Some(data) = states.data_map.get::<TearingSurfaceData>() {
                data.attached.store(false, Ordering::Release);
            }
            states.cached_state.get::<TearingSurfaceCachedState>().pending().tearing = false;
        });
    }
}

#[cfg(test)]
mod tests;
