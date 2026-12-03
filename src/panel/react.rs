//! The reactive bar: how the bar of an output changes shape and shows or hides in answer to the
//! windows and the pointer (`[panel] visibility`, `reactive_maximized`, docs/PANEL.md "The
//! reactive bar").
//!
//! Everything here is pure: a bar's state ([`BarReact`]), the facts that decide it ([`Facts`])
//! and the settings that read them ([`Settings`]) go in, the state's targets and the instant it
//! wants to be asked again come out. The compositor gathers the facts per output
//! ([`crate::state::Skarn::panel_react_update`]), the host keeps one [`BarReact`] per output and
//! draws from it ([`super::host`]), the exclusive zone reads its *targets* ([`zone_reserved`]).
//!
//! # Two numbers, two clocks
//!
//! `flat` (0 = floating and rounded, 1 = flush and square) and `shown` (0 = hidden, 1 = shown) are
//! each an [`Eased`] value: a time-based transition on the monotonic clock, sampled at the
//! instant a frame is built for (the frame's target time), never advanced by a timer. A new target
//! while one runs is approached from the value being drawn, so nothing jumps. [`Eased`] is
//! deliberately tiny and self-contained: when the compositor's animation module can drive a value
//! like this, replacing it touches this file only.
//!
//! # What windows are told
//!
//! Windows never follow the animation: the exclusive zone ([`zone_reserved`]) is a function of the
//! *targets* (the bar is flat or not, hides or not), so a maximized window is configured once, to
//! the area above the flush bar, while the bar glides to it. The bar is drawn over the windows, so
//! for the length of the transition the bar's card and the window's last rows may overlap (maximize
//! in, by the margin) or leave the margin's rows to the wallpaper (maximize out); it is never
//! longer than `reactive_duration_ms`, and no window is resized per frame.
//!
//! # No ping-pong
//!
//! `maximized` is the window's *state* (xdg maximized, or an X11 window the shell maximized), not
//! its geometry. The bar's shape follows the state; the work area follows the bar's target shape;
//! the maximized windows are fitted to the work area. Nothing in that loop reads a size back, so
//! fitting a window never changes whether it is maximized, and the bar settles after one step.

use std::time::Duration;

use super::{
    config::{PanelPosition, PanelVisibility},
    host::BarShape,
};

/// A value moving to a target between two monotonic instants with an ease-out cubic, which can be
/// sent somewhere else while it moves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eased {
    from: f32,
    to: f32,
    start: Duration,
    duration: Duration,
}

impl Eased {
    /// A value at rest at `value`.
    pub const fn at_rest(value: f32) -> Eased {
        Eased {
            from: value,
            to: value,
            start: Duration::ZERO,
            duration: Duration::ZERO,
        }
    }

    /// Where it is going.
    pub fn target(&self) -> f32 {
        self.to
    }

    /// Whether it has been sent anywhere (it is not at rest where it started).
    pub fn travelled(&self) -> bool {
        self.from != self.to
    }

    /// When it arrives.
    pub fn end(&self) -> Duration {
        self.start.saturating_add(self.duration)
    }

    /// Whether it has arrived by `now`.
    pub fn done(&self, now: Duration) -> bool {
        now >= self.end()
    }

    /// The value at `now`: `from` before the start, the target from the end on.
    pub fn value(&self, now: Duration) -> f32 {
        if self.done(now) {
            return self.to;
        }
        let t = (now.saturating_sub(self.start).as_secs_f64() / self.duration.as_secs_f64()) as f32;
        self.from + (self.to - self.from) * ease_out_cubic(t)
    }

    /// Sends it to `to` from the value at `now`, taking `duration` for the whole 0 ..= 1 range
    /// (a shorter way takes proportionally less, so a reversal half way is half as long). The
    /// same target again changes nothing. Returns whether the target changed.
    pub fn retarget(&mut self, to: f32, now: Duration, duration: Duration) -> bool {
        if to == self.to {
            return false;
        }
        let here = self.value(now);
        let share = (to - here).abs().clamp(0.0, 1.0);
        *self = Eased {
            from: here,
            to,
            start: now,
            duration: duration.mul_f32(share),
        };
        true
    }

    /// Puts it at `value` at once.
    pub fn snap(&mut self, value: f32) -> bool {
        let changed = *self != Eased::at_rest(value);
        *self = Eased::at_rest(value);
        changed
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = if t > 0.0 { t.min(1.0) } else { 0.0 };
    1.0 - (1.0 - t).powi(3)
}

/// What decides a bar's state at one instant (gathered per output by the compositor).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// A maximized window is on the output's shown workspace.
    pub maximized: bool,
    /// A window of the shown workspace overlaps the bar's rectangle (dodge).
    pub overlapped: bool,
    /// The pointer is in the hot zone along the bar's edge of the output and may reveal the bar
    /// (not locked, not held by a drag, not on a covered output).
    pub at_edge: bool,
    /// The pointer is over the bar's strip.
    pub on_bar: bool,
    /// Something of the panel is open on the output: a popup, a menu, a tooltip, a toast, an OSD,
    /// or a panel surface holds the keyboard.
    pub held_open: bool,
    /// The bar is not drawn at all (a fullscreen window covers the output, the session is locked,
    /// the output is off).
    pub covered: bool,
}

/// The settings a bar reads (`[panel]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub visibility: PanelVisibility,
    pub reactive_maximized: bool,
    /// The bar floats and has something to lose (a margin or a radius).
    pub flattens: bool,
    pub duration: Duration,
    pub delay: Duration,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            visibility: PanelVisibility::Always,
            reactive_maximized: true,
            flattens: true,
            duration: Duration::from_millis(180),
            delay: Duration::from_millis(400),
        }
    }
}

impl Settings {
    /// The settings `[panel]` and the theme's shape give.
    pub fn of(config: &super::config::PanelConfig, shape: BarShape) -> Settings {
        Settings {
            visibility: config.visibility,
            reactive_maximized: config.reactive_maximized,
            flattens: shape.can_flatten(),
            duration: Duration::from_millis(u64::from(config.reactive_duration_ms)),
            delay: Duration::from_millis(u64::from(config.autohide_delay_ms)),
        }
    }

    /// Whether the bar is flat for `facts`.
    pub fn flat_for(&self, facts: &Facts) -> bool {
        self.reactive_maximized && self.flattens && facts.maximized && !facts.covered
    }
}

/// What changed in a step, for the host to repaint and the compositor to re-fit the windows and
/// wake up for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stepped {
    /// The flat target moved (the exclusive zone changed).
    pub flat: bool,
    /// The shown target moved.
    pub shown: bool,
    /// The bar wants to be asked again at this instant (a hide delay runs out).
    pub wake: Option<Duration>,
}

/// One bar's state: how flat and how shown it is, and when it is due to hide.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarReact {
    pub flat: Eased,
    pub shown: Eased,
    /// When the bar hides if nothing holds it by then.
    hide_at: Option<Duration>,
}

impl Default for BarReact {
    fn default() -> BarReact {
        BarReact {
            flat: Eased::at_rest(0.0),
            shown: Eased::at_rest(1.0),
            hide_at: None,
        }
    }
}

impl BarReact {
    /// A bar that is shown, floating, and at rest.
    pub fn new() -> BarReact {
        BarReact::default()
    }

    /// Brings the state up to `facts` at `now`.
    pub fn step(&mut self, facts: &Facts, settings: &Settings, now: Duration) -> Stepped {
        let mut out = Stepped::default();
        let flat = if settings.flat_for(facts) { 1.0 } else { 0.0 };
        out.flat = self.flat.retarget(flat, now, settings.duration);

        let was_shown = self.shown.target() > 0.5;
        let wants = match settings.visibility {
            PanelVisibility::Always => {
                self.hide_at = None;
                true
            }
            _ if facts.covered => {
                // Nothing is drawn: start again hidden when the cover goes (an autohiding bar does
                // not flash up under a fullscreen window's exit).
                self.hide_at = None;
                self.shown.snap(0.0);
                return Stepped {
                    shown: was_shown,
                    ..out
                };
            }
            visibility => {
                let resting = visibility == PanelVisibility::Dodge && !facts.overlapped;
                let held = facts.at_edge || facts.held_open || (facts.on_bar && was_shown);
                if resting || held {
                    self.hide_at = None;
                    true
                } else if was_shown {
                    let at = *self.hide_at.get_or_insert(now.saturating_add(settings.delay));
                    if now >= at {
                        self.hide_at = None;
                        false
                    } else {
                        out.wake = Some(at);
                        true
                    }
                } else {
                    false
                }
            }
        };
        out.shown = self.shown.retarget(if wants { 1.0 } else { 0.0 }, now, settings.duration);
        out
    }

    /// Whether the bar is in the scene: shown, or on its way out until the instant it arrives
    /// (the frame after it is the first without the bar, and it is asked for: the animation
    /// wishes a frame for as long as it runs). A hidden bar is not drawn at all.
    pub fn visible(&self, now: Duration) -> bool {
        self.shown.target() > 0.5 || (self.shown.travelled() && now <= self.shown.end())
    }

    /// Whether the bar takes the pointer: it is shown, not going away.
    pub fn takes_input(&self) -> bool {
        self.shown.target() > 0.5
    }

    /// Whether either value is still moving at `now`.
    pub fn animating(&self, now: Duration) -> bool {
        !self.flat.done(now) || !self.shown.done(now)
    }

    /// The instant the last moving value arrives.
    pub fn settles(&self) -> Duration {
        self.flat.end().max(self.shown.end())
    }

    /// The shape at `now` of a bar whose resting shape is `base`.
    pub fn shape(&self, base: BarShape, now: Duration) -> BarShape {
        base.flattened(self.flat.value(now))
    }

    /// The shape the bar is going to: what the zone and the popups' strip read.
    pub fn target_shape(&self, base: BarShape) -> BarShape {
        base.flattened(self.flat.target())
    }
}

/// How thick a strip the windows lose to the bar of an output, along the bar's edge: nothing
/// when the bar can hide, else the strip of the bar's *target* shape. The one rule the exclusive
/// zone follows.
pub fn zone_reserved(base: BarShape, visibility: PanelVisibility, flat_target: bool) -> i32 {
    if visibility.hides() {
        return 0;
    }
    base.flattened(if flat_target { 1.0 } else { 0.0 }).reserved()
}

/// Whether any of `windows` (output-local rectangles, decorations included) overlaps `bar`.
pub fn overlaps(bar: crate::ui::kit::Rect, windows: impl IntoIterator<Item = crate::ui::kit::Rect>) -> bool {
    windows
        .into_iter()
        .any(|window| bar.intersection(window).is_some_and(|common| !common.size.is_empty()))
}

/// Whether the pointer at `at` (output-local) on an output of `size` is in the hot zone: the
/// `px` rows or columns along `edge`, corners included.
pub fn in_hot_zone(at: (f64, f64), size: (i32, i32), edge: PanelPosition, px: u32) -> bool {
    let ((x, y), (w, h), px) = (at, (f64::from(size.0), f64::from(size.1)), f64::from(px));
    match edge {
        PanelPosition::Bottom => y >= h - px && y <= h,
        PanelPosition::Top => y >= 0.0 && y < px,
        PanelPosition::Left => x >= 0.0 && x < px,
        PanelPosition::Right => x >= w - px && x <= w,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::rect;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn base() -> BarShape {
        BarShape {
            height: 46,
            margin: 8,
            radius: 14,
            floating: true,
            edge: PanelPosition::Bottom,
        }
    }

    fn settings(visibility: PanelVisibility) -> Settings {
        Settings {
            visibility,
            ..Settings::default()
        }
    }

    #[test]
    fn eased_goes_out_cubic_and_arrives() {
        let mut e = Eased::at_rest(0.0);
        assert!(e.retarget(1.0, MS(1000), MS(180)));
        assert_eq!(e.value(MS(1000)), 0.0);
        let half = e.value(MS(1090));
        assert!(half > 0.8 && half < 0.9, "{half}: out-cubic at one half is 0.875");
        assert_eq!(e.value(MS(1180)), 1.0);
        assert!(!e.done(MS(1179)) && e.done(MS(1180)));
        // The same target again does not restart it.
        assert!(!e.retarget(1.0, MS(1100), MS(180)));
        assert_eq!(e.end(), MS(1180));
    }

    #[test]
    fn retargeting_starts_from_the_value_drawn_and_a_shorter_way_is_shorter() {
        let mut e = Eased::at_rest(0.0);
        e.retarget(1.0, MS(0), MS(200));
        let drawn = e.value(MS(60));
        assert!(drawn > 0.0 && drawn < 1.0);
        // Back to 0 from there: continuous at the turning point, and proportionally quick.
        e.retarget(0.0, MS(60), MS(200));
        assert_eq!(e.value(MS(60)), drawn);
        assert_eq!(e.end(), MS(60) + MS(200).mul_f32(drawn));
        let mut last = drawn;
        for t in (60..=e.end().as_millis() as u64).step_by(5) {
            let v = e.value(MS(t));
            assert!(v <= last + 1e-6, "monotone back to 0: {v} after {last}");
            last = v;
        }
        assert_eq!(e.value(e.end()), 0.0);
    }

    #[test]
    fn a_zero_duration_is_at_once() {
        let mut e = Eased::at_rest(0.0);
        e.retarget(1.0, MS(5), Duration::ZERO);
        assert!(e.done(MS(5)));
        assert_eq!(e.value(MS(5)), 1.0);
    }

    #[test]
    fn the_shape_is_interpolated_and_whole_pixels() {
        let b = base();
        assert_eq!(b.flattened(0.0), b);
        let mid = b.flattened(0.5);
        assert_eq!((mid.margin, mid.radius, mid.floating), (4, 7, true));
        let flat = b.flattened(1.0);
        assert_eq!((flat.margin, flat.radius, flat.floating), (0, 0, false));
        assert_eq!(flat.reserved(), 46);
        assert!(b.can_flatten());
        assert!(!BarShape { margin: 0, radius: 0, ..b }.can_flatten());
        assert!(!BarShape { floating: false, margin: 0, radius: 0, ..b }.can_flatten());
    }

    #[test]
    fn a_maximized_window_flattens_the_bar_and_leaving_floats_it_again() {
        let s = settings(PanelVisibility::Always);
        let mut bar = BarReact::new();
        let mut facts = Facts::default();
        assert_eq!(bar.step(&facts, &s, MS(0)), Stepped::default());
        facts.maximized = true;
        let stepped = bar.step(&facts, &s, MS(100));
        assert!(stepped.flat && !stepped.shown);
        assert_eq!(bar.shape(base(), MS(100)), base());
        assert_eq!(bar.shape(base(), MS(280)).margin, 0);
        assert!(bar.animating(MS(200)) && !bar.animating(MS(280)));
        assert_eq!(bar.target_shape(base()).reserved(), 46);
        // The same facts again: nothing happens, nothing restarts.
        assert_eq!(bar.step(&facts, &s, MS(150)), Stepped::default());
        // Leaving half way: it turns round from where it is.
        facts.maximized = false;
        assert!(bar.step(&facts, &s, MS(190)).flat);
        let here = bar.shape(base(), MS(190));
        assert!(here.margin > 0 && here.margin < 8, "{here:?}");
        assert_eq!(bar.shape(base(), MS(190) + MS(180)), base());
        assert_eq!(bar.target_shape(base()).reserved(), 54);
    }

    #[test]
    fn the_key_off_or_a_flush_bar_never_flattens() {
        let mut facts = Facts { maximized: true, ..Facts::default() };
        let off = Settings { reactive_maximized: false, ..Settings::default() };
        let mut bar = BarReact::new();
        assert!(!bar.step(&facts, &off, MS(0)).flat);
        let docked = Settings { flattens: false, ..Settings::default() };
        assert!(!bar.step(&facts, &docked, MS(0)).flat);
        // Covered by a fullscreen window: the bar is not drawn and does not react.
        facts.covered = true;
        assert!(!bar.step(&facts, &Settings::default(), MS(0)).flat);
    }

    #[test]
    fn the_zone_follows_targets_not_the_animation() {
        let b = base();
        assert_eq!(zone_reserved(b, PanelVisibility::Always, false), 54);
        assert_eq!(zone_reserved(b, PanelVisibility::Always, true), 46);
        // A bar that can hide reserves nothing, flat or not.
        for visibility in [PanelVisibility::Autohide, PanelVisibility::Dodge] {
            assert_eq!(zone_reserved(b, visibility, false), 0);
            assert_eq!(zone_reserved(b, visibility, true), 0);
        }
        // A maximized window is fitted to the output less the *target* strip, and at every
        // instant of the transition the zone says the same: no frame asks for another size.
        let mut bar = BarReact::new();
        let facts = Facts { maximized: true, ..Facts::default() };
        bar.step(&facts, &Settings::default(), MS(0));
        for t in (0..=300).step_by(10) {
            let zone = zone_reserved(b, PanelVisibility::Always, bar.flat.target() > 0.5);
            assert_eq!(zone, 46, "at {t} ms");
            // The card's top is never lower than the window's bottom plus the margin left.
            let card_top = 1440 - bar.shape(b, MS(t)).reserved();
            assert!(card_top <= 1440 - 46, "the card covers the window's last rows, never a gap: {card_top}");
        }
    }

    #[test]
    fn maximizing_does_not_change_whether_it_is_maximized() {
        // The loop: state -> shape -> zone -> window size. Nothing reads the size back, so a
        // second round with the same state changes nothing.
        let s = Settings::default();
        let mut bar = BarReact::new();
        let facts = Facts { maximized: true, ..Facts::default() };
        let mut zones = Vec::new();
        for round in 0..4 {
            bar.step(&facts, &s, MS(round * 7));
            zones.push(zone_reserved(base(), PanelVisibility::Always, bar.flat.target() > 0.5));
        }
        assert_eq!(zones, vec![46; 4]);
    }

    #[test]
    fn autohide_reveals_at_the_edge_and_hides_after_the_delay() {
        let s = settings(PanelVisibility::Autohide);
        let mut bar = BarReact::new();
        // Starts shown (a bar that has just opened); nothing holds it: it hides after 400 ms.
        let idle = Facts::default();
        let stepped = bar.step(&idle, &s, MS(0));
        assert_eq!(stepped.wake, Some(MS(400)));
        assert!(!stepped.shown);
        let stepped = bar.step(&idle, &s, MS(399));
        assert_eq!(stepped.wake, Some(MS(400)), "the deadline does not slide");
        let stepped = bar.step(&idle, &s, MS(400));
        assert!(stepped.shown);
        assert!(!bar.takes_input());
        assert!(bar.visible(MS(450)), "still sliding out");
        assert!(!bar.visible(MS(400) + MS(181)), "gone");
        assert!(!bar.animating(MS(1000)));

        // The pointer touching the edge shows it at once.
        let edge = Facts { at_edge: true, ..idle };
        let stepped = bar.step(&edge, &s, MS(1000));
        assert!(stepped.shown && stepped.wake.is_none());
        assert!(bar.takes_input());
        assert_eq!(bar.shown.value(MS(1000) + MS(180)), 1.0);
        // On the bar it stays; leaving starts the delay; coming back before it runs out cancels.
        let on = Facts { on_bar: true, ..idle };
        assert_eq!(bar.step(&on, &s, MS(1500)), Stepped::default());
        assert_eq!(bar.step(&idle, &s, MS(1600)).wake, Some(MS(2000)));
        assert_eq!(bar.step(&on, &s, MS(1900)).wake, None);
        assert_eq!(bar.step(&idle, &s, MS(2000)).wake, Some(MS(2400)), "a fresh delay");
    }

    #[test]
    fn anything_open_holds_the_bar_and_the_delay_starts_when_it_closes() {
        let s = settings(PanelVisibility::Autohide);
        let mut bar = BarReact::new();
        let open = Facts { held_open: true, ..Facts::default() };
        for t in [0, 500, 5000] {
            assert_eq!(bar.step(&open, &s, MS(t)), Stepped::default());
        }
        assert!(bar.takes_input());
        // Closed: the delay counts from then.
        let stepped = bar.step(&Facts::default(), &s, MS(6000));
        assert_eq!(stepped.wake, Some(MS(6400)));
    }

    #[test]
    fn a_zero_delay_hides_at_once() {
        let s = Settings { delay: Duration::ZERO, ..settings(PanelVisibility::Autohide) };
        let mut bar = BarReact::new();
        assert!(bar.step(&Facts::default(), &s, MS(10)).shown);
        assert!(!bar.takes_input());
    }

    #[test]
    fn dodge_hides_under_a_window_and_shows_when_it_is_gone() {
        let s = settings(PanelVisibility::Dodge);
        let mut bar = BarReact::new();
        let clear = Facts::default();
        assert_eq!(bar.step(&clear, &s, MS(0)), Stepped::default(), "no window: shown");
        let under = Facts { overlapped: true, ..clear };
        assert_eq!(bar.step(&under, &s, MS(100)).wake, Some(MS(500)));
        assert!(bar.step(&under, &s, MS(500)).shown);
        assert!(!bar.takes_input());
        // The edge reveals it temporarily, even under a window, and it goes again afterwards.
        let touched = Facts { at_edge: true, ..under };
        assert!(bar.step(&touched, &s, MS(900)).shown);
        assert!(bar.takes_input());
        assert_eq!(bar.step(&under, &s, MS(1000)).wake, Some(MS(1400)));
        assert!(bar.step(&under, &s, MS(1400)).shown);
        // The window moves away: it comes back with no delay.
        let stepped = bar.step(&clear, &s, MS(2000));
        assert!(stepped.shown && stepped.wake.is_none());
        assert!(bar.takes_input());
    }

    #[test]
    fn a_covered_output_snaps_a_hiding_bar_away_and_leaves_an_always_bar_alone() {
        let covered = Facts { covered: true, ..Facts::default() };
        let mut bar = BarReact::new();
        assert!(bar.step(&covered, &settings(PanelVisibility::Autohide), MS(0)).shown);
        assert!(!bar.visible(MS(0)));
        assert!(!bar.animating(MS(0)));
        let mut always = BarReact::new();
        assert_eq!(always.step(&covered, &settings(PanelVisibility::Always), MS(0)), Stepped::default());
        assert!(always.takes_input());
    }

    #[test]
    fn a_change_to_always_shows_the_bar_again() {
        let mut bar = BarReact::new();
        bar.step(&Facts::default(), &Settings { delay: Duration::ZERO, ..settings(PanelVisibility::Autohide) }, MS(0));
        assert!(!bar.takes_input());
        assert!(bar.step(&Facts::default(), &settings(PanelVisibility::Always), MS(50)).shown);
        assert!(bar.takes_input());
    }

    #[test]
    fn overlap_is_the_intersection_with_the_bar_rectangle() {
        let bar = rect(8, 1386, 2544, 46);
        // Above it, touching only along an edge, and below the output: not overlapping.
        assert!(!overlaps(bar, [rect(0, 0, 2560, 1386)]));
        assert!(!overlaps(bar, [rect(0, 1432, 2560, 8)]));
        assert!(!overlaps(bar, []));
        assert!(!overlaps(bar, [rect(0, 1400, 0, 0)]));
        // One row in, a window across the whole output, a window beside the bar's side.
        assert!(overlaps(bar, [rect(0, 0, 2560, 1387)]));
        assert!(overlaps(bar, [rect(0, 0, 100, 100), rect(1000, 1300, 200, 200)]));
        assert!(overlaps(bar, [rect(0, 0, 2560, 1440)]));
        assert!(!overlaps(bar, [rect(0, 1390, 8, 20)]), "left of the card, in the gap");
    }

    #[test]
    fn the_hot_zone_is_the_bottom_rows_of_the_output() {
        let zone = |y: f64, px: u32| in_hot_zone((1000.0, y), (2560, 1440), PanelPosition::Bottom, px);
        assert!(zone(1439.0, 2));
        assert!(zone(1438.0, 2));
        assert!(!zone(1437.9, 2));
        assert!(zone(1440.0, 1));
        assert!(!zone(0.0, 2));
        assert!(zone(1424.0, 16));
    }

    #[test]
    fn the_hot_zone_is_along_the_bar_s_edge() {
        let size = (2560, 1440);
        let zone = |x: f64, y: f64, edge| in_hot_zone((x, y), size, edge, 2);
        // The top two rows, corners included; the third row and the bottom edge are not it.
        assert!(zone(1000.0, 0.0, PanelPosition::Top) && zone(2559.0, 1.9, PanelPosition::Top));
        assert!(!zone(1000.0, 2.0, PanelPosition::Top) && !zone(1000.0, 1439.0, PanelPosition::Top));
        // The left two columns.
        assert!(zone(0.0, 700.0, PanelPosition::Left) && zone(1.5, 0.0, PanelPosition::Left));
        assert!(!zone(2.0, 700.0, PanelPosition::Left) && !zone(2559.0, 700.0, PanelPosition::Left));
        // The right two columns.
        assert!(zone(2559.0, 700.0, PanelPosition::Right) && zone(2558.0, 1439.0, PanelPosition::Right));
        assert!(!zone(2557.9, 700.0, PanelPosition::Right) && !zone(0.0, 700.0, PanelPosition::Right));
        // The bottom edge is no longer the zone of a bar elsewhere.
        assert!(!zone(1000.0, 1439.0, PanelPosition::Left));
    }

    #[test]
    fn the_zone_is_as_thick_on_every_edge() {
        for edge in PanelPosition::ALL {
            let b = BarShape { edge, ..base() };
            assert_eq!(zone_reserved(b, PanelVisibility::Always, false), 54, "{edge:?}");
            assert_eq!(zone_reserved(b, PanelVisibility::Always, true), 46, "{edge:?}");
            assert_eq!(zone_reserved(b, PanelVisibility::Autohide, false), 0, "{edge:?}");
        }
    }
}
