//! The placeholder card (05 §2.8.2): what a popup shows in place of a list it cannot show, in one
//! shape for every such state: a big glyph, a headline, one explanatory paragraph and, when the
//! state has a way out, one button under it.
//!
//! The Network and Bluetooth popups use it for "NetworkManager is not running", "Bluetooth is
//! off" and the rest of the state tables, and the packages that fill those popups (NET.2, BT.2)
//! use it for the states of their own. It draws with the kit: the glyph and text in the panel
//! theme's colours, the paragraph through `Frame::paragraph` (wrapped, never cut mid-word), the
//! button the kit's own ([`widgets::button`]). Everything is laid out from the card's width, so
//! the same card is the same height at any scale.

use std::sync::Arc;

use smithay::utils::{Logical, Size};

use super::{component::Cx, theme::PanelText};
use crate::ui::kit::{
    layout::LayoutCx,
    rect,
    widgets::{button, ButtonKind, Ctx},
    Align, Font, Frame, Rect, RichText, WidgetId, LINE_HEIGHT_SCALE,
};

/// Room around the card's content.
pub const PADDING: i32 = 24;
/// Between the glyph, the headline, the paragraph and the button.
pub const GAP: i32 = 10;
/// The glyph's size relative to the bar's.
const GLYPH_SCALE: f32 = 2.75;
/// The most lines of the paragraph.
const MAX_LINES: u16 = 4;
/// The button's size.
const BUTTON_HEIGHT: i32 = 36;
const BUTTON_WIDTH: i32 = 160;

/// A placeholder: what to say, and the button that goes with it, if any.
#[derive(Clone, Debug)]
pub struct Placeholder {
    /// A Nerd Font glyph.
    pub glyph: &'static str,
    pub headline: String,
    line: Arc<RichText>,
    /// The button's label.
    pub action: Option<String>,
}

impl PartialEq for Placeholder {
    fn eq(&self, other: &Self) -> bool {
        (self.glyph, &self.headline, &*self.line, &self.action)
            == (other.glyph, &other.headline, &*other.line, &other.action)
    }
}

/// Where a placeholder drew its button, for the owner to give an activation meaning.
pub type ActionRect = Option<Rect>;

impl Placeholder {
    pub fn new(glyph: &'static str, headline: impl Into<String>, line: &str) -> Placeholder {
        Placeholder {
            glyph,
            headline: headline.into(),
            line: Arc::new(RichText::plain(line)),
            action: None,
        }
    }

    /// With a button labelled `label`.
    pub fn with_action(mut self, label: impl Into<String>) -> Placeholder {
        self.action = Some(label.into());
        self
    }

    fn glyph_font(cx: &Cx<'_>) -> Font {
        let glyph = cx.theme.font(PanelText::Glyph);
        Font {
            size: (glyph.size * GLYPH_SCALE).round(),
            ..glyph
        }
    }

    fn line_height(font: Font) -> i32 {
        (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
    }

    /// The card's height at `width`: the padding, the glyph, the headline, the paragraph as it
    /// wraps, and the button.
    pub fn height(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) -> i32 {
        let body = cx.theme.font(PanelText::Body);
        let paragraph = lcx
            .measure
            .paragraph(&self.line, body, (width - 2 * PADDING).max(1), MAX_LINES);
        let mut height = PADDING + Self::line_height(Self::glyph_font(cx)) + GAP;
        height += cx.theme.line(PanelText::Strong) + GAP / 2 + paragraph.height;
        if self.action.is_some() {
            height += GAP + BUTTON_HEIGHT;
        }
        height + PADDING
    }

    /// Draws the card in `area` (the glyph at its top, the content centred across), the button
    /// as widget `action`. Returns the button's rectangle.
    pub fn draw(
        &self,
        frame: &mut Frame,
        cx: &Cx<'_>,
        lcx: &mut LayoutCx<'_, '_>,
        area: Rect,
        id: WidgetId,
        action: WidgetId,
    ) -> ActionRect {
        let theme = cx.theme;
        let width = (area.size.w - 2 * PADDING).max(1);
        let x = area.loc.x + PADDING;
        let mut y = area.loc.y + PADDING;
        let glyph = Self::glyph_font(cx);
        let glyph_line = Self::line_height(glyph);
        frame.text(
            (id, 0),
            rect(x, y, width, glyph_line),
            self.glyph,
            glyph,
            theme.subtext,
            Align::Centre,
        );
        y += glyph_line + GAP;
        let strong = theme.font(PanelText::Strong);
        let strong_line = theme.line(PanelText::Strong);
        frame.text(
            (id, 1),
            rect(x, y, width, strong_line),
            &self.headline,
            strong,
            theme.text,
            Align::Centre,
        );
        y += strong_line + GAP / 2;
        let body = theme.font(PanelText::Body);
        let paragraph = lcx.measure.paragraph(&self.line, body, width, MAX_LINES);
        frame.paragraph(
            (id, 2),
            rect(x, y, width, paragraph.height),
            &self.line,
            body,
            theme.subtext,
            theme.accent,
            MAX_LINES,
            Align::Centre,
        );
        y += paragraph.height;
        let label = self.action.as_deref()?;
        y += GAP;
        let button_rect = rect(
            area.loc.x + (area.size.w - BUTTON_WIDTH) / 2,
            y,
            BUTTON_WIDTH,
            BUTTON_HEIGHT,
        );
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        button(frame, &ctx, action, button_rect, label, ButtonKind::Secondary, true);
        Some(button_rect)
    }

    /// The card's size at `width`.
    pub fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) -> Size<i32, Logical> {
        (width, self.height(cx, lcx, width)).into()
    }
}
