//! What the display's list builder takes from the animations for one frame ([`AnimScene`]).

use std::{rc::Rc, time::Duration};

use smithay::{
    backend::renderer::element::Element,
    desktop::Window,
    output::Output,
    utils::{Logical, Point, Scale},
};

use super::{element::AnimatedElement, Anim, Rect};
use crate::backend::render_elements::SkarnRenderElement;

/// The animations as one frame sees them: the state and the instant the frame is for (its
/// target time, so the picture does not depend on when the frame happened to be built).
pub struct AnimScene<'a> {
    pub anim: &'a Anim,
    pub now: Duration,
    frame: usize,
}

impl<'a> AnimScene<'a> {
    /// The scene of the next frame to draw.
    pub fn new(anim: &'a Anim, now: Duration) -> AnimScene<'a> {
        AnimScene {
            anim,
            now,
            frame: anim.next_frame(),
        }
    }

    /// `group`, the elements of `window`, drawn the way the animations have it: through the map of
    /// its own animation and of its output's slide. Unchanged when it is not animating.
    ///
    /// `frame` is the window's frame in the layout (global logical pixels), `origin` its output's
    /// corner and `width` the output's width (logical). A blurred backdrop of the window is left
    /// out meanwhile: it would blur where the window is not.
    #[allow(clippy::too_many_arguments)]
    pub fn wrap_window(
        &self,
        window: &Window,
        output: &Output,
        group: Vec<SkarnRenderElement>,
        frame: Rect,
        origin: Point<i32, Logical>,
        scale: Scale<f64>,
        width: i32,
    ) -> Vec<SkarnRenderElement> {
        let width = f64::from(width) * scale.x;
        let origin = (f64::from(origin.x), f64::from(origin.y));
        let xf = self.anim.window_xf(window, &output.name(), self.now, frame, origin, scale.x, width);
        if xf.is_none() {
            return self.fade_popups(group);
        }
        match xf {
            Some(xf) => group
                .into_iter()
                .filter(|element| !matches!(element, SkarnRenderElement::Backdrop(_)))
                .map(|element| SkarnRenderElement::Animated(AnimatedElement::new(Rc::new(element), xf, self.frame)))
                .collect(),
            None => group,
        }
    }

    /// `group` with the popups that are still fading in drawn at their opacity.
    fn fade_popups(&self, group: Vec<SkarnRenderElement>) -> Vec<SkarnRenderElement> {
        let none = smithay::utils::Rectangle::default();
        group
            .into_iter()
            .map(|element| match self.anim.popup_alpha(element.id(), self.now) {
                Some(alpha) => SkarnRenderElement::Animated(AnimatedElement::new(
                    Rc::new(element),
                    crate::render::Xf::fade(none, alpha),
                    self.frame,
                )),
                None => element,
            })
            .collect()
    }

    /// The groups of the ghosts on `output`, front to back, each with the window it was.
    /// A ghost whose window is on screen again (`live`) is left out: the window shows itself.
    pub fn ghost_groups(
        &self,
        output: &Output,
        scale: Scale<f64>,
        width: i32,
        live: &[&Window],
    ) -> Vec<(Window, Vec<SkarnRenderElement>)> {
        let width = f64::from(width) * scale.x;
        let mut ghosts = self.anim.ghosts(&output.name(), self.now, scale.x, width);
        // The newest in front.
        ghosts.reverse();
        ghosts
            .into_iter()
            .filter(|(ghost, _)| !live.contains(&&ghost.window))
            .map(|(ghost, xf)| {
                let group = ghost
                    .elements
                    .iter()
                    .map(|element| {
                        SkarnRenderElement::Animated(AnimatedElement::new(Rc::clone(element), xf, self.frame))
                    })
                    .collect();
                (ghost.window.clone(), group)
            })
            .collect()
    }
}
