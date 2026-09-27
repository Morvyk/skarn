//! The tooltip (02 §7.6, §12.7): a small card of wrapped body text over a widget.
//!
//! The panel's host decides when one is due (the pointer rested on a widget whose hit asked for
//! one, [`HitOpts::tooltip`](crate::ui::kit::HitOpts), for 500 ms, L24); the widget's owner then
//! opens a surface for it ([`SurfaceSpec::tooltip`](crate::panel::host::SurfaceSpec::tooltip):
//! 5 px above the widget, no pointer, no keyboard, no shadow), sizes it with [`tooltip_size`] and
//! draws it with [`tooltip`]. The card is the popups' colour rounded by 4, the text 6 px from its
//! sides and 4 px from its top and bottom, wrapped at 360 px less those.

// The panel's components show their tooltips with it (CMP.1).
#![cfg_attr(not(test), allow(dead_code))]

use std::sync::Arc;

use smithay::utils::{Logical, Size};

use super::Ctx;
use crate::ui::kit::{measure::TextMeasure, rect, widget_id, Align, RichText, TextStyle, Theme};

/// The widest a tooltip gets (logical pixels); longer text wraps.
pub const TOOLTIP_MAX_WIDTH: i32 = 360;
/// The text's distance from the card's sides and from its top and bottom.
const PADDING: (i32, i32) = (6, 4);
/// The card's corner radius.
const RADIUS: f32 = 4.0;
/// The most lines a tooltip shows; more end in "…".
pub const TOOLTIP_MAX_LINES: u16 = 12;

/// The card's parts.
const CARD: u8 = 0;
const TEXT: u8 = 1;

/// The size of the tooltip card for `text`, at most `max_width` wide (0 or less: the text
/// alone decides, up to [`TOOLTIP_MAX_WIDTH`]).
pub fn tooltip_size(
    text: &RichText,
    theme: &Theme,
    measure: &mut TextMeasure<'_>,
    max_width: i32,
) -> Size<i32, Logical> {
    let max_width = if max_width > 0 {
        max_width.min(TOOLTIP_MAX_WIDTH)
    } else {
        TOOLTIP_MAX_WIDTH
    };
    let wrap = (max_width - 2 * PADDING.0).max(1);
    let metrics = measure.paragraph(text, theme.font(TextStyle::Body), wrap, TOOLTIP_MAX_LINES);
    if metrics.lines == 0 {
        return Size::default();
    }
    (
        (metrics.width + 2 * PADDING.0).min(max_width),
        metrics.height + 2 * PADDING.1,
    )
        .into()
}

/// The tooltip showing `text` on the whole of `frame` (sized by [`tooltip_size`]).
pub fn tooltip(frame: &mut crate::ui::kit::Frame, ctx: &Ctx<'_>, text: &Arc<RichText>) {
    let id = widget_id("tooltip");
    let theme = ctx.theme;
    let bounds = frame.bounds();
    frame.fill((id, CARD), bounds, theme.card, [RADIUS; 4]);
    let inner = rect(
        PADDING.0,
        PADDING.1,
        bounds.size.w - 2 * PADDING.0,
        bounds.size.h - 2 * PADDING.1,
    );
    frame.paragraph(
        (id, TEXT),
        inner,
        text,
        theme.font(TextStyle::Body),
        theme.text,
        theme.accent,
        TOOLTIP_MAX_LINES,
        Align::Start,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        panel::theme::PanelTheme,
        ui::kit::{measure::MeasureCache, Frame, Prim, WidgetState},
    };

    fn theme() -> Theme {
        Theme::panel(&PanelTheme::default(), 1)
    }

    #[test]
    fn a_tooltip_fits_its_text_and_wraps_at_360() {
        let theme = theme();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let short = tooltip_size(&RichText::plain("Volume 40 %"), &theme, &mut measure, 0);
        assert!(short.w > 2 * PADDING.0 && short.w < 200, "{short:?}");
        assert_eq!(short.h, theme.line(TextStyle::Body) + 2 * PADDING.1);
        let long = tooltip_size(&RichText::plain("word ".repeat(80)), &theme, &mut measure, 0);
        assert!(long.w <= TOOLTIP_MAX_WIDTH, "{long:?}");
        assert!(long.h > short.h, "it wraps: {long:?}");
        // A narrower limit wraps sooner; nothing to say is nothing to show.
        let narrow = tooltip_size(&RichText::plain("word ".repeat(80)), &theme, &mut measure, 200);
        assert!(narrow.w <= 200 && narrow.h > long.h, "{narrow:?}");
        assert_eq!(
            tooltip_size(&RichText::plain("  "), &theme, &mut measure, 0),
            Size::default()
        );
    }

    #[test]
    fn a_tooltip_is_a_rounded_card_with_its_text_inside_the_padding() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let mut frame = Frame::new((120, 26).into());
        tooltip(&mut frame, &ctx, &Arc::new(RichText::plain("Clock")));
        assert!(frame.hits.is_empty() && frame.stops.is_empty(), "it takes no input");
        match &frame.prims[..] {
            [Prim::Fill {
                rect: card,
                radii,
                color,
                ..
            }, Prim::Paragraph { rect: text, .. }] => {
                assert_eq!(*card, frame.bounds());
                assert_eq!(*radii, [RADIUS; 4]);
                assert_eq!(*color, theme.card);
                assert_eq!(*text, rect(6, 4, 108, 18));
            }
            prims => panic!("{prims:?}"),
        }
    }
}
