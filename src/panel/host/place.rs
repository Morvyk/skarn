//! Where shell surfaces go (02 §7.3, §7.6): pure functions of a card's size, the output's
//! rectangle and the bar's strip, so every rule is tested without a compositor.
//!
//! Rectangles are output-local logical pixels. Everything but the bar keeps [`MARGIN`] from the
//! output's edges and stays off the bar's strip (a popup anchored to a bar item sits `gap` above
//! it), except what its owner placed itself ([`Place::Fixed`]) and what covers the whole output
//! ([`Place::Cover`]). A card larger than the room it gets is cut to it: the source lays it out at
//! the size it was given, and its content scrolls.

use smithay::utils::{Logical, Point, Size};

use crate::ui::kit::{rect, Rect};

/// Around every placed surface, from the output's edges (UX §1.4).
pub const MARGIN: i32 = 8;

/// How much a submenu overlaps the row it opens from.
// Menus open submenus with it (KIT.11).
#[allow(dead_code)]
pub const SUBMENU_OVERLAP: i32 = 4;

/// The bar's shape on an output: how tall it is and, when it floats, how far from the output's
/// sides and bottom edge and how round (the `[panel]` keys, through the theme).
///
/// The *strip* is what the bar reserves: the output's bottom rows, full width, `reserved` tall
/// (the card and the gap under it). It is the windows' exclusive zone and what popups and toasts
/// keep off ([`Place::BarStrip`]). The *card* is what is drawn and takes the pointer: the strip
/// itself while docked, inset by the margin on both sides and at the bottom while floating, so
/// the gap belongs to whatever is below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarShape {
    /// The card's height.
    pub height: i32,
    /// The gap between the card and the output's sides and bottom edge; 0 while docked.
    pub margin: i32,
    /// The card's corner radius, before it is cut to half the height; 0 while docked.
    pub radius: i32,
    /// Whether it floats: a rounded card with a border and a shadow, not the docked strip with
    /// its line along the top.
    pub floating: bool,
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

    /// The strip's height: the card and the gap below it.
    pub fn reserved(self) -> i32 {
        self.height + self.margin
    }

    /// The card inside `strip` (output-local, what [`Place::BarStrip`] placed): inset at the
    /// sides and the bottom by the margin, never less than empty.
    pub fn card(self, strip: Rect) -> Rect {
        let side = self.margin.clamp(0, (strip.size.w / 2).max(0));
        let below = self.margin.clamp(0, strip.size.h.max(0));
        rect(
            strip.loc.x + side,
            strip.loc.y,
            strip.size.w - 2 * side,
            strip.size.h - below,
        )
    }

    /// The card's corner radius (logical): at most half its height, which is a pill.
    pub fn corner(self, card: Rect) -> f32 {
        self.radius.clamp(0, card.size.h / 2) as f32
    }
}

/// Where a surface is placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The bar's strip: the output's bottom rows, full width, as tall as the card asks (the
    /// bar's [`BarShape::reserved`] height; its card is [`BarShape::card`] inside it).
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
    // What placed surfaces must stay inside: the output less the margins, and above the bar.
    let left = bounds.loc.x + MARGIN;
    let right = bounds.loc.x + bounds.size.w - MARGIN;
    let top = bounds.loc.y + MARGIN;
    let floor = bar.map_or(bounds.loc.y + bounds.size.h, |bar| {
        bar.loc.y.min(bounds.loc.y + bounds.size.h)
    });
    let bottom = floor - MARGIN;
    let room_w = (right - left).max(0);
    match place {
        Place::BarStrip => {
            let h = h.min(bounds.size.h);
            rect(bounds.loc.x, bounds.loc.y + bounds.size.h - h, bounds.size.w, h)
        }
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
            rect(slide(x, w, left, right), y, w, h)
        }
    }
}

/// `start` of something `len` long moved into `[min, max − len]`; to `min` when it is longer.
fn slide(start: i32, len: i32, min: i32, max: i32) -> i32 {
    start.min(max - len).max(min)
}

/// The toasts' stack (02 §7.6, UX §6.3): bottom-right on the output, 10 px from the right edge
/// and 5 px above the bar, the newest nearest the bar, 8 px apart, and no taller than three
/// quarters of the output: the oldest that would reach higher are left out. Pure: the owner
/// (CMP) opens each toast [`Place::Fixed`] at the origin it gets here and animates moves itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToastStack {
    /// From the output's right edge.
    pub right: i32,
    /// Above the bar (or the output's bottom edge without one).
    pub above_bar: i32,
    /// Between two toasts.
    pub spacing: i32,
}

impl Default for ToastStack {
    fn default() -> ToastStack {
        ToastStack {
            right: 10,
            above_bar: 5,
            spacing: 8,
        }
    }
}

impl ToastStack {
    /// The origins of toasts of `sizes`, newest first, on an output of `bounds` with the bar's
    /// strip `bar`: one per toast that fits, in the same order (the rest, the oldest, are left
    /// out).
    pub fn layout(&self, sizes: &[Size<i32, Logical>], bounds: Rect, bar: Option<Rect>) -> Vec<Point<i32, Logical>> {
        let floor = bar.map_or(bounds.loc.y + bounds.size.h, |bar| bar.loc.y) - self.above_bar;
        // Three quarters of the output's height, from its bottom edge.
        let ceiling = bounds.loc.y + bounds.size.h - bounds.size.h * 3 / 4;
        let edge = bounds.loc.x + bounds.size.w - self.right;
        let mut bottom = floor;
        let mut origins = Vec::with_capacity(sizes.len());
        for size in sizes {
            let y = bottom - size.h;
            // The newest always shows, whatever its height.
            if y < ceiling && !origins.is_empty() {
                break;
            }
            origins.push(Point::from(((edge - size.w).max(bounds.loc.x), y)));
            bottom = y - self.spacing;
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

    /// The bar's strip on [`OUTPUT`]: 46 px tall.
    fn bar() -> Rect {
        place(&Place::BarStrip, size(2560, 46), output(), None)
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
        assert_eq!(
            place(&Place::BarStrip, size(10, 900), rect(0, 0, 800, 600), None),
            rect(0, 0, 800, 600)
        );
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
        let bar = place(&Place::BarStrip, size(1280, 46), small, None);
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
        let bar = place(&Place::BarStrip, size(1280, 46), small, None);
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
        let origins = stack.layout(&sizes, output(), Some(bar()));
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
        let bar = place(&Place::BarStrip, size(1280, 46), small, None);
        let sizes = vec![size(380, 150); 6];
        let origins = stack.layout(&sizes, small, Some(bar));
        // 720 / 4 = 180: toasts end below y = 180.
        assert!(origins.len() < 6);
        assert!(origins.iter().all(|origin| origin.y >= 180));
        // One that is taller than all of it still shows, alone.
        let origins = stack.layout(&[size(380, 700), size(380, 90)], small, Some(bar));
        assert_eq!(origins.len(), 1);
    }

    /// A floating bar of 46 px with the default 8 px gap and 14 px corners.
    const FLOATING: BarShape = BarShape {
        height: 46,
        margin: 8,
        radius: 14,
        floating: true,
    };

    #[test]
    fn a_floating_bar_reserves_its_gap_and_its_card_is_inset_in_the_strip() {
        assert_eq!(FLOATING.reserved(), 54);
        let strip = place(&Place::BarStrip, size(2560, 54), output(), None);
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
        let strip = place(&Place::BarStrip, size(2560, docked.reserved()), output(), None);
        assert_eq!(docked.card(strip), strip);
        assert_eq!(docked.corner(strip), 0.0);
        // A margin of 0 floats flush: the zone is the height.
        let flush = BarShape { margin: 0, ..FLOATING };
        assert_eq!(flush.reserved(), 46);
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
        let strip = place(&Place::BarStrip, size(2560, 54), output(), None);
        // A popup anchored on the card's launcher button, 5 px above it, as high as asked and
        // slid to the output's margin.
        let button = rect(12, 1386, 46, 46);
        let card = place(&above(button), size(300, 200), output(), Some(strip));
        assert_eq!(card, rect(MARGIN, 1386 - 5 - 200, 300, 200));
        // A centred one is kept off the strip and the margin above it.
        let centred = place(&Place::Centred, size(300, 4000), output(), Some(strip));
        assert_eq!(centred.loc.y + centred.size.h, 1386 - MARGIN);
        // The toasts sit 5 px above the card's top.
        let origins = ToastStack::default().layout(&[size(380, 90)], output(), Some(strip));
        assert_eq!(origins, vec![Point::from((2560 - 10 - 380, 1386 - 5 - 90))]);
    }

    #[test]
    fn the_card_and_its_corners_land_on_whole_physical_pixels_at_every_scale() {
        use crate::decor::physical_rect;
        use smithay::utils::Scale;
        for (scale, w, h) in [(1.0, 1920, 1080), (1.5, 1707, 960), (2.0, 1920, 1080)] {
            let bounds = rect(0, 0, w, h);
            let strip = place(&Place::BarStrip, size(w, 54), bounds, None);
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
