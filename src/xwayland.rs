//! XWayland: X11 clients as first-class windows.
//!
//! An X11 window is put in the same [`Space`](smithay::desktop::Space) as a Wayland one and
//! goes through the same code everywhere else: the same titlebar and border ([`crate::decor`]),
//! the same move, resize, maximize, fullscreen, minimize and close paths ([`crate::shell`]),
//! the same key bindings. [`crate::window`] is the only place that knows which protocol a
//! window speaks.
//!
//! # Scaling
//!
//! X11 has no per-window scale factor: a client draws in pixels and looks up one global DPI.
//! Skarn therefore runs XWayland at the scale of the primary output and tells X clients about
//! it as a DPI: an output scale of 1.5 becomes 144 dots per inch (96 × 1.5), published through
//! XSETTINGS, which is what GTK and Qt read. The client then draws its window 1.5× larger in
//! pixels, and Smithay's [client scale](smithay::wayland::compositor::CompositorClientState::set_client_scale)
//! maps those pixels back: the window's size in the compositor's logical coordinates is the
//! pixel size divided by 1.5, so one client pixel lands on exactly one output pixel. X11
//! windows are therefore as sharp as native ones instead of being upscaled, and they are the
//! same size as a Wayland window asking for the same logical size.
//!
//! The scale follows the first output's; it is applied when XWayland starts and again whenever
//! the configuration changes it (existing windows are reconfigured, which X clients handle as
//! an ordinary resize). With several outputs at different scales the X clients still see one
//! DPI, as X11 has no notion of a per-output scale.
//!
//! # Clipboard
//!
//! Both selections, the clipboard and the primary selection, are bridged both ways, so copy and
//! paste works between X11 and Wayland clients: an X client taking a selection publishes its mime
//! types to the Wayland clients, and a Wayland client's or Skarn's own selection is offered to X
//! clients ([`crate::selection`]).

use std::{os::fd::OwnedFd, process::Stdio};

use smithay::{
    desktop::Window,
    input::Seat,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Client},
    utils::{Logical, Rectangle, SERIAL_COUNTER},
    wayland::{
        selection::{
            data_device::{
                clear_data_device_selection, request_data_device_client_selection, set_data_device_selection,
            },
            primary_selection::{clear_primary_selection, request_primary_client_selection, set_primary_selection},
            SelectionTarget,
        },
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{settings::Value, Reorder, WmWindowProperty, XwmId},
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    config::cursor_env,
    hooks::{ClipboardOwner, WindowChange},
    selection::{persist, SkarnSelection},
    state::Skarn,
    window,
    x11_helper::X11HelperLink,
};

/// How often XWayland is restarted after it exits before Skarn gives up on X11.
const MAX_XWAYLAND_RESTARTS: u32 = 8;

/// The longest mime type of an X11 selection offered to Wayland clients, in bytes. Smithay takes
/// every target atom whose name has a `/` in it as a mime type, and an X11 atom name can be
/// 65535 bytes long. A `wl_data_offer.offer` event longer than wayland-backend's 4096-byte
/// message buffer is not refused: it disconnects the client it was for, which would be every
/// Wayland client that takes the keyboard focus while that selection stands. Real mime types are
/// far shorter.
const MAX_MIME_TYPE: usize = 1024;

/// The reference DPI of an unscaled X11 screen.
pub const BASE_DPI: f64 = 96.0;

/// The DPI X clients are told about for an output scale of `scale`.
///
/// `SKARN_XWAYLAND_DPI` overrides it, for an application that draws itself at the DPI but
/// places its click targets as if it were 96: telling it 96 leaves its interface small but
/// consistent. The pointer mapping does not change with it, only what X clients are told.
/// The cursor size X clients are told, in X pixels: `size` (logical) at the scale they run at.
pub fn x_cursor_size(size: u32, scale: f64) -> u32 {
    (f64::from(size) * scale).round().max(1.0) as u32
}

pub fn dpi_for_scale(scale: f64) -> f64 {
    if let Some(dpi) = std::env::var("SKARN_XWAYLAND_DPI")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|dpi| dpi.is_finite() && (24.0..=768.0).contains(dpi))
    {
        return dpi;
    }
    let scale = if scale.is_finite() { scale.clamp(0.25, 8.0) } else { 1.0 };
    BASE_DPI * scale
}

/// Everything the compositor keeps for its XWayland instance.
#[derive(Debug)]
pub struct XWaylandState {
    /// The Wayland client XWayland connects as (its compositor state carries the scale).
    pub client: Client,
    /// The X11 window manager, once XWayland is up.
    pub wm: Option<X11Wm>,
    /// The X display number (`:1`), once XWayland is up.
    pub display: Option<u32>,
    /// The scale X clients are rendering at.
    pub scale: f64,
    /// The X11 helper's connection to this instance ([`crate::x11_helper`]), once it is up.
    pub helper: Option<X11HelperLink>,
}

impl XWaylandState {
    /// Applies `scale` to the client (so its pixels map to logical coordinates) and publishes
    /// the matching DPI to X clients.
    fn apply_scale(&mut self, scale: f64, cursor: (Option<String>, u32)) {
        self.scale = scale;
        if let Some(data) = self.client.get_data::<smithay::xwayland::XWaylandClientData>() {
            data.compositor_state.set_client_scale(scale);
        }
        let Some(wm) = self.wm.as_mut() else {
            return;
        };
        let dpi = dpi_for_scale(scale);
        // XSETTINGS carries DPI in 1024ths, and the GTK scaling factor stays at 1: the DPI
        // already accounts for the scale, doubling it again would make everything huge.
        let mut settings = vec![
            ("Xft/DPI".to_string(), Value::Integer((dpi * 1024.0).round() as i32)),
            ("Gdk/UnscaledDPI".to_string(), Value::Integer((dpi * 1024.0).round() as i32)),
            ("Gdk/WindowScalingFactor".to_string(), Value::Integer(1)),
        ];
        // The cursor size in X pixels, as every size an X client is told: the configured size
        // times the scale, which the client scale maps back to the configured size. Unscaled, the
        // clients that read it (Chromium and CEF, Steam's web pages; GTK on X11) drew a cursor two
        // thirds the size of the one libXcursor clients draw from `Xcursor.size`.
        let (theme, size) = cursor;
        if let Some(theme) = theme {
            settings.push(("Gtk/CursorThemeName".to_string(), Value::String(theme)));
        }
        settings.push(("Gtk/CursorThemeSize".to_string(), Value::Integer(x_cursor_size(size, scale) as i32)));
        match wm.set_xsettings(settings.into_iter()) {
            Ok(()) => info!(scale, dpi, "xwayland scale applied"),
            Err(err) => warn!("cannot publish the X11 settings: {err}"),
        }
    }
}

impl Skarn {
    /// The scale X clients run at: the first output's, falling back to the configuration.
    pub fn xwayland_scale(&self) -> f64 {
        self.space
            .outputs()
            .next()
            .map(|output| output.current_scale().fractional_scale())
            .unwrap_or(1.0)
    }

    /// The cursor theme and the configured size (logical) passed to X clients through
    /// XSETTINGS and the X resources ([`x_cursor_size`] makes it X pixels).
    pub(crate) fn xwayland_cursor(&self) -> (Option<String>, u32) {
        let general = &self.config.general;
        let theme = general
            .cursor_theme
            .clone()
            .filter(|theme| !theme.is_empty())
            .or_else(|| std::env::var("XCURSOR_THEME").ok());
        (theme, general.cursor_size.filter(|size| *size > 0).unwrap_or(24))
    }

    /// Starts XWayland. Failures are logged and leave the compositor running without X11
    /// support (a missing `Xwayland` binary is not fatal).
    pub fn start_xwayland(&mut self) {
        if self.xwayland.is_some() {
            return;
        }
        let env: Vec<(String, String)> = cursor_env(&self.config.general)
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect();
        // XWayland gets the sockets Smithay hands it and nothing else of Skarn's.
        let _spawning = crate::helpers::process::about_to_spawn();
        let spawned = XWayland::spawn(
            &self.display_handle,
            None,
            env,
            std::iter::empty::<&str>(),
            true,
            Stdio::null(),
            Stdio::null(),
            |_user_data| {},
        );
        let (xwayland, client) = match spawned {
            Ok(pair) => pair,
            Err(err) => {
                warn!("xwayland not started ({err}); X11 applications will not run");
                self.xwayland_gone();
                return;
            }
        };

        let inserted = self.handle.insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => state.xwayland_ready(x11_socket, display_number),
            XWaylandEvent::Error => {
                error!("xwayland failed to start; X11 applications will not run");
                state.xwayland = None;
                state.xwayland_gone();
            }
        });
        if let Err(err) = inserted {
            warn!("cannot watch xwayland: {err}");
            self.xwayland_gone();
            return;
        }
        self.xwayland = Some(XWaylandState {
            client,
            wm: None,
            display: None,
            scale: 1.0,
            helper: None,
        });
        // The scale has to be on the client before XWayland connects. Every output sends its
        // logical size when the client binds `zxdg_output_v1`, converted with whatever scale
        // the client had at that moment, and XWayland turns that size into the X screen and
        // the modes X clients can pick: a scale applied later would leave X at the logical
        // size (a 4K output at 1.5 would offer 2560x1440 as its largest mode). It is applied
        // again in `xwayland_ready`, which is the first moment XSETTINGS can carry the DPI.
        let scale = self.xwayland_scale();
        let cursor = self.xwayland_cursor();
        if let Some(state) = self.xwayland.as_mut() {
            state.apply_scale(scale, cursor);
        }
        debug!(scale, "xwayland starting");
    }

    /// Starts the X11 window manager once XWayland is listening.
    fn xwayland_ready(&mut self, x11_socket: std::os::unix::net::UnixStream, display_number: u32) {
        let Some(state) = self.xwayland.as_mut() else {
            return;
        };
        let client = state.client.clone();
        let wm = match X11Wm::start_wm(self.handle.clone(), &self.display_handle, x11_socket, client) {
            Ok(wm) => wm,
            Err(err) => {
                error!("cannot start the X11 window manager: {err}");
                self.xwayland = None;
                self.xwayland_gone();
                return;
            }
        };
        state.wm = Some(wm);
        state.display = Some(display_number);
        // Clients spawned from now on are given DISPLAY (see `Skarn::child_env`); the
        // compositor's own environment is never changed, which would race with the renderer's
        // and the font loader's threads. The session environment gets it too, so D-Bus-started
        // X11 programs find the server (again, after a restart).
        let display_name = format!(":{display_number}");
        info!(display = display_name, "xwayland ready");
        self.portal.supervisor.set_env("DISPLAY", &display_name);

        let scale = self.xwayland_scale();
        let cursor = self.xwayland_cursor();
        if let Some(state) = self.xwayland.as_mut() {
            state.apply_scale(scale, cursor);
        }
        self.update_xwayland_cursor();

        // The helper reads what Smithay's window manager does not (`_NET_WM_ICON`, the
        // X-Resource pid), on a connection and a thread of its own.
        let helper = self.start_x11_helper(display_number);
        if let Some(state) = self.xwayland.as_mut() {
            state.helper = helper;
        }
        self.update_x11_resources();
    }

    /// XWayland is gone for good (it could not start, or exited and is not restarted): the
    /// session environment's `DISPLAY` is unset (an empty value), so services D-Bus starts later
    /// do not try an X server that no longer exists, or one of another session.
    fn xwayland_gone(&mut self) {
        self.portal.supervisor.set_env("DISPLAY", "");
    }

    /// Re-applies the scale (and DPI) after the output configuration changed, reconfiguring
    /// the X11 windows so their pixel size follows.
    pub fn update_xwayland_scale(&mut self) {
        let scale = self.xwayland_scale();
        let cursor = self.xwayland_cursor();
        let Some(state) = self.xwayland.as_mut() else {
            return;
        };
        if (state.scale - scale).abs() < f64::EPSILON && state.wm.is_some() {
            return;
        }
        state.apply_scale(scale, cursor);
        self.update_x11_resources();
        // An output's logical size is per client (X clients count in pixels), and it is only
        // re-sent when the output's state changes, so ask every output to send it again;
        // otherwise XWayland keeps the screen size it was given at bind time.
        for output in self.space.outputs().cloned().collect::<Vec<_>>() {
            output.change_current_state(None, None, None, None);
        }
        self.update_xwayland_primary_output();
        let windows: Vec<Window> = self
            .space
            .elements()
            .filter(|window| window.x11_surface().is_some())
            .cloned()
            .collect();
        for window in windows {
            if let Some(rect) = self.space.element_bbox(&window) {
                window::configure_x11(&window, Some(rect));
            }
        }
        self.schedule_repaint_all();
    }

    /// Tells the X server which output is primary, so X clients (games especially) pick the
    /// right one when they go fullscreen.
    pub fn update_xwayland_primary_output(&mut self) {
        let primary = self.space.outputs().next().cloned();
        if let Some(wm) = self.xwm() {
            if let Err(err) = wm.set_randr_primary_output(primary.as_ref()) {
                debug!("cannot set the primary X11 output: {err}");
            }
        }
    }

    /// Publishes the cursor theme to X clients (they read it from XSETTINGS, and libXcursor from
    /// the X resources).
    pub fn update_xwayland_cursor(&mut self) {
        let scale = self.xwayland_scale();
        let cursor = self.xwayland_cursor();
        if let Some(state) = self.xwayland.as_mut() {
            if state.wm.is_some() {
                state.apply_scale(scale, cursor);
            }
        }
        self.update_x11_resources();
    }

    /// The X11 window manager, if XWayland is running.
    fn xwm(&mut self) -> Option<&mut X11Wm> {
        self.xwayland.as_mut().and_then(|state| state.wm.as_mut())
    }

    /// The window backed by `surface`: mapped, on a hidden workspace or minimized.
    fn window_for_x11(&self, surface: &X11Surface) -> Option<Window> {
        self.managed_windows()
            .find(|window| window.x11_surface() == Some(surface))
            .cloned()
    }

    /// Tells the X server where the window ended up (X clients need absolute coordinates, for
    /// instance to place their own menus).
    pub fn configure_x11_from_space(&self, window: &Window) {
        if window.x11_surface().is_none() {
            return;
        }
        if let Some(rect) = self.space.element_bbox(window) {
            window::configure_x11(window, Some(rect));
        }
    }

    /// Raises an X11 window in the X stacking order so its own menus land above it.
    pub fn raise_x11_window(&mut self, window: &Window) {
        let Some(surface) = window.x11_surface().cloned() else {
            return;
        };
        if let Some(wm) = self.xwm() {
            if let Err(err) = wm.raise_window(&surface) {
                debug!("cannot raise the X11 window: {err}");
            }
        }
    }

    /// An override-redirect window (a menu, a tooltip) was mapped, moved or unmapped. Captures
    /// of X11 windows draw such windows of their process over them (`capture::scene::companions`),
    /// and nothing needs to commit for that to change: they are looked at again, as after a
    /// commit of XWayland, whose surfaces all X11 windows are.
    fn x11_companions_changed(&mut self) {
        if let Some(state) = &self.xwayland {
            self.capture.client_committed(&state.client.id());
        }
    }

    /// Removes an X11 window from the compositor (unmapped or destroyed).
    fn remove_x11_window(&mut self, surface: &X11Surface) {
        let Some(window) = self.window_for_x11(surface) else {
            return;
        };
        if surface.is_override_redirect() {
            self.x11_companions_changed();
        } else {
            self.x11_helper_forget(surface.window_id());
        }
        let had_focus = self
            .keyboard_focus()
            .map(|focus| focus.same_window(&window))
            .unwrap_or(false);
        self.minimized.retain(|minimized| minimized.window != window);
        if !surface.is_override_redirect() {
            self.anim_window_closing(&window);
        }
        self.clear_window_state(&window);
        self.space.unmap_elem(&window);
        self.on_window_closed(&window);
        if had_focus {
            self.refocus_topmost(SERIAL_COUNTER.next_serial());
        }
        self.schedule_repaint_all();
    }
}

impl XwmHandler for Skarn {
    fn xwm_state(&mut self, xwm: XwmId) -> &mut X11Wm {
        if self
            .xwayland
            .as_ref()
            .and_then(|state| state.wm.as_ref())
            .map(|wm| wm.id() == xwm)
            .unwrap_or(false)
        {
            return self
                .xwayland
                .as_mut()
                .and_then(|state| state.wm.as_mut())
                .expect("checked just above");
        }
        // An event from the instance that just exited: its window manager is kept alive for
        // exactly this reason (see `disconnected`).
        self.retired_xwm
            .as_mut()
            .filter(|wm| wm.id() == xwm)
            .expect("an X11 event arrived for a window manager that never existed")
    }

    fn new_window(&mut self, _xwm: XwmId, _surface: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _surface: X11Surface) {}

    fn map_window_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Err(err) = surface.set_mapped(true) {
            warn!("cannot map the X11 window: {err}");
            return;
        }
        let requested = surface.last_configure();
        let window = Window::new_x11_window(surface);
        // Its workspace (01 §3.6): its `WM_TRANSIENT_FOR` window's, else the focused output's.
        // On a hidden workspace it is parked where it is placed below, stays mapped on the X
        // side and gets the focus only when the workspace is shown.
        self.assign_workspace(&window);
        // The window rules say how it opens ([`crate::placement`]); a position of theirs is
        // placed below, once the window is in the space.
        crate::shell::take_unopened(&window);
        let opened = self.open_by_rule(&window);
        // A window that asked for a position (a dialog placing itself) keeps it; anything
        // else is centred like a Wayland toplevel, its frame included.
        if opened.position.is_some() && self.place_by_rule(&window) {
            // The rule placed it.
        } else if requested.loc.x != 0 || requested.loc.y != 0 {
            // The position the client asked for is where its frame goes, so the content is
            // offset by the titlebar and border (as `centre_window` does).
            let offset = self
                .frame_layout(&window)
                .map(|layout| layout.client.loc)
                .unwrap_or_default();
            self.map_window(&window, requested.loc + offset, true);
        } else {
            self.place_new_window(&window);
        }
        self.configure_x11_from_space(&window);
        // The state it asked to open in: `_NET_WM_STATE` set before the window was mapped, which
        // the window manager is to honour (EWMH), and which is how SDL and Wine open a game that
        // starts fullscreen. Left as the property it came in, the window said it was fullscreen,
        // was placed as any new window, in the work area beside the bar, and stayed there: a
        // fullscreen window's size is the compositor's, so its own requests changed nothing.
        // Where it was placed is what it returns to. (A rule that opened it has done the same.)
        let (fullscreen, maximized) = window
            .x11_surface()
            .map_or((false, false), |surface| (surface.is_fullscreen(), surface.is_maximized()));
        if fullscreen && !self.is_fullscreen_in_model(&window) {
            debug!("an x11 window opens fullscreen");
            self.fullscreen_window_request(&window, None);
        } else if maximized && !fullscreen && opened.maximized != Some(true) {
            debug!("an x11 window opens maximized");
            self.maximize_window(&window);
        }
        if let Some(surface) = window.x11_surface() {
            self.x11_helper_watch(surface.window_id());
        }
        self.refresh_window_icon(&window);
        // `WM_HINTS` in IconicState: the window asked to start minimized.
        let iconic = window.x11_surface().is_some_and(X11Surface::is_hidden);
        if !iconic && !self.is_parked(&window) && opened.focus != Some(false) {
            self.focus_window(&window, SERIAL_COUNTER.next_serial());
        }
        // A window mapped with its urgency hint already set (none comes with `property_notify`).
        self.x11_hints_changed(&window);
        // Managed and mapped: the toplevel list shows it from now on.
        self.capture.toplevels_changed();
        self.on_window_opened(&window);
        if iconic {
            self.minimize_window(&window);
        }
        debug!(
            title = window::title(&window),
            class = window::app_id(&window),
            decorated = window::wants_decorations(&window),
            override_redirect = window::is_override_redirect(&window),
            geometry = ?self.space.element_bbox(&window),
            "x11 window mapped"
        );
    }

    fn map_window_notify(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(window) = self.window_for_x11(&surface) {
            self.configure_x11_from_space(&window);
            self.schedule_repaint_all();
        }
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        // Menus, tooltips and drag icons: they place themselves and are never managed.
        let location = surface.last_configure().loc;
        let window = Window::new_x11_window(surface);
        self.space.map_element(window, location, false);
        // Its surface may have committed before it was in the space, where no capture saw it.
        self.x11_companions_changed();
        self.schedule_repaint_all();
    }

    fn unmapped_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        self.remove_x11_window(&surface);
        if !surface.is_override_redirect() {
            if let Err(err) = surface.set_mapped(false) {
                debug!("cannot unmap the X11 window: {err}");
            }
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, surface: X11Surface) {
        self.remove_x11_window(&surface);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        surface: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        let window = self.window_for_x11(&surface);
        // A managed window keeps the position the compositor gave it; an unmapped one (or one
        // that is not in the space yet) may place itself.
        let mapped = window.as_ref().and_then(|window| self.space.element_bbox(window));
        let mut geometry = mapped.unwrap_or_else(|| surface.last_configure());
        if mapped.is_none() {
            if let Some(x) = x {
                geometry.loc.x = x;
            }
            if let Some(y) = y {
                geometry.loc.y = y;
            }
        }
        // Maximized and fullscreen windows are sized by the compositor.
        let managed_size = window
            .as_ref()
            .map(|window| window::is_maximized(window) || window::is_fullscreen(window))
            .unwrap_or(false);
        if !managed_size {
            if let Some(w) = w {
                geometry.size.w = (w as i32).max(1);
            }
            if let Some(h) = h {
                geometry.size.h = (h as i32).max(1);
            }
        }
        if let Err(err) = surface.configure(Some(geometry)) {
            warn!("cannot answer an X11 configure request: {err}");
            return;
        }
        if let Some(window) = window.filter(|window| !self.is_minimized(window)) {
            self.map_window(&window, geometry.loc, false);
            self.schedule_repaint_all();
        }
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        surface: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let Some(window) = self.window_for_x11(&surface) else {
            return;
        };
        // Override-redirect windows move themselves; managed ones only get here after our own
        // configure, where the location already matches. A minimized window stays hidden: it
        // is still mapped on the X side and can keep reporting geometry.
        if self.is_minimized(&window) {
            return;
        }
        if self.space.element_location(&window) != Some(geometry.loc) {
            if surface.is_override_redirect() {
                self.x11_companions_changed();
            }
            self.map_window(&window, geometry.loc, false);
        }
        self.schedule_repaint_all();
    }

    fn property_notify(&mut self, _xwm: XwmId, surface: X11Surface, property: WmWindowProperty) {
        let Some(window) = self.window_for_x11(&surface) else {
            return;
        };
        match property {
            WmWindowProperty::Title => {
                self.refresh_window_title(&window);
                self.on_window_changed(&window, WindowChange::TITLE);
            }
            WmWindowProperty::Class => {
                crate::decor::with_decoration(&window, |deco| deco.icon_dirty = true);
                self.refresh_window_icon(&window);
                self.on_window_changed(&window, WindowChange::APP_ID);
            }
            // Its urgency flag (nothing to repaint: the urgency is shown by the bar).
            WmWindowProperty::Hints => {
                self.x11_hints_changed(&window);
                return;
            }
            _ => return,
        }
        self.schedule_repaint_all();
    }

    fn maximize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        debug!("x11 maximize request");
        if let Some(window) = self.window_for_x11(&surface) {
            self.maximize_window(&window);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(window) = self.window_for_x11(&surface) {
            self.unmaximize_window(&window);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(window) = self.window_for_x11(&surface) {
            self.fullscreen_window_request(&window, None);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(window) = self.window_for_x11(&surface) {
            self.unfullscreen_window(&window);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        debug!("x11 minimize request");
        if let Some(window) = self.window_for_x11(&surface) {
            if self.space.elements().any(|mapped| *mapped == window) {
                self.minimize_window(&window);
            }
        }
    }

    fn unminimize_request(&mut self, _xwm: XwmId, surface: X11Surface) {
        if let Some(window) = self.window_for_x11(&surface) {
            self.restore_window(&window);
        }
    }

    fn resize_request(&mut self, _xwm: XwmId, surface: X11Surface, _button: u32, edges: smithay::xwayland::xwm::ResizeEdge) {
        let Some(window) = self.window_for_x11(&surface) else {
            debug!("resize request for an unknown X11 window");
            return;
        };
        let Some(start_data) = self.pointer_grab_start_data() else {
            debug!("resize request without a pointer");
            return;
        };
        debug!(?edges, "x11 resize request");
        let edges = match edges {
            smithay::xwayland::xwm::ResizeEdge::Top => crate::shell::ResizeEdge::TOP,
            smithay::xwayland::xwm::ResizeEdge::Bottom => crate::shell::ResizeEdge::BOTTOM,
            smithay::xwayland::xwm::ResizeEdge::Left => crate::shell::ResizeEdge::LEFT,
            smithay::xwayland::xwm::ResizeEdge::Right => crate::shell::ResizeEdge::RIGHT,
            smithay::xwayland::xwm::ResizeEdge::TopLeft => crate::shell::ResizeEdge::TOP_LEFT,
            smithay::xwayland::xwm::ResizeEdge::TopRight => crate::shell::ResizeEdge::TOP_RIGHT,
            smithay::xwayland::xwm::ResizeEdge::BottomLeft => crate::shell::ResizeEdge::BOTTOM_LEFT,
            smithay::xwayland::xwm::ResizeEdge::BottomRight => crate::shell::ResizeEdge::BOTTOM_RIGHT,
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.begin_resize(&window, start_data, edges, serial);
    }

    fn move_request(&mut self, _xwm: XwmId, surface: X11Surface, _button: u32) {
        let Some(window) = self.window_for_x11(&surface) else {
            debug!("move request for an unknown X11 window");
            return;
        };
        let Some(start_data) = self.pointer_grab_start_data() else {
            debug!("move request without a pointer");
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        self.begin_client_move(&window, start_data, serial);
    }

    // ---- selections (clipboard bridging) --------------------------------------------------

    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        // Only while an X11 window has the keyboard focus, so an X client cannot read the
        // clipboard in the background.
        self.keyboard_focus().map(|focus| focus.is_x11()).unwrap_or(false)
    }

    fn send_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
        // An X client wants to read a Wayland-side selection: Skarn's own, which Skarn serves, or
        // a client's, which Smithay hands to the client. Smithay's request consumes the fd even
        // when it refuses a compositor selection, so Skarn's own is looked for first.
        if let Some(owned) = self.owned_selection(selection) {
            self.write_owned_selection(&owned, &mime_type, fd);
            return;
        }
        // The client writes into a pipe of Skarn's, which is read whole and written to the XWM as it
        // drains it: Smithay's XWM ends an INCR transfer early when its source is slow to write.
        let (read, write) = match rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) {
            Ok(pipe) => pipe,
            Err(err) => {
                debug!("cannot make a pipe for the X client: {err}");
                return;
            }
        };
        let requested = match selection {
            SelectionTarget::Clipboard => {
                request_data_device_client_selection(&self.seat, mime_type, write).map_err(|err| err.to_string())
            }
            SelectionTarget::Primary => {
                request_primary_client_selection(&self.seat, mime_type, write).map_err(|err| err.to_string())
            }
        };
        match requested {
            Ok(()) => self.relay_read(read, fd),
            Err(err) => debug!(?selection, "cannot hand the selection to the X client: {err}"),
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        // An X client took a selection: offer it to the Wayland clients.
        let mime_types = offerable_mime_types(mime_types);
        let (dh, seat) = (&self.display_handle, &self.seat);
        match selection {
            SelectionTarget::Clipboard => {
                set_data_device_selection(dh, seat, mime_types.clone(), SkarnSelection::X11);
                self.on_clipboard_changed(&ClipboardOwner::X11 {
                    mime_types: mime_types.clone(),
                });
            }
            SelectionTarget::Primary => set_primary_selection(dh, seat, mime_types.clone(), SkarnSelection::X11),
        }
        // The seat has it now: what Skarn keeps of it is read.
        persist::x11_selection_changed(self, selection, mime_types);
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        // An owner that went away leaves the selection to Skarn, with the copy of it (the XWM does
        // not say whether it went away or cleared the selection).
        if persist::x11_cleared(self, selection) {
            return;
        }
        match selection {
            SelectionTarget::Clipboard => {
                clear_data_device_selection(&self.display_handle, &self.seat);
                self.on_clipboard_changed(&ClipboardOwner::None);
            }
            SelectionTarget::Primary => clear_primary_selection(&self.display_handle, &self.seat),
        }
    }

    /// XWayland exited: it is started with `-terminate`, so this happens every time the last
    /// X client disconnects, not only on a crash.
    fn disconnected(&mut self, _xwm: XwmId) {
        info!("xwayland exited; its windows are gone");
        // Its selections went too; Skarn keeps the copies it has.
        persist::xwayland_gone(self);
        let windows: Vec<Window> = self
            .managed_windows()
            .filter(|window| window.x11_surface().is_some())
            .cloned()
            .collect();
        for window in &windows {
            self.clear_window_state(window);
            self.space.unmap_elem(window);
        }
        self.minimized.retain(|minimized| minimized.window.x11_surface().is_none());
        for window in &windows {
            self.on_window_closed(window);
        }
        if let Some(link) = self.xwayland.as_mut().and_then(|state| state.helper.take()) {
            self.stop_x11_helper(link);
        }
        if let Some(mut state) = self.xwayland.take() {
            // The window manager is kept alive rather than dropped: a queued event would
            // otherwise find it gone and `xwm_state` has to return one.
            self.retired_xwm = state.wm.take();
        }
        self.refocus_topmost(SERIAL_COUNTER.next_serial());
        self.schedule_repaint_all();
        // Start a fresh server so the next X application works, unless it keeps failing.
        if self.config.general.xwayland && self.xwayland_restarts < MAX_XWAYLAND_RESTARTS {
            self.xwayland_restarts += 1;
            self.start_xwayland();
        } else {
            if self.config.general.xwayland {
                warn!("xwayland restarted too often; X11 applications will not run any more");
            }
            self.xwayland_gone();
        }
    }
}

impl XWaylandShellHandler for Skarn {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        // The window now has content; make sure its frame is drawn with the real title.
        if let Some(window) = self.window_for_x11(&surface) {
            self.refresh_window_title(&window);
            self.refresh_window_icon(&window);
            self.schedule_repaint_all();
        }
    }
}
crate::dispatch::delegate_xwayland_shell!(Skarn);

/// The mime types of an X11 selection that can be offered to Wayland clients: those no longer
/// than [`MAX_MIME_TYPE`]. A longer one is dropped rather than cut, which would offer a type
/// the X client does not have.
fn offerable_mime_types(mut mime_types: Vec<String>) -> Vec<String> {
    mime_types.retain(|mime_type| {
        let fits = mime_type.len() <= MAX_MIME_TYPE;
        if !fits {
            debug!(bytes = mime_type.len(), "an X11 selection target too long for a mime type is not offered");
        }
        fits
    });
    mime_types
}

/// Offers a Wayland client's or Skarn's selection, with `mime_types`, to the X clients (`None`:
/// the selection was cleared).
pub fn wayland_selection_changed(state: &mut Skarn, ty: SelectionTarget, mime_types: Option<Vec<String>>) {
    let Some(wm) = state.xwayland.as_mut().and_then(|x| x.wm.as_mut()) else {
        return;
    };
    if let Err(err) = wm.new_selection(ty, mime_types) {
        debug!(?ty, "cannot offer the selection to X clients: {err}");
    }
}

/// Hands a selection owned by an X client to a Wayland client: the XWM writes it to `fd`.
pub fn wayland_selection_requested(
    state: &mut Skarn,
    ty: SelectionTarget,
    mime_type: String,
    fd: OwnedFd,
    _seat: Seat<Skarn>,
) {
    let Some(wm) = state.xwayland.as_mut().and_then(|x| x.wm.as_mut()) else {
        return;
    };
    if let Err(err) = wm.send_selection(ty, mime_type, fd) {
        debug!(?ty, "cannot read the X selection: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlong_x11_mime_types_are_not_offered() {
        let long = format!("text/{}", "x".repeat(5000));
        let offered = offerable_mime_types(vec![
            "text/plain;charset=utf-8".into(),
            long,
            format!("image/{}", "y".repeat(MAX_MIME_TYPE - 6)),
        ]);
        assert_eq!(offered.len(), 2);
        assert_eq!(offered[0], "text/plain;charset=utf-8");
        assert_eq!(offered[1].len(), MAX_MIME_TYPE, "one that fits exactly is kept");
    }

    #[test]
    fn dpi_follows_the_scale() {
        assert_eq!(dpi_for_scale(1.0), 96.0);
        assert_eq!(dpi_for_scale(1.5), 144.0);
        assert_eq!(dpi_for_scale(2.0), 192.0);
        // Nonsense values fall back to an unscaled screen.
        assert_eq!(dpi_for_scale(f64::NAN), 96.0);
        assert_eq!(dpi_for_scale(0.0), 24.0);
    }
}
