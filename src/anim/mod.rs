//! Animations: the windows and workspaces of the display move, grow, fade and slide instead of
//! jumping (`docs/ANIMATIONS.md`).
//!
//! Layout is never animated, only what the display shows. A window is mapped, moved, resized or
//! unmapped at once, the keyboard and the pointer go to the new state at once, and the clients are
//! told nothing: the animation is a different way to draw the frames in between. The design has
//! four parts:
//!
//! * [`engine`]: easing curves and [`Tween`]s, pure functions of a monotonic time. They are
//!   sampled at the *target time of the frame* being built, so nothing depends on how often
//!   frames come.
//! * [`model`]: the rules (where a rectangle is `e` of the way, which way a workspace switch
//!   slides, when a resize animation is over) as plain functions and small state machines.
//! * [`Anim`] (this file): what is animating, per window, per output and per ghost, and the
//!   questions the list builder asks: which map ([`Xf`]) a window is drawn through now, which
//!   ghosts to add, whether anything is still moving.
//! * [`element`] and `render::xform`: a render element that draws another one through a map, with
//!   its opacity, and the frame state that makes the clip, the shadow and the blending follow it.
//!
//! A **ghost** is what stays on the display after its window is gone from the layout: a closed
//! window, a minimized one on its way to the panel, a workspace that was switched away from. It is
//! the list of render elements the window had, built when it left (they hold their own textures
//! and buffers, so the window can be destroyed meanwhile), drawn for the duration of the animation
//! and dropped with it, which is also when the client's buffer is released.
//!
//! **Idle costs nothing**: [`Anim::is_active_on`] is false whenever no animation is running, and
//! the pacing only asks for another frame while it is true.

pub mod config;
pub mod element;
pub mod engine;
pub mod hooks;
pub mod model;
mod scene;

use std::{cell::Cell, rc::Rc, time::Duration};

use smithay::{backend::renderer::element::Id, desktop::Window};

pub use self::{
    config::{AnimConfig, Kind},
    element::AnimatedElement,
    engine::{Curve, Tween},
    model::{FrameAnim, Phase, Rect},
    scene::AnimScene,
};
use crate::{backend::render_elements::SkarnRenderElement, render::Xf};

/// The elements a ghost draws.
pub type GhostElements = Vec<Rc<SkarnRenderElement>>;

/// The most ghosts at once; the oldest give way. A ghost holds the buffers of its window's
/// surfaces, so this caps the memory animations can hold.
pub const MAX_GHOSTS: usize = 48;

/// How long the picture of a window that was asked to close is kept for its closing animation.
pub const CLOSING_KEPT: Duration = Duration::from_secs(3);

/// What a window being on screen is doing.
#[derive(Clone, Debug)]
enum LiveKind {
    /// Fading in and growing; `fade_only` for a window that covers its output.
    Open { fade_only: bool, tween: Tween },
    /// Coming back from its panel button (`button` in global logical pixels).
    Restore { button: Rect, tween: Tween },
    /// Its frame moving to a new place.
    Frame(FrameAnim),
}

#[derive(Clone, Debug)]
struct Live<W> {
    window: W,
    output: String,
    kind: LiveKind,
}

/// What a ghost is doing.
#[derive(Clone, Debug)]
enum GhostKind {
    /// Fading out and shrinking where it was.
    Close { fade_only: bool, tween: Tween },
    /// Flying to its panel button (output-local logical pixels).
    Fly { button: Rect, tween: Tween },
    /// Sliding sideways, in output widths from where it rests.
    Slide { tween: Tween },
}

/// What remains of a window that left the layout.
#[derive(Debug)]
pub struct Ghost<W, G> {
    pub window: W,
    output: String,
    /// The scale the elements were made at: a ghost is dropped if the output's changes.
    scale: f64,
    pub elements: G,
    /// Where the window's frame was, output-local physical pixels.
    frame: Rect,
    kind: GhostKind,
}

impl<W, G> Ghost<W, G> {
    fn end(&self) -> Duration {
        match &self.kind {
            GhostKind::Close { tween, .. } | GhostKind::Fly { tween, .. } | GhostKind::Slide { tween } => tween.end(),
        }
    }
}

/// An output sliding its windows in.
#[derive(Clone, Debug)]
struct Slide {
    output: String,
    /// `1`: the new workspace comes in from the right.
    direction: i32,
    tween: Tween,
}

impl Slide {
    /// Where the windows are, in output widths from their places (0 when settled).
    fn offset(&self, now: Duration) -> f64 {
        f64::from(self.direction) * (1.0 - self.tween.value(now))
    }
}

/// A window that left a hidden workspace, waiting for the rest of the switch to be known.
#[derive(Debug)]
pub struct Pending<W, G> {
    pub window: W,
    pub output: String,
    pub scale: f64,
    pub elements: G,
    pub frame: Rect,
    /// Where it was, in output widths (non-zero when it was itself still sliding in).
    pub offset: f64,
}

/// What animated since the compositor started, for the test verb and the docs' numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Animations begun.
    pub started: u64,
    /// Animations that ran to their end (or were cut short by the user's next action).
    pub finished: u64,
    /// Frames built with at least one animated element.
    pub frames: u64,
}

/// The animation state of the display.
pub struct Anim<W = Window, G = GhostElements> {
    config: AnimConfig,
    live: Vec<Live<W>>,
    ghosts: Vec<Ghost<W, G>>,
    slides: Vec<Slide>,
    /// Popups fading in, by the id of their surface's elements.
    popups: Vec<(Id, String, Tween)>,
    pending: Vec<Pending<W, G>>,
    /// Windows that stay where they are while their output slides (a window that is on every
    /// workspace): `(output, window)`, for the slide that runs.
    still: Vec<(String, W)>,
    /// The same for the switch that is being put together ([`Anim::hold_still`]).
    still_pending: Vec<(String, W)>,
    /// Pictures of windows that were asked to close, with when: a client that goes away without
    /// destroying its surface first has nothing left to draw by the time it is gone.
    closing: Vec<(Duration, Pending<W, G>)>,
    /// The direction the user asked a workspace switch for, while one is applied.
    hint: Option<i32>,
    stats: Cell<Stats>,
    /// Numbers the frames that draw animated elements (their commit counters).
    frame: Cell<usize>,
}

impl<W: PartialEq + Clone, G> Default for Anim<W, G> {
    fn default() -> Self {
        Anim::new(AnimConfig::default())
    }
}

impl<W, G> std::fmt::Debug for Anim<W, G> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Anim")
            .field("live", &self.live.len())
            .field("ghosts", &self.ghosts.len())
            .field("slides", &self.slides.len())
            .finish()
    }
}

impl<W: PartialEq + Clone, G> Anim<W, G> {
    pub fn new(config: AnimConfig) -> Self {
        Anim {
            config,
            live: Vec::new(),
            ghosts: Vec::new(),
            slides: Vec::new(),
            popups: Vec::new(),
            pending: Vec::new(),
            still: Vec::new(),
            still_pending: Vec::new(),
            closing: Vec::new(),
            hint: None,
            stats: Cell::new(Stats::default()),
            frame: Cell::new(0),
        }
    }

    pub fn config(&self) -> &AnimConfig {
        &self.config
    }

    /// Takes a new configuration (a reload). Turning animations off ends the running ones at once;
    /// anything else lets them finish with the timing they started with. Returns whether the
    /// display has to be redrawn because animations were cut short.
    pub fn set_config(&mut self, config: AnimConfig) -> bool {
        let cut = !config.enabled || config.speed <= 0.0;
        self.config = config;
        if cut && self.is_active() {
            self.clear();
            return true;
        }
        false
    }

    /// Ends every animation where it stands (the final state shows from the next frame).
    pub fn clear(&mut self) {
        let ended = self.count();
        self.bump_finished(ended as u64);
        self.live.clear();
        self.ghosts.clear();
        self.slides.clear();
        self.popups.clear();
        self.pending.clear();
        self.closing.clear();
    }

    /// How long and how `kind` animates now, `None` for instant.
    pub fn timing(&self, kind: Kind) -> Option<(Duration, Curve)> {
        self.config.timing(kind)
    }

    pub fn stats(&self) -> Stats {
        self.stats.get()
    }

    fn bump_started(&self) {
        let mut stats = self.stats.get();
        stats.started += 1;
        self.stats.set(stats);
    }

    fn bump_finished(&self, by: u64) {
        let mut stats = self.stats.get();
        stats.finished += by;
        self.stats.set(stats);
    }

    /// Whether anything is animating.
    pub fn is_active(&self) -> bool {
        self.count() > 0
    }

    /// Whether anything animating is on `output`: the pacing keeps drawing frames for it.
    pub fn is_active_on(&self, output: &str) -> bool {
        self.live.iter().any(|live| live.output == output)
            || self.ghosts.iter().any(|ghost| ghost.output == output)
            || self.slides.iter().any(|slide| slide.output == output)
            || self.popups.iter().any(|(_, popup_output, _)| popup_output == output)
    }

    /// How many animations run (windows, ghosts and slides).
    pub fn count(&self) -> usize {
        self.live.len() + self.ghosts.len() + self.slides.len() + self.popups.len()
    }

    /// How many ghosts are held.
    pub fn ghost_count(&self) -> usize {
        self.ghosts.len()
    }

    // ---- starting animations -----------------------------------------------------------------

    fn drop_live(&mut self, window: &W) {
        let before = self.live.len();
        self.live.retain(|live| live.window != *window);
        self.bump_finished((before - self.live.len()) as u64);
    }

    /// `window` appeared on `output`.
    pub fn window_opened(&mut self, window: W, output: &str, fade_only: bool, now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Open) else {
            return false;
        };
        self.drop_live(&window);
        self.bump_started();
        self.live.push(Live {
            window,
            output: output.to_owned(),
            kind: LiveKind::Open {
                fade_only,
                tween: Tween::new(0.0, 1.0, now, duration, curve),
            },
        });
        true
    }

    /// A popup whose surface's elements are `id` appeared on `output`: it fades in.
    pub fn popup_opened(&mut self, id: Id, output: &str, now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Popup) else {
            return false;
        };
        self.bump_started();
        self.popups.push((id, output.to_owned(), Tween::new(0.0, 1.0, now, duration, curve)));
        if self.popups.len() > 64 {
            self.popups.remove(0);
        }
        true
    }

    /// The opacity of the popup `id` at `now`, while it fades in.
    pub fn popup_alpha(&self, id: &Id, now: Duration) -> Option<f32> {
        let (_, _, tween) = self.popups.iter().find(|(popup, _, _)| popup == id)?;
        (!tween.finished(now)).then(|| tween.value(now).clamp(0.0, 1.0) as f32)
    }

    /// `window`, back from its panel button `button` (global logical pixels).
    pub fn window_restored(&mut self, window: W, output: &str, button: Rect, now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Minimize) else {
            return false;
        };
        self.drop_live(&window);
        self.bump_started();
        self.live.push(Live {
            window,
            output: output.to_owned(),
            kind: LiveKind::Restore {
                button,
                tween: Tween::new(0.0, 1.0, now, duration, curve),
            },
        });
        true
    }

    /// `window`'s frame goes from `from` to `to` (global logical pixels); `client` is the size
    /// its client was asked for. A frame already moving turns around from where it is.
    pub fn frame_changed(&mut self, window: &W, output: &str, from: Rect, to: Rect, client: (i32, i32), now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Maximize) else {
            return false;
        };
        if from.is_empty() || to.is_empty() || from == to {
            return false;
        }
        if let Some(live) = self.live.iter_mut().find(|live| live.window == *window) {
            if let LiveKind::Frame(anim) = &mut live.kind {
                anim.retarget(now, to, client, duration, curve);
                return true;
            }
        }
        self.drop_live(window);
        self.bump_started();
        self.live.push(Live {
            window: window.clone(),
            output: output.to_owned(),
            kind: LiveKind::Frame(FrameAnim::new(from, to, client, now, duration, curve)),
        });
        true
    }

    fn push_ghost(&mut self, ghost: Ghost<W, G>) {
        self.bump_started();
        self.ghosts.push(ghost);
        if self.ghosts.len() > MAX_GHOSTS {
            let drop = self.ghosts.len() - MAX_GHOSTS;
            self.ghosts.drain(..drop);
            self.bump_finished(drop as u64);
        }
    }

    /// The window `window` closed: `elements` (made at `scale`) fade out around its `frame`
    /// (output-local physical pixels).
    #[allow(clippy::too_many_arguments)]
    pub fn window_closed(&mut self, window: W, output: &str, scale: f64, elements: G, frame: Rect, fade_only: bool, now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Close) else {
            return false;
        };
        self.drop_live(&window);
        self.push_ghost(Ghost {
            window,
            output: output.to_owned(),
            scale,
            elements,
            frame,
            kind: GhostKind::Close {
                fade_only,
                tween: Tween::new(0.0, 1.0, now, duration, curve),
            },
        });
        true
    }

    /// `window` was minimized: `elements` fly from `frame` to `button` (output-local logical).
    #[allow(clippy::too_many_arguments)]
    pub fn window_minimized(&mut self, window: W, output: &str, scale: f64, elements: G, frame: Rect, button: Rect, now: Duration) -> bool {
        let Some((duration, curve)) = self.timing(Kind::Minimize) else {
            return false;
        };
        self.drop_live(&window);
        self.push_ghost(Ghost {
            window,
            output: output.to_owned(),
            scale,
            elements,
            frame,
            kind: GhostKind::Fly {
                button,
                tween: Tween::new(0.0, 1.0, now, duration, curve),
            },
        });
        true
    }

    // ---- workspace switches ------------------------------------------------------------------

    /// The direction the user asked the switch being applied for (`+1`, `-1`).
    pub fn set_hint(&mut self, hint: Option<i32>) {
        self.hint = hint;
    }

    pub fn hint(&self) -> Option<i32> {
        self.hint
    }

    /// Where `output`'s windows are in output widths (0 when it is not sliding).
    pub fn slide_offset(&self, output: &str, now: Duration) -> f64 {
        self.slides
            .iter()
            .find(|slide| slide.output == output)
            .map_or(0.0, |slide| slide.offset(now))
    }

    /// Keeps a window of the workspace being hidden until the switch is known.
    pub fn stash(&mut self, pending: Pending<W, G>) {
        self.pending.push(pending);
    }

    /// Keeps the picture of `pending.window`, which was asked to close, for [`Anim::take_closing`].
    pub fn stash_closing(&mut self, pending: Pending<W, G>, now: Duration) {
        self.closing.retain(|(_, kept)| kept.window != pending.window);
        self.closing.push((now, pending));
        if self.closing.len() > 8 {
            self.closing.remove(0);
        }
    }

    /// The picture stashed for `window`, if one was kept no more than [`CLOSING_KEPT`] ago.
    pub fn take_closing(&mut self, window: &W, now: Duration) -> Option<Pending<W, G>> {
        let at = self.closing.iter().position(|(_, kept)| kept.window == *window)?;
        let (since, pending) = self.closing.remove(at);
        (now.saturating_sub(since) <= CLOSING_KEPT).then_some(pending)
    }

    /// `window` stays on `output` through the switch that is being put together: if the output
    /// slides for it ([`Anim::slide`]), this window does not.
    pub fn hold_still(&mut self, output: &str, window: W) {
        self.still_pending.push((output.to_owned(), window));
    }

    /// Forgets what was stashed (a switch that does not slide).
    pub fn discard_pending(&mut self) {
        self.still_pending.clear();
        self.pending.clear();
    }

    /// Whether anything is stashed for `output`.
    pub fn has_pending(&self, output: &str) -> bool {
        self.pending.iter().any(|pending| pending.output == output)
    }

    /// The switch on `output` is `direction` (`1`: the new workspace comes from the right): the
    /// stashed windows of the old one slide out the other way, the windows on the output slide in.
    /// Returns whether it animates.
    pub fn slide(&mut self, output: &str, direction: i32, now: Duration) -> bool {
        let (held, other): (Vec<_>, Vec<_>) = std::mem::take(&mut self.still_pending)
            .into_iter()
            .partition(|(still_on, _)| still_on == output);
        self.still_pending = other;
        let Some((duration, curve)) = self.timing(Kind::Workspace).filter(|_| direction != 0) else {
            self.pending.retain(|pending| pending.output != output);
            return false;
        };
        self.still.retain(|(still_on, _)| still_on != output);
        self.still.extend(held);
        let (mine, other): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|pending| pending.output == output);
        self.pending = other;
        // What was still sliding in goes the way it was going; a slide that was cut by this one
        // continues from where it stands (the windows it moved are the stash).
        for pending in mine {
            let from = pending.offset;
            self.push_ghost(Ghost {
                window: pending.window,
                output: pending.output,
                scale: pending.scale,
                elements: pending.elements,
                frame: pending.frame,
                kind: GhostKind::Slide {
                    tween: Tween::new(from, -f64::from(direction), now, duration, curve),
                },
            });
        }
        self.slides.retain(|slide| slide.output != output);
        self.bump_started();
        self.slides.push(Slide {
            output: output.to_owned(),
            direction,
            tween: Tween::new(0.0, 1.0, now, duration, curve),
        });
        true
    }

    /// Drops what belongs to `output` (it was unplugged).
    pub fn output_removed(&mut self, output: &str) {
        let before = self.count();
        self.live.retain(|live| live.output != output);
        self.ghosts.retain(|ghost| ghost.output != output);
        self.slides.retain(|slide| slide.output != output);
        self.still.retain(|(still_on, _)| still_on != output);
        self.popups.retain(|(_, popup_output, _)| popup_output != output);
        self.pending.retain(|pending| pending.output != output);
        self.bump_finished((before - self.count()) as u64);
    }

    /// Drops everything about `window` that is not a ghost (it is going away for good).
    pub fn forget(&mut self, window: &W) {
        self.still.retain(|(_, held)| held != window);
        self.still_pending.retain(|(_, held)| held != window);
        self.drop_live(window);
    }

    // ---- time --------------------------------------------------------------------------------

    /// Removes what ended by `now`. `committed` says how large a window's last buffer is (`None`
    /// for a window that is gone). Returns whether anything ended: the frame that follows shows
    /// the settled state.
    pub fn prune(&mut self, now: Duration, committed: impl Fn(&W) -> Option<(i32, i32)>) -> bool {
        let before = self.count();
        self.live.retain(|live| match &live.kind {
            LiveKind::Open { tween, .. } | LiveKind::Restore { tween, .. } => !tween.finished(now),
            LiveKind::Frame(anim) => match committed(&live.window) {
                Some(size) => anim.phase(now, size) != Phase::Done,
                None => false,
            },
        });
        self.ghosts.retain(|ghost| now < ghost.end());
        self.closing.retain(|(since, _)| now.saturating_sub(*since) <= CLOSING_KEPT);
        self.slides.retain(|slide| !slide.tween.finished(now));
        if !self.still.is_empty() {
            let slides = &self.slides;
            self.still.retain(|(still_on, _)| slides.iter().any(|slide| slide.output == *still_on));
        }
        self.popups.retain(|(_, _, tween)| !tween.finished(now));
        let ended = before - self.count();
        self.bump_finished(ended as u64);
        ended > 0
    }

    // ---- what the list builder asks ----------------------------------------------------------

    /// Whether `window`'s frame is moving: it is not drawn as a covering window meanwhile (the
    /// desktop shows around the growing frame).
    pub fn blocks_cover(&self, window: &W) -> bool {
        self.live
            .iter()
            .any(|live| live.window == *window && matches!(live.kind, LiveKind::Frame(_)))
    }

    /// Whether `window` is animating itself (not counting a slide of its output).
    pub fn is_animating(&self, window: &W) -> bool {
        self.live.iter().any(|live| live.window == *window)
    }

    /// Whether the output slides its windows now.
    pub fn is_sliding(&self, output: &str) -> bool {
        self.slides.iter().any(|slide| slide.output == output)
    }

    /// The map `window` is drawn through at `now`, or `None` when it is drawn as it is.
    ///
    /// `frame` is the window's frame as the layout has it now (global logical pixels, the
    /// decoration included) and `origin` the output's corner in the same space. The result is in
    /// output-local physical pixels at `scale`; `width` is the output's width in them.
    #[allow(clippy::too_many_arguments)]
    pub fn window_xf(&self, window: &W, output: &str, now: Duration, frame: Rect, origin: (f64, f64), scale: f64, width: f64) -> Option<Xf> {
        let mut dst = frame;
        let mut alpha = 1.0;
        let mut moved = false;
        if let Some(live) = self.live.iter().find(|live| live.window == *window) {
            moved = true;
            match &live.kind {
                LiveKind::Open { fade_only, tween } => {
                    (dst, alpha) = model::pop(frame, tween.value(now), true, *fade_only);
                }
                LiveKind::Restore { button, tween } => {
                    (dst, alpha) = model::fly(frame, *button, 1.0 - tween.value(now));
                }
                LiveKind::Frame(anim) => {
                    dst = anim.frame(now);
                }
            }
        }
        let still = self.still.iter().any(|(still_on, held)| still_on == output && held == window);
        let shift = if still { 0.0 } else { self.slide_offset(output, now) * width };
        if !moved && shift == 0.0 {
            return None;
        }
        let to_phys = |rect: Rect| {
            smithay::utils::Rectangle::<f64, smithay::utils::Physical>::new(
                ((rect.x - origin.0) * scale, (rect.y - origin.1) * scale).into(),
                (rect.w * scale, rect.h * scale).into(),
            )
        };
        let src = to_phys(frame);
        let mut dst = to_phys(dst);
        dst.loc.x += shift;
        let xf = Xf::new(src, dst, alpha as f32);
        (!xf.is_identity()).then_some(xf)
    }

    /// The ghosts of `output` with the maps they are drawn through at `now`, oldest first.
    /// `scale` is the output's; a ghost made at another scale is skipped (and dropped at the next
    /// prune by its end). `width` is the output's width in physical pixels.
    pub fn ghosts(&self, output: &str, now: Duration, scale: f64, width: f64) -> Vec<(&Ghost<W, G>, Xf)> {
        self.ghosts
            .iter()
            .filter(|ghost| ghost.output == output && (ghost.scale - scale).abs() < 1e-9)
            .map(|ghost| {
                let reference = smithay::utils::Rectangle::<f64, smithay::utils::Physical>::new(
                    (ghost.frame.x, ghost.frame.y).into(),
                    (ghost.frame.w, ghost.frame.h).into(),
                );
                let (dst, alpha, shift) = match &ghost.kind {
                    GhostKind::Close { fade_only, tween } => {
                        let (rect, alpha) = model::pop(ghost.frame, tween.value(now), false, *fade_only);
                        (rect, alpha, 0.0)
                    }
                    GhostKind::Fly { button, tween } => {
                        let button = Rect::new(button.x * scale, button.y * scale, button.w * scale, button.h * scale);
                        let (rect, alpha) = model::fly(ghost.frame, button, tween.value(now));
                        (rect, alpha, 0.0)
                    }
                    GhostKind::Slide { tween } => (ghost.frame, 1.0, tween.value(now) * width),
                };
                let dst = smithay::utils::Rectangle::<f64, smithay::utils::Physical>::new(
                    (dst.x + shift, dst.y).into(),
                    (dst.w, dst.h).into(),
                );
                (ghost, Xf::new(reference, dst, alpha as f32))
            })
            .collect()
    }

    /// Counts a frame drawn with animated elements and numbers it.
    pub fn next_frame(&self) -> usize {
        let n = self.frame.get().wrapping_add(1);
        self.frame.set(n);
        let mut stats = self.stats.get();
        stats.frames += 1;
        self.stats.set(stats);
        n
    }
}

#[cfg(test)]
mod tests;
