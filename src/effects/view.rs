//! What the list builders read from the effects: the alpha a window or a layer surface is drawn
//! with, and the surface elements of a window with its popups kept out of it (contract §3).
//!
//! The rules' result is stored with the object ([`super::window`], [`super::layer`]); the renderer
//! never runs the engine. A window's variants (`opacity_inactive`, `opacity_fullscreen`) are
//! picked here, at list-building time, where focus and fullscreen are known, so a focus change
//! needs no re-evaluation, only the repaint it already asks for.

use smithay::{
    backend::renderer::element::{
        surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
        AsRenderElements, Kind,
    },
    desktop::{LayerSurface, PopupManager, Window, WindowSurface},
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Physical, Point, Scale},
};

use crate::render::VulkanRenderer;

/// Whether a list shows the effects of the rules or the client's own pixels (contract §3.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectsMode {
    /// What the display shows: opacity (and, later, blur). Output captures are built like this
    /// too, because they show what is on screen.
    Display,
    /// The client's own pixels: a capture of one window, its thumbnail, the portal's window source.
    Raw,
}

/// The alpha the rules give the surface tree of `window` in `mode`: 1.0 for [`EffectsMode::Raw`]
/// and for a window no rule touches.
///
/// Focus is the activated state the compositor last asked of the window (its pending state, not
/// the one the client acknowledged and committed), so that the opacity follows a focus change in
/// the frame the change asks for and does not wait for the client. Smithay multiplies `wp_alpha_modifier_v1` into the element's alpha on
/// top of this number; the client's own buffer alpha is preserved by the shader.
pub fn window_alpha(window: &Window, mode: EffectsMode) -> f32 {
    window_alpha_with(window, mode, crate::window::is_fullscreen(window))
}

/// [`window_alpha`] for a caller that already knows whether the window is fullscreen (the
/// fullscreen list shows it as such whatever its toplevel state says yet).
pub fn window_alpha_with(window: &Window, mode: EffectsMode, fullscreen: bool) -> f32 {
    match mode {
        EffectsMode::Raw => 1.0,
        EffectsMode::Display => super::window::resolved(window).opacity_for(is_focused(window), fullscreen),
    }
}

/// Whether the compositor has asked `window` to be the activated one.
fn is_focused(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.with_pending_state(|state| state.states.contains(xdg_toplevel::State::Activated))
        }
        WindowSurface::X11(surface) => surface.is_activated(),
    }
}

/// The alpha a layer surface is drawn with: its rule's opacity, one value whatever its focus.
pub fn layer_alpha(layer: &LayerSurface, mode: EffectsMode) -> f32 {
    match mode {
        EffectsMode::Raw => 1.0,
        EffectsMode::Display => super::layer::resolved(layer).opacity_for(true, false),
    }
}

/// The surface elements of `window` with the top-left corner of its surface at `location`: its
/// popups first (they are in front), then its surface tree, the latter with `alpha` and the
/// popups always with 1.0. A menu of a translucent terminal stays a readable, opaque menu, where
/// Smithay's own `Window::render_elements` would give both the same alpha. The offsets are
/// Smithay's.
pub fn window_surface_elements(
    window: &Window,
    renderer: &mut VulkanRenderer,
    location: Point<i32, Physical>,
    scale: Scale<f64>,
    alpha: f32,
) -> Vec<WaylandSurfaceRenderElement<VulkanRenderer>> {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            let surface = toplevel.wl_surface();
            let mut elements = Vec::new();
            for (popup, popup_offset) in PopupManager::popups_for_surface(surface) {
                let offset =
                    (window.geometry().loc + popup_offset - popup.geometry().loc).to_physical_precise_round(scale);
                elements.extend(render_elements_from_surface_tree(
                    renderer,
                    popup.wl_surface(),
                    location + offset,
                    scale,
                    1.0,
                    Kind::Unspecified,
                ));
            }
            elements.extend(render_elements_from_surface_tree(
                renderer,
                surface,
                location,
                scale,
                alpha,
                Kind::Unspecified,
            ));
            elements
        }
        // An X11 window has no popups: its menus are override-redirect windows of their own.
        WindowSurface::X11(_) => {
            AsRenderElements::<VulkanRenderer>::render_elements(window, renderer, location, scale, alpha)
        }
    }
}
