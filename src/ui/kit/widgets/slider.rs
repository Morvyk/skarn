//! The slider (02 §12.1): a value from 0 to 1 on a track, dragged anywhere on its rectangle,
//! stepped by the keys and the wheel.
//!
//! The widget only draws the value it is given. While the user drags, the owner keeps the value
//! drawn from the pointer ([`slider_value`]) and ignores what the model echoes back until the
//! drag is over (03 §6.7.4), so the knob never jumps back under the pointer.
//!
//! The whole rectangle is a [`DragArea`](crate::ui::kit::DragArea): a thin track and a small knob
//! are easy to miss, and a press anywhere on the row starts the drag where it landed.

// The mixer, the hover previews and the media card draw it (CMP.6, CMP.10, CMP.11).
#![allow(dead_code)]

use std::time::Duration;

use smithay::{input::keyboard::Keysym, input::pointer::CursorIcon};

use super::{radii, rings, Ctx, PART_BODY, PART_OWN};
use crate::ui::kit::{
    faded, rect,
    time::{AnimState, Motion},
    Axis, Frame, Rect, WidgetId,
};

/// The knob's size while the pointer is elsewhere, as a fraction of its full size.
pub const KNOB_IDLE: f32 = 0.8;

/// How a slider is drawn and stepped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SliderSpec {
    /// The value shown, 0 to 1 (clamped).
    pub value: f32,
    /// False: drawn at 40 % opacity, neither draggable nor focusable (a seek slider without a
    /// length).
    pub enabled: bool,
    /// What a key or a wheel notch moves the value by: 0.05 (5 %).
    pub step: f32,
    /// The track's height: 6.
    pub track: i32,
    /// The knob's diameter at full size: 14.
    pub knob: i32,
    /// The knob's size as a fraction of `knob`, [`KNOB_IDLE`] to 1: the owner's tween
    /// ([`knob_scale`]), or `None` for the size the widget state asks for, unanimated.
    pub knob_scale: Option<f32>,
}

impl SliderSpec {
    /// A slider showing `value` with the default sizes and step.
    pub fn new(value: f32) -> SliderSpec {
        SliderSpec {
            value,
            enabled: true,
            step: 0.05,
            track: 6,
            knob: 14,
            knob_scale: None,
        }
    }

    /// How far the knob's centre travels: the width less a knob, so the knob stays inside the
    /// rectangle at both ends.
    fn travel(&self, r: Rect) -> f64 {
        f64::from((r.size.w - self.knob).max(1))
    }
}

/// The knob's part (after the fill, so it is drawn over it).
const PART_KNOB: u8 = PART_OWN + 1;

/// `value` as a slider can show it: 0 to 1, NaN as 0.
fn clamp_value(value: f32) -> f32 {
    if value > 0.0 {
        value.min(1.0)
    } else {
        0.0
    }
}

/// The knob's full size while the pointer is on the slider or it is being dragged, else
/// [`KNOB_IDLE`] of it: what [`knob_scale`] heads for.
pub fn knob_target(ctx: &Ctx<'_>, id: WidgetId) -> f32 {
    if ctx.hovered(id) || ctx.state.pressed == Some(id) {
        1.0
    } else {
        KNOB_IDLE
    }
}

/// The knob's size at `now`, growing and shrinking over 100 ms as the pointer comes and goes
/// (02 §12.1): for [`SliderSpec::knob_scale`].
pub fn knob_scale(anim: &mut AnimState, ctx: &Ctx<'_>, id: WidgetId, now: Duration) -> f32 {
    anim.value((id, PART_KNOB), knob_target(ctx, id), Motion::KNOB, now)
}

/// A slider in `r`: the track (`divider`) across it, vertically centred, filled in the accent
/// up to the knob (the text colour). The whole rectangle is a drag area and a focus stop.
pub fn slider(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, spec: &SliderSpec) {
    let theme = ctx.theme;
    let opacity = if spec.enabled { 1.0 } else { 0.4 };
    let middle_y = r.loc.y + r.size.h / 2;
    let track_h = spec.track.clamp(1, r.size.h.max(1));
    let track = rect(r.loc.x, middle_y - track_h / 2, r.size.w, track_h);
    // The knob's centre, on a whole logical pixel.
    let centre = r.loc.x + spec.knob / 2 + (f64::from(clamp_value(spec.value)) * spec.travel(r)).round() as i32;
    let scale = spec.knob_scale.unwrap_or_else(|| knob_target(ctx, id)).clamp(0.0, 1.0);
    let size = ((spec.knob as f32 * scale).round() as i32).max(1);
    let knob = rect(centre - size / 2, middle_y - size / 2, size, size);

    // The focus ring goes round the whole slider, not the knob: its elements are there, if
    // transparent, in every state, and one that followed the knob would damage its old and new
    // places on every step of a drag.
    rings(frame, ctx, id, r, theme.control_radius as f32, None, spec.enabled);
    let track_radii = radii(track_h as f32 / 2.0);
    frame.fill((id, PART_BODY), track, faded(theme.divider, opacity), track_radii);
    // Never empty (the knob's centre is half a knob in), so the element is there at 0 too.
    let fill = rect(r.loc.x, track.loc.y, (centre - r.loc.x).max(1), track_h);
    frame.fill((id, PART_OWN), fill, faded(theme.accent, opacity), track_radii);
    frame.fill(
        (id, PART_KNOB),
        knob,
        faded(theme.text, opacity),
        radii(size as f32 / 2.0),
    );
    if spec.enabled {
        frame.drag(id, r, CursorIcon::Pointer, Axis::Horizontal);
        frame.stop(id, r);
    }
}

/// The value under `x`, a `DragStart` or `DragMove` position (drag-area-local: 0 at `r`'s left
/// edge): the knob's centre follows the pointer, clamped to the ends.
pub fn slider_value(r: Rect, spec: &SliderSpec, x: f64) -> f32 {
    let value = (x - f64::from(spec.knob) / 2.0) / spec.travel(r);
    clamp_value(value as f32)
}

/// `value` moved by `steps` of the spec's step, clamped to 0..=1.
pub fn slider_step(spec: &SliderSpec, value: f32, steps: i32) -> f32 {
    clamp_value(clamp_value(value) + spec.step * steps as f32)
}

/// The value a key sets on a focused slider: Left and Right step it, Home and End go to the ends;
/// `None` for other keys (they keep navigating).
pub fn slider_key(spec: &SliderSpec, value: f32, key: Keysym) -> Option<f32> {
    match key {
        Keysym::Left | Keysym::KP_Left => Some(slider_step(spec, value, -1)),
        Keysym::Right | Keysym::KP_Right => Some(slider_step(spec, value, 1)),
        Keysym::Home | Keysym::KP_Home => Some(0.0),
        Keysym::End | Keysym::KP_End => Some(1.0),
        _ => None,
    }
}

/// The value a vertical wheel event of `dy` (positive: down, towards the user) sets: up raises
/// it by a step, down lowers it, whatever the event's size (a notch or a touchpad's run of small
/// events each move one step, as the port's sliders do).
pub fn slider_wheel(spec: &SliderSpec, value: f32, dy: f64) -> f32 {
    if dy < 0.0 {
        slider_step(spec, value, 1)
    } else if dy > 0.0 {
        slider_step(spec, value, -1)
    } else {
        clamp_value(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decor::Rgba,
        panel::theme::PanelTheme,
        ui::kit::{Prim, WidgetState},
    };

    /// The fills of a frame with their colours, back to front.
    fn fills(frame: &Frame) -> Vec<(Rect, Rgba)> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Fill { rect, color, .. } => Some((*rect, *color)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn slider_value_follows_the_knobs_centre() {
        let r = rect(20, 0, 214, 20);
        let spec = SliderSpec::new(0.0);
        // The centre travels 200 px, from 7 to 207.
        assert_eq!(slider_value(r, &spec, 7.0), 0.0);
        assert_eq!(slider_value(r, &spec, 107.0), 0.5);
        assert_eq!(slider_value(r, &spec, 207.0), 1.0);
        assert_eq!(slider_value(r, &spec, 57.0), 0.25);
        // Past either end: the end.
        assert_eq!(slider_value(r, &spec, 0.0), 0.0);
        assert_eq!(slider_value(r, &spec, -50.0), 0.0);
        assert_eq!(slider_value(r, &spec, 214.0), 1.0);
        assert_eq!(slider_value(r, &spec, 1e9), 1.0);
        assert_eq!(slider_value(r, &spec, f64::NAN), 0.0);
        // A slider narrower than its knob does not divide by zero.
        let tiny = rect(0, 0, 10, 20);
        assert!((0.0..=1.0).contains(&slider_value(tiny, &spec, 5.0)));
    }

    #[test]
    fn the_knob_is_where_slider_value_reads_it() {
        let theme = PanelTheme::default().kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let id = 7;
        let r = rect(20, 30, 214, 20);
        for value in [0.0, 0.3, 0.5, 1.0] {
            let mut frame = Frame::new((300, 100).into());
            slider(&mut frame, &ctx, id, r, &SliderSpec::new(value));
            let knob = fills(&frame)[4].0;
            let centre = f64::from(knob.loc.x) + f64::from(knob.size.w) / 2.0 - f64::from(r.loc.x);
            assert!(
                (slider_value(r, &SliderSpec::new(0.0), centre) - value).abs() < 0.01,
                "{value}: knob {knob:?}"
            );
            assert!(r.contains_rect(knob), "{knob:?} leaves {r:?}");
        }
    }

    #[test]
    fn a_slider_draws_its_value_and_takes_the_pointer_anywhere() {
        let theme = PanelTheme::default().kit();
        let id = 7;
        let r = rect(20, 30, 214, 20);
        let draw = |state: &WidgetState, spec: SliderSpec| {
            let mut frame = Frame::new((300, 100).into());
            slider(&mut frame, &Ctx { theme: &theme, state }, id, r, &spec);
            frame
        };
        let idle = draw(&WidgetState::default(), SliderSpec::new(0.5));
        let parts = fills(&idle);
        // Focus ring and gap (off), track, fill, knob.
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[2], (rect(20, 37, 214, 6), theme.divider));
        assert_eq!(parts[3], (rect(20, 37, 107, 6), theme.accent));
        // 0.8 of 14, centred on 127.
        assert_eq!(parts[4], (rect(122, 35, 11, 11), theme.text));
        assert_eq!(idle.drags.len(), 1);
        assert_eq!((idle.drags[0].rect, idle.drags[0].axis), (r, Axis::Horizontal));
        assert_eq!(idle.hits[0].rect, r);
        assert_eq!(idle.stops.len(), 1);

        // Hovered: the full knob.
        let hovered = WidgetState {
            hover: Some(id),
            ..Default::default()
        };
        assert_eq!(fills(&draw(&hovered, SliderSpec::new(0.5)))[4].0, rect(120, 33, 14, 14));
        // At 0 the fill is still there (the element stays), as far as the knob's centre.
        let empty = draw(&WidgetState::default(), SliderSpec::new(0.0));
        assert_eq!(fills(&empty)[3].0.size.w, 7);
        // Out of range values are clamped.
        assert_eq!(
            fills(&draw(&WidgetState::default(), SliderSpec::new(7.0)))[4],
            fills(&draw(&WidgetState::default(), SliderSpec::new(1.0)))[4]
        );

        // The same elements in every state: a hover or a drag changes colours and sizes only.
        let shape = |frame: &Frame| {
            frame
                .prims
                .iter()
                .map(|prim| (prim.key(), std::mem::discriminant(prim)))
                .collect::<Vec<_>>()
        };
        let focused = WidgetState {
            focused: Some(id),
            focus_visible: true,
            ..Default::default()
        };
        assert_eq!(shape(&draw(&focused, SliderSpec::new(0.2))), shape(&idle));
        assert_eq!(shape(&empty), shape(&idle));

        // Disabled: faded, neither draggable nor focusable.
        let disabled = draw(
            &WidgetState::default(),
            SliderSpec {
                enabled: false,
                ..SliderSpec::new(0.5)
            },
        );
        assert_eq!(fills(&disabled)[3].1, faded(theme.accent, 0.4));
        assert!(disabled.drags.is_empty() && disabled.hits.is_empty() && disabled.stops.is_empty());
    }

    #[test]
    fn keys_and_the_wheel_step_the_value() {
        let spec = SliderSpec::new(0.5);
        assert_eq!(slider_key(&spec, 0.5, Keysym::Right), Some(0.55));
        assert_eq!(slider_key(&spec, 0.5, Keysym::Left), Some(0.45));
        assert_eq!(slider_key(&spec, 0.98, Keysym::Right), Some(1.0));
        assert_eq!(slider_key(&spec, 0.02, Keysym::Left), Some(0.0));
        assert_eq!(slider_key(&spec, 0.5, Keysym::Home), Some(0.0));
        assert_eq!(slider_key(&spec, 0.5, Keysym::End), Some(1.0));
        assert_eq!(slider_key(&spec, 0.5, Keysym::Up), None, "Up and Down keep navigating");
        assert_eq!(slider_key(&spec, 0.5, Keysym::Tab), None);
        assert_eq!(slider_wheel(&spec, 0.5, -1.0), 0.55);
        assert_eq!(slider_wheel(&spec, 0.5, 15.0), 0.45);
        assert_eq!(slider_wheel(&spec, 0.5, 0.0), 0.5);
        assert_eq!(slider_wheel(&spec, 1.0, -1.0), 1.0);
    }

    #[test]
    fn the_knob_grows_over_100_ms() {
        let theme = PanelTheme::default().kit();
        let id = 7;
        let mut anim = AnimState::default();
        let idle = WidgetState::default();
        let hovered = WidgetState {
            hover: Some(id),
            ..Default::default()
        };
        let at = Duration::from_secs(1);
        let ctx = |state| Ctx { theme: &theme, state };
        assert_eq!(knob_scale(&mut anim, &ctx(&idle), id, at), KNOB_IDLE);
        assert_eq!(knob_scale(&mut anim, &ctx(&hovered), id, at), KNOB_IDLE, "starts now");
        let half = knob_scale(&mut anim, &ctx(&hovered), id, at + Duration::from_millis(50));
        assert!(half > KNOB_IDLE && half < 1.0, "{half}");
        assert!(anim.running(at + Duration::from_millis(50)));
        assert_eq!(
            knob_scale(&mut anim, &ctx(&hovered), id, at + Duration::from_millis(100)),
            1.0
        );
        assert!(!anim.running(at + Duration::from_millis(100)));
        // Pressed with the pointer gone (a drag running off the slider): still full.
        let dragging = WidgetState {
            pressed: Some(id),
            ..Default::default()
        };
        assert_eq!(knob_target(&ctx(&dragging), id), 1.0);
    }
}
