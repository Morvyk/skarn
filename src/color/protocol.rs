//! `wp_color_management_v1` server implementation.
//!
//! Clients describe how their buffers are encoded (`wp_image_description_v1`) and attach a
//! description to a surface (double-buffered, applied on commit). Outputs expose their
//! current encoding and surfaces get `preferred_changed` when the output they are shown on
//! changes between SDR and HDR.
//!
//! NOTE: stub; the real implementation replaces the bodies. The public API below is what the
//! rest of the compositor is written against.

#![allow(unused_variables, dead_code)]

use smithay::{
    output::Output,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle},
};

use super::{ImageDescription, OutputColorState};

/// Global state of the colour management protocol.
#[derive(Debug)]
pub struct ColorManagementState {
    _private: (),
}

/// Compositor callbacks required by the protocol implementation.
pub trait ColorManagementHandler {
    /// Access to the protocol state.
    fn color_management_state(&mut self) -> &mut ColorManagementState;

    /// The current colour state of `output` (SDR when unknown).
    fn output_color_state(&self, output: &Output) -> OutputColorState;

    /// The output a surface is preferably shown on (its primary scanout output), if any.
    fn preferred_output(&self, surface: &WlSurface) -> Option<Output>;

    /// Called when a surface's committed image description changed (a repaint is needed and
    /// direct-scanout eligibility may have changed).
    fn surface_color_changed(&mut self, surface: &WlSurface) {}
}

impl ColorManagementState {
    /// Creates the `wp_color_manager_v1` global.
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: ColorManagementHandler + 'static,
    {
        ColorManagementState { _private: () }
    }

    /// The committed image description of `surface`, if the client set one.
    ///
    /// Surfaces without one are sRGB SDR ([`ImageDescription::SDR_SRGB`]).
    pub fn surface_description(surface: &WlSurface) -> Option<ImageDescription> {
        None
    }

    /// Applies the pending (double-buffered) image description of `surface`. Called from the
    /// compositor's commit handler after `on_commit_buffer_handler`.
    pub fn commit_surface(surface: &WlSurface) -> bool {
        false
    }

    /// Notifies the protocol that `output`'s colour state changed: surfaces preferring this
    /// output get `preferred_changed`, and output objects get `image_description_changed`.
    pub fn output_changed(&mut self, output: &Output, state: &OutputColorState) {}

    /// Notifies the protocol that a surface's preferred output changed.
    pub fn surface_output_changed(&mut self, surface: &WlSurface) {}
}

/// Delegates the protocol dispatch to [`ColorManagementState`].
#[macro_export]
macro_rules! delegate_color_management {
    ($ty:ty) => {};
}
