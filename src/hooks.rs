//! Cross-subsystem notifications.
//!
//! An event several subsystems care about (a window closing for good, an output appearing or
//! going away) is reported by its event site calling one hook here, exactly once, and each
//! subsystem adds one line to the hook's body. Event sites never reach into another
//! subsystem's state, and a subsystem never has to know every place an event comes from.
//!
//! Changes only one subsystem cares about stay direct calls at their sites: a title change or a
//! first buffer only concerns the toplevel list, so those sites call
//! [`CaptureState::toplevels_changed`](crate::capture::CaptureState::toplevels_changed) themselves.

use smithay::{desktop::Window, output::Output};

use crate::state::Skarn;

impl Skarn {
    /// A toplevel (xdg or X11) is gone for good: its client destroyed it, the X11 window was
    /// unmapped or destroyed, or XWayland exited. Called from `toplevel_destroyed`,
    /// `remove_x11_window` and the XWayland exit loop once the window has left the space and
    /// [`Skarn::minimized`], for windows in either. X11 menus and tooltips (override-redirect
    /// windows) come through here as well when they go.
    pub fn on_window_closed(&mut self, window: &Window) {
        self.capture.toplevels_changed();
        self.ui_window_closed(window);
        self.portal_window_closed(window);
    }

    /// A new output is up: called at the end of a successful `connector_connected` (after
    /// `initialize_output`), never for an output whose initialisation failed and whose global
    /// was removed again. Also reached when `enabled = true` re-enables an output.
    pub fn on_output_added(&mut self, output: &Output) {
        self.portal.output_added(output);
    }

    /// An output is about to be removed (start of `remove_output`; also for `enabled = false`).
    pub fn on_output_removed(&mut self, output: &Output) {
        self.capture.output_removed(output);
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
    }

    /// The set of image capture sessions changed (created, stopped or destroyed; not cursor
    /// sessions or thumbnails). Called from Skarn's `CaptureHandler::capture_sessions_changed`
    /// by the capture pass, once per main-loop turn, so that a session a client replaced within
    /// the turn (the portal restarting a capture) is no change. The sharing indicator needs it:
    /// on an idle screen nothing else repaints to show or hide it.
    pub fn on_capture_sessions_changed(&mut self) {
        self.ui_sharing_changed();
    }
}
