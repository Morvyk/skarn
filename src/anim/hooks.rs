//! Where the compositor tells the animations what happened, and where they ask it for what only
//! it knows (a window's frame, its panel button, the elements it is drawn with).
//!
//! None of these changes the layout or tells a client anything. They run in the same turn as the
//! change they follow, before the next frame is built, and each one is a few lines: ask for the
//! timing (instant ends it there), take what the animation needs, hand it over.

use std::{rc::Rc, time::Duration};

use smithay::{
    desktop::Window,
    output::Output,
    utils::{IsAlive, Logical, Rectangle, Scale},
};

use super::{model, Anim, GhostElements, Kind, Pending, Rect};
use crate::{
    backend::{
        device::OutputId,
        render_elements::{window_elements_at, OutputContent},
    },
    state::Skarn,
    window as win,
    workspace::model::WorkspaceId,
};

/// The size of the stand-in for a panel button when there is no panel: a small tab at the
/// bottom edge, in the middle.
const FALLBACK_BUTTON: (f64, f64) = (48.0, 32.0);

impl Skarn {
    /// The instant the animations are told about.
    pub(crate) fn anim_now(&self) -> Duration {
        self.clock.now().into()
    }

    /// The output `window` is mostly on.
    pub(crate) fn anim_output_of(&self, window: &Window) -> Option<Output> {
        let bbox = self.space.element_bbox(window)?;
        self.space
            .outputs()
            .filter_map(|output| {
                let area = self.space.output_geometry(output)?.intersection(bbox)?;
                Some((i64::from(area.size.w) * i64::from(area.size.h), output))
            })
            .max_by_key(|(area, _)| *area)
            .map(|(_, output)| output.clone())
    }

    /// `window`'s frame as the layout has it (global logical pixels): its decoration's, else its
    /// client's.
    pub(crate) fn anim_frame_of(&self, window: &Window) -> Option<Rect> {
        let frame = crate::backend::render_elements::decoration_frame(&self.decorations, &self.space, window)
            .map(|(rect, _)| rect)
            .or_else(|| self.space.element_geometry(window))?;
        Some(rect_of(frame))
    }

    /// The frame a window with the client area `client` will have in its state now.
    fn anim_frame_for(&self, window: &Window, client: Rectangle<i32, Logical>) -> Rect {
        let framed = win::wants_decorations(window) && !win::is_fullscreen(window) && !win::is_override_redirect(window);
        let frame = if framed {
            crate::decor::frame_rect(self.decorations.config(), client, win::is_maximized(window))
        } else {
            client
        };
        rect_of(frame)
    }

    /// The elements `window` is drawn with now, for a ghost, with its frame in output-local
    /// physical pixels and the scale they were made at. `None` when the window cannot be drawn
    /// (no output, no renderer, a dead surface).
    fn anim_build_ghost(&mut self, window: &Window, output: &Output) -> Option<(GhostElements, Rect, f64)> {
        if !window.alive() {
            return None;
        }
        let id = output.user_data().get::<OutputId>()?;
        let color = self.backend.output_color_state(output);
        let geometry = self.space.output_geometry(output)?;
        let location = self.space.element_location(window)?;
        let scale = Scale::from(output.current_scale().fractional_scale());
        let device = self.backend.devices.get_mut(&id.node)?;
        let mut content = OutputContent::default();
        let (elements, frame) = window_elements_at(
            window,
            location,
            &mut self.decorations,
            geometry,
            &mut device.renderer,
            scale,
            &color,
            &mut content,
        );
        if elements.is_empty() {
            return None;
        }
        let physical = Rect::new(
            f64::from(frame.loc.x - geometry.loc.x) * scale.x,
            f64::from(frame.loc.y - geometry.loc.y) * scale.y,
            f64::from(frame.size.w) * scale.x,
            f64::from(frame.size.h) * scale.y,
        );
        let elements: GhostElements = elements.into_iter().map(Rc::new).collect();
        Some((elements, physical, scale.x))
    }

    /// Where the panel's button for `window` is on `output` (output-local logical pixels), else a
    /// tab at the bottom edge, in the middle.
    fn anim_button_rect(&mut self, window: &Window, output: &Output) -> Rect {
        let key = win::app_id(window).trim().to_lowercase();
        if self.config.general.panel && !key.is_empty() {
            let wanted = format!("task:{key}");
            if let Some(anchor) = self
                .panel_anchors(&output.name())
                .into_iter()
                .find(|anchor| anchor.key == wanted)
            {
                return rect_of(anchor.rect);
            }
        }
        let size = self
            .space
            .output_geometry(output)
            .map(|geometry| geometry.size)
            .unwrap_or_default();
        Rect::new(
            f64::from(size.w) / 2.0 - FALLBACK_BUTTON.0 / 2.0,
            f64::from(size.h) - FALLBACK_BUTTON.1,
            FALLBACK_BUTTON.0,
            FALLBACK_BUTTON.1,
        )
    }

    // ---- the events --------------------------------------------------------------------------

    /// A window was listed (`on_window_opened`): it grows and fades in where it is, if it is on
    /// screen.
    pub(crate) fn anim_window_opened(&mut self, window: &Window) {
        if self.anim.timing(Kind::Open).is_none() {
            return;
        }
        if win::is_override_redirect(window) || !self.space.elements().any(|shown| shown == window) {
            return;
        }
        let Some(output) = self.anim_output_of(window) else {
            return;
        };
        // A window that covers its output only fades: nothing is drawn around it to scale into,
        // and the fade is all the direct scanout path has to give up.
        let covering = crate::shell::fullscreen_window(&output).as_ref() == Some(window);
        let now = self.anim_now();
        if self.anim.window_opened(window.clone(), &output.name(), covering, now) {
            self.schedule_repaint_output(&output);
        }
    }

    /// A window is about to leave the layout for good: what it shows fades out where it was.
    /// Called before it is unmapped, while its buffers are still its own.
    pub(crate) fn anim_window_closing(&mut self, window: &Window) {
        self.anim.forget(window);
        if self.anim.timing(Kind::Close).is_none() {
            return;
        }
        if win::is_override_redirect(window) || window.geometry().size.is_empty() {
            tracing::debug!(target: "skarn::anim", "no close animation: the window has no geometry");
            return;
        }
        if !self.space.elements().any(|shown| shown == window) {
            tracing::debug!(target: "skarn::anim", "no close animation: the window is not on screen");
            return;
        }
        let Some(output) = self.anim_output_of(window) else {
            tracing::debug!(target: "skarn::anim", "no close animation: no output");
            return;
        };
        let covering = crate::shell::fullscreen_window(&output).as_ref() == Some(window);
        let now = self.anim_now();
        let built = self.anim_build_ghost(window, &output);
        // A client that left without destroying its surface first: the picture from when it was
        // asked to close.
        let built = built.or_else(|| {
            let kept = self.anim.take_closing(window, now)?;
            Some((kept.elements, kept.frame, kept.scale))
        });
        let Some((elements, frame, scale)) = built else {
            tracing::debug!(target: "skarn::anim", "no close animation: the window cannot be drawn");
            return;
        };
        if self
            .anim
            .window_closed(window.clone(), &output.name(), scale, elements, frame, covering, now)
        {
            self.schedule_repaint_output(&output);
        }
    }

    /// A window was asked to close (`xdg_toplevel.close`): its picture is kept, in case the
    /// client goes away in a way that leaves nothing to draw.
    pub(crate) fn anim_close_requested(&mut self, window: &Window) {
        if self.anim.timing(Kind::Close).is_none() || win::is_override_redirect(window) {
            return;
        }
        let Some(output) = self.anim_output_of(window) else {
            return;
        };
        let Some((elements, frame, scale)) = self.anim_build_ghost(window, &output) else {
            return;
        };
        let now = self.anim_now();
        self.anim.stash_closing(
            Pending {
                window: window.clone(),
                output: output.name(),
                scale,
                elements,
                frame,
                offset: 0.0,
            },
            now,
        );
    }

    /// A popup of `parent` was created: it fades in.
    pub(crate) fn anim_popup_opened(&mut self, surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface, parent: &Window) {
        if self.anim.timing(Kind::Popup).is_none() {
            return;
        }
        let Some(output) = self.anim_output_of(parent) else {
            return;
        };
        let id = smithay::backend::renderer::element::Id::from_wayland_resource(surface);
        let now = self.anim_now();
        if self.anim.popup_opened(id, &output.name(), now) {
            self.schedule_repaint_output(&output);
        }
    }

    /// A window is about to be minimized: it flies to its panel button.
    pub(crate) fn anim_window_minimizing(&mut self, window: &Window) {
        self.anim.forget(window);
        if self.anim.timing(Kind::Minimize).is_none() {
            return;
        }
        if !self.space.elements().any(|shown| shown == window) {
            return;
        }
        let Some(output) = self.anim_output_of(window) else {
            return;
        };
        let button = self.anim_button_rect(window, &output);
        let Some((elements, frame, scale)) = self.anim_build_ghost(window, &output) else {
            return;
        };
        let now = self.anim_now();
        if self
            .anim
            .window_minimized(window.clone(), &output.name(), scale, elements, frame, button, now)
        {
            self.schedule_repaint_output(&output);
        }
    }

    /// A minimized window is back on screen: it flies from its panel button to its place.
    pub(crate) fn anim_window_restored(&mut self, window: &Window) {
        if self.anim.timing(Kind::Minimize).is_none() {
            return;
        }
        if !self.space.elements().any(|shown| shown == window) {
            return;
        }
        let Some(output) = self.anim_output_of(window) else {
            return;
        };
        let Some(origin) = self.space.output_geometry(&output).map(|geometry| geometry.loc) else {
            return;
        };
        let button = self.anim_button_rect(window, &output).moved(f64::from(origin.x), f64::from(origin.y));
        let now = self.anim_now();
        if self.anim.window_restored(window.clone(), &output.name(), button, now) {
            self.schedule_repaint_output(&output);
        }
    }

    /// The frame of `window` was asked to become the client area `client` (maximize, unmaximize,
    /// fullscreen): from `from`, its frame before the change.
    pub(crate) fn anim_frame_changed(&mut self, window: &Window, from: Option<Rect>, client: Rectangle<i32, Logical>) {
        if self.anim.timing(Kind::Maximize).is_none() {
            return;
        }
        let Some(from) = from else {
            return;
        };
        let Some(output) = self.anim_output_of(window) else {
            return;
        };
        let to = self.anim_frame_for(window, client);
        let now = self.anim_now();
        if self
            .anim
            .frame_changed(window, &output.name(), from, to, (client.size.w, client.size.h), now)
        {
            self.schedule_repaint_output(&output);
        }
    }

    // ---- workspace switches ------------------------------------------------------------------

    /// A window of the workspace being hidden on `output` is about to leave the space: its
    /// picture is kept until the switch is known (`anim_finish_switch`).
    pub(crate) fn anim_stash_hidden(&mut self, window: &Window, output_name: &str) {
        if self.anim.timing(Kind::Workspace).is_none() {
            return;
        }
        let Some(output) = self.output_named(output_name) else {
            return;
        };
        let now = self.anim_now();
        let offset = self.anim.slide_offset(output_name, now);
        let Some((elements, frame, scale)) = self.anim_build_ghost(window, &output) else {
            return;
        };
        self.anim.stash(Pending {
            window: window.clone(),
            output: output_name.to_owned(),
            scale,
            elements,
            frame,
            offset,
        });
    }

    /// The batch of workspace changes is applied: every output that hid one numbered workspace
    /// and showed another slides, the way the numbers go.
    pub(crate) fn anim_finish_switch(&mut self, hides: &[(WorkspaceId, String)], shows: &[(WorkspaceId, String)]) {
        let now = self.anim_now();
        for (hidden, output) in hides {
            let Some((shown, _)) = shows.iter().find(|(_, shown_on)| shown_on == output) else {
                continue;
            };
            let number = |id: WorkspaceId| self.workspaces.set.get(id).and_then(|ws| ws.number());
            let (old, new) = (number(*hidden), number(*shown));
            let direction = match (old, new) {
                (Some(old), Some(new)) if old != new => model::slide_direction(Some(old), Some(new), self.anim.hint()),
                _ => 0,
            };
            if self.anim.slide(output, direction, now) {
                if let Some(output) = self.output_named(output) {
                    self.schedule_repaint_output(&output);
                }
            }
        }
        self.anim.discard_pending();
    }

    /// `[animations]` changed.
    pub(crate) fn anim_apply_config(&mut self) {
        if self.anim.set_config(self.config.animations.clone()) {
            self.schedule_repaint_all();
        }
    }

    /// Ends the animations that ended by the frame being built for `target`, and answers whether
    /// anything did (the outputs are redrawn so that the last animated frame is replaced by the
    /// settled one on all of them).
    pub(crate) fn anim_prune(&mut self, target: Duration) -> bool {
        self.anim.prune(target, |window| {
            window
                .alive()
                .then(|| window.geometry().size)
                .map(|size| (size.w, size.h))
        })
    }

    /// The animation state for the test verb and `damage-stats`.
    pub(crate) fn anim_state(&self) -> &Anim {
        &self.anim
    }
}

fn rect_of(rect: Rectangle<i32, Logical>) -> Rect {
    Rect::new(
        f64::from(rect.loc.x),
        f64::from(rect.loc.y),
        f64::from(rect.size.w),
        f64::from(rect.size.h),
    )
}
