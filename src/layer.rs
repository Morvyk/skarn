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
//! the focus returns to what had it before when it goes away; `on_demand` (a panel with an
//! input field) gets it when clicked and keeps it until a click elsewhere; `none` never does,
//! except through a popup grab (a bar's menu must see Esc). The focus is only looked at again
//! when a layer surface's commit changes what it says about focus ([`FocusMemo`]), so a clock
//! ticking in a bar does not take the keyboard from a text field in another panel.
//!
//! A fullscreen window covers the top, bottom and background layers — that is what fullscreen
//! means — but not the overlay: a notification or a lock screen must still be visible. The
//! fullscreen render path only leaves its direct-scanout fast path when an overlay surface is
//! actually there.

use std::cell::Cell;

use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::{find_popup_root_surface, layer_map_for_output, LayerSurface, PopupKind, WindowSurfaceType},
    output::Output,
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point, Rectangle, Serial},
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
    /// the focused output (01 W10), else the first.
    fn layer_output(&self, wl_output: Option<&WlOutput>) -> Option<Output> {
        wl_output
            .and_then(Output::from_resource)
            .or_else(|| self.focused_output())
            .or_else(|| self.space.outputs().next().cloned())
    }

    /// The part of `output` that windows may use: everything the panels have not claimed as
    /// exclusive, and above Skarn's own bar while the output has one ([`BarZone`]). In global
    /// logical coordinates, like [`Space::output_geometry`].
    ///
    /// Everything that places or fits windows asks this, and so does the IPC, so the bar's strip
    /// is taken from the windows here and nowhere else (contract A22).
    ///
    /// [`Space::output_geometry`]: smithay::desktop::Space::output_geometry
    /// [`BarZone`]: crate::panel::zone::BarZone
    pub fn work_area(&self, output: &Output) -> Option<Rectangle<i32, Logical>> {
        let geometry = self.space.output_geometry(output)?;
        let layers = work_area(geometry, layer_map_for_output(output).non_exclusive_zone());
        let strip = self.panel.zone.strip(output);
        Some(crate::panel::zone::windows_area(geometry, layers, strip))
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
    /// re-fits the maximized windows on the output.
    ///
    /// `LayerMap::arrange` only reports a change when a surface's own geometry changed, so the
    /// area left to the windows is also compared with the one of the last call ([`LastZone`]):
    /// a bar that only shrinks its exclusive zone, or one that went away (unmapping arranges the
    /// map already, so the arrange here reports nothing), still gives the space back.
    pub fn arrange_layers(&mut self, output: &Output) {
        // Every new, committed or destroyed layer surface comes through here.
        self.ipc.touch(skarn_ipc::Topic::Layers);
        let changed = layer_map_for_output(output).arrange();
        self.refit_if_moved(output, changed);
        self.schedule_repaint_output(output);
    }

    /// Re-fits the maximized and the snapped windows on `output` if its work area moved since it
    /// was last looked at ([`LastZone`]), and always when `changed` (a layer surface moved). The layers' zones
    /// ([`Skarn::arrange_layers`]) and the panel's strip ([`Skarn::panel_zone_sync`]) both come
    /// through here, so what is compared is the one combined area.
    pub(crate) fn refit_if_moved(&mut self, output: &Output, changed: bool) {
        let (Some(geometry), Some(area)) = (self.space.output_geometry(output), self.work_area(output)) else {
            return;
        };
        // Output-local, so an output moved in the layout is not the area moving (as in S1).
        let local = Rectangle::new(area.loc - geometry.loc, area.size);
        let last = output.user_data().get_or_insert(LastZone::default);
        if zone_changed(&last.0, changed, local) {
            // The IPC's `outputs` carry the work area.
            self.ipc.touch(skarn_ipc::Topic::Outputs);
            self.refit_maximized(output);
            self.refit_snapped(output);
        }
    }

    /// Fits the maximized windows on `output` to its work area again.
    ///
    /// Only the windows maximized on this output, those of the workspaces it shows (the hidden
    /// ones are fitted again when they are shown): the others keep their work area.
    pub fn refit_maximized(&mut self, output: &Output) {
        let set = &self.workspaces.set;
        let maximized: Vec<_> = self
            .space
            .elements()
            .filter(|window| crate::window::is_maximized_pending(window))
            .filter(
                |window| match set.workspace_of(window).and_then(|id| set.shown_on(id)) {
                    Some(shown) => shown == output.name(),
                    None => self.space.outputs_for_element(window).first() == Some(output),
                },
            )
            .cloned()
            .collect();
        for window in maximized {
            self.remaximize(&window);
        }
    }

    /// Fits the windows snapped on `output` to their part of its work area again: a half is
    /// half of what there is now. The windows of the workspaces it shows, as with the maximized
    /// ones; a fullscreen window keeps its output.
    pub fn refit_snapped(&mut self, output: &Output) {
        let set = &self.workspaces.set;
        let snapped: Vec<_> = self
            .space
            .elements()
            .filter_map(|window| Some((window, crate::shell::snapped_zone(window)?)))
            .filter(
                |(window, _)| match set.workspace_of(window).and_then(|id| set.shown_on(id)) {
                    Some(shown) => shown == output.name(),
                    None => self.space.outputs_for_element(window).first() == Some(output),
                },
            )
            .map(|(window, zone)| (window.clone(), zone))
            .collect();
        for (window, zone) in snapped {
            self.resnap(&window, zone, output);
        }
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

    /// The topmost layer surface demanding the keyboard, if any.
    ///
    /// The protocol gives exclusive focus to the topmost such surface above the windows, so an
    /// `overlay` surface on any output wins over a `top` one on any other; between outputs, the
    /// one with the keyboard focus (else the pointer) comes first. A `top` surface under a
    /// fullscreen window is not shown and so does not count, nor does one with no buffer yet.
    /// None does while the session is locked: the lock surface has the keyboard.
    pub fn exclusive_layer(&self) -> Option<LayerSurface> {
        if self.is_locked() {
            return None;
        }
        let outputs = self.focus_ordered_outputs();
        let maps: Vec<_> = outputs.iter().map(layer_map_for_output).collect();
        let candidates = outputs.iter().zip(&maps).enumerate().flat_map(|(rank, (output, map))| {
            let fullscreen = crate::shell::fullscreen_window(output).is_some();
            ABOVE.iter().flat_map(move |layer| {
                map.layers_on(*layer).map(move |surface| ExclusiveCandidate {
                    output: rank,
                    layer: *layer,
                    fullscreen,
                    exclusive: surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                        && has_buffer(surface.wl_surface()),
                    item: surface,
                })
            })
        });
        pick_exclusive(candidates).cloned()
    }

    /// The outputs, the focused output first (01 W10: where the keyboard focus, the pointer or
    /// an action went last), then the others in layout order.
    fn focus_ordered_outputs(&self) -> Vec<Output> {
        let focused = self.focused_output();
        let mut outputs: Vec<Output> = focused.iter().cloned().collect();
        outputs.extend(
            self.space
                .outputs()
                .filter(|output| Some(*output) != focused.as_ref())
                .cloned(),
        );
        outputs
    }

    /// Gives the keyboard to a layer surface, remembering what had it.
    pub fn focus_layer(&mut self, layer: &LayerSurface, serial: Serial) {
        let target = KeyboardFocusTarget::Layer(layer.clone());
        // While the session is locked the lock surface keeps the keyboard; the layer surface
        // gets it at unlock.
        if self.lock_keeps_keyboard(Some(target.clone())) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.current_focus().as_ref() == Some(&target) {
            return;
        }
        self.remember_focus_before_layer();
        debug!(namespace = layer.namespace(), "layer surface took the keyboard");
        keyboard.set_focus(self, Some(target), serial);
    }

    /// Records the current keyboard focus as the one to go back to when a layer surface lets go
    /// of the keyboard ([`Skarn::focus_back_from_layer`]). A layer surface, or a popup of one,
    /// is not recorded: the focus goes back past it to what it was taken from. A popup of a
    /// window is recorded as its window, since its grab ends when the keyboard leaves it.
    pub fn remember_focus_before_layer(&mut self) {
        let Some(focus) = self.keyboard_focus() else {
            self.focus_before_layer = None;
            return;
        };
        match focus {
            KeyboardFocusTarget::Window(_) => self.focus_before_layer = Some(focus),
            // The panel's surfaces close when they lose the keyboard: nothing to go back to.
            KeyboardFocusTarget::Layer(_) | KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_) => {}
            KeyboardFocusTarget::Popup(popup) => {
                let window = find_popup_root_surface(&popup)
                    .ok()
                    .and_then(|root| self.window_for_surface(&root));
                if let Some(window) = window {
                    self.focus_before_layer = Some(KeyboardFocusTarget::Window(window));
                }
            }
        }
    }

    /// Takes the keyboard from a layer surface that may no longer have it: back to what it was
    /// taken from if that is still on screen, else to the topmost window.
    pub fn focus_back_from_layer(&mut self, serial: Serial) {
        match self.focus_before_layer.take() {
            Some(KeyboardFocusTarget::Window(window))
                if window.alive() && self.space.elements().any(|shown| *shown == window) =>
            {
                debug!("the keyboard goes back to the window a layer surface took it from");
                self.focus_window(&window, serial);
            }
            _ => self.refocus_topmost(serial),
        }
    }

    /// Keeps the keyboard focus in step with the layer surfaces: a newly mapped `exclusive`
    /// surface takes it, and when the surface holding it goes away, unmaps or stops wanting it,
    /// the focus goes back ([`Skarn::focus_back_from_layer`]). An `on_demand` surface holding the
    /// keyboard keeps it: only a click elsewhere takes it away (`update_keyboard_focus`).
    pub fn refocus_layers(&mut self, serial: Serial) {
        // The lock surface has the keyboard; what the layers want is looked at again at unlock.
        if self.is_locked() {
            return;
        }
        if let Some(layer) = self.exclusive_layer() {
            self.focus_layer(&layer, serial);
            return;
        }
        let focus = self.keyboard_focus();
        let Some(KeyboardFocusTarget::Layer(layer)) = focus else {
            return;
        };
        let shown = layer.alive()
            && self
                .layer_for_surface_type(layer.wl_surface(), WindowSurfaceType::TOPLEVEL)
                .is_some()
            && has_buffer(layer.wl_surface());
        if !shown || !layer.can_receive_keyboard_focus() {
            self.focus_back_from_layer(serial);
        }
    }
}

/// Stored in an [`Output`]'s user data: the work area (output-local) its layer map and the
/// panel's strip left to the windows when it was last looked at ([`Skarn::refit_if_moved`]).
#[derive(Debug, Default)]
struct LastZone(Cell<Option<Rectangle<i32, Logical>>>);

/// Whether the maximized windows must be re-fitted after an arrange that reported `changed` and
/// left `zone`; records `zone` in `last`.
fn zone_changed(last: &Cell<Option<Rectangle<i32, Logical>>>, changed: bool, zone: Rectangle<i32, Logical>) -> bool {
    let moved = last.replace(Some(zone)) != Some(zone);
    changed || moved
}

/// What the last commit of a layer surface said about focus, kept in the [`LayerSurface`]'s
/// user data. Only a commit that changes it makes Skarn look at the keyboard focus again:
/// another frame of a bar's clock must not take the keyboard from a panel's text field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FocusMemo {
    interactivity: KeyboardInteractivity,
    layer: Layer,
    /// The surface has a buffer.
    mapped: bool,
}

/// The user data holding a layer surface's [`FocusMemo`].
#[derive(Debug, Default)]
struct FocusMemoCell(Cell<Option<FocusMemo>>);

/// Stores `now` in `cell` and says whether it differs from what was there (the first memo
/// always does).
fn focus_memo_changed(cell: &Cell<Option<FocusMemo>>, now: FocusMemo) -> bool {
    cell.replace(Some(now)) != Some(now)
}

/// One layer surface as [`pick_exclusive`] sees it.
#[derive(Debug)]
struct ExclusiveCandidate<T> {
    /// The rank of its output: 0 for the focused one, then layout order.
    output: usize,
    layer: Layer,
    /// A fullscreen window covers the output's `top` layer.
    fullscreen: bool,
    /// It asks for `exclusive` interactivity and has a buffer.
    exclusive: bool,
    item: T,
}

/// The layer surface that gets exclusive keyboard focus among `candidates`, which come in
/// stacking order (bottom to top) within each output and layer: the topmost exclusive `overlay`
/// surface of the first output that has one, else the topmost exclusive `top` surface of the
/// first output that has one and shows no fullscreen window.
fn pick_exclusive<T>(candidates: impl IntoIterator<Item = ExclusiveCandidate<T>>) -> Option<T> {
    let rank = |candidate: &ExclusiveCandidate<T>| (candidate.layer != Layer::Overlay, candidate.output);
    let mut best: Option<ExclusiveCandidate<T>> = None;
    for candidate in candidates {
        let eligible = candidate.exclusive
            && ABOVE.contains(&candidate.layer)
            && !(candidate.layer == Layer::Top && candidate.fullscreen);
        // A later candidate of the same output and layer is above the earlier ones.
        if eligible && best.as_ref().map(|best| rank(&candidate) <= rank(best)).unwrap_or(true) {
            best = Some(candidate);
        }
    }
    best.map(|best| best.item)
}

/// Whether `surface` has a buffer attached (as of its last commit).
fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

/// The work area of an output whose geometry is `output` (global) and whose layer map leaves
/// `zone` (output-local) outside the exclusive zones.
///
/// A zone that has collapsed to nothing — a panel that claimed the whole output, or one that
/// has not been configured yet — is ignored: windows with no area at all would be worse than
/// windows under a bar.
pub(crate) fn work_area(output: Rectangle<i32, Logical>, zone: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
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
        self.effects_evaluate_layer(&output, &layer_surface);
        self.arrange_layers(&output);
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: smithay::wayland::shell::xdg::PopupSurface) {
        self.unconstrain_popup(&popup);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(popup.clone())) {
            warn!("failed to track a layer popup: {err}");
        }
        // Qt asks for a bar menu's grab before it names the bar as the menu's parent.
        if let Some((seat, serial)) = crate::shell::take_early_popup_grab(&popup) {
            smithay::wayland::shell::xdg::XdgShellHandler::grab(self, popup, seat, serial);
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        // When the client disconnects, its `wl_surface` may be gone before the layer surface:
        // the surface-tree lookup then finds nothing, so the layer is also matched by handle.
        let found = self.layer_for_surface(surface.wl_surface()).or_else(|| {
            self.space.outputs().find_map(|output| {
                let map = layer_map_for_output(output);
                let layer = map.layers().find(|layer| *layer.layer_surface() == surface)?.clone();
                Some((output.clone(), layer))
            })
        });
        let Some((output, layer)) = found else {
            return;
        };
        debug!(namespace = layer.namespace(), "layer surface unmapped");
        layer_map_for_output(&output).unmap_layer(&layer);
        self.arrange_layers(&output);
        self.refocus_layers(smithay::utils::SERIAL_COUNTER.next_serial());
        // Nothing else repaints the output: a shell that quits would leave its wallpaper and
        // bar on screen until something else changed there.
        self.schedule_repaint_output(&output);
    }
}
crate::dispatch::delegate_layer_shell!(Skarn);

/// Handles a commit on a layer surface: sends the initial configure, re-runs the layout and
/// hands over the keyboard when the surface asks for it. The keyboard focus is looked at again
/// only when the commit changed the surface's [`FocusMemo`]. Returns whether `surface` was one.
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
    // A `set_layer` arrives with a commit: the rules see the layer it has now.
    state.effects_evaluate_layer(&output, &layer);
    // The layout runs first: the configure carries the size the surface was given.
    state.arrange_layers(&output);
    if !initial_configure_sent {
        layer.layer_surface().send_configure();
    }
    let cached = layer.cached_state();
    let memo = FocusMemo {
        interactivity: cached.keyboard_interactivity,
        layer: cached.layer,
        mapped: has_buffer(surface),
    };
    let cell = layer.user_data().get_or_insert(FocusMemoCell::default);
    if focus_memo_changed(&cell.0, memo) {
        state.refocus_layers(smithay::utils::SERIAL_COUNTER.next_serial());
    }
    true
}

#[cfg(test)]
pub(crate) mod seat_tests;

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

    fn memo(interactivity: KeyboardInteractivity, layer: Layer, mapped: bool) -> FocusMemo {
        FocusMemo {
            interactivity,
            layer,
            mapped,
        }
    }

    #[test]
    fn only_a_commit_that_changes_the_focus_memo_counts() {
        let cell = Cell::new(None);
        let bar = memo(KeyboardInteractivity::None, Layer::Top, false);
        // The first commit always counts.
        assert!(focus_memo_changed(&cell, bar));
        // The clock ticking: nothing changed.
        assert!(!focus_memo_changed(&cell, bar));
        // The first buffer, then each field on its own.
        let mapped = memo(KeyboardInteractivity::None, Layer::Top, true);
        assert!(focus_memo_changed(&cell, mapped));
        assert!(!focus_memo_changed(&cell, mapped));
        let on_demand = memo(KeyboardInteractivity::OnDemand, Layer::Top, true);
        assert!(focus_memo_changed(&cell, on_demand));
        let overlay = memo(KeyboardInteractivity::OnDemand, Layer::Overlay, true);
        assert!(focus_memo_changed(&cell, overlay));
        let unmapped = memo(KeyboardInteractivity::OnDemand, Layer::Overlay, false);
        assert!(focus_memo_changed(&cell, unmapped));
        assert!(!focus_memo_changed(&cell, unmapped));
        assert_eq!(cell.get(), Some(unmapped));
    }

    /// A candidate named `name` for [`pick_exclusive`].
    fn candidate(
        name: &'static str,
        output: usize,
        layer: Layer,
        fullscreen: bool,
        exclusive: bool,
    ) -> ExclusiveCandidate<&'static str> {
        ExclusiveCandidate {
            output,
            layer,
            fullscreen,
            exclusive,
            item: name,
        }
    }

    #[test]
    fn exclusive_focus_goes_to_the_topmost_surface_above_the_windows() {
        use Layer::*;
        // Nothing asks for it.
        assert_eq!(pick_exclusive([candidate("bar", 0, Top, false, false)]), None);
        // The topmost of one layer: later candidates are above earlier ones.
        assert_eq!(
            pick_exclusive([
                candidate("launcher", 0, Top, false, true),
                candidate("bar", 0, Top, false, false),
                candidate("menu", 0, Top, false, true),
            ]),
            Some("menu")
        );
        // An overlay surface on another output wins over a top one on the focused output.
        assert_eq!(
            pick_exclusive([
                candidate("launcher", 0, Top, false, true),
                candidate("lock", 1, Overlay, false, true),
            ]),
            Some("lock")
        );
        // Between outputs, the focused one (rank 0) first, whatever order they come in.
        assert_eq!(
            pick_exclusive([
                candidate("far", 1, Overlay, false, true),
                candidate("near", 0, Overlay, false, true),
            ]),
            Some("near")
        );
        assert_eq!(
            pick_exclusive([
                candidate("near", 0, Top, false, true),
                candidate("far", 1, Top, false, true),
            ]),
            Some("near")
        );
    }

    #[test]
    fn a_fullscreen_window_hides_the_top_layer_from_exclusive_focus() {
        use Layer::*;
        // The top surface under the fullscreen window does not count; the other output's does.
        assert_eq!(
            pick_exclusive([
                candidate("hidden", 0, Top, true, true),
                candidate("shown", 1, Top, false, true),
            ]),
            Some("shown")
        );
        assert_eq!(pick_exclusive([candidate("hidden", 0, Top, true, true)]), None);
        // The overlay stays above a fullscreen window.
        assert_eq!(pick_exclusive([candidate("osd", 0, Overlay, true, true)]), Some("osd"));
        // The layers below the windows never take exclusive focus.
        assert_eq!(
            pick_exclusive([
                candidate("dock", 0, Bottom, false, true),
                candidate("wallpaper", 0, Background, false, true),
            ]),
            None
        );
    }

    #[test]
    fn the_windows_are_refitted_when_the_zone_moves_or_the_map_changed() {
        let last = Cell::new(None);
        let zone = Rectangle::new((0, 0).into(), (1920, 1040).into());
        // The first arrange always re-fits.
        assert!(zone_changed(&last, false, zone));
        // A clock tick: nothing moved.
        assert!(!zone_changed(&last, false, zone));
        // A surface moved without changing the zone.
        assert!(zone_changed(&last, true, zone));
        // The bar shrank its exclusive zone, or went away: the zone grew.
        let whole = Rectangle::new((0, 0).into(), (1920, 1080).into());
        assert!(zone_changed(&last, false, whole));
        assert!(!zone_changed(&last, false, whole));
        assert_eq!(last.get(), Some(whole));
    }
}
