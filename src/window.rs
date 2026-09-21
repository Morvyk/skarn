//! Helpers that work on a [`Window`] whatever kind of client owns it: an xdg-shell toplevel
//! or an X11 window through XWayland.
//!
//! Everything above this module (the shell, the input handling, the decorations) deals in
//! [`Window`]s and never asks which protocol a window came from; this module is the one place
//! that knows. That is what makes an X11 window behave exactly like a Wayland one: the same
//! titlebar, the same key bindings, the same maximize and fullscreen paths.
//!
//! # Decorations
//!
//! `xdg-decoration` says that a client which does not negotiate a mode keeps drawing its own
//! decorations ("If compositor and client do not negotiate the use of a server-side decoration
//! using this protocol, clients continue to self-decorate as they see fit"), so a toplevel is
//! only given a Skarn titlebar once its client has asked for `server_side` (or created a
//! decoration object without stating a preference, in which case the compositor picks). GTK
//! and Electron windows, which never create the object, keep their own header bars instead of
//! being given a second titlebar on top. X11 windows follow `_MOTIF_WM_HINTS`: a window that
//! asks for no decorations is left alone, everything else is decorated.

use std::cell::Cell;

use smithay::{
    desktop::{Window, WindowSurface},
    output::Output,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};
use tracing::warn;

/// What a toplevel's client asked for through `zxdg_toplevel_decoration_v1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Decorations {
    /// The client never created a decoration object: it draws its own (the protocol's
    /// default), so Skarn adds nothing.
    #[default]
    ClientOnly,
    /// The client asked for (or accepted) server-side decorations.
    Server,
    /// The client explicitly asked to decorate itself.
    Client,
}

impl Decorations {
    /// Whether Skarn draws a titlebar and border for this window.
    pub fn server_side(&self) -> bool {
        matches!(self, Decorations::Server)
    }
}

/// The negotiated decoration mode, stored in the toplevel surface's data map.
type DecorationsCell = Cell<Decorations>;

fn with_decorations<T>(surface: &WlSurface, f: impl FnOnce(&DecorationsCell) -> T) -> T {
    with_states(surface, |states| {
        states.data_map.insert_if_missing(DecorationsCell::default);
        let cell = states
            .data_map
            .get::<DecorationsCell>()
            .expect("decoration state was inserted above");
        f(cell)
    })
}

/// Records what a toplevel's client negotiated (see [`Decorations`]).
pub fn set_decorations(toplevel: &ToplevelSurface, decorations: Decorations) {
    with_decorations(toplevel.wl_surface(), |cell| cell.set(decorations));
}

/// What a toplevel's client negotiated.
pub fn decorations(toplevel: &ToplevelSurface) -> Decorations {
    with_decorations(toplevel.wl_surface(), Cell::get)
}

/// Whether Skarn draws its titlebar and border for `window`.
///
/// Fullscreen windows never have one; X11 windows follow their Motif hints and
/// override-redirect windows (menus, tooltips, drag icons) are never touched.
pub fn wants_decorations(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => decorations(toplevel).server_side(),
        WindowSurface::X11(surface) => !surface.is_override_redirect() && !surface.is_decorated(),
    }
}

/// Whether the window is an X11 override-redirect window: a menu, tooltip or drag icon that
/// positions itself and must never be moved, resized, decorated or focused by the compositor.
pub fn is_override_redirect(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(_) => false,
        WindowSurface::X11(surface) => surface.is_override_redirect(),
    }
}

/// The window's title, for the titlebar.
pub fn title(window: &Window) -> String {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|data| data.title.clone())
                .unwrap_or_default()
        }),
        WindowSurface::X11(surface) => surface.title(),
    }
}

/// The window's application id, for the icon lookup (the X11 class for X windows, which is
/// what their `.desktop` files are keyed by).
pub fn app_id(window: &Window) -> String {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|data| data.app_id.clone())
                .unwrap_or_default()
        }),
        WindowSurface::X11(surface) => {
            let class = surface.class();
            if class.is_empty() {
                surface.instance()
            } else {
                class
            }
        }
    }
}

/// Whether the window has the keyboard focus (drawn as the active titlebar).
pub fn is_activated(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Activated),
        WindowSurface::X11(surface) => surface.is_activated(),
    }
}

/// The rectangle an X11 window's client believes it has, in logical coordinates (Smithay
/// divides the X pixel geometry by the client's scale). `None` for a Wayland window.
///
/// This is what the X server was told, so a difference between it and the size the window's
/// buffer is drawn at means the application is laying itself out for a different rectangle
/// than the one the pointer is mapped onto.
pub fn x11_geometry(window: &Window) -> Option<Rectangle<i32, Logical>> {
    match window.underlying_surface() {
        WindowSurface::Wayland(_) => None,
        WindowSurface::X11(surface) => Some(surface.geometry()),
    }
}

/// The id of an X11 window: the window its application created and knows, which is what it
/// passes around (as a portal `parent_window`, for instance), not the frame Smithay reparents it
/// into. `None` for a Wayland window.
pub fn x11_window_id(window: &Window) -> Option<u32> {
    match window.underlying_surface() {
        WindowSurface::Wayland(_) => None,
        WindowSurface::X11(surface) => Some(surface.window_id()),
    }
}

/// The id of the window an X11 window belongs to (`WM_TRANSIENT_FOR`, which dialogs and most
/// menus set). `None` for a Wayland window and an X11 window without one.
pub fn x11_transient_for(window: &Window) -> Option<u32> {
    match window.underlying_surface() {
        WindowSurface::Wayland(_) => None,
        WindowSurface::X11(surface) => surface.is_transient_for(),
    }
}

/// Whether the window is maximized.
pub fn is_maximized(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized),
        WindowSurface::X11(surface) => surface.is_maximized(),
    }
}

/// Whether the window is fullscreen.
pub fn is_fullscreen(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Fullscreen),
        WindowSurface::X11(surface) => surface.is_fullscreen(),
    }
}

/// Asks the window to close (the close button and the `close-window` binding).
pub fn send_close(window: &Window) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.send_close(),
        WindowSurface::X11(surface) => {
            if let Err(err) = surface.close() {
                warn!("cannot close the X11 window: {err}");
            }
        }
    }
}

/// The size limits the client asked for (`0` means unlimited).
pub fn size_limits(window: &Window) -> (Size<i32, Logical>, Size<i32, Logical>) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => with_states(toplevel.wl_surface(), |states| {
            let mut guard = states
                .cached_state
                .get::<smithay::wayland::shell::xdg::SurfaceCachedState>();
            let cached = guard.current();
            (cached.min_size, cached.max_size)
        }),
        WindowSurface::X11(surface) => (
            surface.min_size().unwrap_or_default(),
            surface.max_size().unwrap_or_default(),
        ),
    }
}

/// Whether the client pinned its size: the same non-zero minimum and maximum on both axes (a
/// dialog that is not resizable, a splash screen).
pub fn is_fixed_size(window: &Window) -> bool {
    let (min, max) = size_limits(window);
    max.w > 0 && max.h > 0 && min == max
}

/// Tells the client its new state and size. For Wayland this is a pending configure that the
/// caller flushes with [`send_configure`]; for X11 the window is configured right away, which
/// is why the caller passes the rectangle the window occupies in the space.
pub fn set_maximized(window: &Window, maximized: bool, geometry: Option<Rectangle<i32, Logical>>) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            if maximized {
                state.states.set(xdg_toplevel::State::Maximized);
            } else {
                state.states.unset(xdg_toplevel::State::Maximized);
            }
            state.size = geometry.map(|rect| rect.size);
        }),
        WindowSurface::X11(surface) => {
            if let Err(err) = surface.set_maximized(maximized) {
                warn!("cannot set the maximized state of the X11 window: {err}");
            }
            configure_x11(window, geometry);
        }
    }
}

/// See [`set_maximized`].
pub fn set_fullscreen(
    window: &Window,
    fullscreen: bool,
    geometry: Option<Rectangle<i32, Logical>>,
    output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            if fullscreen {
                state.states.set(xdg_toplevel::State::Fullscreen);
                state.fullscreen_output = output;
            } else {
                state.states.unset(xdg_toplevel::State::Fullscreen);
                state.fullscreen_output = None;
            }
            state.size = geometry.map(|rect| rect.size);
        }),
        WindowSurface::X11(surface) => {
            if let Err(err) = surface.set_fullscreen(fullscreen) {
                warn!("cannot set the fullscreen state of the X11 window: {err}");
            }
            configure_x11(window, geometry);
        }
    }
}

/// Marks the window suspended (minimized): Wayland clients stop drawing, X11 clients are told
/// they are iconified.
pub fn set_suspended(window: &Window, suspended: bool) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            if suspended {
                state.states.set(xdg_toplevel::State::Suspended);
                state.states.unset(xdg_toplevel::State::Activated);
            } else {
                state.states.unset(xdg_toplevel::State::Suspended);
            }
        }),
        WindowSurface::X11(surface) => {
            if let Err(err) = surface.set_suspended(suspended) {
                warn!("cannot suspend the X11 window: {err}");
            }
        }
    }
}

/// Asks the client for a new size (a Wayland configure, an X11 reconfigure).
pub fn set_size(window: &Window, size: Option<Size<i32, Logical>>, geometry: Option<Rectangle<i32, Logical>>) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| state.size = size),
        WindowSurface::X11(_) => configure_x11(window, geometry),
    }
}

/// Sets or unsets the resizing state (Wayland only; X11 has no such notion).
pub fn set_resizing(window: &Window, resizing: bool) {
    if let WindowSurface::Wayland(toplevel) = window.underlying_surface() {
        toplevel.with_pending_state(|state| {
            if resizing {
                state.states.set(xdg_toplevel::State::Resizing);
            } else {
                state.states.unset(xdg_toplevel::State::Resizing);
            }
        });
    }
}

/// Flushes a pending Wayland configure (a no-op for X11, which is configured immediately).
///
/// `force` sends one even when nothing changed, which the protocol requires as the answer to
/// some requests. A toplevel that has not had its initial configure yet is left alone: the
/// commit handler sends that one.
pub fn send_configure(window: &Window, force: bool) {
    if let WindowSurface::Wayland(toplevel) = window.underlying_surface() {
        if !toplevel.is_initial_configure_sent() {
            return;
        }
        if force {
            toplevel.send_configure();
        } else {
            toplevel.send_pending_configure();
        }
    }
}

/// Moves and resizes an X11 window (the X server needs absolute coordinates; Smithay converts
/// them to the client's pixel scale).
pub fn configure_x11(window: &Window, geometry: Option<Rectangle<i32, Logical>>) {
    let WindowSurface::X11(surface) = window.underlying_surface() else {
        return;
    };
    if surface.is_override_redirect() {
        return;
    }
    if let Err(err) = surface.configure(geometry) {
        warn!("cannot configure the X11 window: {err}");
    }
}

/// The `wl_output` of `output` for the client owning `window`, if the client has bound it.
pub fn client_output(
    window: &Window,
    output: &Output,
    display: &smithay::reexports::wayland_server::DisplayHandle,
) -> Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput> {
    use smithay::reexports::wayland_server::Resource;
    use smithay::wayland::seat::WaylandFocus;
    let surface = window.wl_surface()?;
    let client = display.get_client(surface.id()).ok()?;
    output.client_outputs(&client).next()
}

/// The decoration mode to answer a client's `zxdg_toplevel_decoration_v1` request with.
///
/// Skarn honours what the client asks for: a client that wants to draw its own decorations
/// keeps them, everything else is decorated by the compositor.
pub fn decoration_reply(requested: Option<DecorationMode>) -> (DecorationMode, Decorations) {
    match requested {
        Some(DecorationMode::ClientSide) => (DecorationMode::ClientSide, Decorations::Client),
        // No preference: the compositor decides, and Skarn decorates.
        _ => (DecorationMode::ServerSide, Decorations::Server),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoration_replies_follow_the_client() {
        assert_eq!(
            decoration_reply(Some(DecorationMode::ClientSide)),
            (DecorationMode::ClientSide, Decorations::Client)
        );
        assert_eq!(
            decoration_reply(Some(DecorationMode::ServerSide)),
            (DecorationMode::ServerSide, Decorations::Server)
        );
        assert_eq!(
            decoration_reply(None),
            (DecorationMode::ServerSide, Decorations::Server)
        );
    }

    #[test]
    fn only_server_side_draws_a_frame() {
        // A client that never negotiates keeps its own decorations (the protocol's default).
        assert!(!Decorations::ClientOnly.server_side());
        assert!(!Decorations::Client.server_side());
        assert!(Decorations::Server.server_side());
        assert_eq!(Decorations::default(), Decorations::ClientOnly);
    }
}
