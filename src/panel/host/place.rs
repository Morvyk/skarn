//! Where shell surfaces go (02 §7.3, §7.6): pure functions of a card's size, the output's
//! rectangle and the bar's strip, so every rule is tested without a compositor.
//!
//! Rectangles are output-local logical pixels. The bar is along one edge of the output (`[panel]
//! position`, [`BarShape::edge`]): a row along the top or the bottom, a column along the left or
//! the right. Everything but the bar keeps [`MARGIN`] from the output's edges and stays off the
//! bar's strip (a popup anchored to a bar item sits `gap` away from it, on the side away from the
//! output's edge: [`Edge::away_from`]), except what its owner placed itself ([`Place::Fixed`])
//! and what covers the whole output ([`Place::Cover`]). A card larger than the room it gets is cut
//! to it: the source lays it out at the size it was given, and its content scrolls.

use smithay::utils::{Logical, Point, Size};

use crate::{
    panel::config::PanelPosition,
    ui::kit::{rect, Rect},
};

/// Around every placed surface, from the output's edges (UX §1.4).
pub const MARGIN: i32 = 8;

/// How much a submenu overlaps the row it opens from.
// Menus open submenus with it (KIT.11).
#[allow(dead_code)]
pub const SUBMENU_OVERLAP: i32 = 4;

/// The bar's shape on an output: which edge it is along, how thick it is and, when it floats,
/// how far from the output's edges and how round (the `[panel]` keys, through the theme).
///
/// The *strip* is what the bar reserves ([`BarShape::strip`]): the rows (or, for a bar along the
/// left or the right, the columns) of the output along the bar's edge, from end to end,
/// `reserved` thick (the card and the gap between it and the edge). It is the windows' exclusive
/// zone and what popups and toasts keep off. The *card* is what is drawn and takes the pointer:
/// the strip itself while docked, inset by the margin at both ends and on the edge's side while
/// floating, so the gap belongs to whatever is behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarShape {
    /// The card's thickness: its height along the top or the bottom edge, its width along the
    /// left or the right one (`[panel] height`).
    pub height: i32,
    /// The gap between the card and the output's edges (the one it is along and the two at its
    /// ends); 0 while docked.
    pub margin: i32,
    /// The card's corner radius, before it is cut to half the thickness; 0 while docked.
    pub radius: i32,
    /// Whether it floats: a rounded card with a border and a shadow, not the docked strip with
    /// its line along the side that faces the windows.
    pub floating: bool,
    /// The edge of the output it is along.
    pub edge: PanelPosition,
}

/// The strip `thickness` thick along `edge` of `bounds`, from end to end; never thicker than
/// `bounds`.
pub fn edge_strip(edge: PanelPosition, thickness: i32, bounds: Rect) -> Rect {
    let (x, y) = (bounds.loc.x, bounds.loc.y);
    let (w, h) = (bounds.size.w.max(0), bounds.size.h.max(0));
    let thick = thickness.clamp(0, if edge.vertical() { w } else { h });
    match edge {
        PanelPosition::Bottom => rect(x, y + h - thick, w, thick),
        PanelPosition::Top => rect(x, y, w, thick),
        PanelPosition::Left => rect(x, y, thick, h),
        PanelPosition::Right => rect(x + w - thick, y, thick, h),
    }
}

/// What `bounds` (the output) has left beside the bar's strip `bar`: everything without one. The
/// strip is one [`edge_strip`] made: it runs from end to end along the edge it touches, which is
/// how its edge is told (a strip as thick as the output leaves nothing).
pub fn beside_bar(bounds: Rect, bar: Option<Rect>) -> Rect {
    let (mut left, mut top) = (bounds.loc.x, bounds.loc.y);
    let (mut right, mut bottom) = (left + bounds.size.w.max(0), top + bounds.size.h.max(0));
    if let Some(bar) = bar.filter(|bar| !bar.size.is_empty()) {
        let (bar_right, bar_bottom) = (bar.loc.x + bar.size.w, bar.loc.y + bar.size.h);
        if bar.size.w >= bounds.size.w {
            // A row: along the top when it starts there and ends above the bottom edge.
            if bar.loc.y <= top && bar_bottom < bottom {
                top = bar_bottom.clamp(top, bottom);
            } else {
                bottom = bar.loc.y.clamp(top, bottom);
            }
        } else if bar.loc.x <= left {
            left = bar_right.clamp(left, right);
        } else {
            right = bar.loc.x.clamp(left, right);
        }
    }
    rect(left, top, right - left, bottom - top)
}

impl BarShape {
    /// Whether the bar has anything to lose under a maximized window: it floats and has a gap or
    /// a rounding (a docked bar, or a floating one with margin and radius 0, is flush already).
    pub fn can_flatten(self) -> bool {
        self.floating && (self.margin > 0 || self.radius > 0)
    }

    /// The shape `flat` of the way (0: this one, 1: flush and square) to the flush bar, in whole
    /// logical pixels. It floats (draws as a card) until it is all the way there.
    pub fn flattened(self, flat: f32) -> BarShape {
        if !self.can_flatten() {
            return self;
        }
        let keep = 1.0 - flat.clamp(0.0, 1.0);
        let scaled = |value: i32| (value as f32 * keep).round() as i32;
        BarShape {
            margin: scaled(self.margin),
            radius: scaled(self.radius),
            floating: keep > 0.0,
            ..self
        }
    }

    /// The strip's thickness: the card and the gap between it and the output's edge.
    pub fn reserved(self) -> i32 {
        self.height + self.margin
    }

    /// Whether the bar is a column: along the left or the right edge.
    pub fn vertical(self) -> bool {
        self.edge.vertical()
    }

    /// The bar's strip in `bounds` (the output's rectangle): [`BarShape::reserved`] thick along
    /// its edge, never thicker than the output.
    pub fn strip(self, bounds: Rect) -> Rect {
        edge_strip(self.edge, self.reserved(), bounds)
    }

    /// The card inside `strip` (output-local, [`BarShape::strip`]): inset by the margin at both
    /// ends and on the side of the output's edge, never less than empty.
    pub fn card(self, strip: Rect) -> Rect {
        let (x, y, w, h) = (strip.loc.x, strip.loc.y, strip.size.w.max(0), strip.size.h.max(0));
        let (along, across) = if self.vertical() { (h, w) } else { (w, h) };
        let end = self.margin.clamp(0, along / 2);
        let out = self.margin.clamp(0, across);
        match self.edge {
            PanelPosition::Bottom => rect(x + end, y, w - 2 * end, h - out),
            PanelPosition::Top => rect(x + end, y + out, w - 2 * end, h - out),
            PanelPosition::Left => rect(x + out, y + end, w - out, h - 2 * end),
            PanelPosition::Right => rect(x, y + end, w - out, h - 2 * end),
        }
    }

    /// The card's corner radius (logical): at most half its thickness, which is a pill.
    pub fn corner(self, card: Rect) -> f32 {
        self.radius.clamp(0, (card.size.w.min(card.size.h) / 2).max(0)) as f32
    }

    /// The offset of a bar moved `distance` logical pixels towards the output's edge it is along
    /// (a hiding bar slides out that way).
    pub fn slid(self, distance: f32) -> (f32, f32) {
        match self.edge {
            PanelPosition::Bottom => (0.0, distance),
            PanelPosition::Top => (0.0, -distance),
            PanelPosition::Left => (-distance, 0.0),
            PanelPosition::Right => (distance, 0.0),
        }
    }
}

/// Where a surface is placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The bar's strip, which its shape places ([`BarShape::strip`], along the edge `[panel]
    /// position` names; its card is [`BarShape::card`] inside it). The host places the bar from
    /// its shape; [`place`] hands back the strip it is given.
    BarStrip,
    /// Anchored to a rectangle (a button's rectangle in the bar, a menu row), on `edge`'s side of
    /// it, `gap` away (negative: overlapping), aligned with it across as `align` says.
    Anchored {
        anchor: Rect,
        edge: Edge,
        gap: i32,
        align: CrossAlign,
    },
    /// At a point with an offset, mirrored to the point's other side on an axis that would cross
    /// the far edge (the clipboard manager, UX §9).
    AtPoint {
        point: Point<i32, Logical>,
        offset: (i32, i32),
    },
    /// Centred in the work area (the output without the bar's strip).
    Centred,
    /// Where its owner computed (toasts, through [`ToastStack`]): never moved.
    Fixed(Point<i32, Logical>),
    /// The whole output, whatever size is asked: the wallpaper, the lock screen.
    Cover,
}

/// Which side of its anchor a surface goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Above,
    Below,
    Right,
    Left,
}

impl Edge {
    /// The side of a bar item its popup, menu or tooltip opens on: away from the output's edge
    /// the bar is along (above a bar along the bottom, to the right of one along the left).
    pub fn away_from(bar: PanelPosition) -> Edge {
        match bar {
            PanelPosition::Bottom => Edge::Above,
            PanelPosition::Top => Edge::Below,
            PanelPosition::Left => Edge::Right,
            PanelPosition::Right => Edge::Left,
        }
    }

    /// The offset a surface on this side of its anchor comes in from as it opens: `distance`
    /// logical pixels back towards the anchor (a popup above its button rises into place).
    pub fn slide_in(self, distance: i32) -> (i32, i32) {
        match self {
            Edge::Above => (0, distance),
            Edge::Below => (0, -distance),
            Edge::Right => (-distance, 0),
            Edge::Left => (distance, 0),
        }
    }
}

/// How a surface lines up with its anchor across the edge it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossAlign {
    Centre,
    /// Its left (or top) edge on the anchor's.
    Start,
    /// Its right (or bottom) edge on the anchor's.
    End,
}

/// Where a card of `size` goes: `bounds` is the output's logical rectangle (output-local, so at
/// the origin), `bar` the bar's strip when the output shows one. See the module documentation.
pub fn place(place: &Place, size: Size<i32, Logical>, bounds: Rect, bar: Option<Rect>) -> Rect {
    let (w, h) = (size.w.max(0), size.h.max(0));
    // What placed surfaces must stay inside: the output beside the bar's strip, less the margins.
    let beside = beside_bar(bounds, bar);
    let left = beside.loc.x + MARGIN;
    let right = beside.loc.x + beside.size.w - MARGIN;
    let top = beside.loc.y + MARGIN;
    let bottom = beside.loc.y + beside.size.h - MARGIN;
    let room_w = (right - left).max(0);
    match place {
        // The bar is placed by its shape: here it is the strip it was given.
        Place::BarStrip => bar.unwrap_or_default(),
        Place::Cover => bounds,
        Place::Fixed(at) => rect(at.x, at.y, w, h),
        Place::Centred => {
            let (w, h) = (w.min(room_w), h.min((bottom - top).max(0)));
            let x = left + (room_w - w) / 2;
            let y = top + ((bottom - top).max(0) - h) / 2;
            rect(x, y, w, h)
        }
        Place::AtPoint { point, offset } => {
            let (w, h) = (w.min(room_w), h.min((bottom - top).max(0)));
            let mut x = point.x + offset.0;
            if x + w > right {
                x = point.x - offset.0 - w;
            }
            let mut y = point.y + offset.1;
            if y + h > bottom {
                y = point.y - offset.1 - h;
            }
            rect(slide(x, w, left, right), slide(y, h, top, bottom), w, h)
        }
        Place::Anchored {
            anchor,
            edge,
            gap,
            align,
        } => anchored(*anchor, *edge, *gap, *align, (w, h), (left, right, top, bottom)),
    }
}

/// [`Place::Anchored`]; `room` is (left, right, top, bottom) of what the surface must stay in.
fn anchored(
    anchor: Rect,
    edge: Edge,
    gap: i32,
    align: CrossAlign,
    (w, h): (i32, i32),
    room: (i32, i32, i32, i32),
) -> Rect {
    let (left, right, top, bottom) = room;
    let (a_left, a_top) = (anchor.loc.x, anchor.loc.y);
    let (a_right, a_bottom) = (a_left + anchor.size.w, a_top + anchor.size.h);
    let across = |start: i32, len: i32, size: i32| match align {
        CrossAlign::Centre => start + (len - size) / 2,
        CrossAlign::Start => start,
        CrossAlign::End => start + len - size,
    };
    match edge {
        Edge::Above | Edge::Below => {
            let w = w.min((right - left).max(0));
            let x = slide(across(a_left, anchor.size.w, w), w, left, right);
            // The side with room for the card, preferring the one asked for; with room on
            // neither, the one asked for, cut to what it has.
            let above = (a_top - gap - top).max(0);
            let below = (bottom - (a_bottom + gap)).max(0);
            let up = match edge {
                Edge::Above => h <= above || above >= below,
                _ => !(h <= below || below >= above),
            };
            if up {
                let h = h.min(above);
                rect(x, a_top - gap - h, w, h)
            } else {
                let h = h.min(below);
                rect(x, a_bottom + gap, w, h)
            }
        }
        Edge::Right | Edge::Left => {
            let h = h.min((bottom - top).max(0));
            let y = slide(across(a_top, anchor.size.h, h), h, top, bottom);
            let w = w.min((right - left).max(0));
            let on_right = a_right + gap;
            let on_left = a_left - gap - w;
            let fits_right = on_right + w <= right;
            let fits_left = on_left >= left;
            let x = match edge {
                Edge::Right if fits_right || !fits_left => on_right,
                Edge::Right => on_left,
                _ if fits_left || !fits_right => on_left,
                _ => on_right,
            };
            // An anchor outside the room is an item of a bar along the left or the right edge:
            // its popup sits `gap` from it, as one above a bar along the bottom does, not the
            // margin from the strip.
            let min = if a_right <= left { left.min(on_right) } else { left };
            let max = if a_left >= right { right.max(on_left + w) } else { right };
            rect(slide(x, w, min, max), y, w, h)
        }
    }
}

/// `start` of something `len` long moved into `[min, max − len]`; to `min` when it is longer.
fn slide(start: i32, len: i32, min: i32, max: i32) -> i32 {
    start.min(max - len).max(min)
}

/// The toasts' stack (02 §7.6, UX §6.3): in what the bar's strip leaves of the output, in the
/// corner at the bar's end (where its clock and bell are), on the bar's side of the output:
///
/// | the bar is along | the corner | the stack grows |
/// |---|---|---|
/// | the bottom | bottom right, above the bar | up |
/// | the top | top right, under the bar | down |
/// | the right | bottom right, left of the bar | up |
/// | the left | bottom left, right of the bar | up |
///
/// 10 px from the output's side edge (or a bar along it) and 5 px from its bottom or top edge
/// (or a bar along it), the newest nearest that edge, 8 px apart, and no taller than three
/// quarters of the output: the oldest that would reach further are left out. Pure: the owner
/// (CMP) opens each toast [`Place::Fixed`] at the origin it gets here and animates moves itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToastStack {
    /// From the output's left or right edge (or a bar along it).
    pub side: i32,
    /// From the output's bottom or top edge (or a bar along it), where the stack starts.
    pub from_bar: i32,
    /// Between two toasts.
    pub spacing: i32,
}

impl Default for ToastStack {
    fn default() -> ToastStack {
        ToastStack {
            side: 10,
            from_bar: 5,
            spacing: 8,
        }
    }
}

impl ToastStack {
    /// Whether the stack is at the output's left for a bar along `edge` (else at its right).
    pub fn at_left(edge: PanelPosition) -> bool {
        edge == PanelPosition::Left
    }

    /// The origins of toasts of `sizes`, newest first, on an output of `bounds` with the bar's
    /// strip `bar` along `edge`: one per toast that fits, in the same order (the rest, the
    /// oldest, are left out). `edge` picks the corner whether or not the output has a bar.
    pub fn layout(
        &self,
        sizes: &[Size<i32, Logical>],
        bounds: Rect,
        bar: Option<Rect>,
        edge: PanelPosition,
    ) -> Vec<Point<i32, Logical>> {
        let beside = beside_bar(bounds, bar);
        let (left, right) = (beside.loc.x, beside.loc.x + beside.size.w);
        let (top, bottom) = (beside.loc.y, beside.loc.y + beside.size.h);
        // A toast wider than the room starts at its left edge, at either side.
        let x = |w: i32| {
            if Self::at_left(edge) {
                (left + self.side).min(right - w).max(left)
            } else {
                (right - self.side - w).max(left)
            }
        };
        // Three quarters of the output's height from the edge the stack starts at, and never
        // over a bar along the far edge.
        let reach = bounds.size.h * 3 / 4;
        let mut origins = Vec::with_capacity(sizes.len());
        if edge == PanelPosition::Top {
            let limit = (bounds.loc.y + reach).min(bottom);
            let mut y = top + self.from_bar;
            for size in sizes {
                // The newest always shows, whatever its height.
                if y + size.h > limit && !origins.is_empty() {
                    break;
                }
                origins.push(Point::from((x(size.w), y)));
                y += size.h + self.spacing;
            }
        } else {
            let limit = (bounds.loc.y + bounds.size.h - reach).max(top);
            let mut end = bottom - self.from_bar;
            for size in sizes {
                let y = end - size.h;
                if y < limit && !origins.is_empty() {
                    break;
                }
                origins.push(Point::from((x(size.w), y)));
                end = y - self.spacing;
            }
        }
        origins
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i32, h: i32) -> Size<i32, Logical> {
        (w, h).into()
    }

    /// A 2560 × 1440 output (DP-1 at 1.5).
    const OUTPUT: (i32, i32, i32, i32) = (0, 0, 2560, 1440);

    fn output() -> Rect {
        rect(OUTPUT.0, OUTPUT.1, OUTPUT.2, OUTPUT.3)
    }

    /// A docked bar 46 px thick along `edge`.
    fn docked(edge: PanelPosition) -> BarShape {
        BarShape {
            height: 46,
            margin: 0,
            radius: 0,
            floating: false,
            edge,
        }
    }

    /// The bar's strip on [`OUTPUT`]: 46 px tall, along the bottom.
    fn bar() -> Rect {
        docked(PanelPosition::Bottom).strip(output())
    }

    fn above(anchor: Rect) -> Place {
        Place::Anchored {
            anchor,
            edge: Edge::Above,
            gap: 5,
            align: CrossAlign::Centre,
        }
    }

    fn inside(inner: Rect, outer: Rect) -> bool {
        outer.contains_rect(inner)
    }

    #[test]
    fn the_bar_is_the_bottom_strip() {
        assert_eq!(bar(), rect(0, 1394, 2560, 46));
        // Never taller than the output.
        let huge = BarShape {
            height: 900,
            ..docked(PanelPosition::Bottom)
        };
        assert_eq!(huge.strip(rect(0, 0, 800, 600)), rect(0, 0, 800, 600));
        // Placed as `BarStrip`, the bar is the strip its shape made.
        assert_eq!(place(&Place::BarStrip, size(1, 1), output(), Some(bar())), bar());
    }

    #[test]
    fn the_strip_runs_along_the_edge_the_bar_is_on() {
        let strips = PanelPosition::ALL.map(|edge| docked(edge).strip(output()));
        assert_eq!(
            strips,
            [
                rect(0, 1394, 2560, 46),
                rect(0, 0, 2560, 46),
                rect(0, 0, 46, 1440),
                rect(2514, 0, 46, 1440),
            ]
        );
        // Never thicker than the output, on an output that is not at the origin either.
        let small = rect(100, 50, 30, 600);
        assert_eq!(docked(PanelPosition::Left).strip(small), small);
        assert_eq!(docked(PanelPosition::Right).strip(small), small);
        assert_eq!(docked(PanelPosition::Top).strip(small), rect(100, 50, 30, 46));
        // What each leaves of the output.
        let left = PanelPosition::ALL.map(|edge| beside_bar(output(), Some(docked(edge).strip(output()))));
        assert_eq!(
            left,
            [
                rect(0, 0, 2560, 1394),
                rect(0, 46, 2560, 1394),
                rect(46, 0, 2514, 1440),
                rect(0, 0, 2514, 1440),
            ]
        );
        assert_eq!(beside_bar(output(), None), output());
        assert_eq!(beside_bar(output(), Some(rect(0, 1440, 2560, 0))), output());
        // A strip as thick as the output leaves nothing.
        assert!(beside_bar(output(), Some(output())).size.is_empty());
    }

    #[test]
    fn popups_open_away_from_the_edge_and_keep_off_the_strip_on_every_edge() {
        // (the bar's edge, a button of the bar's card, where a 400 x 300 popup lands)
        let cases = [
            (PanelPosition::Bottom, rect(1200, 1394, 60, 46), rect(1030, 1089, 400, 300)),
            (PanelPosition::Top, rect(1200, 0, 60, 46), rect(1030, 51, 400, 300)),
            (PanelPosition::Left, rect(0, 600, 46, 60), rect(51, 480, 400, 300)),
            (PanelPosition::Right, rect(2514, 600, 46, 60), rect(2109, 480, 400, 300)),
        ];
        for (edge, button, expected) in cases {
            let strip = docked(edge).strip(output());
            let popup = Place::Anchored {
                anchor: button,
                edge: Edge::away_from(edge),
                gap: 5,
                align: CrossAlign::Centre,
            };
            let card = place(&popup, size(400, 300), output(), Some(strip));
            assert_eq!(card, expected, "{edge:?}");
            assert!(card.intersection(strip).is_none_or(|common| common.size.is_empty()), "{edge:?}");
            // A card too large for the room is cut to it and still keeps off the strip.
            let big = place(&popup, size(4000, 4000), output(), Some(strip));
            assert!(inside(big, beside_bar(output(), Some(strip))), "{edge:?}: {big:?}");
            // Centred surfaces and those at a point stay in the room too.
            let centred = place(&Place::Centred, size(4000, 4000), output(), Some(strip));
            assert!(inside(centred, beside_bar(output(), Some(strip))), "{edge:?}");
            let at = Place::AtPoint {
                point: Point::from((button.loc.x, button.loc.y)),
                offset: (12, 12),
            };
            let pointed = place(&at, size(300, 200), output(), Some(strip));
            assert!(inside(pointed, beside_bar(output(), Some(strip))), "{edge:?}: {pointed:?}");
        }
        // The launcher's card starts on its button's edge: its left edge along the top or the
        // bottom, its top edge along the left or the right.
        let start = |edge, button| Place::Anchored {
            anchor: button,
            edge: Edge::away_from(edge),
            gap: 5,
            align: CrossAlign::Start,
        };
        let left = docked(PanelPosition::Left).strip(output());
        let card = place(&start(PanelPosition::Left, rect(0, 12, 46, 46)), size(560, 700), output(), Some(left));
        assert_eq!((card.loc.x, card.loc.y), (51, 12));
        // A submenu near a bar along the right edge still flips to its row's left.
        let right = docked(PanelPosition::Right).strip(output());
        let row = rect(2200, 600, 240, 30);
        let submenu = Place::Anchored {
            anchor: row,
            edge: Edge::Right,
            gap: -SUBMENU_OVERLAP,
            align: CrossAlign::Start,
        };
        let card = place(&submenu, size(240, 200), output(), Some(right));
        assert_eq!(card, rect(2200 + SUBMENU_OVERLAP - 240, 600, 240, 200));
    }

    #[test]
    fn a_popup_slides_in_from_its_anchor_s_side() {
        assert_eq!(Edge::away_from(PanelPosition::Bottom).slide_in(6), (0, 6));
        assert_eq!(Edge::away_from(PanelPosition::Top).slide_in(6), (0, -6));
        assert_eq!(Edge::away_from(PanelPosition::Left).slide_in(6), (-6, 0));
        assert_eq!(Edge::away_from(PanelPosition::Right).slide_in(6), (6, 0));
    }

    #[test]
    fn bar_popups_sit_above_their_button_centred() {
        let button = rect(1200, 1394, 60, 46);
        let popup = place(&above(button), size(400, 500), output(), Some(bar()));
        // Its bottom edge 5 px above the button, centred on it.
        assert_eq!(popup, rect(1030, 889, 400, 500));
        assert!(popup.loc.y + popup.size.h <= bar().loc.y);
    }

    #[test]
    fn the_launcher_lands_at_the_left_margin() {
        // Kickoff: the launcher is the first button, the card slides right to the margin.
        let launcher = rect(4, 1394, 40, 46);
        let popup = place(&above(launcher), size(560, 712), output(), Some(bar()));
        assert_eq!(popup.loc.x, MARGIN);
        assert_eq!(popup.loc.y + popup.size.h, 1394 - 5);
        // And a button at the far right slides left to the margin.
        let clock = rect(2500, 1394, 56, 46);
        let popup = place(&above(clock), size(380, 400), output(), Some(bar()));
        assert_eq!(popup.loc.x + popup.size.w, 2560 - MARGIN);
    }

    #[test]
    fn a_card_taller_than_the_room_above_is_cut_to_it() {
        let small = rect(0, 0, 1280, 720);
        let bar = docked(PanelPosition::Bottom).strip(small);
        let button = rect(600, 674, 40, 46);
        let popup = place(&above(button), size(400, 900), small, Some(bar));
        assert_eq!(popup.loc.y, MARGIN);
        assert_eq!(popup.size.h, 674 - 5 - MARGIN);
        // Wider than the output: cut to it less the margins.
        let popup = place(&above(button), size(2000, 100), small, Some(bar));
        assert_eq!((popup.loc.x, popup.size.w), (MARGIN, 1280 - 2 * MARGIN));
    }

    #[test]
    fn below_flips_above_without_room() {
        let row = rect(100, 1300, 200, 30);
        let place_below = Place::Anchored {
            anchor: row,
            edge: Edge::Below,
            gap: 2,
            align: CrossAlign::Start,
        };
        let card = place(&place_below, size(200, 300), output(), Some(bar()));
        // No room between the row and the bar: it goes above the row, left edges aligned.
        assert_eq!(card, rect(100, 1300 - 2 - 300, 200, 300));
        let row = rect(100, 100, 200, 30);
        let place_below = Place::Anchored {
            anchor: row,
            edge: Edge::Below,
            gap: 2,
            align: CrossAlign::End,
        };
        assert_eq!(
            place(&place_below, size(250, 300), output(), Some(bar())),
            rect(50, 132, 250, 300)
        );
    }

    #[test]
    fn submenus_open_right_and_flip_left_at_the_edge() {
        let submenu = |row: Rect| Place::Anchored {
            anchor: row,
            edge: Edge::Right,
            gap: -SUBMENU_OVERLAP,
            align: CrossAlign::Start,
        };
        let row = rect(300, 600, 240, 30);
        assert_eq!(
            place(&submenu(row), size(240, 200), output(), Some(bar())),
            rect(536, 600, 240, 200)
        );
        // A row near the right edge: the submenu goes to its left, overlapping by as much.
        let row = rect(2200, 600, 240, 30);
        assert_eq!(
            place(&submenu(row), size(240, 200), output(), Some(bar())),
            rect(2200 + SUBMENU_OVERLAP - 240, 600, 240, 200)
        );
        // A row near the bar: slid up so the submenu stays off the bar.
        let row = rect(300, 1300, 240, 30);
        let card = place(&submenu(row), size(240, 200), output(), Some(bar()));
        assert_eq!(card.loc.y + card.size.h, bar().loc.y - MARGIN);
    }

    #[test]
    fn a_three_level_chain_fits_a_small_output() {
        let small = rect(0, 0, 1280, 720);
        let bar = docked(PanelPosition::Bottom).strip(small);
        // A tray menu above its item at the right end of the bar, then two submenus.
        let item = rect(1100, 674, 32, 46);
        let menu = place(&above(item), size(260, 300), small, Some(bar));
        let row = rect(menu.loc.x, menu.loc.y + 60, menu.size.w, 30);
        let first = place(
            &Place::Anchored {
                anchor: row,
                edge: Edge::Right,
                gap: -SUBMENU_OVERLAP,
                align: CrossAlign::Start,
            },
            size(260, 400),
            small,
            Some(bar),
        );
        let row = rect(first.loc.x, first.loc.y + 330, first.size.w, 30);
        let second = place(
            &Place::Anchored {
                anchor: row,
                edge: Edge::Right,
                gap: -SUBMENU_OVERLAP,
                align: CrossAlign::Start,
            },
            size(260, 300),
            small,
            Some(bar),
        );
        let room = rect(MARGIN, MARGIN, 1280 - 2 * MARGIN, 674 - 2 * MARGIN);
        for card in [first, second] {
            assert!(inside(card, room), "{card:?} in {room:?}");
        }
        // The first flipped left of the menu (no room on its right) and overlaps it; the second
        // has room on its parent's right again.
        assert_eq!(first.loc.x + first.size.w, menu.loc.x + SUBMENU_OVERLAP);
        assert_eq!(second.loc.x, first.loc.x + first.size.w - SUBMENU_OVERLAP);
        assert!(inside(menu, rect(MARGIN, MARGIN, 1280 - 2 * MARGIN, 674 - 5)));
    }

    #[test]
    fn at_a_point_it_mirrors_at_the_far_edges() {
        let at = |x, y| Place::AtPoint {
            point: Point::from((x, y)),
            offset: (12, 12),
        };
        assert_eq!(
            place(&at(100, 100), size(300, 200), output(), Some(bar())),
            rect(112, 112, 300, 200)
        );
        // Near the right edge and the bar: to the left of and above the point.
        assert_eq!(
            place(&at(2500, 1300), size(300, 200), output(), Some(bar())),
            rect(2500 - 12 - 300, 1300 - 12 - 200, 300, 200)
        );
        // Too big for either side: clamped inside the margins.
        let card = place(&at(1280, 700), size(2600, 2000), output(), Some(bar()));
        assert!(inside(card, rect(MARGIN, MARGIN, 2560 - 2 * MARGIN, 1394 - 2 * MARGIN)));
    }

    #[test]
    fn centred_is_in_the_work_area() {
        let card = place(&Place::Centred, size(600, 400), output(), Some(bar()));
        assert_eq!(card, rect(980, (1394 - 400) / 2, 600, 400));
        // Without a bar the whole output is the work area.
        let card = place(&Place::Centred, size(600, 400), output(), None);
        assert_eq!(card, rect(980, 520, 600, 400));
    }

    #[test]
    fn fixed_and_cover_are_left_alone() {
        let at = Point::from((2000, 1300));
        assert_eq!(
            place(&Place::Fixed(at), size(400, 90), output(), Some(bar())),
            rect(2000, 1300, 400, 90)
        );
        assert_eq!(place(&Place::Cover, size(1, 1), output(), Some(bar())), output());
    }

    #[test]
    fn placement_does_not_depend_on_the_scale() {
        // Placement is logical: the same output at 1, 1.5 and 2 is the same logical rectangle
        // (the painter converts), so the same cards land in the same places.
        let logical = [rect(0, 0, 2560, 1440), rect(0, 0, 2560, 1440), rect(0, 0, 2560, 1440)];
        let button = rect(1200, 1394, 60, 46);
        let places: Vec<Rect> = logical
            .iter()
            .map(|bounds| place(&above(button), size(400, 500), *bounds, Some(bar())))
            .collect();
        assert!(places.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn toasts_stack_up_from_the_bar_newest_first() {
        let stack = ToastStack::default();
        let sizes = [size(380, 90), size(380, 120), size(380, 90)];
        let origins = stack.layout(&sizes, output(), Some(bar()), PanelPosition::Bottom);
        let edge = 2560 - 10 - 380;
        assert_eq!(
            origins,
            vec![
                Point::from((edge, 1394 - 5 - 90)),
                Point::from((edge, 1394 - 5 - 90 - 8 - 120)),
                Point::from((edge, 1394 - 5 - 90 - 8 - 120 - 8 - 90)),
            ]
        );
    }

    #[test]
    fn the_oldest_toasts_give_way_at_three_quarters_of_the_height() {
        let stack = ToastStack::default();
        let small = rect(0, 0, 1280, 720);
        let bar = docked(PanelPosition::Bottom).strip(small);
        let sizes = vec![size(380, 150); 6];
        let origins = stack.layout(&sizes, small, Some(bar), PanelPosition::Bottom);
        // 720 / 4 = 180: toasts end below y = 180.
        assert!(origins.len() < 6);
        assert!(origins.iter().all(|origin| origin.y >= 180));
        // One that is taller than all of it still shows, alone.
        let origins = stack.layout(&[size(380, 700), size(380, 90)], small, Some(bar), PanelPosition::Bottom);
        assert_eq!(origins.len(), 1);
        // Under a bar along the top the same holds from the top: they end above y = 540.
        let bar = docked(PanelPosition::Top).strip(small);
        let origins = stack.layout(&sizes, small, Some(bar), PanelPosition::Top);
        assert!(origins.len() < 6 && origins.len() > 1);
        assert!(origins.iter().all(|origin| origin.y + 150 <= 540));
        let origins = stack.layout(&[size(380, 700), size(380, 90)], small, Some(bar), PanelPosition::Top);
        assert_eq!(origins, vec![Point::from((1280 - 10 - 380, 46 + 5))]);
    }

    /// A floating bar of 46 px with the default 8 px gap and 14 px corners.
    const FLOATING: BarShape = BarShape {
        height: 46,
        margin: 8,
        radius: 14,
        floating: true,
        edge: PanelPosition::Bottom,
    };

    #[test]
    fn a_floating_bar_reserves_its_gap_and_its_card_is_inset_in_the_strip() {
        assert_eq!(FLOATING.reserved(), 54);
        let strip = FLOATING.strip(output());
        assert_eq!(strip, rect(0, 1386, 2560, 54));
        let card = FLOATING.card(strip);
        assert_eq!(card, rect(8, 1386, 2544, 46));
        // The gap is what is left of the strip: the sides and the 8 px under the card.
        assert_eq!(card.loc.y + card.size.h + FLOATING.margin, 1440);
        // Docked: the card is the strip.
        let docked = BarShape {
            margin: 0,
            radius: 0,
            floating: false,
            ..FLOATING
        };
        let strip = docked.strip(output());
        assert_eq!(docked.card(strip), strip);
        assert_eq!(docked.corner(strip), 0.0);
        // A margin of 0 floats flush: the zone is the height.
        let flush = BarShape { margin: 0, ..FLOATING };
        assert_eq!(flush.reserved(), 46);
    }

    #[test]
    fn a_floating_card_keeps_its_gap_from_the_edge_and_both_ends_on_every_edge() {
        let cards = PanelPosition::ALL.map(|edge| {
            let shape = BarShape { edge, ..FLOATING };
            shape.card(shape.strip(output()))
        });
        assert_eq!(
            cards,
            [
                rect(8, 1386, 2544, 46),
                rect(8, 8, 2544, 46),
                rect(8, 8, 46, 1424),
                rect(2506, 8, 46, 1424),
            ]
        );
        for (edge, card) in PanelPosition::ALL.into_iter().zip(cards) {
            let shape = BarShape { edge, ..FLOATING };
            // The card is as thick as `[panel] height` says, and its corners are the radius.
            let thick = if edge.vertical() { card.size.w } else { card.size.h };
            assert_eq!((thick, shape.corner(card)), (46, 14.0), "{edge:?}");
            // Flat, it is the docked strip of that edge.
            let flat = shape.flattened(1.0);
            assert_eq!(flat.card(flat.strip(output())), docked(edge).strip(output()), "{edge:?}");
        }
        // A narrow column's corners are a pill at most, as a low row's.
        let slim = BarShape {
            radius: 64,
            edge: PanelPosition::Left,
            ..FLOATING
        };
        assert_eq!(slim.corner(slim.card(slim.strip(output()))), 23.0);
        // A hiding bar slides out over the edge it is along.
        assert_eq!(FLOATING.slid(70.0), (0.0, 70.0));
        assert_eq!(BarShape { edge: PanelPosition::Top, ..FLOATING }.slid(70.0), (0.0, -70.0));
        assert_eq!(BarShape { edge: PanelPosition::Left, ..FLOATING }.slid(70.0), (-70.0, 0.0));
        assert_eq!(BarShape { edge: PanelPosition::Right, ..FLOATING }.slid(70.0), (70.0, 0.0));
    }

    #[test]
    fn toasts_are_in_the_corner_at_the_bar_s_end_on_any_edge() {
        let stack = ToastStack::default();
        let sizes = [size(380, 90), size(380, 120)];
        let origins = |edge| stack.layout(&sizes, output(), Some(docked(edge).strip(output())), edge);
        // Above a bar along the bottom, at the right: the newest lowest.
        assert_eq!(
            origins(PanelPosition::Bottom),
            vec![
                Point::from((2560 - 10 - 380, 1394 - 5 - 90)),
                Point::from((2560 - 10 - 380, 1394 - 5 - 90 - 8 - 120)),
            ]
        );
        // Under a bar along the top, at the right: the newest highest, the older ones below it.
        assert_eq!(
            origins(PanelPosition::Top),
            vec![
                Point::from((2560 - 10 - 380, 46 + 5)),
                Point::from((2560 - 10 - 380, 46 + 5 + 90 + 8)),
            ]
        );
        // Beside a bar along the left or the right, at the bottom, growing up.
        assert_eq!(
            origins(PanelPosition::Left),
            vec![
                Point::from((46 + 10, 1440 - 5 - 90)),
                Point::from((46 + 10, 1440 - 5 - 90 - 8 - 120)),
            ]
        );
        assert_eq!(
            origins(PanelPosition::Right),
            vec![
                Point::from((2514 - 10 - 380, 1440 - 5 - 90)),
                Point::from((2514 - 10 - 380, 1440 - 5 - 90 - 8 - 120)),
            ]
        );
        // No bar is covered, however many toasts there are and wherever the stack starts.
        let many = vec![size(380, 300); 8];
        for edge in [PanelPosition::Bottom, PanelPosition::Top, PanelPosition::Left, PanelPosition::Right] {
            let strip = docked(edge).strip(output());
            let origins = stack.layout(&many, output(), Some(strip), edge);
            assert!(origins.len() > 1, "{edge:?}");
            for origin in origins {
                let toast = rect(origin.x, origin.y, 380, 300);
                assert!(!toast.overlaps(strip), "{edge:?}: {toast:?} is over the bar");
                assert!(output().contains_rect(toast), "{edge:?}: {toast:?} leaves the output");
            }
        }
        // An output without a bar (a fullscreen window's, a second one) has them in the same
        // corner, at its own edges.
        let bare = |edge| stack.layout(&sizes[..1], output(), None, edge)[0];
        assert_eq!(bare(PanelPosition::Top), Point::from((2560 - 10 - 380, 5)));
        assert_eq!(bare(PanelPosition::Left), Point::from((10, 1440 - 5 - 90)));
        // A toast wider than the room starts at its left edge, at either side.
        let narrow = rect(0, 0, 300, 720);
        for edge in [PanelPosition::Left, PanelPosition::Right] {
            assert_eq!(stack.layout(&sizes[..1], narrow, None, edge)[0].x, 0, "{edge:?}");
        }
    }

    #[test]
    fn the_card_is_never_negative_and_the_corners_are_a_pill_at_most() {
        // An output narrower than twice the margin has a card of no width, not a negative one.
        let narrow = rect(0, 0, 10, 54);
        assert!(FLOATING.card(narrow).size.w >= 0);
        assert_eq!(FLOATING.card(rect(0, 0, 0, 0)).size, size(0, 0));
        let card = rect(8, 0, 400, 46);
        assert_eq!(FLOATING.corner(card), 14.0);
        let round = BarShape { radius: 64, ..FLOATING };
        assert_eq!(round.corner(card), 23.0);
        let square = BarShape { radius: 0, ..FLOATING };
        assert_eq!(square.corner(card), 0.0);
    }

    #[test]
    fn popups_and_toasts_keep_off_the_whole_strip_of_a_floating_bar() {
        let strip = FLOATING.strip(output());
        // A popup anchored on the card's launcher button, 5 px above it, as high as asked and
        // slid to the output's margin.
        let button = rect(12, 1386, 46, 46);
        let card = place(&above(button), size(300, 200), output(), Some(strip));
        assert_eq!(card, rect(MARGIN, 1386 - 5 - 200, 300, 200));
        // A centred one is kept off the strip and the margin above it.
        let centred = place(&Place::Centred, size(300, 4000), output(), Some(strip));
        assert_eq!(centred.loc.y + centred.size.h, 1386 - MARGIN);
        // The toasts sit 5 px above the card's top.
        let origins = ToastStack::default().layout(&[size(380, 90)], output(), Some(strip), PanelPosition::Bottom);
        assert_eq!(origins, vec![Point::from((2560 - 10 - 380, 1386 - 5 - 90))]);
    }

    #[test]
    fn the_card_and_its_corners_land_on_whole_physical_pixels_at_every_scale() {
        use crate::decor::physical_rect;
        use smithay::utils::Scale;
        for (scale, w, h) in [(1.0, 1920, 1080), (1.5, 1707, 960), (2.0, 1920, 1080)] {
            let bounds = rect(0, 0, w, h);
            let strip = FLOATING.strip(bounds);
            let card = FLOATING.card(strip);
            let physical = physical_rect((0, 0).into(), card, Scale::from(scale));
            // The gap under the card and at its sides, in physical pixels, matches on both sides
            // to within the pixel the rounding of an odd logical width can move.
            let output = physical_rect((0, 0).into(), bounds, Scale::from(scale));
            let (left, right) = (physical.loc.x, output.size.w - physical.loc.x - physical.size.w);
            let below = output.size.h - physical.loc.y - physical.size.h;
            assert!((left - right).abs() <= 1, "{scale}: {left} {right}");
            assert_eq!(left, (8.0 * scale).round() as i32, "{scale}");
            assert_eq!(
                below,
                (h as f64 * scale).round() as i32 - (((h - 8) as f64) * scale).round() as i32,
                "{scale}"
            );
            // Its corner radius is a whole number of physical pixels at the scales that are
            // whole and the nearest half at 1.5: 21 px.
            let radius = FLOATING.corner(card) * scale as f32;
            assert!(radius.fract() == 0.0, "{scale}: {radius}");
        }
    }
}
