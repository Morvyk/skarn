//! xdg-shell: toplevel and popup handling, window placement, focus, move/resize grabs,
//! maximize/fullscreen and server-side decorations.
//!
//! Windows are placed centred (frame included) on the output under the pointer. Decorations
//! are always server-side (`zxdg_toplevel_decoration_v1` requests for client-side decorations
//! are answered with `ServerSide`) and drawn by [`crate::decor`]: maximized windows are sized
//! to the output minus the titlebar, minimized windows leave the [`Space`] and wait in
//! [`Skarn::minimized`] with their location. A window that goes fullscreen is remembered on
//! its output so the backend can render it alone and let the DRM compositor scan the client
//! buffer out directly.

use std::cell::RefCell;

use smithay::{
    desktop::{
        find_popup_root_surface, get_popup_toplevel_coords, PopupKeyboardGrab, PopupKind, PopupPointerGrab,
        PopupUngrabStrategy, Window,
    },
    input::{
        pointer::{
            AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab,
            PointerInnerHandle, RelativeMotionEvent,
        },
        Seat,
    },
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
            Resource,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size, SERIAL_COUNTER},
    wayland::{
        compositor::with_states,
        seat::WaylandFocus,
        shell::xdg::{
            decoration::XdgDecorationHandler, PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
    },
    delegate_xdg_decoration, delegate_xdg_shell,
};
use tracing::{debug, warn};

use crate::{
    decor::{client_size_for_frame, with_decoration, FrameLayout},
    state::{KeyboardFocusTarget, MinimizedWindow, Skarn},
};

/// The Linux input code of the left mouse button.
const BTN_LEFT: u32 = 0x110;

/// Stored in an [`Output`]'s user data: the window that is fullscreen on it.
#[derive(Debug, Default)]
pub struct FullscreenSurface(RefCell<Option<Window>>);

impl FullscreenSurface {
    fn set(&self, window: Window) {
        *self.0.borrow_mut() = Some(window);
    }

    fn get(&self) -> Option<Window> {
        let mut window = self.0.borrow_mut();
        if window.as_ref().map(|w| !w.alive()).unwrap_or(false) {
            *window = None;
        }
        window.clone()
    }

    fn clear(&self) -> Option<Window> {
        self.0.borrow_mut().take()
    }
}

/// The window that is fullscreen on `output`, if any.
pub fn fullscreen_window(output: &Output) -> Option<Window> {
    output.user_data().get::<FullscreenSurface>().and_then(FullscreenSurface::get)
}

/// Per-window shell bookkeeping stored in the window's user data.
#[derive(Debug, Default)]
struct WindowState {
    /// The window has been mapped by `new_toplevel` but not yet centred with its real size.
    awaiting_placement: bool,
    /// The window has not received keyboard focus yet.
    awaiting_focus: bool,
    /// Location and size before maximize/fullscreen, restored afterwards.
    saved_geometry: Option<Rectangle<i32, Logical>>,
}

type WindowStateCell = RefCell<WindowState>;

fn with_window_state<T>(window: &Window, f: impl FnOnce(&mut WindowState) -> T) -> T {
    window.user_data().insert_if_missing(WindowStateCell::default);
    let cell = window
        .user_data()
        .get::<WindowStateCell>()
        .expect("window state was inserted above");
    f(&mut cell.borrow_mut())
}

/// The state of an interactive resize, stored in the toplevel surface's data map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ResizeSurfaceState {
    #[default]
    Idle,
    Resizing {
        edges: ResizeEdge,
        initial_rect: Rectangle<i32, Logical>,
    },
    /// The button was released; the next commit finishes the resize.
    WaitingForLastCommit {
        edges: ResizeEdge,
        initial_rect: Rectangle<i32, Logical>,
    },
}

impl ResizeSurfaceState {
    fn with<T>(surface: &WlSurface, f: impl FnOnce(&mut Self) -> T) -> T {
        with_states(surface, |states| {
            states.data_map.insert_if_missing(RefCell::<Self>::default);
            let state = states
                .data_map
                .get::<RefCell<Self>>()
                .expect("resize state was inserted above");
            f(&mut state.borrow_mut())
        })
    }

    fn commit(&mut self) -> Option<(ResizeEdge, Rectangle<i32, Logical>)> {
        match *self {
            Self::Resizing { edges, initial_rect } => Some((edges, initial_rect)),
            Self::WaitingForLastCommit { edges, initial_rect } => {
                *self = Self::Idle;
                Some((edges, initial_rect))
            }
            Self::Idle => None,
        }
    }
}

bitflags::bitflags! {
    /// Edges of a window being resized.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
    pub struct ResizeEdge: u32 {
        const TOP = 0b0001;
        const BOTTOM = 0b0010;
        const LEFT = 0b0100;
        const RIGHT = 0b1000;
        const TOP_LEFT = Self::TOP.bits() | Self::LEFT.bits();
        const BOTTOM_LEFT = Self::BOTTOM.bits() | Self::LEFT.bits();
        const TOP_RIGHT = Self::TOP.bits() | Self::RIGHT.bits();
        const BOTTOM_RIGHT = Self::BOTTOM.bits() | Self::RIGHT.bits();
    }
}

impl From<xdg_toplevel::ResizeEdge> for ResizeEdge {
    fn from(edge: xdg_toplevel::ResizeEdge) -> Self {
        // The protocol enum uses the same bit layout.
        Self::from_bits_truncate(edge as u32)
    }
}

/// Returns the pointer grab start data if `serial` belongs to a click on a surface of the same
/// client as `surface` (i.e. the client may start an interactive move/resize).
fn check_grab(seat: &Seat<Skarn>, surface: &WlSurface, serial: Serial) -> Option<PointerGrabStartData<Skarn>> {
    let pointer = seat.get_pointer()?;
    if !pointer.has_grab(serial) {
        return None;
    }
    let start_data = pointer.grab_start_data()?;
    let (focus, _) = start_data.focus.as_ref()?;
    if !focus.id().same_client_as(&surface.id()) {
        return None;
    }
    Some(start_data)
}

/// Pointer travel (logical pixels) before a titlebar press counts as a drag.
const DRAG_THRESHOLD: f64 = 4.0;

/// Interactive move started by `xdg_toplevel.move` or a titlebar drag.
pub struct MoveSurfaceGrab {
    start_data: PointerGrabStartData<Skarn>,
    window: Window,
    initial_window_location: Point<i32, Logical>,
    /// The window is maximized: it is restored (under the pointer) once the pointer has
    /// travelled [`DRAG_THRESHOLD`], so a click without a drag (a double click) leaves it alone.
    restore_on_drag: bool,
    /// The pointer has travelled [`DRAG_THRESHOLD`] since the press.
    dragged: bool,
}

impl MoveSurfaceGrab {
    /// A move of `window` whose geometry is at `initial_window_location` when the grab starts.
    pub fn new(
        start_data: PointerGrabStartData<Skarn>,
        window: Window,
        initial_window_location: Point<i32, Logical>,
        restore_on_drag: bool,
    ) -> Self {
        MoveSurfaceGrab {
            start_data,
            window,
            initial_window_location,
            restore_on_drag,
            dragged: false,
        }
    }
}

impl PointerGrab<Skarn> for MoveSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut Skarn,
        handle: &mut PointerInnerHandle<'_, Skarn>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        // No client has pointer focus while the grab is active.
        handle.motion(data, None, event);
        let delta = event.location - self.start_data.location;
        if !self.dragged {
            if delta.x.abs() < DRAG_THRESHOLD && delta.y.abs() < DRAG_THRESHOLD {
                return;
            }
            self.dragged = true;
            // A drag is not the first half of a double click.
            data.last_titlebar_click = None;
            if self.restore_on_drag {
                self.restore_on_drag = false;
                self.initial_window_location = data.restore_for_drag(&self.window, self.start_data.location);
            }
        }
        if !data.space.elements().any(|window| *window == self.window) {
            // Minimized (or unmapped) during the drag: nothing to move any more.
            return;
        }
        let new_location = self.initial_window_location.to_f64() + delta;
        data.space
            .map_element(self.window.clone(), new_location.to_i32_round(), true);
        data.schedule_repaint_all();
    }

    fn relative_motion(
        &mut self,
        data: &mut Skarn,
        handle: &mut PointerInnerHandle<'_, Skarn>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &ButtonEvent) {
        handle.button(data, event);
        if !handle.current_pressed().contains(&BTN_LEFT) {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeBeginEvent) {
        handle.gesture_swipe_begin(data, event)
    }

    fn gesture_swipe_update(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeUpdateEvent) {
        handle.gesture_swipe_update(data, event)
    }

    fn gesture_swipe_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeEndEvent) {
        handle.gesture_swipe_end(data, event)
    }

    fn gesture_pinch_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchBeginEvent) {
        handle.gesture_pinch_begin(data, event)
    }

    fn gesture_pinch_update(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchUpdateEvent) {
        handle.gesture_pinch_update(data, event)
    }

    fn gesture_pinch_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchEndEvent) {
        handle.gesture_pinch_end(data, event)
    }

    fn gesture_hold_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureHoldBeginEvent) {
        handle.gesture_hold_begin(data, event)
    }

    fn gesture_hold_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureHoldEndEvent) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<Skarn> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut Skarn) {}
}

/// Interactive resize started by `xdg_toplevel.resize`.
pub struct ResizeSurfaceGrab {
    start_data: PointerGrabStartData<Skarn>,
    window: Window,
    edges: ResizeEdge,
    initial_rect: Rectangle<i32, Logical>,
    last_window_size: Size<i32, Logical>,
}

impl ResizeSurfaceGrab {
    /// Begins a resize of `window` (currently at `initial_rect`) from `edges`.
    pub fn start(
        start_data: PointerGrabStartData<Skarn>,
        window: Window,
        edges: ResizeEdge,
        initial_rect: Rectangle<i32, Logical>,
    ) -> Option<Self> {
        let toplevel = window.toplevel()?;
        ResizeSurfaceState::with(toplevel.wl_surface(), |state| {
            *state = ResizeSurfaceState::Resizing { edges, initial_rect };
        });
        Some(Self {
            start_data,
            window,
            edges,
            initial_rect,
            last_window_size: initial_rect.size,
        })
    }
}

impl PointerGrab<Skarn> for ResizeSurfaceGrab {
    fn motion(
        &mut self,
        data: &mut Skarn,
        handle: &mut PointerInnerHandle<'_, Skarn>,
        _focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);

        let mut delta = event.location - self.start_data.location;
        let mut new_width = self.initial_rect.size.w;
        let mut new_height = self.initial_rect.size.h;

        if self.edges.intersects(ResizeEdge::LEFT | ResizeEdge::RIGHT) {
            if self.edges.intersects(ResizeEdge::LEFT) {
                delta.x = -delta.x;
            }
            new_width = (self.initial_rect.size.w as f64 + delta.x) as i32;
        }
        if self.edges.intersects(ResizeEdge::TOP | ResizeEdge::BOTTOM) {
            if self.edges.intersects(ResizeEdge::TOP) {
                delta.y = -delta.y;
            }
            new_height = (self.initial_rect.size.h as f64 + delta.y) as i32;
        }

        let Some(toplevel) = self.window.toplevel() else {
            return;
        };
        let (min_size, max_size) = with_states(toplevel.wl_surface(), |states| {
            let mut guard = states.cached_state.get::<SurfaceCachedState>();
            let cached = guard.current();
            (cached.min_size, cached.max_size)
        });
        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        let max_width = if max_size.w == 0 { i32::MAX } else { max_size.w };
        let max_height = if max_size.h == 0 { i32::MAX } else { max_size.h };

        self.last_window_size = Size::from((
            new_width.clamp(min_width, max_width),
            new_height.clamp(min_height, max_height),
        ));

        toplevel.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Resizing);
            state.size = Some(self.last_window_size);
        });
        toplevel.send_pending_configure();
    }

    fn relative_motion(
        &mut self,
        data: &mut Skarn,
        handle: &mut PointerInnerHandle<'_, Skarn>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &ButtonEvent) {
        handle.button(data, event);
        if handle.current_pressed().contains(&BTN_LEFT) {
            return;
        }
        handle.unset_grab(self, data, event.serial, event.time, true);

        let Some(toplevel) = self.window.toplevel() else {
            return;
        };
        toplevel.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Resizing);
            state.size = Some(self.last_window_size);
        });
        toplevel.send_pending_configure();
        ResizeSurfaceState::with(toplevel.wl_surface(), |state| {
            *state = ResizeSurfaceState::WaitingForLastCommit {
                edges: self.edges,
                initial_rect: self.initial_rect,
            };
        });
    }

    fn axis(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, details: AxisFrame) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeBeginEvent) {
        handle.gesture_swipe_begin(data, event)
    }

    fn gesture_swipe_update(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeUpdateEvent) {
        handle.gesture_swipe_update(data, event)
    }

    fn gesture_swipe_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureSwipeEndEvent) {
        handle.gesture_swipe_end(data, event)
    }

    fn gesture_pinch_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchBeginEvent) {
        handle.gesture_pinch_begin(data, event)
    }

    fn gesture_pinch_update(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchUpdateEvent) {
        handle.gesture_pinch_update(data, event)
    }

    fn gesture_pinch_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GesturePinchEndEvent) {
        handle.gesture_pinch_end(data, event)
    }

    fn gesture_hold_begin(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureHoldBeginEvent) {
        handle.gesture_hold_begin(data, event)
    }

    fn gesture_hold_end(&mut self, data: &mut Skarn, handle: &mut PointerInnerHandle<'_, Skarn>, event: &GestureHoldEndEvent) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &PointerGrabStartData<Skarn> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut Skarn) {}
}

impl Skarn {
    /// The output a new or orphaned window should be placed on: the one under the pointer,
    /// else the first one.
    fn placement_output(&self) -> Option<Output> {
        self.space
            .output_under(self.pointer.current_location())
            .next()
            .or_else(|| self.space.outputs().next())
            .cloned()
    }

    /// Centres `window` (its frame included) on `area` (or the whole first output when `area`
    /// is `None`).
    fn centre_window(&mut self, window: &Window, area: Option<Rectangle<i32, Logical>>) {
        let area = area
            .or_else(|| self.placement_output().and_then(|o| self.space.output_geometry(&o)))
            .unwrap_or_else(|| Rectangle::from_size((800, 600).into()));
        let layout = FrameLayout::new(self.decorations.config(), window.geometry().size, false);
        let frame = Point::from((
            area.loc.x + (area.size.w - layout.size.w).max(0) / 2,
            area.loc.y + (area.size.h - layout.size.h).max(0) / 2,
        ));
        self.space.map_element(window.clone(), frame + layout.client.loc, false);
    }

    /// The client size and location a maximized `window` gets: its output minus the titlebar.
    fn maximized_geometry(&self, window: &Window, wl_output: Option<&wl_output::WlOutput>) -> Option<(Output, Rectangle<i32, Logical>)> {
        let (output, geometry) = self.output_geometry_for_window(window, wl_output)?;
        let layout = FrameLayout::new(self.decorations.config(), client_size_for_frame(self.decorations.config(), geometry.size, true), true);
        Some((output, Rectangle::new(geometry.loc + layout.client.loc, layout.client.size)))
    }

    /// Re-sends the maximized size of `window` (after the titlebar height changed).
    pub fn remaximize(&mut self, window: &Window) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        if let Some((_, geometry)) = self.maximized_geometry(window, None) {
            toplevel.with_pending_state(|state| {
                state.size = Some(geometry.size);
            });
            self.space.map_element(window.clone(), geometry.loc, false);
            if toplevel.is_initial_configure_sent() {
                toplevel.send_pending_configure();
            }
        }
    }

    /// Maximizes `window` if it is not, restores it if it is.
    pub fn toggle_maximize(&mut self, window: &Window) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        if toplevel.current_state().states.contains(xdg_toplevel::State::Maximized) {
            self.unmaximize_request(toplevel.clone());
        } else {
            self.maximize_request(toplevel.clone());
        }
    }

    /// Makes `window` fullscreen on its output if it is not, restores it if it is.
    pub fn toggle_fullscreen(&mut self, window: &Window) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        if toplevel.current_state().states.contains(xdg_toplevel::State::Fullscreen) {
            self.unfullscreen_request(toplevel.clone());
        } else {
            self.fullscreen_request(toplevel.clone(), None);
        }
    }

    /// Hides `window`: it leaves the space (no frames, no input) and is told it is suspended;
    /// the focus moves to the topmost remaining window.
    pub fn minimize_window(&mut self, window: &Window) {
        let Some(location) = self.space.element_location(window) else {
            return;
        };
        if self.minimized.iter().any(|minimized| minimized.window == *window) {
            return;
        }
        if self.pointer.is_grabbed() {
            // A move/resize of this (or any) window cannot continue on a hidden window.
            let pointer = self.pointer.clone();
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), self.clock.now().as_millis());
        }
        let had_focus = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .map(|focus| matches!(focus, KeyboardFocusTarget::Window(ref focused) if focused == window))
            .unwrap_or(false);
        if let Some(toplevel) = window.toplevel() {
            if toplevel.current_state().states.contains(xdg_toplevel::State::Fullscreen) {
                self.unfullscreen_request(toplevel.clone());
            }
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Suspended);
                state.states.unset(xdg_toplevel::State::Activated);
            });
            if toplevel.is_initial_configure_sent() {
                toplevel.send_pending_configure();
            }
        }
        self.space.unmap_elem(window);
        with_decoration(window, |deco| {
            deco.hover = None;
            deco.pressed = None;
        });
        self.minimized.push(MinimizedWindow {
            window: window.clone(),
            location,
        });
        debug!("window minimized");
        if had_focus {
            self.refocus_topmost(SERIAL_COUNTER.next_serial());
        }
        self.schedule_repaint_all();
    }

    /// Restores a minimized `window` at its old location and focuses it.
    pub fn restore_window(&mut self, window: &Window) {
        let Some(index) = self.minimized.iter().position(|minimized| &minimized.window == window) else {
            return;
        };
        let minimized = self.minimized.remove(index);
        if !window.alive() {
            return;
        }
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Suspended);
            });
        }
        self.space.map_element(window.clone(), minimized.location, true);
        self.fixup_window_positions();
        if let Some(toplevel) = window.toplevel() {
            // The titlebar height may have changed while the window was hidden.
            if toplevel.current_state().states.contains(xdg_toplevel::State::Maximized) {
                self.remaximize(window);
            }
        }
        self.focus_window(window, SERIAL_COUNTER.next_serial());
        debug!("window restored");
    }

    /// Restores the most recently minimized window.
    pub fn restore_last_minimized(&mut self) {
        if let Some(window) = self.minimized.last().map(|minimized| minimized.window.clone()) {
            self.restore_window(&window);
        }
    }

    /// Focuses the least recently used window: a minimized one first (restoring it), else the
    /// bottom of the stack. Focusing raises it, so repeated calls cycle through all windows.
    pub fn cycle_window(&mut self) {
        if let Some(window) = self.minimized.first().map(|minimized| minimized.window.clone()) {
            self.restore_window(&window);
            return;
        }
        let Some(window) = self.space.elements().next().cloned() else {
            return;
        };
        self.focus_window(&window, SERIAL_COUNTER.next_serial());
    }

    /// Starts an interactive move of `window` from a titlebar drag or `xdg_toplevel.move`.
    /// A maximized window is restored under the pointer once the drag really starts
    /// ([`Skarn::restore_for_drag`]).
    pub fn begin_move(&mut self, window: &Window, start_data: PointerGrabStartData<Skarn>, serial: Serial) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        let pointer = self.pointer.clone();
        let Some(initial_window_location) = self.space.element_location(window) else {
            return;
        };
        let maximized = toplevel.current_state().states.contains(xdg_toplevel::State::Maximized);
        let grab = MoveSurfaceGrab::new(start_data, window.clone(), initial_window_location, maximized);
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    /// Unmaximizes `window` for a titlebar drag that started at `pointer`: the restored
    /// frame is centred horizontally under the pointer with the titlebar still under it.
    /// Returns the geometry location the drag continues from.
    fn restore_for_drag(&mut self, window: &Window, pointer: Point<f64, Logical>) -> Point<i32, Logical> {
        let saved = with_window_state(window, |state| state.saved_geometry.take());
        if let Some(toplevel) = window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Maximized);
                state.size = saved.map(|rect| rect.size);
            });
            toplevel.send_configure();
        }
        let location = pointer.to_i32_round::<i32>();
        let width = saved.map(|rect| rect.size.w).unwrap_or(window.geometry().size.w);
        let titlebar = self.decorations.config().titlebar_height;
        Point::from((location.x - width / 2, location.y + titlebar / 2))
    }

    /// Starts an interactive resize of `window` from `edges`.
    pub fn begin_resize(&mut self, window: &Window, start_data: PointerGrabStartData<Skarn>, edges: ResizeEdge, serial: Serial) {
        let pointer = self.pointer.clone();
        let Some(location) = self.space.element_location(window) else {
            return;
        };
        if let Some(toplevel) = window.toplevel() {
            let states = toplevel.current_state().states;
            if states.contains(xdg_toplevel::State::Maximized) || states.contains(xdg_toplevel::State::Fullscreen) {
                return;
            }
        }
        let initial_rect = Rectangle::new(location, window.geometry().size);
        if let Some(grab) = ResizeSurfaceGrab::start(start_data, window.clone(), edges, initial_rect) {
            pointer.set_grab(self, grab, serial, Focus::Clear);
        }
    }

    /// Copies the toplevel's title into its decoration state.
    fn refresh_window_title(&mut self, window: &Window) {
        let Some(toplevel) = window.toplevel() else {
            return;
        };
        let title = with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|data| data.title.clone())
                .unwrap_or_default()
        });
        with_decoration(window, |deco| deco.title = title);
    }

    /// Re-places every window that is no longer on any output (after outputs changed).
    pub fn fixup_window_positions(&mut self) {
        let outputs: Vec<Rectangle<i32, Logical>> = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .collect();
        let orphaned: Vec<Window> = self
            .space
            .elements()
            .filter(|window| {
                let Some(location) = self.space.element_location(window) else {
                    return false;
                };
                let origin = window.geometry().loc + location;
                !outputs.iter().any(|geometry| geometry.contains(origin))
            })
            .cloned()
            .collect();
        for window in orphaned {
            self.centre_window(&window, None);
        }
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self.window_for_surface(&root) else {
            return;
        };
        let mut outputs = self.space.outputs_for_element(&window);
        let Some(first) = outputs.pop() else {
            return;
        };
        let Some(mut outputs_geometry) = self.space.output_geometry(&first) else {
            return;
        };
        for output in outputs {
            if let Some(geometry) = self.space.output_geometry(&output) {
                outputs_geometry = outputs_geometry.merge(geometry);
            }
        }
        let Some(window_geometry) = self.space.element_geometry(&window) else {
            return;
        };

        // The positioner works relative to the parent's geometry.
        let mut target = outputs_geometry;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geometry.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    fn output_geometry_for_window(&self, window: &Window, wl_output: Option<&wl_output::WlOutput>) -> Option<(Output, Rectangle<i32, Logical>)> {
        let output = wl_output
            .and_then(Output::from_resource)
            .or_else(|| self.space.outputs_for_element(window).first().cloned())
            .or_else(|| self.placement_output())?;
        let geometry = self.space.output_geometry(&output)?;
        Some((output, geometry))
    }

    fn save_geometry(&self, window: &Window) {
        if let Some(location) = self.space.element_location(window) {
            let geometry = Rectangle::new(location, window.geometry().size);
            with_window_state(window, |state| {
                if state.saved_geometry.is_none() {
                    state.saved_geometry = Some(geometry);
                }
            });
        }
    }

    fn restore_geometry(&mut self, window: &Window, toplevel: &ToplevelSurface) {
        let saved = with_window_state(window, |state| state.saved_geometry.take());
        toplevel.with_pending_state(|state| {
            state.size = saved.map(|rect| rect.size);
        });
        if let Some(rect) = saved {
            self.space.map_element(window.clone(), rect.loc, true);
        }
    }
}

impl XdgShellHandler for Skarn {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // The initial configure is sent on the first commit (see `handle_commit`).
        surface.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        let window = Window::new_wayland_window(surface.clone());
        let area = self
            .placement_output()
            .and_then(|output| self.space.output_geometry(&output));
        if let Some(area) = area {
            let bounds = client_size_for_frame(self.decorations.config(), area.size, false);
            surface.with_pending_state(|state| {
                state.bounds = Some(bounds);
            });
        }
        with_window_state(&window, |state| {
            state.awaiting_placement = true;
            state.awaiting_focus = true;
        });
        // Map at the centre now; re-centre with the real size on the first commit.
        self.centre_window(&window, area);
        self.space.raise_element(&window, true);
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            warn!("failed to track popup: {err}");
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Some(root) = find_popup_root_surface(&kind)
            .ok()
            .and_then(|root| self.window_for_surface(&root))
            .map(KeyboardFocusTarget::from)
        else {
            return;
        };
        let Ok(mut grab) = self.popups.grab_popup(root, kind, &seat, serial) else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial) || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            return;
        };
        let Some(start_data) = check_grab(&seat, surface.wl_surface(), serial) else {
            return;
        };
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        self.begin_move(&window, start_data, serial);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            return;
        };
        let Some(start_data) = check_grab(&seat, surface.wl_surface(), serial) else {
            return;
        };
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        self.begin_resize(&window, start_data, edges.into(), serial);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Maximize)
        {
            if let Some(window) = self.window_for_surface(surface.wl_surface()) {
                if let Some((_, geometry)) = self.maximized_geometry(&window, None) {
                    self.save_geometry(&window);
                    surface.with_pending_state(|state| {
                        state.states.set(xdg_toplevel::State::Maximized);
                        state.size = Some(geometry.size);
                    });
                    self.space.map_element(window, geometry.loc, true);
                }
            }
        }
        // The protocol requires a configure in reply, whether or not the request was honoured.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if !surface.current_state().states.contains(xdg_toplevel::State::Maximized) {
            return;
        }
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Maximized);
            state.size = None;
        });
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.restore_geometry(&window, &surface);
        }
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
        self.schedule_repaint_all();
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, mut wl_output: Option<wl_output::WlOutput>) {
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Fullscreen)
        {
            if let Some(window) = self.window_for_surface(surface.wl_surface()) {
                if let Some((output, geometry)) = self.output_geometry_for_window(&window, wl_output.as_ref()) {
                    // Send the output the window ends up on, as one of the client's wl_output objects.
                    if let Ok(client) = self.display_handle.get_client(surface.wl_surface().id()) {
                        if let Some(client_output) = output.client_outputs(&client).next() {
                            wl_output = Some(client_output);
                        }
                    }
                    self.save_geometry(&window);
                    surface.with_pending_state(|state| {
                        state.states.set(xdg_toplevel::State::Fullscreen);
                        state.size = Some(geometry.size);
                        state.fullscreen_output = wl_output;
                    });
                    self.space.map_element(window.clone(), geometry.loc, true);
                    output.user_data().insert_if_missing(FullscreenSurface::default);
                    if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                        fullscreen.set(window);
                    }
                    debug!(output = output.name(), "window went fullscreen");
                }
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if !surface.current_state().states.contains(xdg_toplevel::State::Fullscreen) {
            return;
        }
        let previous_output = surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.size = None;
            state.fullscreen_output.take()
        });
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.restore_geometry(&window, &surface);
        }
        let outputs: Vec<Output> = previous_output
            .as_ref()
            .and_then(Output::from_resource)
            .into_iter()
            .chain(self.space.outputs().cloned())
            .collect();
        for output in outputs {
            if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                if fullscreen
                    .get()
                    .map(|w| w.wl_surface().as_deref() == Some(surface.wl_surface()))
                    .unwrap_or(false)
                {
                    fullscreen.clear();
                    // The swapchain buffers are stale after direct scanout; force a full redraw.
                    self.backend.reset_buffers(&output);
                }
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
        self.schedule_repaint_all();
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            if self.space.elements().any(|mapped| *mapped == window) {
                self.minimize_window(&window);
            }
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.refresh_window_title(&window);
            self.schedule_repaint_for_surface(surface.wl_surface());
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            with_decoration(&window, |deco| deco.icon_dirty = true);
            self.refresh_window_icon(&window);
            self.schedule_repaint_for_surface(surface.wl_surface());
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.minimized
            .retain(|minimized| minimized.window.wl_surface().as_deref() != Some(surface.wl_surface()));
        if self
            .last_titlebar_click
            .as_ref()
            .map(|(window, _)| window.wl_surface().as_deref() == Some(surface.wl_surface()))
            .unwrap_or(false)
        {
            self.last_titlebar_click = None;
        }
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            let had_focus = self
                .seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .map(|focus| focus.surface() == surface.wl_surface())
                .unwrap_or(false);
            for output in self.space.outputs() {
                if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                    if fullscreen.get().as_ref() == Some(&window) {
                        fullscreen.clear();
                    }
                }
            }
            self.space.unmap_elem(&window);
            if had_focus {
                self.refocus_topmost(SERIAL_COUNTER.next_serial());
            }
        }
        self.schedule_repaint_all();
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.schedule_repaint_all();
    }
}
delegate_xdg_shell!(Skarn);

impl XdgDecorationHandler for Skarn {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        // `send_configure` (not `send_pending_configure`): the mode may equal the pending one,
        // which would send nothing, but the protocol demands a reply to every request.
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        // Decorations are always drawn by the compositor.
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        // `send_configure` (not `send_pending_configure`): the mode may equal the pending one,
        // which would send nothing, but the protocol demands a reply to every request.
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }
}
delegate_xdg_decoration!(Skarn);

/// Shell work to do on every `wl_surface.commit`: initial configures, first placement and
/// focus of new windows, and finishing interactive resizes.
pub fn handle_commit(state: &mut Skarn, surface: &WlSurface) {
    if let Some(window) = state.window_for_surface(surface) {
        if let Some(toplevel) = window.toplevel() {
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .and_then(|data| data.lock().ok())
                    .map(|data| data.initial_configure_sent)
                    .unwrap_or(true)
            });
            if !initial_configure_sent {
                toplevel.send_configure();
                return;
            }
        }

        // A window is considered mapped once it has a non-empty geometry (a buffer). A window
        // minimized before its first buffer stays hidden until it is restored.
        let mapped = !window.geometry().size.is_empty()
            && !state.minimized.iter().any(|minimized| minimized.window == window);
        let (place, focus) = with_window_state(&window, |ws| {
            let place = mapped && ws.awaiting_placement;
            let focus = mapped && ws.awaiting_focus;
            if mapped {
                ws.awaiting_placement = false;
                ws.awaiting_focus = false;
            }
            (place, focus)
        });
        if place {
            state.refresh_window_title(&window);
            state.centre_window(&window, None);
        }
        if focus {
            state.focus_window(&window, SERIAL_COUNTER.next_serial());
        }
        state.refresh_window_icon(&window);

        finish_resize(state, &window, surface);
        return;
    }

    if let Some(PopupKind::Xdg(popup)) = state.popups.find_popup(surface) {
        if !popup.is_initial_configure_sent() {
            if let Err(err) = popup.send_configure() {
                warn!("failed to send the initial popup configure: {err:?}");
            }
        }
    }
}

/// Moves a window whose top or left edge is being resized so the opposite edge stays put.
fn finish_resize(state: &mut Skarn, window: &Window, surface: &WlSurface) {
    let Some(mut location) = state.space.element_location(window) else {
        return;
    };
    let geometry = window.geometry();
    let new_location: Option<Point<Option<i32>, Logical>> = ResizeSurfaceState::with(surface, |resize| {
        resize.commit().and_then(|(edges, initial_rect)| {
            edges.intersects(ResizeEdge::TOP_LEFT).then(|| {
                let new_x = edges
                    .intersects(ResizeEdge::LEFT)
                    .then_some(initial_rect.loc.x + (initial_rect.size.w - geometry.size.w));
                let new_y = edges
                    .intersects(ResizeEdge::TOP)
                    .then_some(initial_rect.loc.y + (initial_rect.size.h - geometry.size.h));
                Point::from((new_x, new_y))
            })
        })
    });
    let Some(new_location) = new_location else {
        return;
    };
    if let Some(x) = new_location.x {
        location.x = x;
    }
    if let Some(y) = new_location.y {
        location.y = y;
    }
    if new_location.x.is_some() || new_location.y.is_some() {
        state.space.map_element(window.clone(), location, false);
    }
}
