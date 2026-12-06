//! xdg-shell: toplevel and popup handling, window placement, focus, move/resize grabs,
//! maximize/fullscreen and server-side decorations.
//!
//! Windows are placed centred (frame included) on the output of their workspace
//! ([`crate::workspace`]); a transient child (a dialog, see [`crate::window`]) is centred over
//! its parent instead ([`centre_over`]). Decorations are always server-side
//! (`zxdg_toplevel_decoration_v1` requests for client-side decorations are answered with
//! `ServerSide`) and drawn by [`crate::decor`]: maximized windows are sized to the output minus
//! the titlebar, minimized windows leave the [`Space`] and wait in [`Skarn::minimized`], their
//! place kept by their workspace. A window that goes fullscreen is remembered on its output so
//! the backend can render it alone and let the DRM compositor scan the client buffer out
//! directly; only its transient children are drawn over it. Fullscreen is per workspace: the
//! output remembers the fullscreen window of the workspace it shows.
//!
//! `Space::map_element` puts the window it maps on top of the stack, so windows are mapped
//! through [`Skarn::map_window`], which raises the window's transient children after it: a
//! window that moves, is maximized or resizes itself never ends up above its own dialogs.
//!
//! While one of Skarn's dialogs is up ([`crate::ui`]) the seat is the dialog's: interactive
//! moves and resizes do not start (one under way ends where it is), menus cannot grab, and a
//! window minimized meanwhile leaves the dialogs' grab alone. A window under a modal dialog (a
//! portal file chooser over it) opens no menu that grabs either: the grab would take the
//! keyboard from the dialog ([`Skarn::modal_dialog`]).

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
            GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, PointerHandle,
            PointerInnerHandle, RelativeMotionEvent,
        },
        Seat, SeatHandler,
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
            decoration::XdgDecorationHandler, PopupSurface, PositionerState, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
    },
};
use tracing::{debug, warn};

use crate::{
    decor::{client_size_for_frame, with_decoration, FrameLayout},
    hooks::WindowChange,
    state::{KeyboardFocusTarget, MinimizedWindow, Skarn},
    window::{self as win, wants_decorations},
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

/// Makes `window` the window that is fullscreen on `output` (`None`: none is). Returns whether
/// that changed. The workspaces set it from the workspace the output shows.
pub(crate) fn set_fullscreen_cache(output: &Output, window: Option<Window>) -> bool {
    let cache = output.user_data().get_or_insert(FullscreenSurface::default);
    if cache.get() == window {
        return false;
    }
    match window {
        Some(window) => cache.set(window),
        None => {
            cache.clear();
        }
    }
    true
}

/// Per-window shell bookkeeping stored in the window's user data.
#[derive(Debug, Default)]
struct WindowState {
    /// The window has been mapped by `new_toplevel` but not yet centred with its real size.
    awaiting_placement: bool,
    /// The window has not received keyboard focus yet.
    awaiting_focus: bool,
    /// Location and size before maximize/fullscreen/snapping, restored afterwards.
    saved_geometry: Option<Rectangle<i32, Logical>>,
    /// The zone the window was snapped to ([`crate::snap`]); `None` once it is moved or resized.
    snapped: Option<crate::snap::SnapZone>,
    /// The size of the window's geometry at its last commit: a commit that changes it reports a
    /// `GEOMETRY` change ([`finish_resize`]).
    committed_size: Size<i32, Logical>,
    /// Where the rules that opened the window put its frame ([`crate::placement`]), until its
    /// first picture is placed.
    open_position: Option<crate::effects::opening::OpenPosition>,
    /// The rules that match the window were asked how it opens.
    opened_by_rule: bool,
}

type WindowStateCell = RefCell<WindowState>;

/// The zone `window` is snapped to, if it is ([`crate::snap`]).
pub(crate) fn snapped_zone(window: &Window) -> Option<crate::snap::SnapZone> {
    with_window_state(window, |state| state.snapped)
}

/// How much of a window's frame, in logical pixels along each axis (or all of a smaller frame),
/// has to be left in the work area of an output that changed for the window to stay where it
/// is ([`Skarn::fixup_window_positions`]): enough of a titlebar to see and take hold of.
const REACHABLE: (i32, i32) = (160, 80);

/// An output's rectangle when its windows were last looked at, in the output's user data.
#[derive(Default)]
struct LastGeometry(std::cell::Cell<Option<Rectangle<i32, Logical>>>);

fn with_window_state<T>(window: &Window, f: impl FnOnce(&mut WindowState) -> T) -> T {
    window.user_data().insert_if_missing(WindowStateCell::default);
    let cell = window
        .user_data()
        .get::<WindowStateCell>()
        .expect("window state was inserted above");
    f(&mut cell.borrow_mut())
}

/// Moves the geometry `window` returns to from maximized or fullscreen by `delta`. While a window
/// is parked (its workspace hidden, or minimized) that geometry is relative to its workspace's
/// output, as its parked offset is: the workspaces subtract the output's origin when they park it
/// and add the origin of the output it comes back on, so that it returns there.
pub(crate) fn shift_saved_geometry(window: &Window, delta: Point<i32, Logical>) {
    with_window_state(window, |state| {
        if let Some(saved) = state.saved_geometry.as_mut() {
            saved.loc += delta;
        }
    });
}

/// A rule opened `window` with `open_focus = false`: it does not wait for the keyboard.
pub(crate) fn open_without_focus(window: &Window) {
    with_window_state(window, |state| state.awaiting_focus = false);
}

/// Where the rules that opened `window` put its frame, for its first picture.
pub(crate) fn set_open_position(window: &Window, position: Option<crate::effects::opening::OpenPosition>) {
    with_window_state(window, |state| state.open_position = position);
}

pub(crate) fn take_open_position(window: &Window) -> Option<crate::effects::opening::OpenPosition> {
    with_window_state(window, |state| state.open_position.take())
}

/// Whether the rules have yet to be asked how `window` opens; they have been from now on.
pub(crate) fn take_unopened(window: &Window) -> bool {
    with_window_state(window, |state| !std::mem::replace(&mut state.opened_by_rule, true))
}

/// Whether `window`, which has just come on screen with its workspace, was waiting for its first
/// keyboard focus; it is not any more (what gets the keyboard is the workspace's to decide).
/// A window without a buffer yet keeps waiting, and is focused when it maps.
pub(crate) fn take_awaiting_focus(window: &Window) -> bool {
    if window.geometry().size.is_empty() {
        return false;
    }
    with_window_state(window, |state| std::mem::take(&mut state.awaiting_focus))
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

/// An `xdg_popup.grab` that came before the popup had a parent, stored in the popup surface's
/// data map until the parent comes ([`take_early_popup_grab`]).
///
/// A popup of a layer surface is made without a parent (`xdg_surface.get_popup` with a null
/// one) and gets it from `zwlr_layer_surface_v1.get_popup`. Qt (Quickshell's `PopupWindow` with
/// `grabFocus`, a bar's menu) asks for the grab between the two, which xdg-shell allows: both
/// only have to come before the popup's first commit. Without its parent the popup has no root
/// to grab for, so the grab waits for it.
struct EarlyPopupGrab(RefCell<Option<(wl_seat::WlSeat, Serial)>>);

/// The grab `popup` asked for before it had a parent ([`EarlyPopupGrab`]), if any; taken.
pub(crate) fn take_early_popup_grab(popup: &PopupSurface) -> Option<(wl_seat::WlSeat, Serial)> {
    with_states(popup.wl_surface(), |states| {
        states
            .data_map
            .get::<EarlyPopupGrab>()
            .and_then(|early| early.0.borrow_mut().take())
    })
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

/// Ends the grab of `pointer` at `time` when a window is hidden: an interactive move or resize
/// of that window (or of any other) cannot go on, nor a click or a menu. Not while Skarn's
/// dialogs are up (`modal`): their grab holds the pointer then, and nothing a client asks for
/// (`xdg_toplevel.set_minimized`, an X11 iconify) may hand it back to the clients.
pub(crate) fn end_grab_for_hidden_window<D: SeatHandler + 'static>(
    data: &mut D,
    pointer: &PointerHandle<D>,
    modal: bool,
    serial: Serial,
    time: u32,
) {
    if pointer.is_grabbed() && !modal {
        pointer.unset_grab(data, serial, smithay::backend::input::InputTime::from_millis(time));
    }
}

/// Pointer travel (logical pixels) before a titlebar press counts as a drag.
const DRAG_THRESHOLD: f64 = 4.0;

/// The interactive operation the pointer is running, so a client that repeats its move or
/// resize request during the drag does not restart it.
#[derive(Debug, Clone, PartialEq)]
pub enum Interactive {
    Move(Window),
    Resize(Window),
}

/// Ends an interactive move or resize on the button release that finished it.
///
/// The grab is ended first, which restores the pointer focus, so that when the grab was
/// started by the client itself (`xdg_toplevel.move`, `_NET_WM_MOVERESIZE`) the release can
/// be forwarded to it: that client already received the press, and a press without a release
/// leaves it (an X11 client in particular, through XWayland's button state) believing the
/// button is still down, after which every click on it is read as another drag. A grab
/// started from a titlebar or border of ours has no such client press to balance, so nothing
/// is forwarded.
fn end_grab(
    grab: &mut dyn PointerGrab<Skarn>,
    data: &mut Skarn,
    handle: &mut PointerInnerHandle<'_, Skarn>,
    event: &ButtonEvent,
    notify_client: bool,
) {
    handle.unset_grab(grab, data, event.serial, event.time, true);
    if notify_client {
        handle.button(data, event);
    }
}

/// The button whose release ends a move or resize grab started with `start_data`: the left one,
/// which titlebars, borders and clients drag with, or the one a pointer bind names
/// ([`crate::pointer_binds`]; `Super` + right drag resizes until the right button comes up).
/// Skarn's own grabs carry no focus, so a client's grab keeps ending on the left button as it
/// always has, whatever button its click started with.
fn grab_button(start_data: &PointerGrabStartData<Skarn>) -> u32 {
    match start_data.focus {
        None => start_data.button,
        Some(_) => BTN_LEFT,
    }
}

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
    /// Wait for [`DRAG_THRESHOLD`] before moving. A titlebar press has to, so that a double
    /// click is not read as a drag; a client that asks to be moved has already decided.
    threshold: bool,
    /// The first actual move was logged.
    logged: bool,
}

impl MoveSurfaceGrab {
    /// A move of `window` whose geometry is at `initial_window_location` when the grab starts.
    pub fn new(
        start_data: PointerGrabStartData<Skarn>,
        window: Window,
        initial_window_location: Point<i32, Logical>,
        restore_on_drag: bool,
        threshold: bool,
    ) -> Self {
        MoveSurfaceGrab {
            start_data,
            window,
            initial_window_location,
            restore_on_drag,
            dragged: false,
            threshold,
            logged: false,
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
            if self.threshold && delta.x.abs() < DRAG_THRESHOLD && delta.y.abs() < DRAG_THRESHOLD {
                return;
            }
            self.dragged = true;
            // A drag is not the first half of a double click.
            data.last_titlebar_click = None;
            // The move's own cursor for as long as it runs.
            data.grab_cursor = Some(smithay::input::pointer::CursorIcon::Move);
            data.refresh_cursor_status();
            if self.restore_on_drag {
                self.restore_on_drag = false;
                self.initial_window_location = data.restore_for_drag(&self.window, self.start_data.location);
            }
        }
        if !data.space.elements().any(|window| *window == self.window) {
            // Minimized (or unmapped) during the drag: nothing to move any more.
            debug!("move grab: the window left the space");
            return;
        }
        let new_location = self.initial_window_location.to_f64() + delta;
        if !self.logged {
            self.logged = true;
            debug!(?delta, ?new_location, "move grab moving the window");
        }
        data.map_window(&self.window, new_location.to_i32_round(), true);
        // X clients need to know where they ended up (they place their own menus).
        data.configure_x11_from_space(&self.window);
        // At an edge of an output, the zone it would snap to shows ([`crate::snap`]).
        data.snap_drag_moved(&self.window, event.location);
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
        if handle.current_pressed().contains(&grab_button(&self.start_data)) {
            handle.button(data, event);
            return;
        }
        let notify = self.start_data.focus.is_some();
        // Let go in a zone: the window snaps there.
        if self.dragged {
            data.snap_drag_released(&self.window);
        }
        end_grab(self, data, handle, event, notify);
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

    fn unset(&mut self, data: &mut Skarn) {
        debug!(dragged = self.dragged, "move grab ended");
        data.interactive = None;
        data.snap_drag_ended();
        data.grab_cursor = None;
        data.refresh_cursor_status();
    }
}

/// Interactive resize started by `xdg_toplevel.resize`.
pub struct ResizeSurfaceGrab {
    start_data: PointerGrabStartData<Skarn>,
    window: Window,
    edges: ResizeEdge,
    initial_rect: Rectangle<i32, Logical>,
    last_window_size: Size<i32, Logical>,
    /// The resize is over: the button came up, or another grab took the pointer.
    ended: bool,
}

impl ResizeSurfaceGrab {
    /// Begins a resize of `window` (currently at `initial_rect`) from `edges`.
    pub fn start(
        start_data: PointerGrabStartData<Skarn>,
        window: Window,
        edges: ResizeEdge,
        initial_rect: Rectangle<i32, Logical>,
    ) -> Option<Self> {
        // A Wayland client answers with a commit, so the move of the top/left edge is
        // finished from the commit handler; an X11 window is placed straight away.
        if let Some(toplevel) = window.toplevel() {
            ResizeSurfaceState::with(toplevel.wl_surface(), |state| {
                *state = ResizeSurfaceState::Resizing { edges, initial_rect };
            });
        }
        Some(Self {
            start_data,
            window,
            edges,
            initial_rect,
            last_window_size: initial_rect.size,
            ended: false,
        })
    }

    /// Ends the resize at the size it reached: the window stops resizing, and its client's
    /// next commit puts its far edge in place ([`finish_resize`]).
    fn finish(&self, data: &Skarn) {
        win::set_resizing(&self.window, false);
        win::set_size(&self.window, Some(self.last_window_size), data.space.element_bbox(&self.window));
        win::send_configure(&self.window, false);
        if let Some(toplevel) = self.window.toplevel() {
            ResizeSurfaceState::with(toplevel.wl_surface(), |state| {
                *state = ResizeSurfaceState::WaitingForLastCommit {
                    edges: self.edges,
                    initial_rect: self.initial_rect,
                };
            });
        }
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

        let (min_size, max_size) = win::size_limits(&self.window);
        let min_width = min_size.w.max(1);
        let min_height = min_size.h.max(1);
        // A client can claim a minimum above its maximum (X11 size hints are not checked);
        // the minimum wins rather than `clamp` panicking.
        let max_width = if max_size.w == 0 { i32::MAX } else { max_size.w.max(min_width) };
        let max_height = if max_size.h == 0 { i32::MAX } else { max_size.h.max(min_height) };

        self.last_window_size = Size::from((
            new_width.clamp(min_width, max_width),
            new_height.clamp(min_height, max_height),
        ));

        // An X11 window keeps its far edge fixed, which the compositor has to do itself:
        // the client only learns the new rectangle.
        let mut location = self.initial_rect.loc;
        if self.edges.intersects(ResizeEdge::LEFT) {
            location.x = self.initial_rect.loc.x + (self.initial_rect.size.w - self.last_window_size.w);
        }
        if self.edges.intersects(ResizeEdge::TOP) {
            location.y = self.initial_rect.loc.y + (self.initial_rect.size.h - self.last_window_size.h);
        }
        let rect = Rectangle::new(location, self.last_window_size);
        win::set_resizing(&self.window, true);
        win::set_size(&self.window, Some(self.last_window_size), Some(rect));
        win::send_configure(&self.window, false);
        if self.window.x11_surface().is_some() {
            data.map_window(&self.window, location, false);
            data.schedule_repaint_all();
        }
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
        if handle.current_pressed().contains(&grab_button(&self.start_data)) {
            handle.button(data, event);
            return;
        }
        let notify = self.start_data.focus.is_some();
        self.ended = true;
        end_grab(self, data, handle, event, notify);
        self.finish(data);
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

    fn unset(&mut self, data: &mut Skarn) {
        data.interactive = None;
        data.grab_cursor = None;
        data.refresh_cursor_status();
        // Another grab took the pointer before the button came up (one of Skarn's dialogs
        // appeared): the resize ends where it is.
        if !std::mem::replace(&mut self.ended, true) {
            debug!("resize grab taken over");
            self.finish(data);
        }
    }
}

/// Where the frame of a transient window, `frame_size` large, goes over the frame of its parent,
/// `parent_frame`: centre on centre, then moved into `work_area` (the work area of the parent's
/// output) as far as it has to. A frame larger than the work area is pinned to the area's
/// top-left corner, where its titlebar can be reached. Global logical coordinates.
pub fn centre_over(
    frame_size: Size<i32, Logical>,
    parent_frame: Rectangle<i32, Logical>,
    work_area: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    let axis = |parent: i32, parent_length: i32, length: i32, area: i32, area_length: i32| {
        // Rounded down on both sides of the parent's centre, whichever frame is larger.
        let centred = parent + (parent_length - length).div_euclid(2);
        centred.min(area + area_length - length).max(area)
    };
    Point::from((
        axis(
            parent_frame.loc.x,
            parent_frame.size.w,
            frame_size.w,
            work_area.loc.x,
            work_area.size.w,
        ),
        axis(
            parent_frame.loc.y,
            parent_frame.size.h,
            frame_size.h,
            work_area.loc.y,
            work_area.size.h,
        ),
    ))
}

/// The rectangle a window's popups are kept in, from the window's outputs as
/// `(output geometry, work area, a window is fullscreen there)`: the union of their work areas,
/// taking the whole output where a fullscreen window hides the panels. `None` for a window on
/// no output. Global logical coordinates.
fn popup_constraint(
    outputs: impl IntoIterator<Item = (Rectangle<i32, Logical>, Rectangle<i32, Logical>, bool)>,
) -> Option<Rectangle<i32, Logical>> {
    outputs
        .into_iter()
        .map(|(geometry, work_area, fullscreen)| if fullscreen { geometry } else { work_area })
        .reduce(|union, area| union.merge(area))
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

    /// The output `window` is placed on: its workspace's (01 §3.6), else the one under the
    /// pointer, else the first one.
    fn window_placement_output(&self, window: &Window) -> Option<Output> {
        self.window_workspace_output(window).or_else(|| self.placement_output())
    }

    /// Centres `window` (its frame included) on `area` (or the work area of the output it is
    /// placed on when `area` is `None`). A window of a hidden workspace is centred where it is
    /// parked ([`Skarn::map_window`]).
    fn centre_window(&mut self, window: &Window, area: Option<Rectangle<i32, Logical>>) {
        let area = area
            .or_else(|| {
                self.window_placement_output(window)
                    .and_then(|output| self.work_area(&output))
            })
            .unwrap_or_else(|| Rectangle::from_size((800, 600).into()));
        let (frame_size, offset) = self.frame_size_and_offset(window);
        let frame = Point::from((
            area.loc.x + (area.size.w - frame_size.w).max(0) / 2,
            area.loc.y + (area.size.h - frame_size.h).max(0) / 2,
        ));
        self.map_window(window, frame + offset, false);
        self.configure_x11_from_space(window);
    }

    /// The frame size of `window` and where its client area lies in the frame.
    pub(crate) fn frame_size_and_offset(&self, window: &Window) -> (Size<i32, Logical>, Point<i32, Logical>) {
        match self.frame_layout(window) {
            Some(layout) => (layout.size, layout.client.loc),
            None => (window.geometry().size, Point::default()),
        }
    }

    /// Centres `window` (its frame included) over `parent`, a transient parent on screen, inside
    /// the work area of the output the parent's middle is on ([`centre_over`]). `false` when the
    /// parent is not in the space (minimized) and the window was left where it is.
    fn centre_over_parent(&mut self, window: &Window, parent: &Window) -> bool {
        // A fullscreen parent, and one that draws its own frame and has no border, have no frame:
        // the client area is all there is.
        let Some(parent_frame) = self
            .window_frame(parent)
            .map(|(frame, _)| frame)
            .or_else(|| self.space.element_geometry(parent))
        else {
            return false;
        };
        let middle = parent_frame.loc + parent_frame.size.downscale(2).to_point();
        let output = self
            .space
            .output_under(middle.to_f64())
            .next()
            .cloned()
            .or_else(|| self.space.outputs_for_element(parent).into_iter().next())
            .or_else(|| self.placement_output());
        let Some(area) = output.and_then(|output| self.work_area(&output)) else {
            return false;
        };
        let (frame_size, offset) = self.frame_size_and_offset(window);
        let frame = centre_over(frame_size, parent_frame, area);
        self.map_window(window, frame + offset, false);
        self.configure_x11_from_space(window);
        debug!(?parent_frame, frame = ?Rectangle::new(frame, frame_size), "transient window centred over its parent");
        true
    }

    /// The frame layout of `window` for its current state (see
    /// [`crate::decor::frame_layout_for`]).
    pub fn frame_layout(&self, window: &Window) -> Option<FrameLayout> {
        crate::decor::frame_layout_for(self.decorations.config(), window)
    }

    /// Places a newly mapped window: centred over its transient parent when that is on screen (a
    /// dialog over the window it belongs to), else centred on the output under the pointer.
    pub fn place_new_window(&mut self, window: &Window) {
        if let Some((parent, _)) = win::transient_parent(window) {
            if self.centre_over_parent(window, &parent) {
                return;
            }
        }
        self.centre_window(window, None);
    }

    /// Puts `window` at `location` (its geometry's top-left corner), as `Space::map_element` does,
    /// which also puts it on top of the stack. Its transient children are raised after it, so it
    /// never covers them (see the [module docs](self)). `activate` makes it the active window, or
    /// the modal dialog that has the keyboard in its stead ([`Skarn::modal_target`]).
    ///
    /// A window that is parked (its workspace hidden, or minimized) stays out of the space: the
    /// place becomes where it is parked (01 §3.7), so a client that moves itself while hidden does
    /// not appear.
    pub fn map_window(&mut self, window: &Window, location: Point<i32, Logical>, activate: bool) {
        if self.park_moved_window(window, location) {
            return;
        }
        self.space.map_element(window.clone(), location, false);
        self.raise_transients(window);
        self.on_window_changed(window, WindowChange::GEOMETRY);
        if activate {
            let target = self.modal_target(window);
            self.activate_only(&target);
            self.raise_special_over(window);
        }
    }

    /// The window the keyboard focus goes to when `window` is focused: its topmost modal
    /// transient child that is on screen (with a buffer, not minimized), and so on down, or
    /// `window` itself ([`win::modal_focus`]). A dialog that has not mapped yet takes the focus
    /// when it maps.
    pub fn modal_target(&self, window: &Window) -> Window {
        self.modal_dialog(window).unwrap_or_else(|| window.clone())
    }

    /// The modal dialog on screen that has the keyboard in place of `window`, if it has one
    /// ([`win::modal_dialog`]): `window` then gets no keys and opens no menu that grabs them.
    pub fn modal_dialog(&self, window: &Window) -> Option<Window> {
        let mapped: Vec<Window> = self
            .space
            .elements()
            .filter(|element| !element.geometry().size.is_empty())
            .cloned()
            .collect();
        win::modal_dialog(&mapped, window, win::transient_parent)
    }

    /// Marks `window` the active window (drawn with the active titlebar, `activated` for its
    /// client) and every other window of the space inactive, as `Space::raise_element` does when
    /// it activates. Every window whose activation this changed is reported (`STATE`).
    pub fn activate_only(&mut self, window: &Window) {
        let changed: Vec<Window> = self
            .space
            .elements()
            .filter(|element| element.set_activated(*element == window))
            .cloned()
            .collect();
        for element in &changed {
            self.on_window_changed(element, WindowChange::STATE);
        }
    }

    /// Raises the transient descendants of `window` (its dialogs, their dialogs, …) in their
    /// stacking order, which leaves them above it.
    fn raise_transients(&mut self, window: &Window) {
        let stack: Vec<Window> = self.space.elements().cloned().collect();
        for child in win::transient_descendants(&stack, window, win::transient_parent_window) {
            self.space.raise_element(&child, false);
        }
    }

    /// Raises the family of `window` (see [`win::family_raise_order`]) without moving the
    /// keyboard focus, when the window is mapped and lies under its transient parent.
    fn restack_under_parent(&mut self, window: &Window) {
        let stack: Vec<Window> = self.space.elements().cloned().collect();
        let position = |window: &Window| stack.iter().position(|other| other == window);
        let under_parent = win::transient_parent_window(window)
            .and_then(|parent| Some(position(&parent)? > position(window)?))
            .unwrap_or(false);
        if !under_parent || window.geometry().size.is_empty() {
            return;
        }
        for member in win::family_raise_order(&stack, window, win::transient_parent_window) {
            self.space.raise_element(&member, false);
        }
        self.schedule_repaint_all();
    }

    /// Forgets the compositor-side state of a window that is going away.
    pub fn clear_window_state(&mut self, window: &Window) {
        with_decoration(window, |deco| {
            deco.hover = None;
            deco.pressed = None;
        });
        if self.decoration_hover.as_ref().map(|(hovered, _)| hovered == window).unwrap_or(false) {
            self.decoration_hover = None;
            self.decoration_cursor = None;
            self.refresh_cursor_status();
        }
        if self.last_titlebar_click.as_ref().map(|(clicked, _)| clicked == window).unwrap_or(false) {
            self.last_titlebar_click = None;
        }
        for output in self.space.outputs() {
            if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                if fullscreen.get().as_ref() == Some(window) {
                    fullscreen.clear();
                }
            }
        }
    }

    /// Grab data for a move or resize a client asked for.
    ///
    /// A client sends the request while the button that started the drag is still held, so
    /// the pointer already carries the implicit grab from that press: its start data is what
    /// the move has to continue from. The focus is cleared because the compositor owns the
    /// pointer for the rest of the drag.
    pub fn pointer_grab_start_data(&self) -> Option<PointerGrabStartData<Skarn>> {
        let pointer = self.seat.get_pointer()?;
        let start_data = pointer.grab_start_data().unwrap_or(PointerGrabStartData {
            focus: None,
            button: BTN_LEFT,
            location: pointer.current_location(),
        });
        Some(PointerGrabStartData {
            focus: None,
            ..start_data
        })
    }

    /// The client size and location a maximized `window` gets: its output minus the titlebar.
    fn maximized_geometry(&self, window: &Window, wl_output: Option<&wl_output::WlOutput>) -> Option<(Output, Rectangle<i32, Logical>)> {
        let (output, mut geometry) = self.output_geometry_for_window(window, wl_output)?;
        // Everything a panel has not claimed for itself (`zwlr_layer_shell_v1` exclusive
        // zones), so a maximized window does not cover the bar.
        if let Some(area) = self.work_area(&output) {
            geometry = area;
        }
        if !wants_decorations(window) {
            // The client decorates itself: it gets the whole output.
            return Some((output, geometry));
        }
        let config = self.decorations.config();
        let layout = FrameLayout::new(config, client_size_for_frame(config, geometry.size, true), true, true);
        Some((output, Rectangle::new(geometry.loc + layout.client.loc, layout.client.size)))
    }

    /// Re-sends the maximized size of `window` (after the titlebar height or the work area
    /// changed). Not to a fullscreen window, which may be maximized as well (it was when it went
    /// fullscreen, and will be when it leaves): it has its whole output until then, and is
    /// fitted to the work area when it leaves ([`Skarn::unfullscreen_window`]). Fitted with the
    /// others, a game stood above the bar from the moment the bar came back.
    pub fn remaximize(&mut self, window: &Window) {
        if self.is_fullscreen_in_model(window) {
            return;
        }
        if let Some((_, geometry)) = self.maximized_geometry(window, None) {
            win::set_size(window, Some(geometry.size), Some(geometry));
            self.map_window(window, geometry.loc, false);
            win::send_configure(window, false);
        }
    }

    /// Maximizes `window` if it is not, restores it if it is.
    pub fn toggle_maximize(&mut self, window: &Window) {
        if win::is_maximized(window) {
            self.unmaximize_window(window);
        } else {
            self.maximize_window(window);
        }
    }

    /// Makes `window` fullscreen on its output if it is not, restores it if it is.
    pub fn toggle_fullscreen(&mut self, window: &Window) {
        if win::is_fullscreen(window) {
            self.unfullscreen_window(window);
        } else {
            self.fullscreen_window_request(window, None);
        }
    }

    /// Maximizes `window` (the same path for a client request, the titlebar button and the
    /// key binding).
    pub fn maximize_window(&mut self, window: &Window) {
        if win::is_override_redirect(window) {
            return;
        }
        // Fullscreen comes first: the window is maximized once it leaves fullscreen, and keeps
        // its output until then (games ask for both, in either order).
        if self.is_fullscreen_in_model(window) {
            if !win::is_maximized_pending(window) {
                win::mark_maximized(window, true);
                win::send_configure(window, false);
                self.on_window_changed(window, WindowChange::STATE);
            }
            return;
        }
        // A reactive bar goes flush before the geometry is worked out, so the window is
        // configured once, to the area above the flush bar.
        if let Some((output, _)) = self.output_geometry_for_window(window, None) {
            self.panel_react_will_maximize(&output);
        }
        if let Some((_, geometry)) = self.maximized_geometry(window, None) {
            let from = self.anim_frame_of(window);
            self.save_geometry(window);
            // A snapped window is maximized from its snap; its geometry before that is kept.
            if with_window_state(window, |state| state.snapped.take()).is_some() {
                win::set_tiled(window, [false; 4]);
            }
            win::set_maximized(window, true, Some(geometry));
            self.map_window(window, geometry.loc, true);
            win::send_configure(window, false);
            self.anim_frame_changed(window, from, geometry);
            self.on_window_changed(window, WindowChange::STATE);
            self.schedule_repaint_all();
        }
    }

    /// Restores a maximized `window` to the geometry it had before (also one whose maximize the
    /// client has not acknowledged yet).
    pub fn unmaximize_window(&mut self, window: &Window) {
        if !win::is_maximized(window) && !win::is_maximized_pending(window) {
            return;
        }
        // Fullscreen comes first: the window keeps its output, and what it returns to from
        // fullscreen is the geometry it had before it was maximized, which stays saved.
        if self.is_fullscreen_in_model(window) {
            win::mark_maximized(window, false);
            win::send_configure(window, false);
            self.on_window_changed(window, WindowChange::STATE);
            return;
        }
        let from = self.anim_frame_of(window);
        let saved = self.take_saved_geometry(window);
        let geometry = saved.or_else(|| self.space.element_bbox(window));
        win::set_maximized(window, false, geometry);
        if let Some(rect) = saved {
            self.map_window(window, rect.loc, true);
        }
        win::send_configure(window, false);
        if let Some(rect) = saved {
            self.anim_frame_changed(window, from, rect);
        }
        self.on_window_changed(window, WindowChange::STATE);
        self.schedule_repaint_all();
    }

    /// Snaps `window` to `zone` of `output` (else the output it is on): maximized for
    /// [`SnapZone::Maximize`](crate::snap::SnapZone), else sized and placed to that part of the
    /// output's work area, told it is tiled there. What it was before is kept, so
    /// [`Skarn::unsnap_window`] (or dragging it away) restores it.
    pub fn snap_window(&mut self, window: &Window, zone: crate::snap::SnapZone, output: Option<Output>) {
        use crate::snap::SnapZone;
        if win::is_override_redirect(window) {
            return;
        }
        if win::is_fullscreen(window) {
            self.unfullscreen_window(window);
        }
        let Some((output, _)) = self.output_geometry_of(window, output) else {
            return;
        };
        let Some(area) = self.work_area(&output) else {
            return;
        };
        if zone == SnapZone::Maximize {
            // On that output: the window goes there first, so it is maximized there.
            if !self.space.outputs_for_element(window).contains(&output) {
                let at = area.loc + Point::from((area.size.w / 4, area.size.h / 4));
                self.save_geometry(window);
                self.map_window(window, at, false);
            }
            self.maximize_window(window);
            return;
        }
        let from = self.anim_frame_of(window);
        if win::is_maximized(window) {
            // From maximized to a half: the geometry before the maximize stays the one to restore.
            win::set_maximized(window, false, None);
        }
        self.save_geometry(window);
        let client = self.snapped_client(window, zone, area);
        with_window_state(window, |state| state.snapped = Some(zone));
        win::set_tiled(window, zone.tiled());
        win::set_size(window, Some(client.size), Some(client));
        self.map_window(window, client.loc, true);
        win::send_configure(window, false);
        self.anim_frame_changed(window, from, client);
        debug!(zone = zone.as_str(), output = output.name(), ?client, "window snapped");
        self.on_window_changed(window, WindowChange::STATE);
        self.schedule_repaint_all();
    }

    /// The client area of `window` snapped to `zone` of the work area `area`: the zone, less the
    /// frame Skarn draws.
    fn snapped_client(
        &self,
        window: &Window,
        zone: crate::snap::SnapZone,
        area: Rectangle<i32, Logical>,
    ) -> Rectangle<i32, Logical> {
        let frame = zone.rect(area);
        if !wants_decorations(window) {
            return frame;
        }
        let config = self.decorations.config();
        let layout = FrameLayout::new(config, client_size_for_frame(config, frame.size, false), false, true);
        Rectangle::new(frame.loc + layout.client.loc, layout.client.size)
    }

    /// Fits `window`, snapped to `zone`, to that part of `output`'s work area as it is now (the
    /// bar came or went, the output's mode or scale changed). What it returns to is untouched.
    /// Not a fullscreen window, which has its whole output until it leaves fullscreen.
    pub(crate) fn resnap(&mut self, window: &Window, zone: crate::snap::SnapZone, output: &Output) {
        if self.is_fullscreen_in_model(window) || zone == crate::snap::SnapZone::Maximize {
            return;
        }
        let Some(area) = self.work_area(output) else {
            return;
        };
        let client = self.snapped_client(window, zone, area);
        if self.space.element_location(window) == Some(client.loc) && window.geometry().size == client.size {
            return;
        }
        win::set_size(window, Some(client.size), Some(client));
        self.map_window(window, client.loc, false);
        win::send_configure(window, false);
    }

    /// Restores a maximized or snapped `window` to the geometry it had before; nothing for a
    /// window that is neither.
    pub fn unsnap_window(&mut self, window: &Window) {
        if win::is_maximized(window) || win::is_maximized_pending(window) {
            self.unmaximize_window(window);
            return;
        }
        if with_window_state(window, |state| state.snapped.take()).is_none() {
            return;
        }
        let from = self.anim_frame_of(window);
        let saved = self.take_saved_geometry(window);
        win::set_tiled(window, [false; 4]);
        if let Some(rect) = saved {
            win::set_size(window, Some(rect.size), Some(rect));
            self.map_window(window, rect.loc, true);
        }
        win::send_configure(window, false);
        if let Some(rect) = saved {
            self.anim_frame_changed(window, from, rect);
        }
        self.on_window_changed(window, WindowChange::STATE);
        self.schedule_repaint_all();
    }

    /// Makes `window` fullscreen on `wl_output` (or the output it is on).
    pub fn fullscreen_window_request(
        &mut self,
        window: &Window,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        let output = wl_output.as_ref().and_then(Output::from_resource);
        self.fullscreen_window_on(window, output, wl_output);
    }

    /// Makes `window` fullscreen on `output` (or the output it is on): the IPC names an output
    /// the client may not have bound, which `fullscreen_window_request` cannot take. `wl_output`
    /// is the client's own choice, told back to it when it has not bound `output`.
    pub fn fullscreen_window_on(
        &mut self,
        window: &Window,
        output: Option<Output>,
        wl_output: Option<wl_output::WlOutput>,
    ) {
        if win::is_override_redirect(window) {
            return;
        }
        let Some((output, geometry)) = self.output_geometry_of(window, output) else {
            return;
        };
        // It covers the output however the focus was, before anything below looks at it.
        win::stamp_cover(window);
        // Fullscreen is per workspace (01 W11): another fullscreen window of the same workspace
        // gives way.
        if let Some(previous) = self.workspaces.set.set_fullscreen(window, true) {
            self.unfullscreen_window(&previous);
        }
        // Tell the client which of its outputs it covers.
        let client_output = win::client_output(window, &output, &self.display_handle).or(wl_output);
        let from = self.anim_frame_of(window);
        self.save_geometry(window);
        win::set_fullscreen(window, true, Some(geometry), client_output);
        self.map_window(window, geometry.loc, true);
        self.anim_frame_changed(window, from, geometry);
        // The output shows it alone while its workspace is what the output shows on top.
        self.refresh_covering(&output.name());
        win::send_configure(window, false);
        debug!(output = output.name(), "window went fullscreen");
        self.on_window_changed(window, WindowChange::STATE);
        self.schedule_repaint_all();
    }

    /// Takes `window` out of fullscreen.
    pub fn unfullscreen_window(&mut self, window: &Window) {
        if !win::is_fullscreen(window) {
            return;
        }
        self.workspaces.set.set_fullscreen(window, false);
        let from = self.anim_frame_of(window);
        // A window that is maximized as well (it was before, or asked to be meanwhile) fills the
        // work area as that is now, and keeps the geometry it returns to from maximized.
        let saved = if win::is_maximized_pending(window) {
            self.maximized_geometry(window, None).map(|(_, geometry)| geometry)
        } else {
            self.take_saved_geometry(window)
        };
        win::set_fullscreen(window, false, saved, None);
        if let Some(rect) = saved {
            self.map_window(window, rect.loc, true);
            self.anim_frame_changed(window, from, rect);
        }
        for output in self.space.outputs().cloned().collect::<Vec<_>>() {
            if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                if fullscreen.get().as_ref() == Some(window) {
                    fullscreen.clear();
                    // The swapchain buffers are stale after direct scanout; force a full redraw.
                    self.backend.reset_buffers(&output);
                }
            }
        }
        win::send_configure(window, false);
        self.on_window_changed(window, WindowChange::STATE);
        self.schedule_repaint_all();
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
        let pointer = self.pointer.clone();
        let (modal, time) = (self.ui.is_modal(), self.clock.now().as_millis());
        end_grab_for_hidden_window(self, &pointer, modal, SERIAL_COUNTER.next_serial(), time);
        let had_focus = self
            .keyboard_focus()
            .map(|focus| focus.same_window(window))
            .unwrap_or(false);
        if win::is_fullscreen(window) {
            self.unfullscreen_window(window);
        }
        // Its workspace keeps its place, relative to the workspace's output (01 W12), and
        // with it the geometry it returns to from maximized.
        let origin = self.window_workspace_origin(window).unwrap_or_default();
        self.workspaces.set.minimize(window, location - origin);
        shift_saved_geometry(window, Point::default() - origin);
        win::set_suspended(window, true);
        win::send_configure(window, false);
        // It flies to its button on the panel while it is gone from the layout.
        self.anim_window_minimizing(window);
        self.space.unmap_elem(window);
        with_decoration(window, |deco| {
            deco.hover = None;
            deco.pressed = None;
        });
        self.minimized.push(MinimizedWindow {
            window: window.clone(),
            location,
            refullscreen: false,
        });
        debug!("window minimized");
        self.on_window_changed(window, WindowChange::STATE);
        if had_focus {
            self.refocus_topmost(SERIAL_COUNTER.next_serial());
        }
        self.schedule_repaint_all();
    }

    /// Restores a minimized `window` where it was on its workspace's output and focuses it. A
    /// window of a hidden workspace shows that workspace on the focused output first (01 §3.12),
    /// which maps it with the rest of the workspace.
    pub fn restore_window(&mut self, window: &Window) {
        let Some(index) = self.minimized.iter().position(|minimized| &minimized.window == window) else {
            return;
        };
        let minimized = self.minimized.remove(index);
        if !window.alive() {
            return;
        }
        win::set_suspended(window, false);
        let member = self.workspaces.set.workspace_of(window);
        match self.workspaces.set.unminimize(window) {
            Some(offset) => {
                let output = member.and_then(|id| self.workspace_output(id));
                let area = output.as_ref().and_then(|output| self.space.output_geometry(output));
                let work_area = output.as_ref().and_then(|output| self.work_area(output));
                match (area, work_area) {
                    (Some(area), Some(work_area)) => self.map_parked(window, area.loc, work_area, offset),
                    // An output being set up: where it was.
                    _ => {
                        let origin = self.window_workspace_origin(window).unwrap_or_default();
                        shift_saved_geometry(window, origin);
                        self.map_window(window, origin + offset, false);
                    }
                }
            }
            // Its workspace is hidden: showing it maps the window.
            None if member.is_some() => self.show_workspace_of(window),
            None => self.map_window(window, minimized.location, false),
        }
        if !self.space.elements().any(|shown| shown == window) {
            // Nowhere to show it (no output): it waits, parked, for its workspace to be shown.
            self.on_window_changed(window, WindowChange::STATE);
            return;
        }
        self.fixup_window_positions();
        // The titlebar height may have changed while the window was hidden.
        if win::is_maximized(window) {
            self.remaximize(window);
        }
        self.configure_x11_from_space(window);
        self.on_window_changed(window, WindowChange::STATE);
        if minimized.refullscreen {
            // Minimized for a window that took the focus: back as it was.
            self.fullscreen_window_on(window, None, None);
        }
        self.anim_window_restored(window);
        self.focus_window(window, SERIAL_COUNTER.next_serial());
        debug!("window restored");
    }

    /// Whether `window` is currently minimized.
    pub fn is_minimized(&self, window: &Window) -> bool {
        self.minimized.iter().any(|minimized| minimized.window == *window)
    }

    /// Restores the most recently minimized window of the workspaces the focused output shows,
    /// else the most recently minimized one anywhere, whose workspace is then shown (01 W19).
    pub fn restore_last_minimized(&mut self) {
        let shown = self.focused_output_workspaces();
        let window = self
            .minimized
            .iter()
            .rev()
            .map(|minimized| &minimized.window)
            .find(|window| {
                self.workspaces
                    .set
                    .workspace_of(window)
                    .is_some_and(|id| shown.contains(&id))
            })
            .or_else(|| self.minimized.last().map(|minimized| &minimized.window))
            .cloned();
        if let Some(window) = window {
            self.activate_window(&window, crate::workspace::ActivationSource::Bind);
        }
    }

    /// Focuses the least recently used window of the workspaces the focused output shows (01
    /// W19): a minimized one first (restoring it), else the bottom of their windows. Focusing
    /// raises it, so repeated calls cycle through all of them. Without workspaces (no output), the
    /// whole space.
    pub fn cycle_window(&mut self) {
        let shown = self.focused_output_workspaces();
        let on_shown = |state: &Skarn, window: &Window| {
            shown.is_empty()
                || state
                    .workspaces
                    .set
                    .workspace_of(window)
                    .is_some_and(|id| shown.contains(&id))
        };
        if let Some(window) = self
            .minimized
            .iter()
            .map(|minimized| &minimized.window)
            .find(|window| on_shown(self, window))
            .cloned()
        {
            self.restore_window(&window);
            return;
        }
        let Some(window) = self
            .space
            .elements()
            .find(|window| !win::is_override_redirect(window) && on_shown(self, window))
            .cloned()
        else {
            return;
        };
        self.focus_window(&window, SERIAL_COUNTER.next_serial());
    }

    /// Takes the geometry `window` returns to from maximized or fullscreen, in global
    /// coordinates: a parked window keeps it relative to its workspace's output
    /// ([`shift_saved_geometry`]).
    fn take_saved_geometry(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        let mut saved = with_window_state(window, |state| state.saved_geometry.take())?;
        if self.is_parked(window) {
            saved.loc += self.window_workspace_origin(window).unwrap_or_default();
        }
        Some(saved)
    }

    /// Fits a fullscreen `window` to the output it is on now (its workspace was shown on another
    /// output, or moved there), as `fullscreen_window_request` sized it. The outputs' fullscreen
    /// caches are the workspaces' to set.
    pub(crate) fn refit_fullscreen(&mut self, window: &Window) {
        let Some((output, geometry)) = self.output_geometry_for_window(window, None) else {
            return;
        };
        let client_output = win::client_output(window, &output, &self.display_handle);
        win::set_fullscreen(window, true, Some(geometry), client_output);
        self.map_window(window, geometry.loc, false);
        win::send_configure(window, false);
    }

    /// Fits the fullscreen windows on screen to their outputs as those are now. An output's
    /// size changes with its mode, its scale and its turn, and a fullscreen window left as it
    /// was covered a part of the output, or more than there is of it (2560 x 1440 of a 4K
    /// output whose scale went from 1.5 to 1). Those of hidden workspaces are fitted when they
    /// are shown.
    pub(crate) fn refit_fullscreen_all(&mut self) {
        let set = &self.workspaces.set;
        let shown: Vec<(Window, String)> = self
            .space
            .elements()
            .filter_map(|window| {
                let id = set.workspace_of(window)?;
                let fullscreen = set.get(id)?.fullscreen.as_ref() == Some(window);
                let output = set.shown_on(id)?;
                fullscreen.then(|| (window.clone(), output.to_owned()))
            })
            .collect();
        for (window, name) in shown {
            let Some(output) = self.output_named(&name) else {
                continue;
            };
            let Some(geometry) = self.space.output_geometry(&output) else {
                continue;
            };
            let fits = self.space.element_location(&window) == Some(geometry.loc)
                && window.geometry().size == geometry.size;
            if fits {
                continue;
            }
            let client_output = win::client_output(&window, &output, &self.display_handle);
            win::set_fullscreen(&window, true, Some(geometry), client_output);
            self.map_window(&window, geometry.loc, false);
            win::send_configure(&window, false);
            debug!(output = name, ?geometry, "a fullscreen window follows its output");
        }
    }

    /// Starts an interactive move of `window` from a titlebar drag or `xdg_toplevel.move`.
    /// A maximized window is restored under the pointer once the drag really starts
    /// ([`Skarn::restore_for_drag`]).
    pub fn begin_move(&mut self, window: &Window, start_data: PointerGrabStartData<Skarn>, serial: Serial) {
        self.begin_move_inner(window, start_data, serial, true)
    }

    /// [`Skarn::begin_move`] for a pointer bind (`Super` + left drag, [`crate::pointer_binds`]):
    /// the grab holds `button`, pressed at `location`, and ends when it comes up. The press never
    /// reached the client, so neither does the release (the grab has no focus, as a titlebar
    /// drag's has not), and the drag threshold applies as it does to a titlebar.
    pub fn begin_bind_move(&mut self, window: &Window, button: u32, location: Point<f64, Logical>, serial: Serial) {
        let start_data = PointerGrabStartData {
            focus: None,
            button,
            location,
        };
        self.begin_move(window, start_data, serial);
    }

    /// [`Skarn::begin_move`] for a move a client asked for: it decided the drag started, so
    /// there is no threshold to wait for, and a request it repeats during the drag must not
    /// restart the grab (which would keep resetting the anchor and never move the window).
    pub fn begin_client_move(&mut self, window: &Window, start_data: PointerGrabStartData<Skarn>, serial: Serial) {
        if matches!(&self.interactive, Some(Interactive::Move(moving)) if moving == window) {
            return;
        }
        self.begin_move_inner(window, start_data, serial, false)
    }

    fn begin_move_inner(
        &mut self,
        window: &Window,
        start_data: PointerGrabStartData<Skarn>,
        serial: Serial,
        threshold: bool,
    ) {
        if win::is_override_redirect(window) {
            return;
        }
        // The pointer belongs to Skarn's dialogs while one is up, and to the lock screen while
        // the session is locked.
        if self.ui.is_modal() || self.is_locked() {
            return;
        }
        let pointer = self.pointer.clone();
        let Some(initial_window_location) = self.space.element_location(window) else {
            debug!("move request for a window that is not mapped");
            return;
        };
        // A maximized or snapped window is restored as the drag starts.
        let maximized = win::is_maximized(window) || snapped_zone(window).is_some();
        debug!(
            anchor = ?start_data.location,
            window_at = ?initial_window_location,
            maximized,
            "move grab started"
        );
        let grab = MoveSurfaceGrab::new(start_data, window.clone(), initial_window_location, maximized, threshold);
        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.interactive = Some(Interactive::Move(window.clone()));
    }

    /// Unmaximizes `window` for a titlebar drag that started at `pointer`: the restored
    /// frame is centred horizontally under the pointer with the titlebar still under it.
    /// Returns the geometry location the drag continues from.
    fn restore_for_drag(&mut self, window: &Window, pointer: Point<f64, Logical>) -> Point<i32, Logical> {
        let (saved, snapped) = with_window_state(window, |state| (state.saved_geometry.take(), state.snapped.take()));
        if snapped.is_some() {
            win::set_tiled(window, [false; 4]);
            win::set_size(window, saved.map(|rect| rect.size), saved);
        }
        win::set_maximized(window, false, saved);
        win::send_configure(window, true);
        let location = pointer.to_i32_round::<i32>();
        let width = saved.map(|rect| rect.size.w).unwrap_or(window.geometry().size.w);
        let titlebar = self.decorations.config().titlebar_height;
        Point::from((location.x - width / 2, location.y + titlebar / 2))
    }

    /// Starts an interactive resize of `window` from `edges`.
    pub fn begin_resize(&mut self, window: &Window, start_data: PointerGrabStartData<Skarn>, edges: ResizeEdge, serial: Serial) {
        // A client repeating its request during the drag must not restart the grab.
        if matches!(&self.interactive, Some(Interactive::Resize(resizing)) if resizing == window) {
            return;
        }
        let pointer = self.pointer.clone();
        let Some(location) = self.space.element_location(window) else {
            return;
        };
        if win::is_maximized(window) || win::is_fullscreen(window) || win::is_override_redirect(window) {
            return;
        }
        // The pointer belongs to Skarn's dialogs while one is up, and to the lock screen while
        // the session is locked.
        if self.ui.is_modal() || self.is_locked() {
            return;
        }
        // Resized by hand, a snapped window is no longer in its zone: it keeps this size.
        if with_window_state(window, |state| {
            state.saved_geometry = None;
            state.snapped.take()
        })
        .is_some()
        {
            win::set_tiled(window, [false; 4]);
        }
        let initial_rect = Rectangle::new(location, window.geometry().size);
        if let Some(grab) = ResizeSurfaceGrab::start(start_data, window.clone(), edges, initial_rect) {
            pointer.set_grab(self, grab, serial, Focus::Clear);
            self.interactive = Some(Interactive::Resize(window.clone()));
            // The edges' arrow for as long as the resize runs, whatever is under the pointer.
            self.grab_cursor = Some(crate::input::resize_cursor(edges));
            self.refresh_cursor_status();
        }
    }

    /// [`Skarn::begin_resize`] from `edges` for a pointer bind (`Super` + right drag,
    /// [`crate::pointer_binds`]): the grab holds `button`, pressed at `location`, and ends when it
    /// comes up, which the client is not sent, as it was not sent the press.
    pub fn begin_bind_resize(
        &mut self,
        window: &Window,
        button: u32,
        location: Point<f64, Logical>,
        edges: ResizeEdge,
        serial: Serial,
    ) {
        let start_data = PointerGrabStartData {
            focus: None,
            button,
            location,
        };
        self.begin_resize(window, start_data, edges, serial);
    }

    /// Copies the window's title into its decoration state. A title that changed is also a
    /// [`Skarn::on_window_changed`] (`TITLE`), which its callers report.
    pub fn refresh_window_title(&mut self, window: &Window) {
        let title = win::title(window);
        with_decoration(window, |deco| deco.title = title);
    }

    /// Re-places every window that is no longer on any output (after outputs changed), and
    /// brings back those an output that changed left with next to nothing on it.
    ///
    /// A window whose corner is off every output is centred. One whose corner is still on an
    /// output that became smaller (another mode, a larger scale, a turn) may show a sliver of
    /// itself in that output's far corner: when less than [`REACHABLE`] of its frame is left in
    /// the work area, the frame is moved inside it. Outputs that did not change keep their
    /// windows where the user put them, half off the screen or not.
    pub fn fixup_window_positions(&mut self) {
        let outputs: Vec<(Output, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.clone(), self.space.output_geometry(output)?)))
            .collect();
        let changed: Vec<Output> = outputs
            .iter()
            .filter(|(output, geometry)| {
                let last = output.user_data().get_or_insert(LastGeometry::default);
                // The first look is no change: nothing was placed on it before.
                last.0.replace(Some(*geometry)).is_some_and(|before| before != *geometry)
            })
            .map(|(output, _)| output.clone())
            .collect();
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in windows {
            let Some(location) = self.space.element_location(&window) else {
                continue;
            };
            let origin = window.geometry().loc + location;
            let Some((output, _)) = outputs.iter().find(|(_, geometry)| geometry.contains(origin)) else {
                self.centre_window(&window, None);
                continue;
            };
            let placed_by_state = win::is_override_redirect(&window)
                || self.is_fullscreen_in_model(&window)
                || win::is_maximized_pending(&window)
                || snapped_zone(&window).is_some();
            if placed_by_state || !changed.contains(output) {
                continue;
            }
            let Some(area) = self.work_area(output) else {
                continue;
            };
            let (size, client) = self.frame_size_and_offset(&window);
            let frame = Rectangle::new(location - client, size);
            let seen = frame.intersection(area).map_or((0, 0), |seen| (seen.size.w, seen.size.h));
            if seen.0 >= REACHABLE.0.min(size.w) && seen.1 >= REACHABLE.1.min(size.h) {
                continue;
            }
            // Wholly inside where it fits, else from the area's start, where its titlebar is.
            let fit = |position: i32, length: i32, start: i32, room: i32| {
                if length >= room { start } else { position.clamp(start, start + room - length) }
            };
            let corner = Point::from((
                fit(frame.loc.x, size.w, area.loc.x, area.size.w),
                fit(frame.loc.y, size.h, area.loc.y, area.size.h),
            ));
            debug!(?frame, ?area, "a window left off a changed output is brought back");
            self.map_window(&window, corner + client, false);
            self.configure_x11_from_space(&window);
        }
    }

    pub fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
            return;
        };
        let Some(window) = self.window_for_surface(&root) else {
            // A popup of a layer surface (a launcher's menu): it is constrained to the
            // output the surface is on, relative to where that surface sits.
            self.unconstrain_layer_popup(popup, &root);
            return;
        };
        // A window's menus are drawn under the top layer, so they are kept in the work areas of
        // the window's outputs: a context menu near a bottom bar flips or slides above it. On an
        // output with a fullscreen window there is no top layer to avoid, and the whole output
        // is used.
        let areas = self
            .space
            .outputs_for_element(&window)
            .into_iter()
            .filter_map(|output| {
                let geometry = self.space.output_geometry(&output)?;
                let work_area = self.work_area(&output).unwrap_or(geometry);
                Some((geometry, work_area, fullscreen_window(&output).is_some()))
            });
        let Some(constraint) = popup_constraint(areas) else {
            return;
        };
        let Some(window_geometry) = self.space.element_geometry(&window) else {
            return;
        };

        // The positioner works relative to the parent's geometry.
        let mut target = constraint;
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= window_geometry.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// Keeps a layer surface's popup inside its output.
    fn unconstrain_layer_popup(&self, popup: &PopupSurface, root: &WlSurface) {
        let Some((output, layer)) = self.layer_for_surface(root) else {
            return;
        };
        let Some(output_geometry) = self.space.output_geometry(&output) else {
            return;
        };
        let Some(layer_geometry) = smithay::desktop::layer_map_for_output(&output).layer_geometry(&layer) else {
            return;
        };
        // The positioner works relative to the parent surface, and the layer map's geometry
        // is output-local, so the target is the output rectangle with both offsets removed.
        let mut target = Rectangle::from_size(output_geometry.size);
        target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        target.loc -= layer_geometry.loc;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    fn output_geometry_for_window(&self, window: &Window, wl_output: Option<&wl_output::WlOutput>) -> Option<(Output, Rectangle<i32, Logical>)> {
        self.output_geometry_of(window, wl_output.and_then(Output::from_resource))
    }

    /// `output` (else the output `window` is on, else where it is placed) and its area.
    fn output_geometry_of(&self, window: &Window, output: Option<Output>) -> Option<(Output, Rectangle<i32, Logical>)> {
        let output = output
            .or_else(|| self.space.outputs_for_element(window).first().cloned())
            .or_else(|| self.window_placement_output(window))?;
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

}

/// Placing and stacking a window on request: the IPC's window actions (02 §9.3), which name a
/// window wherever it is (on screen, on a hidden workspace, minimized).
impl Skarn {
    /// Where `window`'s client area is (its geometry's top-left corner, global) or, parked on a
    /// hidden workspace or minimized, where it returns to: its workspace output's origin plus its
    /// parked offset, else the place it was minimized at. What the IPC reports as its geometry.
    pub(crate) fn window_location(&self, window: &Window) -> Option<Point<i32, Logical>> {
        if let Some(location) = self.space.element_location(window) {
            return Some(location);
        }
        if let Some(offset) = self.workspaces.set.member(window).and_then(|member| member.parked) {
            return Some(self.window_workspace_origin(window).unwrap_or_default() + offset);
        }
        self.minimized
            .iter()
            .find(|minimized| minimized.window == *window)
            .map(|minimized| minimized.location)
    }

    /// The work area of the output `window` is placed on (its workspace's): what `resize-window`'s
    /// percentages and `centre-window` measure against.
    pub(crate) fn window_work_area(&self, window: &Window) -> Option<Rectangle<i32, Logical>> {
        self.window_placement_output(window).and_then(|output| self.work_area(&output))
    }

    /// Centres `window`'s frame in the work area of its output (`centre-window`) at the size it
    /// has or, maximized, the size it returns to ([`Skarn::place_window`], which unmaximizes it).
    pub fn centre_window_on_request(&mut self, window: &Window) {
        let saved = win::is_maximized(window)
            .then(|| with_window_state(window, |state| state.saved_geometry.map(|saved| saved.size)))
            .flatten();
        let size = saved.unwrap_or_else(|| window.geometry().size);
        let location = self.centred_location(window, size);
        self.place_window(window, location, None);
    }

    /// Where `window`'s client area goes for its frame to be centred in the work area of its
    /// output once its client area is `size` (the placement of [`Skarn::centre_window`], for a
    /// size the client has not drawn yet).
    fn centred_location(&self, window: &Window, size: Size<i32, Logical>) -> Option<Point<i32, Logical>> {
        let area = self.window_work_area(window)?;
        let (frame, offset) = self.frame_size_and_offset(window);
        let current = window.geometry().size;
        let (width, height) = (frame.w - current.w + size.w, frame.h - current.h + size.h);
        let corner = Point::from((
            area.loc.x + (area.size.w - width).max(0) / 2,
            area.loc.y + (area.size.h - height).max(0) / 2,
        ));
        Some(corner + offset)
    }

    /// Puts `window`'s client area at `location` and asks for client size `size` (each kept when
    /// `None`) in one configure: `move-window`, `resize-window`, `set-window-geometry` and
    /// `centre-window`. A maximized window leaves that state where it is, with the size it had
    /// before unless `size` says otherwise. A parked window (a hidden workspace, minimized) gets
    /// the place it returns to ([`Skarn::map_window`]) and stays hidden. Like every placement,
    /// moving a window on screen puts it on top of the stack (`Space::map_element`). The caller
    /// refuses fullscreen windows and clamps `size` to the client's limits.
    pub fn place_window(
        &mut self,
        window: &Window,
        location: Option<Point<i32, Logical>>,
        size: Option<Size<i32, Logical>>,
    ) {
        let Some(current) = self.window_location(window) else {
            return;
        };
        let maximized = win::is_maximized(window);
        let mut size = size;
        if maximized {
            let saved = self.take_saved_geometry(window);
            size = size.or(saved.map(|saved| saved.size));
            win::set_maximized(window, false, None);
        }
        let location = location.unwrap_or(current);
        if let Some(size) = size {
            win::set_size(window, Some(size), Some(Rectangle::new(location, size)));
        }
        if self.is_minimized(window) && !self.is_parked(window) {
            // No workspace keeps its place (there was no output): the place it returns to is its
            // own, and mapping it would show it.
            if let Some(minimized) = self.minimized.iter_mut().find(|minimized| minimized.window == *window) {
                minimized.location = location;
            }
        } else {
            self.map_window(window, location, false);
            self.configure_x11_from_space(window);
        }
        if !self.space.elements().any(|shown| shown == window) {
            // `map_window` reports only what it mapped; where a hidden window returns to changed.
            self.on_window_changed(window, WindowChange::GEOMETRY);
        }
        win::send_configure(window, false);
        if maximized {
            self.on_window_changed(window, WindowChange::STATE);
        }
        self.schedule_repaint_all();
    }

    /// Puts `window` on top of the stack with its transient family, as focusing it would, but
    /// leaves the keyboard focus and the active window alone (`raise-window`); a special
    /// workspace shown over its output stays on top. `false` when it is not on screen.
    pub fn raise_window(&mut self, window: &Window) -> bool {
        if !self.space.elements().any(|shown| shown == window) {
            return false;
        }
        let stack: Vec<Window> = self.space.elements().cloned().collect();
        let family = win::family_raise_order(&stack, window, win::transient_parent_window);
        for member in &family {
            self.space.raise_element(member, false);
        }
        self.raise_special_over(window);
        for member in &family {
            self.raise_x11_window(member);
        }
        self.schedule_repaint_all();
        true
    }

    /// Puts `window` and its transient family at the bottom of the stack of the outputs it is on
    /// (`lower-window`). Smithay's space cannot lower, so every other window on those outputs is
    /// raised in its current order instead, which keeps their order (special workspaces above
    /// regular ones, dialogs above their parents). `false` when it is not on screen.
    pub fn lower_window(&mut self, window: &Window) -> bool {
        if !self.space.elements().any(|shown| shown == window) {
            return false;
        }
        let family = self.window_family(window);
        let outputs = self.space.outputs_for_element(window);
        let others: Vec<Window> = self
            .space
            .elements()
            .filter(|other| !family.contains(other) && *other != window)
            .filter(|other| {
                outputs.is_empty()
                    || self
                        .space
                        .outputs_for_element(other)
                        .iter()
                        .any(|output| outputs.contains(output))
            })
            .cloned()
            .collect();
        for other in &others {
            self.space.raise_element(other, false);
        }
        for other in &others {
            self.raise_x11_window(other);
        }
        self.schedule_repaint_all();
        true
    }
}

impl XdgShellHandler for Skarn {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // The initial configure is sent on the first commit (see `handle_commit`). The
        // decoration mode is only settled if the client asks (see `apply_decoration_mode`).
        surface.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        let window = Window::new_wayland_window(surface.clone());
        // A toplevel of a portal dialog client belongs to the window the application named: it
        // goes on that window's output and workspace, and over it once it has a size (see
        // `handle_commit`).
        let transient = self.dialog_transient(surface.wl_surface());
        let parent_output = transient
            .as_ref()
            .and_then(|transient| self.space.outputs_for_element(&transient.parent).into_iter().next());
        if let Some(transient) = transient {
            debug!(
                parent = win::app_id(&transient.parent),
                modal = transient.modal,
                kind = ?transient.kind,
                "new toplevel of a portal dialog client"
            );
            win::set_transient(&window, Some(transient));
        }
        // Its workspace (01 §3.6): on a hidden one it is parked, and placed relative to that
        // workspace's output.
        self.assign_workspace(&window);
        let area = parent_output
            .or_else(|| self.window_placement_output(&window))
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
        let root = surface.get_parent_surface().map(|parent| smithay::wayland::compositor::get_parent(&parent).unwrap_or(parent));
        let parent_window = root.and_then(|root| self.window_for_surface(&root));
        let popup_surface = surface.wl_surface().clone();
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            warn!("failed to track popup: {err}");
        }
        if let Some(parent) = parent_window {
            self.anim_popup_opened(&popup_surface, &parent);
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
        // A layer surface's popup whose parent is still to come: the grab is made when it comes
        // (`WlrLayerShellHandler::new_popup`), with every check below.
        if surface.get_parent_surface().is_none() {
            debug!(?serial, "popup grab waits for the popup's parent");
            with_states(surface.wl_surface(), |states| {
                states.data_map.insert_if_missing(|| EarlyPopupGrab(RefCell::new(None)));
                if let Some(early) = states.data_map.get::<EarlyPopupGrab>() {
                    *early.0.borrow_mut() = Some((seat, serial));
                }
            });
            return;
        }
        // No menu opens over one of Skarn's dialogs: its grab would take the seat from it.
        if self.ui.is_modal() {
            debug!("popup grab refused: a dialog of Skarn's is up");
            surface.send_popup_done();
            return;
        }
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            debug!("popup grab refused: the seat is gone");
            return;
        };
        // Nor while the session is locked: only the lock surface may have the keyboard.
        if self.is_locked() {
            debug!("popup grab refused: the session is locked");
            surface.send_popup_done();
            return;
        }
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root_surface) = find_popup_root_surface(&kind) else {
            debug!("popup grab refused: the popup's parent is gone");
            return;
        };
        let root = if let Some(window) = self.window_for_surface(&root_surface) {
            // Nor over a modal dialog of its window: a click on the window still reaches it, but
            // its menu's grab would take the keyboard from the dialog, and hand it to the window
            // when it ends, never to the dialog.
            if let Some(dialog) = self.modal_dialog(&window) {
                debug!(
                    dialog = win::title(&dialog),
                    "no menu for a window under a modal dialog"
                );
                surface.send_popup_done();
                return;
            }
            KeyboardFocusTarget::from(window)
        } else if let Some((_, layer)) = self.layer_for_surface(&root_surface) {
            // A bar's menu (Quickshell's `grabFocus`). It takes the keyboard whatever the bar's
            // `keyboard_interactivity`: xdg-shell gives the keyboard to the topmost grabbing
            // popup, and a bar that never takes the keyboard still needs Esc in its menu. When
            // the grab ends, Smithay gives the keyboard to the bar, and `refresh_focus` takes it
            // back to what had it before if the bar may not have it.
            self.remember_focus_before_layer();
            KeyboardFocusTarget::Layer(layer)
        } else {
            debug!("popup grab refused: its root is neither a window nor a layer surface");
            return;
        };
        let mut grab = match self.popups.grab_popup(root, kind, &seat, serial) {
            Ok(grab) => grab,
            Err(err) => {
                debug!(?err, "popup grab refused");
                return;
            }
        };
        if let Some(keyboard) = seat.get_keyboard() {
            // (An input method's grab is no menu's: the menu takes the keyboard from it, and
            // the input method has it back when the menu is gone, [`crate::ime`].)
            if self.keyboard_held()
                && !(keyboard.has_grab(serial) || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                debug!(?serial, "popup grab refused: another grab has the keyboard");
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
                debug!(?serial, "popup grab refused: another grab has the pointer");
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        debug!(?serial, "popup grab started");
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            return;
        };
        // (A click's serial, or a finger's that then goes on as the pointer: [`crate::touch`].)
        let Some(start_data) = check_grab(&seat, surface.wl_surface(), serial)
            .or_else(|| self.touch_grab_start(surface.wl_surface(), serial))
        else {
            return;
        };
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        self.begin_client_move(&window, start_data, serial);
    }

    /// A client's header bar asks for the window menu (a right click on it): Skarn's
    /// ([`crate::panel::window_menu`]), at the pointer, which made the click.
    fn show_window_menu(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: Serial,
        _location: Point<i32, Logical>,
    ) {
        let Some(seat) = Seat::<Skarn>::from_resource(&seat) else {
            return;
        };
        if check_grab(&seat, surface.wl_surface(), serial).is_none() {
            return;
        }
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        let at = self.pointer.current_location();
        if !self.panel_window_menu(&window, at) {
            debug!("no window menu without the panel");
        }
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
        let Some(start_data) = check_grab(&seat, surface.wl_surface(), serial)
            .or_else(|| self.touch_grab_start(surface.wl_surface(), serial))
        else {
            return;
        };
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        self.begin_resize(&window, start_data, edges.into(), serial);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if surface
            .with_pending_state(|state| state.capabilities.contains(xdg_toplevel::WmCapabilities::Maximize))
        {
            if let Some(window) = self.window_for_surface(surface.wl_surface()) {
                self.maximize_window(&window);
            }
        }
        // The protocol requires a configure in reply, whether or not the request was honoured.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.unmaximize_window(&window);
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, wl_output: Option<wl_output::WlOutput>) {
        if surface
            .with_pending_state(|state| state.capabilities.contains(xdg_toplevel::WmCapabilities::Fullscreen))
        {
            if let Some(window) = self.window_for_surface(surface.wl_surface()) {
                self.fullscreen_window_request(&window, wl_output);
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            self.unfullscreen_window(&window);
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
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
            self.on_window_changed(&window, WindowChange::TITLE);
            self.schedule_repaint_for_surface(surface.wl_surface());
        }
    }

    /// `xdg_toplevel.set_parent`, or `set_parent_of` of an xdg-foreign import ([`crate::foreign`]):
    /// the toplevel becomes a transient child of that window, or stops being one. A toplevel of a
    /// portal dialog client keeps the parent the portal gave it. A child that is already on
    /// screen and under its new parent comes up with the parent's family; one that has not mapped
    /// yet is placed over the parent and raised when it maps.
    fn parent_changed(&mut self, surface: ToplevelSurface) {
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        let transient = win::transient(&window);
        if matches!(
            transient,
            Some(win::Transient {
                kind: win::TransientKind::PortalDialog(_),
                ..
            })
        ) {
            return;
        }
        // A parent whose toplevel is gone (Smithay keeps its surface as the parent) is none.
        let parent = surface
            .parent()
            .and_then(|parent| self.window_for_surface(&parent))
            .filter(|parent| *parent != window);
        if transient.map(|transient| transient.parent) == parent {
            return;
        }
        debug!(parent = parent.as_ref().map(win::app_id), "toplevel parent changed");
        let transient = parent.map(|parent| win::Transient {
            parent,
            modal: false,
            kind: win::TransientKind::Toplevel,
        });
        win::set_transient(&window, transient);
        self.restack_under_parent(&window);
        self.on_window_changed(&window, WindowChange::PARENT);
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            with_decoration(&window, |deco| deco.icon_dirty = true);
            self.refresh_window_icon(&window);
            self.on_window_changed(&window, WindowChange::APP_ID);
            self.schedule_repaint_for_surface(surface.wl_surface());
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // Looked up before the window leaves `minimized`, so a minimized one is found too.
        let window = self.window_for_surface(surface.wl_surface());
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
        if let Some(window) = window {
            // Before anything of it is taken away: what it shows fades out where it was.
            self.anim_window_closing(&window);
            let had_focus = self
                .keyboard_focus()
                .map(|focus| focus.surface().as_ref() == Some(surface.wl_surface()))
                .unwrap_or(false);
            for output in self.space.outputs() {
                if let Some(fullscreen) = output.user_data().get::<FullscreenSurface>() {
                    if fullscreen.get().as_ref() == Some(&window) {
                        fullscreen.clear();
                    }
                }
            }
            self.space.unmap_elem(&window);
            self.on_window_closed(&window);
            if had_focus {
                self.refocus_topmost(SERIAL_COUNTER.next_serial());
            }
        }
        self.schedule_repaint_all();
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        // The client need not commit anything else for its window to look different: captures
        // of its windows are looked at again.
        if let Some(client) = surface.wl_surface().client() {
            self.capture.client_committed(&client.id());
        }
        self.schedule_repaint_all();
    }
}
crate::dispatch::delegate_xdg_shell!(Skarn);

/// Skarn honours what a client asks for: a client that wants to draw its own decorations
/// keeps them (no second titlebar on a GTK header bar), and everything else is decorated by
/// the compositor. A client that never creates a decoration object self-decorates, which is
/// what the protocol says happens when the two do not negotiate.
impl XdgDecorationHandler for Skarn {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.apply_decoration_mode(toplevel, None);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        self.apply_decoration_mode(toplevel, Some(mode));
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        // No preference: the compositor decides.
        self.apply_decoration_mode(toplevel, None);
    }
}

impl Skarn {
    /// Answers a decoration request and records what was agreed.
    fn apply_decoration_mode(&mut self, toplevel: ToplevelSurface, requested: Option<DecorationMode>) {
        let (mode, decorations) = win::decoration_reply(requested);
        let changed = win::decorations(&toplevel) != decorations;
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        win::set_decorations(&toplevel, decorations);
        // `send_configure` (not `send_pending_configure`): the mode may equal the pending one,
        // which would send nothing, but the protocol demands a reply to every request.
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
        if changed {
            debug!(?mode, "decoration mode agreed");
            // The frame appears or disappears without the window itself changing: nothing
            // would be damaged, so redraw the outputs showing it.
            self.reset_buffers_for_surface(toplevel.wl_surface());
            self.schedule_repaint_all();
        }
    }
}
crate::dispatch::delegate_xdg_decoration!(Skarn);

/// Shell work to do on every `wl_surface.commit`: initial configures, first placement and
/// focus of new windows, and finishing interactive resizes.
pub fn handle_commit(state: &mut Skarn, surface: &WlSurface) {
    if crate::lock::handle_commit(state, surface) {
        return;
    }
    if crate::layer::handle_commit(state, surface) {
        return;
    }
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
                // It has said what it is and has no size yet: the rules say how it opens, and
                // its first configure carries what they said ([`crate::placement`]).
                if take_unopened(&window) {
                    state.open_by_rule(&window);
                }
                toplevel.send_configure();
                return;
            }
        }

        // A window is considered mapped once it has a non-empty geometry (a buffer). A window
        // minimized before its first buffer stays hidden until it is restored. One on a hidden
        // workspace is placed where it is parked, and focused only when its workspace is shown.
        let drawn =
            !window.geometry().size.is_empty() && !state.minimized.iter().any(|minimized| minimized.window == window);
        let shown = drawn && state.space.elements().any(|element| *element == window);
        let (place, focus) = with_window_state(&window, |ws| {
            let place = drawn && ws.awaiting_placement;
            let focus = shown && ws.awaiting_focus;
            if place {
                ws.awaiting_placement = false;
            }
            if focus {
                ws.awaiting_focus = false;
            }
            (place, focus)
        });
        if place {
            state.refresh_window_title(&window);
            if !state.place_by_rule(&window) {
                state.place_new_window(&window);
            }
            state.on_window_opened(&window);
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

/// Reports a commit that resized a window (`GEOMETRY`), and moves a window whose top or left
/// edge is being resized so the opposite edge stays put.
fn finish_resize(state: &mut Skarn, window: &Window, surface: &WlSurface) {
    let Some(mut location) = state.space.element_location(window) else {
        return;
    };
    let geometry = window.geometry();
    if with_window_state(window, |ws| std::mem::replace(&mut ws.committed_size, geometry.size) != geometry.size) {
        state.on_window_changed(window, WindowChange::GEOMETRY);
    }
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
        state.map_window(window, location, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The work area of a 1920 x 1080 output with a 30 px panel at the top.
    fn area() -> Rectangle<i32, Logical> {
        rect(0, 30, 1920, 1050)
    }

    /// Where a dialog frame of `frame` goes over the parent frame `parent` in [`area`].
    fn over(frame: (i32, i32), parent: Rectangle<i32, Logical>) -> (i32, i32) {
        let location = centre_over(frame.into(), parent, area());
        (location.x, location.y)
    }

    #[test]
    fn a_dialog_is_centred_over_its_parent() {
        assert_eq!(over((400, 300), rect(100, 100, 800, 600)), (300, 250));
        // Centre on centre, whichever is larger: a dialog larger than its parent overhangs it
        // on both sides.
        assert_eq!(over((600, 400), rect(500, 300, 300, 200)), (350, 200));
        // An odd difference rounds down on both sides of the centre.
        assert_eq!(over((400, 300), rect(100, 100, 801, 601)), (300, 250));
        assert_eq!(over((401, 301), rect(100, 100, 800, 600)), (299, 249));
    }

    #[test]
    fn a_dialog_stays_inside_the_work_area() {
        // A parent partly off the right and bottom edges.
        assert_eq!(over((400, 300), rect(1700, 900, 400, 300)), (1520, 780));
        // A parent partly off the left edge and under the panel.
        assert_eq!(over((400, 300), rect(-300, -200, 400, 300)), (0, 30));
        // A dialog as large as the work area fills it.
        assert_eq!(over((1920, 1050), rect(200, 200, 400, 300)), (0, 30));
    }

    #[test]
    fn a_dialog_larger_than_the_work_area_is_pinned_to_its_top_left() {
        assert_eq!(over((2000, 1200), rect(100, 100, 800, 600)), (0, 30));
        // Only along the axis where it does not fit.
        assert_eq!(over((2000, 500), rect(100, 100, 800, 600)), (0, 150));
        assert_eq!(over((500, 1200), rect(100, 100, 800, 600)), (250, 30));
    }

    #[test]
    fn a_dialog_goes_over_a_fullscreen_parent_and_onto_its_output() {
        // A fullscreen parent has no frame: its client area is the whole output, here a second
        // one right of the first.
        let second = rect(1920, 0, 2560, 1440);
        assert_eq!(centre_over((800, 600).into(), second, second), Point::from((2800, 420)));
        // A parent that spans two outputs keeps its dialog on the one its middle is on.
        let parent = rect(1700, 500, 800, 400);
        assert_eq!(centre_over((400, 300).into(), parent, second), Point::from((1920, 550)));
    }

    #[test]
    fn popups_are_kept_in_the_work_areas_of_their_windows_outputs() {
        // A 40 px bar at the bottom of a 1920 x 1080 output: a menu is kept above it.
        let first = rect(0, 0, 1920, 1080);
        let first_area = rect(0, 0, 1920, 1040);
        assert_eq!(popup_constraint([(first, first_area, false)]), Some(first_area));
        // Across two outputs, the union of their work areas.
        let second = rect(1920, 0, 2560, 1440);
        let second_area = rect(1920, 30, 2560, 1410);
        assert_eq!(
            popup_constraint([(first, first_area, false), (second, second_area, false)]),
            Some(rect(0, 0, 4480, 1440))
        );
        // A fullscreen window's output shows no panels: the whole output.
        assert_eq!(popup_constraint([(first, first_area, true)]), Some(first));
        assert_eq!(
            popup_constraint([(first, first_area, true), (second, second_area, false)]),
            Some(rect(0, 0, 4480, 1440))
        );
        // A window on no output has nothing to be kept in.
        assert_eq!(popup_constraint([]), None);
    }
}
