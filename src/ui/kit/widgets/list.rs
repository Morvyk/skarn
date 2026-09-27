//! Virtualised lists (02 §12.8): a [`VirtualGrid`] one column wide, rows as wide as the
//! viewport. Up and Down move the selection by a row, Page Up and Down by the rows in view, Home
//! and End to the ends; Left and Right move the focus out of it as for any stop. Horizontal
//! lists (the weather's hourly chips) are few enough for S1's horizontal scroll view.

// The panel's lists lay out with it (CMP.*).
#![allow(dead_code)]

use std::ops::Range;

use super::{grid::VirtualGrid, Ctx};
use crate::ui::kit::{nav::NavKey, Frame, Rect, WidgetId};

/// `count` rows `row` high, `gap` apart, scrolled vertically (see [`VirtualGrid`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualList {
    pub id: WidgetId,
    pub count: usize,
    pub row: i32,
    pub gap: i32,
}

impl VirtualList {
    /// The list as a grid whose one column is `width` wide.
    fn grid(&self, width: i32) -> VirtualGrid {
        VirtualGrid {
            id: self.id,
            count: self.count,
            cell: (width.max(1), self.row).into(),
            gap: self.gap,
        }
    }

    /// The whole content's height.
    pub fn content_height(&self) -> i32 {
        self.grid(1).content_height(1)
    }

    /// The indexes of the rows that intersect `viewport` at `offset`, and one either side.
    pub fn visible(&self, viewport: Rect, offset: i32) -> Range<usize> {
        self.grid(viewport.size.w).visible(viewport, offset)
    }

    /// Lays out only the rows intersecting the viewport ± one: `item(frame, index, rect)` draws
    /// row `index` at `rect` (as wide as the viewport), cut to it. See [`VirtualGrid::layout`].
    pub fn layout(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        viewport: Rect,
        item: &mut dyn FnMut(&mut Frame, usize, Rect),
    ) {
        self.grid(viewport.size.w).layout(frame, ctx, viewport, item);
    }

    /// Keyboard: the row `key` moves `selected` to, and the offset that shows it, in a viewport
    /// `viewport_h` high scrolled to `offset`.
    pub fn navigate(&self, selected: usize, key: NavKey, viewport_h: i32, offset: i32) -> (usize, i32) {
        self.grid(1).navigate(selected, key, 1, viewport_h, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{
            nav::{self, Direction},
            rect, widget_id, Theme, WidgetState,
        },
    };

    fn list() -> VirtualList {
        VirtualList {
            id: widget_id("list"),
            count: 10_000,
            row: 40,
            gap: 2,
        }
    }

    #[test]
    fn rows_are_as_wide_as_the_viewport_and_only_those_in_view_are_laid_out() {
        let list = list();
        let theme = Theme::new(&DecorationsConfig::default(), 1);
        let mut state = WidgetState::default();
        state.scroll.insert(list.id, 42 * 5_000);
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let viewport = rect(8, 50, 300, 200);
        let mut frame = Frame::new((320, 300).into());
        let mut drawn = Vec::new();
        list.layout(&mut frame, &ctx, viewport, &mut |_, index, r| drawn.push((index, r)));
        // Row 5 000 at the top, 5 000..=5 004 in view, one either side.
        assert_eq!(list.visible(viewport, 42 * 5_000), 4_999..5_006);
        assert_eq!(drawn.len(), 7);
        assert_eq!(drawn[1], (5_000, rect(8, 50, 300, 40)));
        assert_eq!(list.content_height(), 10_000 * 42 - 2);
        assert_eq!(frame.virtual_area(list.id).map(|area| area.columns), Some(1));
    }

    #[test]
    fn up_and_down_move_by_a_row_and_left_and_right_leave_the_list() {
        let list = list();
        let go = |selected, key, offset| list.navigate(selected, key, 200, offset);
        assert_eq!(go(0, NavKey::Arrow(Direction::Down), 0), (1, 0));
        // Row 5 ends at 5 × 42 + 40 = 250: scrolled by 50.
        assert_eq!(go(4, NavKey::Arrow(Direction::Down), 0), (5, 50));
        assert_eq!(go(5, NavKey::Arrow(Direction::Up), 50), (4, 50));
        // A page is the four whole rows in view; row 4 ends at 208.
        assert_eq!(go(0, NavKey::PageDown, 0), (4, 8));
        assert_eq!(go(9_000, NavKey::Last, 0), (9_999, 419_998 - 200));
        // Left and Right do not move within the list: navigation takes them out of it.
        assert_eq!(go(7, NavKey::Arrow(Direction::Right), 0).0, 7);

        let theme = Theme::new(&DecorationsConfig::default(), 1);
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let mut frame = Frame::new((600, 300).into());
        list.layout(&mut frame, &ctx, rect(0, 0, 300, 200), &mut |_, _, _| {});
        let side = widget_id("side");
        frame.stop(side, rect(320, 0, 100, 200));
        let mut state = WidgetState {
            focused: Some(list.id),
            ..WidgetState::default()
        };
        state.selected.insert(list.id, 3);
        assert!(nav::navigate(&frame, &mut state, NavKey::Arrow(Direction::Right)));
        assert_eq!((state.focused, state.selected(list.id)), (Some(side), Some(3)));
    }
}
