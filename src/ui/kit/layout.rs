//! Layout with measurement (02 §3.4): the context a panel surface is laid out in, and [`Row`],
//! the flex row the bar and the popups' headers are made of.
//!
//! [`Row`] is a pure function of its items and a rectangle, so it is tested without fonts: the
//! caller measures content with the context's [`TextMeasure`] and hands the widths in.

// The panel's surfaces lay out with it (KIT.7, CMP.*).
#![allow(dead_code)]

use std::time::Duration;

use smithay::utils::{Logical, Size};

use super::{measure::TextMeasure, rect, Rect, Theme, WidgetState};

/// What a panel surface's layout reads besides its model: the theme, the widgets' state, the
/// text measure, the time and the output it is laid out for.
#[derive(Debug)]
pub struct LayoutCx<'a, 'm> {
    pub theme: &'a Theme,
    pub state: &'a WidgetState,
    pub measure: &'a mut TextMeasure<'m>,
    /// The monotonic time of this layout (animations, 02 §10.1).
    pub now: Duration,
    /// The host output's logical size.
    pub host: Size<i32, Logical>,
    /// The host output's scale, only for choices that must land on whole pixels (02 §10.3).
    pub scale: f64,
}

/// How wide an item of a [`Row`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    /// Exactly this wide, whatever else happens.
    Fixed(i32),
    /// As wide as its measured content, shortened when the row overflows (its text ellipsised).
    Content(i32),
    /// A share, by weight, of what the fixed and content items leave; nothing when the row is
    /// full.
    Flex(u16),
}

/// Which end of a [`Row`] an item is packed against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The row's start: the bar's left half.
    Start,
    /// The row's end: the bar's right half.
    End,
}

/// One item of a [`Row`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub width: Width,
    /// Its height, centred in the row; `None` for the row's height.
    pub height: Option<i32>,
    /// A content item given up first when the row overflows (the bar's task list).
    pub shrink_first: bool,
}

impl Item {
    /// An item of `width`, as tall as the row.
    pub fn new(width: Width) -> Item {
        Item {
            width,
            height: None,
            shrink_first: false,
        }
    }

    /// The item `height` tall, centred.
    pub fn height(self, height: i32) -> Item {
        Item {
            height: Some(height),
            ..self
        }
    }

    /// The item is given up first when the row overflows.
    pub fn shrink_first(self) -> Item {
        Item {
            shrink_first: true,
            ..self
        }
    }
}

/// A one-pass flex row: items packed against its start and its end, `gap` apart.
///
/// Items of the start group run left to right from the start, those of the end group end at the
/// row's end in the order they were added, and flexible items share what is left between them.
/// When the items do not fit, flexible items get nothing, then content items shrink: those marked
/// [`Item::shrink_first`] first, in order, then the others from the last one back. Fixed items
/// never shrink; what still does not fit is cut at the row's end (its rectangles empty), so no
/// two items ever overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    gap: i32,
    items: Vec<(Side, Item)>,
}

impl Row {
    /// An empty row with `gap` pixels between neighbours.
    pub fn new(gap: i32) -> Row {
        Row {
            gap: gap.max(0),
            items: Vec::new(),
        }
    }

    /// Adds `item` to the start group; returns its index among all items.
    pub fn start(&mut self, item: Item) -> usize {
        self.items.push((Side::Start, item));
        self.items.len() - 1
    }

    /// Adds `item` to the end group; returns its index among all items.
    pub fn end(&mut self, item: Item) -> usize {
        self.items.push((Side::End, item));
        self.items.len() - 1
    }

    /// The rectangle of every item in `area`, by the index [`Row::start`] and [`Row::end`]
    /// returned.
    pub fn layout(&self, area: Rect) -> Vec<Rect> {
        let count = self.items.len();
        if count == 0 {
            return Vec::new();
        }
        let available = area.size.w.max(0);
        let gaps = self.gap * (count as i32 - 1);
        let mut widths: Vec<i32> = self
            .items
            .iter()
            .map(|(_, item)| match item.width {
                Width::Fixed(w) | Width::Content(w) => w.max(0),
                Width::Flex(_) => 0,
            })
            .collect();
        let used: i32 = widths.iter().sum::<i32>() + gaps;
        let mut free = available - used;
        if free > 0 {
            self.share(&mut widths, free);
            free = 0;
        } else if free < 0 {
            free = self.shrink(&mut widths, -free);
        }
        // Whatever is still too much (fixed items) is cut at the row's end.
        let overflow = -free.min(0);

        // Packing: the start group from the left, the end group against the right (or right
        // after the start group when nothing is left between them).
        let starts: Vec<usize> = (0..count).filter(|&i| self.items[i].0 == Side::Start).collect();
        let ends: Vec<usize> = (0..count).filter(|&i| self.items[i].0 == Side::End).collect();
        let mut x = vec![0; count];
        let mut at = area.loc.x;
        for &i in &starts {
            x[i] = at;
            at += widths[i] + self.gap;
        }
        let end_total: i32 = ends.iter().map(|&i| widths[i]).sum::<i32>() + self.gap * (ends.len() as i32 - 1).max(0);
        let mut at = area.loc.x + available - end_total + overflow;
        for &i in &ends {
            x[i] = at;
            at += widths[i] + self.gap;
        }

        let right = area.loc.x + available;
        (0..count)
            .map(|i| {
                let item = &self.items[i].1;
                let height = item.height.map_or(area.size.h, |h| h.clamp(0, area.size.h.max(0)));
                let y = area.loc.y + (area.size.h - height) / 2;
                let left = x[i].min(right);
                let w = (x[i] + widths[i]).min(right) - left;
                rect(left, y, w.max(0), height)
            })
            .collect()
    }

    /// Shares `free` pixels among the flexible items by weight, the rounding remainder going to
    /// the first ones so that no pixel is lost.
    fn share(&self, widths: &mut [i32], free: i32) {
        let weights: Vec<(usize, i64)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, (_, item))| match item.width {
                Width::Flex(weight) if weight > 0 => Some((i, i64::from(weight))),
                _ => None,
            })
            .collect();
        let total: i64 = weights.iter().map(|(_, w)| w).sum();
        if total == 0 {
            return;
        }
        // Cumulative rounding: each item ends where its share of the running total ends.
        let mut given = 0i64;
        let mut sum = 0i64;
        for (i, weight) in weights {
            sum += weight;
            let end = (i64::from(free) * sum + total - 1) / total;
            widths[i] = (end - given) as i32;
            given = end;
        }
    }

    /// Takes `excess` pixels from the content items as [`Row`] says; returns what is left free
    /// (negative when the fixed items alone do not fit).
    fn shrink(&self, widths: &mut [i32], mut excess: i32) -> i32 {
        let content = |i: &usize| matches!(self.items[*i].1.width, Width::Content(_));
        let first = (0..self.items.len())
            .filter(content)
            .filter(|&i| self.items[i].1.shrink_first);
        let rest = (0..self.items.len())
            .rev()
            .filter(content)
            .filter(|&i| !self.items[i].1.shrink_first);
        for i in first.chain(rest) {
            if excess == 0 {
                break;
            }
            let take = widths[i].min(excess);
            widths[i] -= take;
            excess -= take;
        }
        -excess
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::measure::MeasureCache;

    fn widths(rects: &[Rect]) -> Vec<i32> {
        rects.iter().map(|r| r.size.w).collect()
    }

    #[test]
    fn fixed_and_content_items_pack_against_both_ends() {
        let mut row = Row::new(4);
        let a = row.start(Item::new(Width::Fixed(46)));
        let b = row.start(Item::new(Width::Content(30)).height(20));
        let c = row.end(Item::new(Width::Content(50)));
        let d = row.end(Item::new(Width::Fixed(10)));
        let rects = row.layout(rect(100, 10, 400, 46));
        assert_eq!(rects[a], rect(100, 10, 46, 46));
        assert_eq!(rects[b], rect(150, 23, 30, 20), "centred across");
        assert_eq!(rects[c], rect(100 + 400 - 64, 10, 50, 46));
        assert_eq!(rects[d], rect(490, 10, 10, 46), "against the end");
        assert!(Row::new(4).layout(rect(0, 0, 10, 10)).is_empty());
    }

    #[test]
    fn flexible_items_share_what_is_left_without_losing_a_pixel() {
        for available in [100, 101, 173, 999] {
            let mut row = Row::new(3);
            row.start(Item::new(Width::Fixed(10)));
            let f1 = row.start(Item::new(Width::Flex(1)));
            let f2 = row.start(Item::new(Width::Flex(2)));
            let f3 = row.end(Item::new(Width::Flex(1)));
            let last = row.end(Item::new(Width::Content(7)));
            let rects = row.layout(rect(5, 0, available, 30));
            let free = available - 10 - 7 - 4 * 3;
            assert_eq!(rects[f1].size.w + rects[f2].size.w + rects[f3].size.w, free);
            assert!(
                (rects[f2].size.w - 2 * rects[f1].size.w).abs() <= 2,
                "{:?}",
                widths(&rects)
            );
            // Neighbours meet exactly a gap apart, and the last one ends at the row's end.
            for pair in rects.windows(2) {
                assert_eq!(pair[0].loc.x + pair[0].size.w + 3, pair[1].loc.x, "{rects:?}");
            }
            assert_eq!(rects[last].loc.x + rects[last].size.w, 5 + available);
        }
        // A zero weight takes nothing.
        let mut row = Row::new(0);
        let zero = row.start(Item::new(Width::Flex(0)));
        let one = row.start(Item::new(Width::Flex(1)));
        let rects = row.layout(rect(0, 0, 50, 10));
        assert_eq!((rects[zero].size.w, rects[one].size.w), (0, 50));
    }

    #[test]
    fn an_overflowing_row_gives_up_flex_then_the_marked_content_then_the_rest_from_the_end() {
        // The bar: launcher, pills, tasks (shrink first) | tray, clock.
        let mut row = Row::new(0);
        let launcher = row.start(Item::new(Width::Fixed(46)));
        let pills = row.start(Item::new(Width::Content(60)));
        let tasks = row.start(Item::new(Width::Content(300)).shrink_first());
        let flex = row.start(Item::new(Width::Flex(1)));
        let tray = row.end(Item::new(Width::Content(80)));
        let clock = row.end(Item::new(Width::Content(50)));

        let rects = row.layout(rect(0, 0, 536, 46));
        assert_eq!(widths(&rects), [46, 60, 300, 0, 80, 50], "exactly full");

        let rects = row.layout(rect(0, 0, 400, 46));
        assert_eq!(rects[flex].size.w, 0);
        assert_eq!(rects[tasks].size.w, 164, "the task list gives up 136 px");
        assert_eq!(rects[clock].loc.x + 50, 400);

        // Without the tasks: then the clock goes first (the last item), then the tray.
        let rects = row.layout(rect(0, 0, 200, 46));
        assert_eq!(rects[tasks].size.w, 0);
        assert_eq!(widths(&rects), [46, 60, 0, 0, 80, 14]);
        let rects = row.layout(rect(0, 0, 100, 46));
        assert_eq!(widths(&rects), [46, 54, 0, 0, 0, 0]);
        assert_eq!(rects[pills].loc.x, 46);

        // Only the fixed launcher, and less room than it needs: cut at the row's end.
        let rects = row.layout(rect(0, 0, 30, 46));
        assert_eq!(rects[launcher], rect(0, 0, 30, 46));
        assert!(rects.iter().skip(1).all(|r| r.size.w == 0));
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} overlaps {b:?}");
            }
        }
        let _ = tray;
    }

    #[test]
    fn a_layout_context_carries_the_measure() {
        let theme = Theme::new(&Default::default(), 1);
        let state = WidgetState::default();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let cx = LayoutCx {
            theme: &theme,
            state: &state,
            measure: &mut measure,
            now: Duration::from_millis(5),
            host: (2560, 1440).into(),
            scale: 1.5,
        };
        let label = cx.measure.width("Clock", cx.theme.font(super::super::TextStyle::Body));
        let mut row = Row::new(8);
        let i = row.end(Item::new(Width::Content(label)));
        assert_eq!(row.layout(rect(0, 0, cx.host.w, 46))[i].size.w, label);
        assert!(cx.measure.provisional());
    }
}
