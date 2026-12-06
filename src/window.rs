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
//!
//! # Transient windows
//!
//! A dialog belongs to the window it was opened for, its *transient parent* ([`Transient`], kept
//! in the dialog's user data). The file chooser's windows are children of the application window
//! that asked the portal for them ([`crate::portal::dialog`]); a toplevel whose client gave it a
//! parent (`xdg_toplevel.set_parent`, or `set_parent_of` of an xdg-foreign import) is a child of
//! that window. A child is placed centred over its parent when it maps, stays above it (also above
//! a fullscreen parent, which otherwise hides every other window) and comes up with it: focusing
//! any window of a family raises the whole family, each child above its parent
//! ([`family_raise_order`]). A *modal* child takes the keyboard focus whenever its parent would
//! get it ([`modal_focus`]); clicks on the parent still reach the parent, but open no menu that
//! grabs the keyboard, and a focus that lands on the parent anyway moves on to the child
//! ([`modal_dialog`]). X11's
//! `WM_TRANSIENT_FOR` is not followed: an X11 dialog is placed and stacked like any window, though
//! an X11 window can be the parent of a portal dialog.
//!
//! The ordering functions are generic over what they order, so they are tested without windows.

use std::{
    cell::{Cell, RefCell},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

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
    utils::{IsAlive, Logical, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};
use tracing::warn;

use crate::client::DialogId;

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
            .with_committed_state(|state| state.is_some_and(|state| state.states.contains(xdg_toplevel::State::Activated))),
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
        WindowSurface::X11(surface) => Some(surface.last_configure()),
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
            .with_committed_state(|state| state.is_some_and(|state| state.states.contains(xdg_toplevel::State::Maximized))),
        WindowSurface::X11(surface) => surface.is_maximized(),
    }
}

/// Whether the window is maximized as far as the shell has told it: the pending state, which is
/// the current one once the client acknowledged. The reactive bar follows this one, so it does not
/// wait for a client's commit.
pub fn is_maximized_pending(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            toplevel.with_pending_state(|state| state.states.contains(xdg_toplevel::State::Maximized))
        }
        WindowSurface::X11(surface) => surface.is_maximized(),
    }
}

/// Whether the window is fullscreen.
pub fn is_fullscreen(window: &Window) -> bool {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel
            .with_committed_state(|state| state.is_some_and(|state| state.states.contains(xdg_toplevel::State::Fullscreen))),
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

/// Tells the client it is maximized, or no longer, without another size: for a fullscreen
/// window, which is maximized (or not) once it leaves fullscreen and keeps its output until
/// then.
pub fn mark_maximized(window: &Window, maximized: bool) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            if maximized {
                state.states.set(xdg_toplevel::State::Maximized);
            } else {
                state.states.unset(xdg_toplevel::State::Maximized);
            }
        }),
        WindowSurface::X11(surface) => {
            if let Err(err) = surface.set_maximized(maximized) {
                warn!("cannot set the maximized state of the X11 window: {err}");
            }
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
            if let Err(err) = surface.set_hidden(suspended) {
                warn!("cannot suspend the X11 window: {err}");
            }
        }
    }
}

/// Tells a Wayland client which of its edges are against something (`xdg_toplevel`'s `tiled_*`
/// states, which square a client-side frame's corners there): left, right, top, bottom. X11 has no
/// such notion.
pub fn set_tiled(window: &Window, edges: [bool; 4]) {
    if let WindowSurface::Wayland(toplevel) = window.underlying_surface() {
        toplevel.with_pending_state(|state| {
            let states = [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ];
            for (state_flag, on) in states.into_iter().zip(edges) {
                if on {
                    state.states.set(state_flag);
                } else {
                    state.states.unset(state_flag);
                }
            }
        });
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

/*
 * Window facts
 */

/// What the compositor knows about a window that its client never said: whether it wants
/// attention, when it last became the active window, whether it keeps the session awake. Kept in
/// the window's user data, so it lives exactly as long as the window, and read by the IPC's
/// window objects (`urgent`, `focus_seq`, `last_focused_ms`, `idle_inhibiting`).
#[derive(Debug, Default)]
pub struct WindowFacts {
    urgent: Cell<bool>,
    focus_stamp: Cell<u64>,
    cover_stamp: Cell<u64>,
    last_focused: Cell<Option<Duration>>,
    inhibits_idle: Cell<bool>,
    x11_urgency_hint: Cell<bool>,
    no_screencast: Cell<bool>,
    on_top: Cell<bool>,
    pinned: Cell<bool>,
    shield_id: std::cell::OnceCell<smithay::backend::renderer::element::Id>,
}

impl WindowFacts {
    /// Sets the urgency; `true` when that changed it.
    pub fn set_urgent(&self, urgent: bool) -> bool {
        self.urgent.replace(urgent) != urgent
    }

    /// Whether the window wants attention.
    pub fn is_urgent(&self) -> bool {
        self.urgent.get()
    }

    /// Records that the window became the active window at `now` (clock time), under a fresh
    /// stamp of [`next_focus_stamp`], which it returns.
    pub fn stamp_focus(&self, now: Duration) -> u64 {
        let stamp = next_focus_stamp();
        self.focus_stamp.set(stamp);
        self.last_focused.set(Some(now));
        stamp
    }

    /// The stamp of the last time the window became the active window; 0 = never.
    pub fn focus_stamp(&self) -> u64 {
        self.focus_stamp.get()
    }

    /// Records that the window went fullscreen (under a fresh stamp of [`next_focus_stamp`], which
    /// it returns): a fullscreen window covers its output unless a window of the output took
    /// the focus after that ([`crate::covering`]).
    pub fn stamp_cover(&self) -> u64 {
        let stamp = next_focus_stamp();
        self.cover_stamp.set(stamp);
        stamp
    }

    /// The stamp of the last time the window went fullscreen; 0 = never.
    pub fn cover_stamp(&self) -> u64 {
        self.cover_stamp.get()
    }

    /// When the window last became the active window (clock time); `None` = never.
    pub fn last_focused(&self) -> Option<Duration> {
        self.last_focused.get()
    }

    /// Sets whether a visible idle inhibitor of the window's surfaces holds the session awake;
    /// `true` when that changed it.
    pub fn set_inhibits_idle(&self, inhibits: bool) -> bool {
        self.inhibits_idle.replace(inhibits) != inhibits
    }

    /// Whether the window holds the session awake.
    pub fn inhibits_idle(&self) -> bool {
        self.inhibits_idle.get()
    }

    /// Records the urgency flag of an X11 window's `WM_HINTS` as last read; `true` when that
    /// changed it.
    pub fn set_x11_urgency_hint(&self, urgent: bool) -> bool {
        self.x11_urgency_hint.replace(urgent) != urgent
    }
}

/// The focus counter: one sequence for every window and the whole session, so stamps order the
/// windows by how recently each was active (larger = more recent), and a stamp is never handed
/// out twice. Atomic only because a static must be `Sync`: every caller is on the main thread
/// (tests excepted, which run in parallel and still get distinct, increasing stamps).
static FOCUS_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The next focus stamp: larger than every stamp handed out before it, and never 0.
pub fn next_focus_stamp() -> u64 {
    FOCUS_COUNTER.fetch_add(1, Ordering::Relaxed) + 1
}

fn with_facts<T>(window: &Window, f: impl FnOnce(&WindowFacts) -> T) -> T {
    window.user_data().insert_if_missing(WindowFacts::default);
    f(window
        .user_data()
        .get::<WindowFacts>()
        .expect("the window facts were inserted above"))
}

/// Marks `window` as wanting attention, or not; `true` when that changed it. The caller reports
/// a change with `on_window_changed(window, WindowChange::URGENT)`, which the workspace's urgency
/// and the IPC follow. Sources: xdg-activation without a valid token, X11 `WM_HINTS` (WM.12), the
/// IPC's `set-window-urgent`; the window becoming active clears it.
pub fn set_urgent(window: &Window, urgent: bool) -> bool {
    with_facts(window, |facts| facts.set_urgent(urgent))
}

/// Whether `window` wants attention.
#[allow(dead_code)] // Read by the IPC (IPC.4) and the workspaces' urgency (WM.6, WM.12).
pub fn is_urgent(window: &Window) -> bool {
    with_facts(window, WindowFacts::is_urgent)
}

/// Marks `window` as not to be shown by screen captures, or lifts that; `true` when that changed
/// it. The caller reports a change with `on_window_changed(window, WindowChange::NO_SCREENCAST)`.
/// Sources: the IPC's `set-window-no-screencast` and the window menu. It lasts until it is
/// lifted or the window closes.
///
/// What it means is [`shielded`]'s: every screen capture (a screen cast, a recording, a
/// capture-protocol screenshot, another panel's window preview) has opaque black where the
/// window, its popups and its dialogs are, and the panel's own pictures of it (its hover preview,
/// its application's notifications) are black there too. The display shows everything as ever,
/// and so does Skarn's own screenshot tool, which is the user's own act on their own screen.
pub fn set_no_screencast(window: &Window, on: bool) -> bool {
    with_facts(window, |facts| facts.no_screencast.replace(on) != on)
}

/// Whether `window` itself is marked ([`set_no_screencast`]); [`shielded`] is what captures ask.
pub fn no_screencast(window: &Window) -> bool {
    with_facts(window, |facts| facts.no_screencast.get())
}

/// Marks `window` as kept above the windows that are not ([`crate::placement`]), or lifts that;
/// `true` when that changed it. [`Skarn::set_window_on_top`](crate::state::Skarn) is the one
/// caller: it reports the change and restacks.
pub fn set_on_top(window: &Window, on: bool) -> bool {
    with_facts(window, |facts| facts.on_top.replace(on) != on)
}

/// Whether `window` itself is marked ([`set_on_top`]); [`stays_on_top`] is what the stack asks.
pub fn is_on_top(window: &Window) -> bool {
    with_facts(window, |facts| facts.on_top.get())
}

/// Marks `window` as being on every workspace of its output ([`crate::placement`]), or lifts
/// that; `true` when that changed it.
pub fn set_pinned(window: &Window, on: bool) -> bool {
    with_facts(window, |facts| facts.pinned.replace(on) != on)
}

/// Whether `window` is on every workspace of its output ([`set_pinned`]).
pub fn is_pinned(window: &Window) -> bool {
    with_facts(window, |facts| facts.pinned.get())
}

/// How far up a chain of dialogs [`shielded`] looks: xdg-shell refuses a loop, and nothing real
/// nests deeper.
const SHIELD_DEPTH: usize = 32;

/// Whether screen captures must not show `window`: it is marked ([`set_no_screencast`]), or a
/// window it is a dialog of is, however far up. A dialog is its window's own content (a file
/// chooser shows the folder, a prompt the account), so the mark covers the whole family below
/// the marked window; a sibling window of the same application is its own window and is not.
pub fn shielded(window: &Window) -> bool {
    let mut current = window.clone();
    for _ in 0..SHIELD_DEPTH {
        if no_screencast(&current) {
            return true;
        }
        match transient_parent_window(&current) {
            Some(parent) if parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// The windows of `stack` that screen captures show black: the [`shielded`] ones, and the
/// override-redirect windows (menus, tooltips, drag icons) of the process of a shielded X11
/// window. A Wayland window's popups are its own and go with it; an X11 application draws its
/// menus as separate windows that say nothing but their process, which is all there is to go by
/// (as for `capture::scene::companions`).
pub fn shielded_windows(stack: &[Window]) -> Vec<Window> {
    let shielded: Vec<&Window> = stack.iter().filter(|window| self::shielded(window)).collect();
    if shielded.is_empty() {
        return Vec::new();
    }
    let pids: Vec<u32> = shielded
        .iter()
        .filter_map(|window| window.x11_surface().and_then(|surface| surface.pid()))
        .collect();
    stack
        .iter()
        .filter(|window| {
            shielded.contains(window)
                || window.x11_surface().is_some_and(|surface| {
                    surface.is_override_redirect() && surface.pid().is_some_and(|pid| pids.contains(&pid))
                })
        })
        .cloned()
        .collect()
}

/// The element id of the black rectangle captures draw in `window`'s place: one for the window's
/// life, so that a capture which keeps showing the rectangle where it was damages nothing.
pub fn shield_id(window: &Window) -> smithay::backend::renderer::element::Id {
    with_facts(window, |facts| {
        facts
            .shield_id
            .get_or_init(smithay::backend::renderer::element::Id::new)
            .clone()
    })
}

/// Records that `window` became the active window at `now` (clock time): it gets a fresh
/// [`focus_stamp`]. Called when the keyboard focus moves to it.
pub fn stamp_focus(window: &Window, now: Duration) -> u64 {
    with_facts(window, |facts| facts.stamp_focus(now))
}

/// Records that `window` went fullscreen ([`WindowFacts::stamp_cover`]).
pub fn stamp_cover(window: &Window) -> u64 {
    with_facts(window, WindowFacts::stamp_cover)
}

/// The stamp of the last time `window` went fullscreen; 0 = never.
pub fn cover_stamp(window: &Window) -> u64 {
    with_facts(window, WindowFacts::cover_stamp)
}

/// The focus stamp of `window`: 0 if it never was the active window, else larger the more
/// recently it became so (the IPC's `focus_seq`, most-recently-used ordering).
#[allow(dead_code)] // Read by the IPC (IPC.4).
pub fn focus_stamp(window: &Window) -> u64 {
    with_facts(window, WindowFacts::focus_stamp)
}

/// When `window` last became the active window, on the compositor's monotonic clock; `None` if
/// it never was (the IPC's `last_focused_ms`).
#[allow(dead_code)] // Read by the IPC (IPC.4).
pub fn last_focused(window: &Window) -> Option<Duration> {
    with_facts(window, WindowFacts::last_focused)
}

/// Sets whether `window` holds the session awake (a visible idle inhibitor on one of its
/// surfaces); `true` when that changed it. Maintained by `idle_refresh` ([`crate::idle`]).
pub fn set_inhibits_idle(window: &Window, inhibits: bool) -> bool {
    with_facts(window, |facts| facts.set_inhibits_idle(inhibits))
}

/// Whether `window` holds the session awake (the IPC's `idle_inhibiting`): one of its surfaces
/// has an idle inhibitor while it is shown on a lit output and the session is not locked.
pub fn inhibits_idle(window: &Window) -> bool {
    with_facts(window, WindowFacts::inhibits_idle)
}

/// Records the urgency flag of the X11 window `window`'s `WM_HINTS` as last read; `true` when
/// that changed it. Kept so that only a change of the flag changes the window's urgency, not
/// every `WM_HINTS` update ([`Skarn::x11_hints_changed`](crate::state::Skarn)).
pub fn set_x11_urgency_hint(window: &Window, urgent: bool) -> bool {
    with_facts(window, |facts| facts.set_x11_urgency_hint(urgent))
}

/*
 * Transient windows
 */

/// Why a window is a transient child of another (see the [module docs](self)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientKind {
    /// A toplevel of the dialog client the portal connected as this dialog: a child of the window
    /// the application named, until the portal ends the link or that window closes.
    PortalDialog(DialogId),
    /// The toplevel's own parent, which its client set (`xdg_toplevel.set_parent`) or an
    /// xdg-foreign import set for it. Never modal: xdg-shell has no such notion.
    Toplevel,
}

/// A window's transient parent, kept in the child's user data (see the [module docs](self)).
#[derive(Clone, Debug)]
pub struct Transient {
    /// The window this one belongs to.
    pub parent: Window,
    /// The keyboard focus goes to this window whenever it would go to the parent.
    pub modal: bool,
    /// Who made it a child.
    pub kind: TransientKind,
}

/// The transient marker, stored in a window's user data.
type TransientCell = RefCell<Option<Transient>>;

/// The transient marker of `window`, if it has one. Its parent may be gone by now: see
/// [`transient_parent`].
pub fn transient(window: &Window) -> Option<Transient> {
    window
        .user_data()
        .get::<TransientCell>()
        .and_then(|cell| cell.borrow().clone())
}

/// Makes `window` a transient child as `transient` says, or an ordinary window again (`None`).
pub fn set_transient(window: &Window, transient: Option<Transient>) {
    window.user_data().insert_if_missing(TransientCell::default);
    let cell = window
        .user_data()
        .get::<TransientCell>()
        .expect("the transient marker was inserted above");
    *cell.borrow_mut() = transient;
}

/// The window `window` is a transient child of, while that window lives, and whether the child is
/// modal.
pub fn transient_parent(window: &Window) -> Option<(Window, bool)> {
    transient(window)
        .filter(|transient| transient.parent.alive())
        .map(|transient| (transient.parent, transient.modal))
}

/// [`transient_parent`] without the modality: the parent a family is stacked by.
pub fn transient_parent_window(window: &Window) -> Option<Window> {
    transient_parent(window).map(|(parent, _)| parent)
}

/// The parent of `window` by `parent_of`, if it is one of `stack`: a parent that is not on screen
/// (minimized, say) does not hold its family together.
fn parent_in<W: PartialEq>(stack: &[W], window: &W, parent_of: &impl Fn(&W) -> Option<W>) -> Option<W> {
    parent_of(window).filter(|parent| parent != window && stack.contains(parent))
}

/// The transient parents of `window` among `stack`, nearest first. A chain that loops (which only
/// the portal's parents could make: xdg-shell refuses one) ends where it would repeat itself.
fn ancestors<W: PartialEq + Clone>(stack: &[W], window: &W, parent_of: &impl Fn(&W) -> Option<W>) -> Vec<W> {
    let mut chain: Vec<W> = Vec::new();
    let mut current = window.clone();
    while let Some(parent) = parent_in(stack, &current, parent_of) {
        if parent == *window || chain.contains(&parent) {
            break;
        }
        chain.push(parent.clone());
        current = parent;
    }
    chain
}

/// The windows of `stack` (bottom to top) that are transient descendants of `root` (its children,
/// their children and so on), in their stacking order. `parent_of` gives a window's transient
/// parent.
pub fn transient_descendants<W: PartialEq + Clone>(
    stack: &[W],
    root: &W,
    parent_of: impl Fn(&W) -> Option<W>,
) -> Vec<W> {
    stack
        .iter()
        .filter(|window| *window != root && ancestors(stack, window, &parent_of).contains(root))
        .cloned()
        .collect()
}

/// The order in which to raise the family of `focused` so that it comes up as a whole: the topmost
/// transient ancestor of `focused` in `stack` (bottom to top) first, then each of its descendants
/// after its own parent. Siblings keep their stacking order, except that the branch holding
/// `focused` comes last. Raising the windows one after the other in this order leaves every child
/// above its parent and `focused` above all of its family but its own descendants. A window
/// without a parent or children is a family of its own.
pub fn family_raise_order<W: PartialEq + Clone>(
    stack: &[W],
    focused: &W,
    parent_of: impl Fn(&W) -> Option<W>,
) -> Vec<W> {
    let mut branch = ancestors(stack, focused, &parent_of);
    let root = branch.last().cloned().unwrap_or_else(|| focused.clone());
    branch.push(focused.clone());
    let mut order = Vec::new();
    push_family(stack, root, &parent_of, &branch, &mut order);
    order
}

/// Adds `window` and its descendants to `order` (see [`family_raise_order`]); `branch` is the
/// focused window and its ancestors.
fn push_family<W: PartialEq + Clone>(
    stack: &[W],
    window: W,
    parent_of: &impl Fn(&W) -> Option<W>,
    branch: &[W],
    order: &mut Vec<W>,
) {
    order.push(window.clone());
    let mut children: Vec<W> = stack
        .iter()
        .filter(|child| !order.contains(child) && parent_in(stack, child, parent_of).as_ref() == Some(&window))
        .cloned()
        .collect();
    if let Some(index) = children.iter().position(|child| branch.contains(child)) {
        let focused_branch = children.remove(index);
        children.push(focused_branch);
    }
    for child in children {
        // A loop reaches a window twice.
        if !order.contains(&child) {
            push_family(stack, child, parent_of, branch, order);
        }
    }
}

/// The modal dialog that has the keyboard focus in place of `window`, when `window` has one in
/// `stack`: [`modal_focus`], unless that is `window` itself. While it has one, `window` keeps no
/// keyboard focus however it came by it (a menu's grab hands the focus back to the menu's window
/// when it ends, past [`modal_focus`]), and opens no menu that grabs the keyboard, which would
/// take the keys from the dialog.
pub fn modal_dialog<W: PartialEq + Clone>(
    stack: &[W],
    window: &W,
    parent_of: impl Fn(&W) -> Option<(W, bool)>,
) -> Option<W> {
    let target = modal_focus(stack, window, parent_of);
    (target != *window).then_some(target)
}

/// The window the keyboard focus goes to when `focused` is focused: the topmost of its modal
/// children in `stack` (bottom to top: the windows on screen), and then that child's topmost
/// modal child, and so on; `focused` itself when it has none. `parent_of` gives a window's
/// transient parent and whether the window is modal.
pub fn modal_focus<W: PartialEq + Clone>(stack: &[W], focused: &W, parent_of: impl Fn(&W) -> Option<(W, bool)>) -> W {
    let mut target = focused.clone();
    // Each step goes one generation down; a loop would go on for ever.
    for _ in 0..stack.len() {
        let child = stack
            .iter()
            .rev()
            .find(|window| **window != target && parent_of(window) == Some((target.clone(), true)));
        match child {
            Some(child) => target = child.clone(),
            None => break,
        }
    }
    target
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

    /// Windows named by strings, and their transient parents: `(child, parent, modal)`.
    struct Family(Vec<(&'static str, &'static str, bool)>);

    impl Family {
        fn parent(&self, window: &&'static str) -> Option<&'static str> {
            self.modal_parent(window).map(|(parent, _)| parent)
        }

        fn modal_parent(&self, window: &&'static str) -> Option<(&'static str, bool)> {
            self.0
                .iter()
                .find(|(child, _, _)| child == window)
                .map(|&(_, parent, modal)| (parent, modal))
        }
    }

    /// A browser with a file dialog and its overwrite prompt, a preferences window, and an
    /// unrelated terminal; `modal` for the file dialog.
    fn browser(modal: bool) -> Family {
        Family(vec![
            ("file dialog", "browser", modal),
            ("overwrite prompt", "file dialog", true),
            ("preferences", "browser", false),
        ])
    }

    fn raise_order(stack: &[&'static str], family: &Family, focused: &'static str) -> Vec<&'static str> {
        family_raise_order(stack, &focused, |window| family.parent(window))
    }

    /// `stack` after raising `order`, each window to the top in turn, as `Space::raise_element`
    /// does.
    fn raised(stack: &[&'static str], order: &[&'static str]) -> Vec<&'static str> {
        let mut stack = stack.to_vec();
        for window in order {
            stack.retain(|other| other != window);
            stack.push(window);
        }
        stack
    }

    #[test]
    fn focusing_a_parent_brings_its_dialogs_up_with_it() {
        let family = browser(true);
        let stack = ["preferences", "file dialog", "overwrite prompt", "browser", "terminal"];
        let order = raise_order(&stack, &family, "browser");
        assert_eq!(order, ["browser", "preferences", "file dialog", "overwrite prompt"]);
        assert_eq!(
            raised(&stack, &order),
            ["terminal", "browser", "preferences", "file dialog", "overwrite prompt"]
        );
    }

    #[test]
    fn a_focused_dialog_ends_up_above_its_siblings() {
        let family = browser(true);
        let stack = ["browser", "file dialog", "overwrite prompt", "preferences", "terminal"];
        // The preferences window was above the file dialog: it has to stay a child of the browser
        // but go under the dialog the user picked.
        let order = raise_order(&stack, &family, "file dialog");
        assert_eq!(order, ["browser", "preferences", "file dialog", "overwrite prompt"]);
        let order = raise_order(&stack, &family, "preferences");
        assert_eq!(order, ["browser", "file dialog", "overwrite prompt", "preferences"]);
        // The prompt's own branch is the file dialog's: the family comes up from the browser.
        let order = raise_order(&stack, &family, "overwrite prompt");
        assert_eq!(order, ["browser", "preferences", "file dialog", "overwrite prompt"]);
    }

    #[test]
    fn a_window_without_a_family_is_raised_alone() {
        let family = browser(true);
        let stack = ["browser", "file dialog", "terminal"];
        assert_eq!(raise_order(&stack, &family, "terminal"), ["terminal"]);
        // A child whose parent is not on screen (minimized) is a family of its own.
        let stack = ["file dialog", "overwrite prompt", "terminal"];
        assert_eq!(
            raise_order(&stack, &family, "overwrite prompt"),
            ["file dialog", "overwrite prompt"]
        );
    }

    #[test]
    fn a_loop_of_parents_ends() {
        let family = Family(vec![("a", "b", true), ("b", "a", true), ("c", "c", true)]);
        let stack = ["a", "b", "c"];
        let order = raise_order(&stack, &family, "a");
        assert_eq!(order.len(), 2, "{order:?}");
        assert!(order.contains(&"a") && order.contains(&"b"));
        // Its own parent is no parent.
        assert_eq!(raise_order(&stack, &family, "c"), ["c"]);
        assert_eq!(
            transient_descendants(&stack, &"c", |window| family.parent(window)),
            Vec::<&str>::new()
        );
        let target = modal_focus(&stack, &"a", |window| family.modal_parent(window));
        assert!(target == "a" || target == "b");
    }

    #[test]
    fn descendants_come_in_stacking_order() {
        let family = browser(true);
        let stack = ["overwrite prompt", "browser", "terminal", "preferences", "file dialog"];
        let descendants = |root| transient_descendants(&stack, &root, |window| family.parent(window));
        assert_eq!(
            descendants("browser"),
            ["overwrite prompt", "preferences", "file dialog"]
        );
        assert_eq!(descendants("file dialog"), ["overwrite prompt"]);
        assert_eq!(descendants("terminal"), Vec::<&str>::new());
        // A dialog over a minimized window belongs to none on screen.
        let stack = ["file dialog", "overwrite prompt"];
        assert_eq!(
            transient_descendants(&stack, &"browser", |window| family.parent(window)),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_modal_dialog_takes_the_keyboard_from_its_parent() {
        let modal = browser(true);
        let stack = ["browser", "preferences", "file dialog", "overwrite prompt"];
        let focus = |family: &Family, focused| modal_focus(&stack, &focused, |window| family.modal_parent(window));
        // Down to the prompt, which is modal for the file dialog.
        assert_eq!(focus(&modal, "browser"), "overwrite prompt");
        assert_eq!(focus(&modal, "file dialog"), "overwrite prompt");
        // A window without modal children keeps it.
        assert_eq!(focus(&modal, "preferences"), "preferences");
        assert_eq!(focus(&modal, "terminal"), "terminal");
        // A modeless file dialog leaves it with the browser.
        assert_eq!(focus(&browser(false), "browser"), "browser");
        // A modal child that is not on screen does not count.
        let stack = ["browser", "preferences"];
        assert_eq!(
            modal_focus(&stack, &"browser", |window| modal.modal_parent(window)),
            "browser"
        );
    }

    #[test]
    fn a_window_under_a_modal_dialog_gets_no_keys_and_no_menu_grabs() {
        let modal = browser(true);
        let stack = ["browser", "preferences", "file dialog", "overwrite prompt", "terminal"];
        let dialog = |family: &Family, window| modal_dialog(&stack, &window, |window| family.modal_parent(window));
        // A menu of the browser would take the keys from the prompt, and a focus a menu's grab
        // hands back to the browser belongs to the prompt; the same for the file dialog.
        assert_eq!(dialog(&modal, "browser"), Some("overwrite prompt"));
        assert_eq!(dialog(&modal, "file dialog"), Some("overwrite prompt"));
        // The prompt keeps the keys and opens its own menus, as do windows without modal
        // children.
        assert_eq!(dialog(&modal, "overwrite prompt"), None);
        assert_eq!(dialog(&modal, "preferences"), None);
        assert_eq!(dialog(&modal, "terminal"), None);
        // A modeless dialog leaves the browser alone, and so does a modal one not on screen.
        assert_eq!(dialog(&browser(false), "browser"), None);
        assert_eq!(dialog(&browser(false), "file dialog"), Some("overwrite prompt"));
        let stack = ["browser", "preferences"];
        assert_eq!(
            modal_dialog(&stack, &"browser", |window| modal.modal_parent(window)),
            None
        );
    }

    #[test]
    fn urgency_reports_only_real_changes() {
        let facts = WindowFacts::default();
        assert!(!facts.is_urgent());
        assert!(!facts.set_urgent(false), "not urgent already");
        assert!(facts.set_urgent(true));
        assert!(facts.is_urgent());
        assert!(!facts.set_urgent(true), "urgent already");
        assert!(facts.set_urgent(false));
        assert!(!facts.is_urgent());
    }

    #[test]
    fn the_x11_urgency_hint_reports_only_real_changes() {
        let facts = WindowFacts::default();
        assert!(!facts.set_x11_urgency_hint(false), "no hint at first");
        assert!(facts.set_x11_urgency_hint(true));
        assert!(!facts.set_x11_urgency_hint(true), "WM_HINTS rewritten with the flag still set");
        assert!(facts.set_x11_urgency_hint(false));
    }

    #[test]
    fn idle_inhibition_reports_only_real_changes() {
        let facts = WindowFacts::default();
        assert!(!facts.inhibits_idle());
        assert!(!facts.set_inhibits_idle(false));
        assert!(facts.set_inhibits_idle(true));
        assert!(!facts.set_inhibits_idle(true));
        assert!(facts.inhibits_idle());
    }

    #[test]
    fn focus_stamps_increase_strictly() {
        let (a, b) = (WindowFacts::default(), WindowFacts::default());
        assert_eq!((a.focus_stamp(), a.last_focused()), (0, None), "never active");
        let first = a.stamp_focus(Duration::from_millis(5));
        let second = b.stamp_focus(Duration::from_millis(7));
        let third = a.stamp_focus(Duration::from_millis(9));
        assert!(0 < first && first < second && second < third, "{first} {second} {third}");
        assert_eq!((a.focus_stamp(), a.last_focused()), (third, Some(Duration::from_millis(9))));
        assert_eq!((b.focus_stamp(), b.last_focused()), (second, Some(Duration::from_millis(7))));
        // Every stamp handed out is larger than the one before, whoever asks.
        let mut last = third;
        for _ in 0..1000 {
            let next = next_focus_stamp();
            assert!(next > last);
            last = next;
        }
    }

    #[test]
    fn the_topmost_of_two_modal_dialogs_gets_the_keyboard() {
        let family = Family(vec![("open", "editor", true), ("save", "editor", true)]);
        let focus = |stack: &[&'static str]| modal_focus(stack, &"editor", |window| family.modal_parent(window));
        assert_eq!(focus(&["editor", "open", "save"]), "save");
        assert_eq!(focus(&["editor", "save", "open"]), "open");
    }
}
