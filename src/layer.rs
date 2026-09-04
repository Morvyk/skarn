//! `zwlr_layer_shell_v1`: the surfaces that are not windows — panels and bars, launchers,
//! notification popups, wallpapers and on-screen displays.
//!
//! A layer surface belongs to an output rather than to the desktop, and says which of four
//! layers it sits on. Skarn draws them around the windows in that order:
//!
//! ```text
//! overlay      notifications, on-screen displays, screen locks   (above everything)
//! top          panels and launchers
//!   ... windows, with their decorations ...
//! bottom       docks that windows may cover
//! background   wallpapers
//! ```
//!
//! Smithay keeps the surfaces of an output in a [`LayerMap`] stored in the output's user data
//! ([`layer_map_for_output`]) and computes their geometry from the anchors, margins and
//! exclusive zones the clients ask for. What is left after the exclusive zones is the output's
//! *work area* ([`Skarn::work_area`]): where a maximized window goes and where new windows are
//! centred, so a bar is never covered.
//!
//! Keyboard focus follows the protocol's `keyboard_interactivity`: a surface asking for
//! `exclusive` (a launcher, a lock screen) is given the keyboard as soon as it is mapped and
//! the focus returns to the windows when it goes away; `on_demand` (a panel with an input
//! field) gets it when clicked; `none` never does.
//!
//! A fullscreen window covers the top, bottom and background layers — that is what fullscreen
//! means — but not the overlay: a notification or a lock screen must still be visible. The
//! fullscreen render path only leaves its direct-scanout fast path when an overlay surface is
//! actually there.

use smithay::{
    delegate_layer_shell,
    desktop::{layer_map_for_output, LayerSurface, PopupKind, WindowSurfaceType},
    output::Output,
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, Serial},
    wayland::shell::wlr_layer::{
        KeyboardInteractivity, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
        WlrLayerShellState,
    },
};
use tracing::{debug, warn};

use crate::{
    decor::PointerTarget,
    state::{KeyboardFocusTarget, Skarn},
};

/// The layers drawn in front of the windows, front to back.
pub const ABOVE: [Layer; 2] = [Layer::Overlay, Layer::Top];
/// The layers drawn behind the windows, front to back.
pub const BELOW: [Layer; 2] = [Layer::Bottom, Layer::Background];

impl Skarn {
    /// The output a layer surface asking for `wl_output` belongs to: the one it named, else
    /// the one under the pointer, else the first.
    fn layer_output(&self, wl_output: Option<&WlOutput>) -> Option<Output> {
        wl_output
            .and_then(Output::from_resource)
            .or_else(|| self.space.output_under(self.pointer.current_location()).next().cloned())
            .or_else(|| self.space.outputs().next().cloned())
    }

    /// The part of `output` that windows may use: everything the panels have not claimed as
    /// exclusive. In global logical coordinates, like [`Space::output_geometry`].
    ///
    /// [`Space::output_geometry`]: smithay::desktop::Space::output_geometry
    pub fn work_area(&self, output: &Output) -> Option<Rectangle<i32, Logical>> {
        let geometry = self.space.output_geometry(output)?;
        Some(work_area(geometry, layer_map_for_output(output).non_exclusive_zone()))
    }

    /// The output whose layer map holds `surface`, with the surface itself. Matches the layer
    /// surfaces' own trees and their popups.
    pub fn layer_for_surface(&self, surface: &WlSurface) -> Option<(Output, LayerSurface)> {
        self.layer_for_surface_type(surface, WindowSurfaceType::ALL)
    }

    /// As [`Skarn::layer_for_surface`], for one kind of surface: `TOPLEVEL` matches a layer
    /// surface and its subsurfaces but not its popups, which are ordinary xdg popups and are
    /// configured through [`crate::shell::handle_commit`] like any other.
    pub fn layer_for_surface_type(
        &self,
        surface: &WlSurface,
        surface_type: WindowSurfaceType,
    ) -> Option<(Output, LayerSurface)> {
        self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            let layer = map.layer_for_surface(surface, surface_type)?;
            Some((output.clone(), layer.clone()))
        })
    }

    /// Recomputes the layout of `output`'s layer surfaces and, if their exclusive zones moved,
    /// re-fits the windows that follow the work area.
    pub fn arrange_layers(&mut self, output: &Output) {
        let changed = layer_map_for_output(output).arrange();
        if changed {
            let maximized: Vec<_> = self
                .space
                .elements()
                .filter(|window| crate::window::is_maximized(window))
                .cloned()
                .collect();
            for window in maximized {
                self.remaximize(&window);
            }
        }
        self.schedule_repaint_output(output);
    }

    /// The layer surface under `pos` (global logical) on one of `layers`, front to back, with
    /// the client surface and its origin.
    pub fn layer_target(&self, layers: &[Layer], pos: Point<f64, Logical>) -> Option<PointerTarget> {
        let output = self.space.output_under(pos).next()?;
        let geometry = self.space.output_geometry(output)?;
        let local = pos - geometry.loc.to_f64();
        let map = layer_map_for_output(output);
        for layer in layers {
            let Some(surface) = map.layer_under(*layer, local) else {
                continue;
            };
            let Some(layer_geometry) = map.layer_geometry(surface) else {
                continue;
            };
            if let Some((found, origin)) =
                surface.surface_under(local - layer_geometry.loc.to_f64(), WindowSurfaceType::ALL)
            {
                let origin = origin + layer_geometry.loc + geometry.loc;
                return Some(PointerTarget::Surface(found, origin.to_f64()));
            }
        }
        None
    }

    /// The topmost layer surface demanding the keyboard, if any. `exclusive` surfaces on the
    /// overlay layer win over those on the top layer, as the protocol describes.
    pub fn exclusive_layer(&self) -> Option<LayerSurface> {
        self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            ABOVE.iter().find_map(|layer| {
                map.layers_on(*layer)
                    .rev()
                    .find(|surface| {
                        surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                    })
                    .cloned()
            })
        })
    }

    /// Gives the keyboard to a layer surface.
    pub fn focus_layer(&mut self, layer: &LayerSurface, serial: Serial) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let target = KeyboardFocusTarget::Layer(layer.clone());
        if keyboard.current_focus().as_ref() == Some(&target) {
            return;
        }
        debug!(namespace = layer.namespace(), "layer surface took the keyboard");
        keyboard.set_focus(self, Some(target), serial);
    }

    /// Keeps the keyboard focus in step with the layer surfaces: a newly mapped `exclusive`
    /// surface takes it, and when the surface holding it goes away (or stops wanting it) the
    /// focus falls back to the topmost window.
    pub fn refocus_layers(&mut self, serial: Serial) {
        match self.exclusive_layer() {
            Some(layer) => self.focus_layer(&layer, serial),
            None => {
                let holds_focus = self
                    .seat
                    .get_keyboard()
                    .and_then(|keyboard| keyboard.current_focus())
                    .map(|focus| matches!(focus, KeyboardFocusTarget::Layer(_)))
                    .unwrap_or(false);
                if holds_focus {
                    self.refocus_topmost(serial);
                }
            }
        }
    }
}

/// The work area of an output whose geometry is `output` (global) and whose layer map leaves
/// `zone` (output-local) outside the exclusive zones.
///
/// A zone that has collapsed to nothing — a panel that claimed the whole output, or one that
/// has not been configured yet — is ignored: windows with no area at all would be worse than
/// windows under a bar.
fn work_area(output: Rectangle<i32, Logical>, zone: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    let area = Rectangle::new(output.loc + zone.loc, zone.size);
    if area.size.is_empty() {
        output
    } else {
        area
    }
}

impl WlrLayerShellHandler for Skarn {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        layer: Layer,
        namespace: String,
    ) {
        let Some(output) = self.layer_output(wl_output.as_ref()) else {
            // Nothing to put it on. The client is told rather than left waiting for a
            // configure that will never come.
            warn!(namespace, "no output for the layer surface; closing it");
            surface.send_close();
            return;
        };
        let layer_surface = LayerSurface::new(surface, namespace.clone());
        if let Err(err) = layer_map_for_output(&output).map_layer(&layer_surface) {
            warn!(namespace, "cannot map the layer surface: {err}");
            return;
        }
        debug!(namespace, ?layer, output = output.name(), "layer surface mapped");
        self.arrange_layers(&output);
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: smithay::wayland::shell::xdg::PopupSurface) {
        self.unconstrain_popup(&popup);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(popup)) {
            warn!("failed to track a layer popup: {err}");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let Some((output, layer)) = self.layer_for_surface(surface.wl_surface()) else {
            return;
        };
        debug!(namespace = layer.namespace(), "layer surface unmapped");
        layer_map_for_output(&output).unmap_layer(&layer);
        self.arrange_layers(&output);
        self.refocus_layers(smithay::utils::SERIAL_COUNTER.next_serial());
    }
}
delegate_layer_shell!(Skarn);

/// Handles a commit on a layer surface: sends the initial configure, re-runs the layout and
/// hands over the keyboard when the surface asks for it. Returns whether `surface` was one.
pub fn handle_commit(state: &mut Skarn, surface: &WlSurface) -> bool {
    // Popups of a layer surface are left to the xdg-shell path: they need their own initial
    // configure, and swallowing their commit here would leave them waiting for it forever.
    let Some((output, layer)) = state.layer_for_surface_type(surface, WindowSurfaceType::TOPLEVEL) else {
        return false;
    };
    let initial_configure_sent = smithay::wayland::compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .and_then(|data| data.lock().ok())
            .map(|data| data.initial_configure_sent)
            .unwrap_or(true)
    });
    // The layout runs first: the configure carries the size the surface was given.
    state.arrange_layers(&output);
    if !initial_configure_sent {
        layer.layer_surface().send_configure();
    }
    state.refocus_layers(smithay::utils::SERIAL_COUNTER.next_serial());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_work_area_is_the_output_minus_the_exclusive_zones() {
        let output = Rectangle::new((1920, 0).into(), (2560, 1440).into());
        // A 40 px bar at the top of the output leaves the rest, in global coordinates.
        let zone = Rectangle::new((0, 40).into(), (2560, 1400).into());
        assert_eq!(
            work_area(output, zone),
            Rectangle::new((1920, 40).into(), (2560, 1400).into())
        );
        // No panels: the whole output.
        let whole = Rectangle::from_size((2560, 1440).into());
        assert_eq!(work_area(output, whole), output);
        // A panel claiming everything leaves the output rather than nothing.
        assert_eq!(work_area(output, Rectangle::default()), output);
    }
}
