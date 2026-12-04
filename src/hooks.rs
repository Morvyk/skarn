//! Cross-subsystem notifications.
//!
//! An event several subsystems care about (a window closing for good, an output appearing or
//! going away) is reported by its event site calling one hook here, exactly once, and each
//! subsystem adds one line to the hook's body. Event sites never reach into another
//! subsystem's state, and a subsystem never has to know every place an event comes from.
//!
//! Changes only one subsystem cares about stay direct calls at their sites: a first buffer only
//! concerns the toplevel list, so the commit handler calls
//! [`CaptureState::toplevel_committed`](crate::capture::CaptureState::toplevel_committed) itself.
//! A title or app id change is a [`Skarn::on_window_changed`]: the toplevel lists, the IPC and the
//! window protocols all follow it.
//!
//! Some hooks have no caller yet: they are the interface between the shell's packages (the
//! workspaces, the lock, output power, idle) and the areas that follow their events (the IPC, the
//! window protocols), created first so that neither side waits for the other. Each says who
//! calls it.

use std::sync::Arc;

use smithay::{
    desktop::Window,
    output::Output,
    reexports::wayland_server::{
        protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        Client,
    },
    wayland::selection::SelectionSource,
};

use crate::{
    selection::OwnedSelection,
    state::{KeyboardFocusTarget, Skarn},
};

bitflags::bitflags! {
    /// What changed about a window, for [`Skarn::on_window_changed`]. Several bits may come at
    /// once; consumers that only care about some of them test for those.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WindowChange: u32 {
        /// Its title.
        const TITLE = 1 << 0;
        /// Its application id (the class of an X11 window).
        const APP_ID = 1 << 1;
        /// Maximized, fullscreen, minimized or activated.
        const STATE = 1 << 2;
        /// Moved or resized.
        const GEOMETRY = 1 << 3;
        /// Joined another workspace, or was shown or hidden with its workspace.
        const WORKSPACE = 1 << 4;
        /// The outputs it is on.
        const OUTPUTS = 1 << 5;
        /// Its urgency ([`crate::window::set_urgent`]).
        const URGENT = 1 << 6;
        /// Its transient parent.
        const PARENT = 1 << 7;
        /// Its icon's pixels outside a commit (an X11 window's `_NET_WM_ICON`).
        const ICON = 1 << 8;
        /// Whether screen captures show it ([`crate::window::set_no_screencast`]).
        const NO_SCREENCAST = 1 << 9;
        /// Whether it is kept above the other windows, or on every workspace of its output
        /// ([`crate::placement`]).
        const PLACEMENT = 1 << 10;
    }
}

/// What kind of input a [`Skarn::on_user_activity`] was, for the rules that tell keys from the
/// pointer (`[idle] wake_on_key`, `wake_on_pointer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    /// A key went down or up.
    Key,
    /// The pointer moved, a button went down or up, or a wheel or touchpad scrolled.
    Pointer,
}

/// Who owns the clipboard now, for [`Skarn::on_clipboard_changed`] (the panel's clipboard
/// history, S2 CORE.4). The primary selection is never reported.
#[derive(Clone, Debug)]
pub enum ClipboardOwner {
    /// A Wayland client, through `wl_data_device` or a data-control device: `source` to ask for
    /// the data, and `client`, the one that set it, when it is known (for `wl_data_device` the
    /// one with the keyboard focus, which Smithay requires). Who the client is (its pid, app id,
    /// sandbox) is looked up by the bodies that care, not at every copy.
    Client {
        source: SelectionSource,
        client: Option<Client>,
    },
    /// An X client, through the XWM, offering `mime_types`.
    X11 { mime_types: Vec<String> },
    /// Skarn itself (a screenshot, OCR text, a calculator result), or an entry of the panel's
    /// clipboard history put back (`from_history`).
    Skarn {
        selection: Arc<OwnedSelection>,
        from_history: bool,
    },
    /// Nobody: the clipboard was cleared.
    None,
}

#[cfg(test)]
thread_local! {
    /// How often [`Skarn::on_user_activity`] ran on this thread: the tests' way to tell that
    /// input is not user activity (the typist's), whatever the hook's bodies do with it.
    pub(crate) static USER_ACTIVITY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Skarn {
    /// A person used the keyboard or the pointer. Called by the seat functions of
    /// [`crate::input`] for [`InputSource::Physical`](crate::input::InputSource::Physical) input
    /// (libinput's devices, and the test control socket on a headless seat), and by the virtual
    /// keyboard and virtual pointer (S1.IPC.10); never for the IPC's input actions or Skarn's
    /// typist, so that a script neither keeps the session awake nor lights the screens. Comes
    /// with every event, so its bodies stay cheap (the idle notifier throttles itself).
    pub fn on_user_activity(&mut self, kind: ActivityKind) {
        self.power_wake(kind);
        self.idle_activity();
        #[cfg(test)]
        USER_ACTIVITY.with(|count| count.set(count.get() + 1));
    }

    /// A toplevel (xdg or X11) is gone for good: its client destroyed it, the X11 window was
    /// unmapped or destroyed, or XWayland exited. Called from `toplevel_destroyed`,
    /// `remove_x11_window` and the XWayland exit loop once the window has left the space and
    /// [`Skarn::minimized`], for windows in either. X11 menus and tooltips (override-redirect
    /// windows) come through here as well when they go.
    pub fn on_window_closed(&mut self, window: &Window) {
        self.capture.toplevels_changed();
        self.ui_window_closed(window);
        self.portal_window_closed(window);
        self.ipc_window_closed(window);
        self.effects_window_closed(window);
        self.workspace_window_closed(window);
        self.refresh_covering_all();
        self.ftm.mark_dirty();
        self.panel_desk_dirty();
    }

    /// A managed window is listed from now on: an xdg toplevel got its first buffer and was
    /// placed (`handle_commit`), or an X11 window was mapped (`map_window_request`). Called once
    /// per window. [`Skarn::on_window_changed`] can come for a window before this (an xdg
    /// toplevel is placed and activated before it has drawn): consumers that list windows ignore
    /// changes of windows they have not seen opened.
    pub fn on_window_opened(&mut self, window: &Window) {
        self.anim_window_opened(window);
        // Before the IPC lists it: a window of an application marked "no screen cast" is marked
        // from its first frame.
        self.shield_window_of_marked_app(window);
        self.ipc_window_opened(window);
        self.ftm.mark_dirty();
        self.panel_desk_dirty();
    }

    /// Something about `window` changed, as `change` says. Called from:
    ///
    /// * `TITLE`: `title_changed`, and the X11 `property_notify` of the title;
    /// * `APP_ID`: `app_id_changed`, and the X11 `property_notify` of the class;
    /// * `STATE`: `maximize_window`, `unmaximize_window`, `fullscreen_window_request`,
    ///   `unfullscreen_window`, `minimize_window`, `restore_window`, and `activate_only` for every
    ///   window whose activation it changed (X11 requests go through the same functions);
    /// * `GEOMETRY`: `map_window` (every move, placement and remaximize), and the commit that
    ///   resizes a window (`finish_resize`);
    /// * `PARENT`: `parent_changed`, and the end of a transient link (a portal dialog's, a parent
    ///   that closed: `clear_transients`);
    /// * `WORKSPACE`: `apply_workspace_changes` (WM.4); `URGENT`: whoever calls
    ///   [`crate::window::set_urgent`] and changes it (WM.12, the IPC);
    /// * `ICON`: the X11 helper, when a window's `_NET_WM_ICON` changed.
    ///
    /// Consumers throttle: `GEOMETRY` comes with every commit of a resize.
    pub fn on_window_changed(&mut self, window: &Window, change: WindowChange) {
        if change.intersects(WindowChange::TITLE | WindowChange::APP_ID) {
            self.capture.toplevels_changed();
        }
        // It may have become a window of an application marked "no screen cast".
        if change.contains(WindowChange::APP_ID) {
            self.shield_window_of_marked_app(window);
        }
        if change.contains(WindowChange::ICON) {
            self.window_icon_changed(window);
        }
        // Minimized, restored, fullscreen: what covers an output may change.
        if change.contains(WindowChange::STATE) {
            self.refresh_covering_all();
        }
        self.ipc_window_changed(window, change);
        self.effects_window_changed(window, change);
        if change.intersects(!(WindowChange::ICON | WindowChange::URGENT)) {
            self.ftm.mark_dirty();
        }
        if change.contains(WindowChange::URGENT) {
            self.workspace_protocol_changed();
        }
        self.panel_desk_dirty();
    }

    /// The keyboard focus moved to `focus`; `None` = nothing has it. Called from
    /// `SeatHandler::focus_changed`, which Smithay calls for every new focus, and, because Smithay
    /// does not call that when the focus is cleared, where Skarn clears it (`refocus_topmost`
    /// with no window left, a click on the empty desktop). A window that gets the focus has its
    /// focus stamp renewed before this runs ([`crate::window::focus_stamp`]).
    ///
    /// From `focus_changed`, Smithay holds the keyboard's lock: the bodies read the focus from
    /// `focus` or [`Skarn::keyboard_focus`], never from the keyboard, and whatever would move
    /// the focus again waits for [`Skarn::defer_while_keyboard_busy`]. Asking the keyboard here
    /// freezes the compositor.
    pub fn on_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        self.ipc_focus_changed(focus);
        // After the IPC followed the focus: the subject reads `focused` from it.
        self.effects_focus_changed();
        self.workspace_focus_changed(focus);
        // A window with the keyboard covers its output, or stops a fullscreen window doing so.
        self.refresh_covering_all();
        self.activation_focus_changed(focus);
        self.shortcuts_inhibit_focus_changed(focus);
        self.ftm.mark_dirty();
        // A panel surface whose keyboard was taken closes (A26).
        self.panel_focus_changed(focus);
        // Only marks and wakes: the keyboard is locked here.
        self.panel_desk_dirty();
    }

    /// The workspace model changed: a workspace was created, destroyed, renamed, shown, hidden or
    /// moved, a window joined or left one, or the focused output changed. Called by
    /// `apply_workspace_changes` after every batch it applied, and by `workspace_refresh` when
    /// a window joined or left a workspace; several calls may come in one main-loop turn.
    pub fn on_workspaces_changed(&mut self) {
        self.ipc_workspaces_changed();
        self.ftm.mark_dirty();
        self.workspace_protocol_changed();
        self.panel_desk_dirty();
    }

    /// The focused output changed (`None`: no output left). Called by `apply_workspace_changes`
    /// for the model's `FocusOutput` (the pointer crossed onto another output, the keyboard
    /// focus moved there, an action showed a workspace there, `focus-output`), and when the last
    /// output went.
    pub fn on_focused_output_changed(&mut self, _output: Option<&Output>) {
        self.ipc_focused_output_changed();
        self.panel_desk_dirty();
    }

    /// `output` was powered off (`on = false`) or back on, once the change took effect. Called
    /// by output power ([`crate::power`]): when its CRTC was cleared (right away, or after the
    /// flip that was in flight) and when it was switched back on.
    pub fn on_output_power_changed(&mut self, output: &Output, on: bool) {
        self.output_power_changed(output, on);
        self.ipc.touch(skarn_ipc::Topic::Outputs);
        // An output that went dark counts as locked.
        self.lock_check();
        // For a sleep lock too, when the lock was abandoned (no `lock_check` then).
        self.panel_sleep_lock_check();
        self.panel_host_power_changed(output);
        self.panel_desk_dirty();
    }

    /// The session was locked (`true`: from the moment the screens are blanked) or unlocked.
    /// Called by the session lock ([`crate::lock`]): `start_lock` when a locker's request
    /// blanks the screens, `finish_unlock` when the locker unlocked. A new locker taking over
    /// an abandoned lock is no change.
    pub fn on_lock_changed(&mut self, locked: bool) {
        self.cancel_chord_capture("lock state changed");
        self.release_binds.clear();
        self.tap_bind = None;
        self.synthetic_lock_changed(locked);
        self.ipc_session_changed();
        if locked {
            self.output_preview_locked();
            self.clear_identify();
            self.screenshot_session_locked();
        }
        self.panel_lock_changed(locked);
        self.panel_host_lock_changed(locked);
        self.panel_desk_dirty();
    }

    /// Skarn's dialogs took the seat (`modal = true`: the first dialog is shown, the keyboard
    /// and pointer are grabbed) or gave it back (the last one closed). Called by the modal
    /// manager's `ui_start_session` and `ui_end_session` ([`crate::ui`]).
    pub fn on_modal_changed(&mut self, modal: bool) {
        self.cancel_chord_capture("dialog state changed");
        self.release_binds.clear();
        self.tap_bind = None;
        self.synthetic_refresh();
        self.ipc_modal_changed();
        self.panel_host_modal_changed(modal);
    }

    /// Idle inhibition started or ended (a visible idle inhibitor, or an IPC holder). Called by
    /// `idle_refresh` ([`crate::idle`]): once per main-loop turn, and at once when an IPC holder
    /// came or went.
    pub fn on_idle_inhibit_changed(&mut self, _inhibited: bool) {
        self.ipc_session_changed();
    }

    /// A client bound `wl_output` of `output` (`OutputHandler::output_bound`): lists that name
    /// outputs by the client's `wl_output`s (the window protocols) send it what is on it.
    pub fn on_output_bound(&mut self, output: &Output, wl_output: &WlOutput) {
        self.ftm_output_bound(output, wl_output);
        self.workspace_output_bound(output, wl_output);
    }

    /// A new output is up: called at the end of a successful `connector_connected` (after
    /// `initialize_output`), never for an output whose initialisation failed and whose global
    /// was removed again. Also reached when `enabled = true` re-enables an output.
    pub fn on_output_added(&mut self, output: &Output) {
        self.portal.output_added(output);
        self.workspace_output_added(output);
        self.ipc_outputs_changed();
        self.ftm.mark_dirty();
        self.workspace_protocol_changed();
        self.screenshot_outputs_changed();
        self.lock_output_added(output);
        self.panel_outputs_changed(None);
        self.panel_host_output_added(output);
        self.panel_desk_dirty();
        self.night_light_output_added();
        self.lid_outputs_changed();
        self.mirror_outputs_changed();
    }

    /// An output is about to be removed (start of `remove_output`; also for `enabled = false`).
    pub fn on_output_removed(&mut self, output: &Output) {
        self.capture.output_removed(output);
        self.workspace_output_removed(output);
        self.ipc_outputs_changed();
        self.ftm.mark_dirty();
        self.output_power_removed(output);
        self.gamma_output_removed(output);
        self.workspace_protocol_changed();
        self.screenshot_outputs_changed();
        self.lock_output_removed(output);
        self.panel_outputs_changed(Some(output));
        self.panel_host_output_removed(output);
        self.panel_desk_dirty();
        self.lid_outputs_changed();
        self.mirror_outputs_changed();
    }

    /// Capture thumbnails changed: the capture pass drew at least one of them.
    pub fn on_capture_thumbnails_updated(&mut self) {
        // The debug strip shows every thumbnail on every output.
        if crate::capture::views::debug_thumbnails() {
            self.schedule_repaint_all();
        }
        // The visible dialog's live pictures are on its output.
        if let Some(host) = self.ui.host() {
            self.schedule_repaint_output(&host);
        }
        // So are the open task preview's (CMP.6).
        self.panel_task_preview_repaint();
    }

    /// The set of image capture sessions changed (created, stopped or destroyed; not cursor
    /// sessions or thumbnails). Called from Skarn's `CaptureHandler::capture_sessions_changed`
    /// by the capture pass, once per main-loop turn, so that a session a client replaced within
    /// the turn (the portal restarting a capture) is no change. The sharing indicator needs it:
    /// on an idle screen nothing else repaints to show or hide it.
    pub fn on_capture_sessions_changed(&mut self) {
        self.ui_sharing_changed();
        self.ipc_capture_changed();
    }

    /// The config file was read again (`reload_config`: the file changed, `reload-config`),
    /// with `result` saying whether it was applied or why not (the previous config then stays).
    pub fn on_config_reloaded(&mut self, result: &Result<(), String>) {
        self.release_binds.clear();
        self.tap_bind = None;
        self.cancel_chord_capture("configuration reloaded");
        self.ipc_config_reloaded(result);
        self.effects_client_config_changed();
    }

    /// The blur request a client made through `ext-background-effect-v1` or KDE's blur protocol
    /// became current with a commit (or was removed by one). Called from `CompositorHandler::commit`.
    /// Bodies: a repaint of what shows the surface (EFX.5); the window's (or the layer's) IPC object
    /// says whether its blur comes from the client now (`effects.blur`), so it is rebuilt. The
    /// backdrop itself needs no invalidation: the list builder reads the committed request afresh
    /// for every list, and a region that changed changes the backdrop's shape, which is part of
    /// what the context damages and re-blurs (EFX.8).
    pub fn on_client_blur_changed(&mut self, surface: &WlSurface) {
        if self.layer_for_surface(surface).is_some() {
            self.ipc.touch(skarn_ipc::Topic::Layers);
        } else if let Some(window) = self.window_for_surface_tree(surface) {
            self.ipc.touch_window(&window);
        }
        self.schedule_repaint_for_surface(surface);
    }

    /// The configuration was reloaded: `[blur] enabled` and `client_requests` decide whether
    /// `ext-background-effect-v1` advertises `blur`, sent to every bound manager when it changed
    /// (contract §7.1). Requests are kept while it is off and apply again when it returns, so a
    /// change repaints everything.
    fn effects_client_config_changed(&mut self) {
        let allowed = crate::effects::client::client_requests_allowed(&self.config.blur);
        if self.background_effect.set_blur_capability(allowed) {
            self.schedule_repaint_all();
        }
    }

    /// A reload changed something of the panel's: `[general] panel`, `[panel]`, the panel's
    /// `[decorations]` colours, or the `[idle]` and `[lock]` keys the panel and its helpers use,
    /// by class as `diff` says (04 §1.6, contract A24). Called by [`Skarn::apply_panel_config`]
    /// once per reload that changed any of them, after the rest of the config was applied and
    /// with the new values already in [`Skarn::panel`]. Bodies: the helpers switched on and off and their `Config` (CORE.2), the
    /// helper's pictures dropped and the wallpapers looked at again (CORE.3), the
    /// surfaces, theme, zone and clock (KIT.7), the bar's contents (CMP.1); each returns at once
    /// while the panel is off, unless `diff.enabled` switched it.
    pub fn on_panel_config_changed(&mut self, diff: &crate::panel::config::PanelConfigDiff) {
        self.panel_core_config_changed(diff);
        self.panel_images_config_changed(diff);
        self.panel_host_config_changed(diff);
        self.panel_ui_config_changed(diff);
    }

    /// The clipboard (never the primary selection) has a new owner, or none. Called from
    /// `SelectionHandler::new_selection` for a Wayland client's selection (`wl_data_device`, ext-
    /// and wlr-data-control), from the XWM's `new_selection` and `cleared_selection` for an X
    /// client's, and from [`Skarn::set_owned_selection`] and the functions that restore or clear
    /// Skarn's own ([`crate::selection`]). Bodies: the panel's clipboard feed (CORE.4), which
    /// returns at once while the panel is off.
    pub fn on_clipboard_changed(&mut self, owner: &ClipboardOwner) {
        self.panel_clipboard_changed(owner);
    }

    /// A service of the panel helper changed state (`Ready`, `Taken` by another program,
    /// `Unavailable`, …; contract A24). Called by [`Skarn::panel_refresh`] when the helper
    /// reports a state that differs from the last one, with the new state already in
    /// `self.panel.core.services`; likewise for skarn-auth's `Pam` and `Polkit`, in
    /// `self.panel.core.auth.services` (CORE.5). Only while the panel is on. Bodies: the
    /// components' "Handled by another program" (CMP.1).
    pub fn on_panel_service_changed(
        &mut self,
        service: skarn_panel_proto::panel::Service,
        state: &skarn_panel_proto::panel::ServiceState,
    ) {
        self.panel_ui_service_changed(service, state);
    }

    /// IPC connection `conn` closed (the peer went away, a limit closed it, the IPC was switched
    /// off or Skarn exits), after its pending replies were dropped. Whatever the connection held
    /// goes with it: its idle inhibitor (WM.15), its screenshots (SHOT.4), its held synthetic keys
    /// and buttons (IPC.9), its colour or window picker (IPC.15). Called by the IPC server
    /// ([`crate::ipc::server`]) once per connection.
    pub fn on_ipc_connection_closed(&mut self, conn: crate::ipc::ConnId) {
        if self.ipc.chord_capture.as_ref().is_some_and(|capture| capture.owner == conn) { self.cancel_chord_capture("connection closed"); }
        self.output_preview_connection_closed(conn);
        if self.ui.identify.owner == Some(conn) { self.clear_identify(); }
        self.synthetic_ipc_closed(conn);
        self.screenshot_connection_closed(conn.0);
        self.idle_ipc_closed(conn);
        self.ipc_pick_connection_closed(conn);
    }

    /// A screenshot was delivered (its file written, its fd written and closed, its pixels
    /// ready), whoever asked for it: a bind, the IPC's `screenshot` action or method. Called once
    /// per finished screenshot by the screenshot tool ([`crate::screenshot`]) before the one who
    /// asked gets the reply; never for a cancelled or failed one. `taken` has no OCR text and no
    /// pixels: the IPC turns it into the `screenshot-taken` event (S1.IPC.15).
    pub fn on_screenshot_taken(&mut self, taken: &crate::screenshot::ScreenshotTaken) {
        self.ipc_screenshot_taken(taken);
    }
}

#[cfg(test)]
mod tests {
    use super::WindowChange;

    #[test]
    fn window_change_bits_are_distinct() {
        let all: Vec<WindowChange> = WindowChange::all().iter().collect();
        assert_eq!(all.len(), 11);
        for (index, change) in all.iter().enumerate() {
            assert_eq!(change.bits().count_ones(), 1, "{change:?} is one bit");
            for other in &all[index + 1..] {
                assert!(!change.intersects(*other), "{change:?} and {other:?} share a bit");
            }
        }
    }
}
