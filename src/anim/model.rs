//! The rules of the animations, without a renderer or a window in sight: where a rectangle is
//! `e` of the way, how a workspace switch picks its direction, and the state machine of a
//! window whose client has to answer a resize before the animation can end.

use std::time::Duration;

use super::engine::{Curve, Tween};

/// A rectangle in whatever unit the caller works in (logical pixels of the layout).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    /// `self` at `t == 0`, `to` at `t == 1`.
    pub fn lerp(self, to: Rect, t: f64) -> Rect {
        let mix = |a: f64, b: f64| a + (b - a) * t;
        Rect::new(mix(self.x, to.x), mix(self.y, to.y), mix(self.w, to.w), mix(self.h, to.h))
    }

    pub fn centre(self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    /// The same rectangle scaled by `factor` about its centre.
    pub fn scaled(self, factor: f64) -> Rect {
        let (cx, cy) = self.centre();
        Rect::new(cx - self.w * factor / 2.0, cy - self.h * factor / 2.0, self.w * factor, self.h * factor)
    }

    /// A rectangle of the size of `self` scaled by `factor`, centred on `(cx, cy)`.
    pub fn scaled_at(self, factor: f64, cx: f64, cy: f64) -> Rect {
        Rect::new(cx - self.w * factor / 2.0, cy - self.h * factor / 2.0, self.w * factor, self.h * factor)
    }

    pub fn is_empty(self) -> bool {
        !(self.w > 0.0 && self.h > 0.0)
    }

    pub fn moved(self, dx: f64, dy: f64) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// How much smaller than its place a window is when it begins to open or has finished closing.
pub const POP_SCALE: f64 = 0.9;
/// How opaque a minimizing window still is when it reaches the panel.
pub const MINIMIZE_END_ALPHA: f64 = 0.15;
/// The size a minimizing window shrinks to at its button, relative to the button.
pub const MINIMIZE_TO_BUTTON: f64 = 1.0;

/// Where a window is, and how visible, `e` (0 ..= 1, eased) of the way through opening
/// (`opening == true`) or closing, given the rectangle it rests in.
pub fn pop(frame: Rect, e: f64, opening: bool, fade_only: bool) -> (Rect, f64) {
    let e = if opening { e } else { 1.0 - e };
    let scale = if fade_only { 1.0 } else { POP_SCALE + (1.0 - POP_SCALE) * e };
    (frame.scaled(scale), e.clamp(0.0, 1.0))
}

/// Where a window flying between its place `frame` and its panel button `button` is, `e` of the
/// way from the place (`e == 0`) to the button (`e == 1`): the rectangle shrinks onto the
/// button's centre as it moves, and fades towards the end.
pub fn fly(frame: Rect, button: Rect, e: f64) -> (Rect, f64) {
    let (bx, by) = button.centre();
    let (fx, fy) = frame.centre();
    // The size follows the position a little ahead, so the window is small before it arrives.
    let shrink = 1.0 + (MINIMIZE_TO_BUTTON * button.w.max(1.0) / frame.w.max(1.0) - 1.0) * e;
    let shrink_h = 1.0 + (MINIMIZE_TO_BUTTON * button.h.max(1.0) / frame.h.max(1.0) - 1.0) * e;
    let w = frame.w * shrink;
    let h = frame.h * shrink_h;
    let cx = fx + (bx - fx) * e;
    let cy = fy + (by - fy) * e;
    let alpha = 1.0 - (1.0 - MINIMIZE_END_ALPHA) * e * e;
    (Rect::new(cx - w / 2.0, cy - h / 2.0, w, h), alpha)
}

/// The direction a workspace switch slides: `1` when the new workspace comes in from the right
/// (it is after the old one), `-1` from the left. `hint` is the direction the user asked for with
/// a relative reference (`+1`, `-1`), which wins: with `wrap` going forward from the last
/// workspace lands on the first, and that is still a step to the right. Without a hint the order
/// of the numbers decides. `0` means no slide (the same workspace, or a pair with no order).
pub fn slide_direction(old: Option<u32>, new: Option<u32>, hint: Option<i32>) -> i32 {
    if let Some(hint) = hint.filter(|hint| *hint != 0) {
        return hint.signum();
    }
    match (old, new) {
        (Some(old), Some(new)) if new > old => 1,
        (Some(old), Some(new)) if new < old => -1,
        _ => 0,
    }
}

/// The phase of a window animation that ends with the client's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The frame is moving.
    Running,
    /// The frame arrived but the client has not yet committed a buffer of the size it was
    /// asked for: the last buffer is shown stretched to the frame.
    Waiting,
    /// Over: the window is drawn as it is.
    Done,
}

/// How long the final frame is kept for a client that has not answered the resize: the animation
/// never waits for a slow client longer than this after it ended.
pub const CLIENT_GRACE: Duration = Duration::from_millis(250);

/// A window frame moving from one rectangle to another (maximize, unmaximize, fullscreen).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameAnim {
    pub from: Rect,
    pub to: Rect,
    tween: Tween,
    /// The size the client was asked for, which its buffer must reach, in logical pixels.
    pub client: (i32, i32),
}

impl FrameAnim {
    pub fn new(from: Rect, to: Rect, client: (i32, i32), now: Duration, duration: Duration, curve: Curve) -> FrameAnim {
        FrameAnim {
            from,
            to,
            tween: Tween::new(0.0, 1.0, now, duration, curve),
            client,
        }
    }

    /// Starts a new move from where this one is at `now` (the user changed their mind): the
    /// frame does not jump.
    pub fn retarget(&mut self, now: Duration, to: Rect, client: (i32, i32), duration: Duration, curve: Curve) {
        let here = self.frame(now);
        *self = FrameAnim::new(here, to, client, now, duration, curve);
    }

    /// The frame at `now`.
    pub fn frame(&self, now: Duration) -> Rect {
        self.from.lerp(self.to, self.tween.value(now))
    }

    /// Where the animation is at `now` given the size of the buffer the client last committed.
    /// The window is `Done` once the frame arrived and the client's size matches, or the grace
    /// period after the arrival passed (a client that never answers cannot hold it).
    pub fn phase(&self, now: Duration, committed: (i32, i32)) -> Phase {
        if !self.tween.finished(now) {
            return Phase::Running;
        }
        if committed == self.client || now >= self.tween.end() + CLIENT_GRACE {
            Phase::Done
        } else {
            Phase::Waiting
        }
    }

    /// When the animation certainly is over, whatever the client does.
    #[allow(dead_code)] // read by the tests of the hard timeout
    pub fn deadline(&self) -> Duration {
        self.tween.end() + CLIENT_GRACE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    const FRAME: Rect = Rect::new(100.0, 100.0, 400.0, 300.0);

    #[test]
    fn opening_grows_from_ninety_percent_and_fades_in() {
        let (start, alpha) = pop(FRAME, 0.0, true, false);
        assert_eq!(alpha, 0.0);
        assert!((start.w - 360.0).abs() < 1e-9 && (start.h - 270.0).abs() < 1e-9);
        assert_eq!(start.centre(), FRAME.centre());
        let (end, alpha) = pop(FRAME, 1.0, true, false);
        assert_eq!((end, alpha), (FRAME, 1.0));
    }

    #[test]
    fn closing_is_opening_backwards() {
        for step in 0..=10 {
            let e = f64::from(step) / 10.0;
            assert_eq!(pop(FRAME, e, false, false), pop(FRAME, 1.0 - e, true, false));
        }
    }

    #[test]
    fn a_covering_window_only_fades() {
        let (rect, alpha) = pop(FRAME, 0.3, true, true);
        assert_eq!(rect, FRAME);
        assert!((alpha - 0.3).abs() < 1e-9);
    }

    #[test]
    fn minimizing_flies_to_the_button_and_restoring_comes_back() {
        let button = Rect::new(900.0, 1040.0, 40.0, 32.0);
        let (start, a0) = fly(FRAME, button, 0.0);
        assert_eq!((start, a0), (FRAME, 1.0));
        let (end, a1) = fly(FRAME, button, 1.0);
        assert!((end.centre().0 - 920.0).abs() < 1e-9 && (end.centre().1 - 1056.0).abs() < 1e-9);
        assert!((end.w - 40.0).abs() < 1e-9 && (end.h - 32.0).abs() < 1e-9);
        assert!(a1 < 0.2);
        let (mid, _) = fly(FRAME, button, 0.5);
        assert!(mid.w < FRAME.w && mid.w > button.w);
    }

    #[test]
    fn the_direction_follows_the_order_of_the_numbers() {
        assert_eq!(slide_direction(Some(1), Some(3), None), 1);
        assert_eq!(slide_direction(Some(3), Some(1), None), -1);
        assert_eq!(slide_direction(Some(2), Some(2), None), 0);
        assert_eq!(slide_direction(None, Some(2), None), 0);
    }

    #[test]
    fn a_relative_step_wins_over_the_numbers_so_wrapping_keeps_going_the_same_way() {
        // 9 -> 1 by "+1" with wrap: still a step to the right.
        assert_eq!(slide_direction(Some(9), Some(1), Some(1)), 1);
        assert_eq!(slide_direction(Some(1), Some(9), Some(-1)), -1);
        assert_eq!(slide_direction(Some(1), Some(9), Some(0)), 1);
    }

    fn maximize(now: u64) -> FrameAnim {
        FrameAnim::new(
            Rect::new(200.0, 200.0, 800.0, 600.0),
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            (1920, 1050),
            ms(now),
            ms(200),
            Curve::Linear,
        )
    }

    #[test]
    fn the_frame_interpolates_and_ends_exactly_on_the_target() {
        let anim = maximize(0);
        assert_eq!(anim.frame(ms(0)), anim.from);
        let mid = anim.frame(ms(100));
        assert!((mid.w - 1360.0).abs() < 1e-9 && (mid.x - 100.0).abs() < 1e-9);
        assert_eq!(anim.frame(ms(200)), anim.to);
        assert_eq!(anim.frame(ms(9999)), anim.to);
    }

    #[test]
    fn it_runs_until_the_frame_arrives_then_waits_for_the_client() {
        let anim = maximize(0);
        assert_eq!(anim.phase(ms(50), (800, 570)), Phase::Running);
        // The client answered early: still running (the frame is still moving) ...
        assert_eq!(anim.phase(ms(50), (1920, 1050)), Phase::Running);
        // ... and done as soon as it arrives.
        assert_eq!(anim.phase(ms(200), (1920, 1050)), Phase::Done);
        // A client that has not answered: the last buffer is held on the final frame.
        assert_eq!(anim.phase(ms(200), (800, 570)), Phase::Waiting);
        assert_eq!(anim.phase(ms(300), (800, 570)), Phase::Waiting);
        // Until it does.
        assert_eq!(anim.phase(ms(300), (1920, 1050)), Phase::Done);
    }

    #[test]
    fn a_client_that_never_answers_cannot_hold_the_animation() {
        let anim = maximize(0);
        assert_eq!(anim.phase(ms(449), (1, 1)), Phase::Waiting);
        assert_eq!(anim.phase(ms(450), (1, 1)), Phase::Done);
        assert_eq!(anim.deadline(), ms(450));
    }

    #[test]
    fn reversing_in_flight_continues_from_the_current_frame() {
        let mut anim = maximize(0);
        let here = anim.frame(ms(100));
        anim.retarget(ms(100), Rect::new(200.0, 200.0, 800.0, 600.0), (800, 570), ms(200), Curve::Linear);
        assert_eq!(anim.frame(ms(100)), here, "no jump");
        assert_eq!(anim.frame(ms(300)), Rect::new(200.0, 200.0, 800.0, 600.0));
    }
}
