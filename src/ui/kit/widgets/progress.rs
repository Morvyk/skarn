//! The progress line (02 §12.3): a toast's time left, a track's position.
//!
//! A track and a fill of whole logical pixels. The owner asks for a frame only when the fill
//! reaches another pixel ([`Quantised`](crate::ui::kit::time::Quantised), 02 §10.3), so the fill's
//! element is committed again only when what it covers changes; the track never changes.

// Toasts and the media card draw it (CMP.9, CMP.11).
#![allow(dead_code)]

use super::{radii, Ctx, OFF, PART_BODY, PART_OWN};
use crate::{
    decor::Rgba,
    ui::kit::{rect, Frame, Rect, WidgetId},
};

/// How many logical pixels of `width` a line at `fraction` fills: whole pixels, rounded down as
/// [`Quantised::pixel`](crate::ui::kit::time::Quantised::pixel) rounds, so the owner's next change
/// is the next pixel drawn. NaN fills nothing.
pub fn progress_fill(width: i32, fraction: f32) -> i32 {
    let fraction = if fraction > 0.0 { fraction.min(1.0) } else { 0.0 };
    ((f64::from(fraction) * f64::from(width.max(0))).floor() as i32).clamp(0, width.max(0))
}

/// A progress line in `r` at `fraction` (0 to 1): the track in `divider`, the fill in `colour`
/// from the left, both rounded into a pill.
pub fn progress(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, fraction: f32, colour: Rgba) {
    let round = radii(r.size.h as f32 / 2.0);
    frame.fill((id, PART_BODY), r, ctx.theme.divider, round);
    let filled = progress_fill(r.size.w, fraction);
    // At nothing, a transparent pixel keeps the fill's element in its place (an empty one would
    // not be drawn at all, and every element after it would move up the list).
    let (w, colour) = if filled > 0 { (filled, colour) } else { (1, OFF) };
    frame.fill((id, PART_OWN), rect(r.loc.x, r.loc.y, w, r.size.h), colour, round);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        panel::theme::PanelTheme,
        ui::kit::{time::Quantised, Prim, WidgetState},
    };

    #[test]
    fn the_fill_is_whole_pixels_rounded_down() {
        assert_eq!(progress_fill(380, 0.0), 0);
        assert_eq!(progress_fill(380, 0.5), 190);
        assert_eq!(progress_fill(380, 0.999), 379);
        assert_eq!(progress_fill(380, 1.0), 380);
        assert_eq!(progress_fill(380, 3.0), 380);
        assert_eq!(progress_fill(380, -1.0), 0);
        assert_eq!(progress_fill(380, f32::NAN), 0);
        assert_eq!(progress_fill(-5, 0.5), 0);
        // The pixel the owner's quantiser counts at 1 px per unit is the one drawn.
        let q = Quantised { px_per_unit: 380.0 };
        for fraction in [0.1, 0.25, 0.333, 0.77] {
            assert_eq!(i64::from(progress_fill(380, fraction)), q.pixel(fraction));
        }
    }

    #[test]
    fn a_line_keeps_its_elements_from_empty_to_full() {
        let theme = PanelTheme::default().kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let r = rect(10, 50, 380, 2);
        let draw = |fraction: f32| {
            let mut frame = Frame::new((400, 100).into());
            progress(&mut frame, &ctx, 3, r, fraction, theme.accent);
            frame
                .prims
                .iter()
                .map(|prim| match prim {
                    Prim::Fill { key, rect, color, .. } => (*key, *rect, *color),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let half = draw(0.5);
        assert_eq!(half[0], ((3, PART_BODY), r, theme.divider));
        assert_eq!(half[1], ((3, PART_OWN), rect(10, 50, 190, 2), theme.accent));
        let empty = draw(0.0);
        assert_eq!(empty.len(), 2);
        assert_eq!(empty[1].2.a, 0);
        assert_eq!(draw(1.0)[1].1, r);
    }
}
