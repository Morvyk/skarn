//! Windows that screen captures must not show ("no screen cast").
//!
//! A window is marked from the IPC (`set-window-no-screencast`) or from its menu (the panel's
//! window menu, the titlebar's). From then on, until the mark is lifted or the window closes,
//! every capture shows opaque black in its place, and the display shows it as ever: the mark is
//! about what leaves the machine in a screen cast, not about what the person at the screen sees.
//!
//! # What is black
//!
//! [`crate::window::shielded`] says which windows: the marked one and every window that is a
//! dialog of it, however far down (a file chooser shows the folder, a prompt the account). In a
//! capture's element list ([`crate::backend::render_elements::output_elements_with`] with
//! `shield`) such a window is not drawn; in its place are opaque black rectangles
//! ([`shield_rects`]):
//!
//! * its whole frame, Skarn's titlebar included (the title is the window's own words);
//! * each of its popups (menus, tooltips, completion lists), which often reach out of the frame;
//! * for an X11 application, its override-redirect windows, which is how X11 draws menus
//!   ([`crate::window::shielded_windows`]).
//!
//! Black, not absent: what was behind the window stays hidden, as it is on the screen, so a
//! capture never shows something the display does not.
//!
//! The panel draws pictures of windows too, and captures get black there by the same rule
//! (`ShellSource::veiled`): the hover preview of the window's button, and the notifications of
//! its application, as toasts and in the history.
//!
//! # Which captures
//!
//! Everything a client can capture through:
//!
//! * an output or all outputs (ext-image-copy-capture, the portal's screen cast, which is what
//!   screen sharing and recorders use, and capture-protocol screenshot tools such as grim);
//! * the window itself as a source, and another panel's preview of it
//!   (hyprland-toplevel-export): a black picture of the window's size;
//! * the thumbnails of Skarn's own share dialog, so that what the dialog offers is what would
//!   be sent.
//!
//! Not Skarn's own screenshot tool (`Print`, `skarn msg screenshot`, the portal's Screenshot):
//! that is the user's own act on their own screen, with the result in front of them.
//!
//! # A whole application
//!
//! The panel's menu of an opened app marks the application, not one window
//! (`set-window-no-screencast` with `app`, [`Skarn::set_app_no_screencast`]): every window that
//! has its application id now, and every one it opens later (a mail client's compose window, a
//! browser's second window), which are no dialogs of anything and would otherwise show in a cast
//! that the user believes the application is out of. The application is remembered for the
//! session, until the same menu lifts it.
//!
//! # What follows a change
//!
//! [`Skarn::set_window_no_screencast`] is the one place the mark changes. It tells the IPC (the
//! window's `no_screencast`, and its dialogs'), the panel (its menu's tick, what it veils), and
//! the captures: the outputs are painted once more, which is when their sessions look for
//! something new to show, and the window's own sessions and thumbnails are looked at in the next
//! capture pass as after a commit. The element ids of the black rectangles are the window's for
//! its life ([`crate::window::shield_id`]), so a capture that keeps showing them damages nothing.

use smithay::{
    backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
        Color32F,
    },
    desktop::{PopupManager, Space, Window},
    utils::{Logical, Physical, Rectangle, Scale},
    wayland::seat::WaylandFocus,
};

use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    decor::Decorations,
    hooks::WindowChange,
    state::Skarn,
};

/// What a shielded window is in a capture.
pub const SHIELD: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

impl Skarn {
    /// Marks `window` as not to be shown by screen captures (`on`), or lifts the mark; `true`
    /// when that changed it. See the module documentation for what follows.
    pub(crate) fn set_window_no_screencast(&mut self, window: &Window, on: bool) -> bool {
        if !crate::window::set_no_screencast(window, on) {
            return false;
        }
        tracing::info!(on, "a window's no-screencast mark changed");
        self.on_window_changed(window, WindowChange::NO_SCREENCAST);
        // Its dialogs' objects say it too.
        self.ipc.touch_windows();
        // The captures: the window's own sessions and thumbnails as after a commit of its client,
        // those of the outputs with the outputs' next frames.
        if let Some(client) = window.wl_surface().and_then(|surface| {
            use smithay::reexports::wayland_server::Resource;
            surface.client()
        }) {
            self.capture.client_committed(&client.id());
        }
        self.schedule_repaint_all();
        true
    }
}

impl Skarn {
    /// `set-window-no-screencast` with `app`: applies `state` to every listed window with
    /// `window`'s application id and remembers the application, so that the windows it opens
    /// later are marked as they are listed ([`Skarn::shield_window_of_marked_app`]); `off`
    /// forgets it. What `toggle` goes by is the application: remembered, or every window of it
    /// marked already. A window without an application id is only itself. Returns the new state.
    pub(crate) fn set_app_no_screencast(&mut self, window: &Window, state: skarn_ipc::action::Toggle) -> bool {
        let app = crate::window::app_id(window).trim().to_lowercase();
        if app.is_empty() {
            let on = state.apply(crate::window::no_screencast(window));
            self.set_window_no_screencast(window, on);
            return on;
        }
        let windows: Vec<Window> = self
            .capture
            .toplevels()
            .map(|info| info.window.clone())
            .filter(|other| crate::window::app_id(other).trim().to_lowercase() == app)
            .collect();
        let marked = self.no_screencast_apps.contains(&app) || windows.iter().all(crate::window::no_screencast);
        let on = state.apply(marked);
        if on {
            self.no_screencast_apps.insert(app);
        } else {
            self.no_screencast_apps.remove(&app);
        }
        for other in &windows {
            self.set_window_no_screencast(other, on);
        }
        // The window the action named, should the list not have it yet.
        self.set_window_no_screencast(window, on);
        on
    }

    /// `window` was listed, or its application id changed: it is marked when its application is
    /// one [`Skarn::set_app_no_screencast`] remembers. Never lifts a mark.
    pub(crate) fn shield_window_of_marked_app(&mut self, window: &Window) {
        if self.no_screencast_apps.is_empty() {
            return;
        }
        let app = crate::window::app_id(window).trim().to_lowercase();
        if !app.is_empty() && self.no_screencast_apps.contains(&app) {
            self.set_window_no_screencast(window, true);
        }
    }
}

/// The rectangles a capture paints black for the shielded `window`, in the global layout: its
/// frame (Skarn's decoration around it when it has one), then the geometry of each of its popups.
/// `None` for a window that is not mapped in `space`.
pub fn shield_rects(window: &Window, space: &Space<Window>, decorations: &Decorations) -> Option<Vec<Rectangle<i32, Logical>>> {
    let location = space.element_location(window)?;
    let frame = crate::backend::render_elements::decoration_frame(decorations, space, window)
        .map(|(rect, _)| rect)
        .or_else(|| space.element_geometry(window))?;
    let mut rects = vec![frame];
    if let Some(surface) = window.toplevel().map(|toplevel| toplevel.wl_surface().clone()) {
        for (popup, at) in PopupManager::popups_for_surface(&surface) {
            // `at` is the popup's geometry relative to the window's. A popup that set none
            // (xdg_surface.set_window_geometry is optional) is as large as what it drew.
            let geometry = popup.geometry();
            let rect = if geometry.size.is_empty() {
                smithay::desktop::utils::bbox_from_surface_tree(popup.wl_surface(), location + at - geometry.loc)
            } else {
                Rectangle::new(location + at, geometry.size)
            };
            if !rect.is_empty() {
                rects.push(rect);
            }
        }
    }
    Some(rects)
}

/// The black elements of the shielded `window` for the list of `area` (an output's rectangle in
/// the global layout), front to back (popups over the frame): the rectangles that overlap the
/// area, in physical pixels from its corner. Nothing for a window that is not in `space` or not
/// on the area.
pub fn shield_elements(
    window: &Window,
    space: &Space<Window>,
    decorations: &Decorations,
    area: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    let Some(rects) = shield_rects(window, space, decorations) else {
        return Vec::new();
    };
    let id = crate::window::shield_id(window);
    rects
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, rect)| rect.overlaps(area))
        .map(|(n, rect)| {
            let at: Rectangle<i32, Physical> =
                Rectangle::new(rect.loc - area.loc, rect.size).to_physical_precise_round(scale);
            black(part_id(&id, n), at, output_color)
        })
        .collect()
}

/// The id of part `n` of a shield whose frame has `id`: the frame keeps the window's own, a popup
/// gets one per place in the list (popups are few and short-lived: a new one damages its rectangle).
fn part_id(id: &Id, n: usize) -> Id {
    if n == 0 {
        return id.clone();
    }
    thread_local! {
        static PARTS: std::cell::RefCell<std::collections::HashMap<(Id, usize), Id>> = Default::default();
    }
    PARTS.with_borrow_mut(|parts| {
        // Windows that closed leave their few entries behind; a session never has enough of them
        // to matter, and the cap keeps a pathological one from growing the table.
        if parts.len() > 4096 {
            parts.clear();
        }
        parts.entry((id.clone(), n)).or_insert_with(Id::new).clone()
    })
}

/// One opaque black rectangle of a capture's list.
pub fn black(id: Id, rect: Rectangle<i32, Physical>, output_color: &OutputColorState) -> SkarnRenderElement {
    let element = SolidColorRenderElement::new(id, rect, CommitCounter::default(), SHIELD, Kind::Unspecified);
    SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color))
}
