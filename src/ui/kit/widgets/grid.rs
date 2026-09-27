//! Virtualised grids (02 §12.8): thousands of cells of which only the rows in view are laid out.
//!
//! A [`VirtualGrid`] is one focus stop and one scroll view. Its layout calls the owner's `item`
//! only for the rows that intersect the viewport (and one row either side, so a row scrolling in
//! is already there), and records a [`VirtualArea`] in the frame: what the keyboard needs to move
//! the selection by index. The selection lives in [`WidgetState::selected`] rather than in the
//! focus, because S1's navigation walks focus stops, which would need every cell laid out; the
//! arrows, Page Up and Down, Home and End instead move the index ([`nav`](crate::ui::kit::nav))
//! and scroll the grid so the selected cell shows. An arrow that cannot move within the grid
//! (Up in its first row, Left on its first cell) leaves it the S1 way, so a search field above a
//! list is still an arrow away.
//!
//! The owner draws the selection itself (`ctx.state.selected(id) == Some(index)`): a cell is
//! whatever the owner makes of it, a launcher row or a wallpaper thumbnail.

// The panel's lists and pickers lay out with it (CMP.*).
#![allow(dead_code)]

use std::ops::Range;

use smithay::utils::{Logical, Size};

use super::{radii, Ctx, PART_BODY, SCROLLBAR};
use crate::ui::kit::{columns, grid_height, nav::NavKey, rect, Axis, Frame, Rect, ScrollArea, WidgetId, WidgetState};

/// What the keyboard needs of a laid-out virtual list or grid (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualArea {
    pub id: WidgetId,
    pub count: usize,
    /// At least one.
    pub columns: i32,
    /// The height of a row of cells.
    pub row: i32,
    /// The gap between rows.
    pub gap: i32,
    /// The viewport's height.
    pub viewport_h: i32,
    /// The offset it was laid out at.
    pub offset: i32,
}

impl VirtualArea {
    /// The index `key` moves the selection to from `selected` (`None`: nothing selected yet, so
    /// any movement selects the first item, End the last), and the offset that shows it. `None`
    /// when the key does not move it: Tab and Shift+Tab, an arrow against the grid's edge, an
    /// empty grid. Page Up and Down, Home and End always stay in the grid.
    pub fn navigate(&self, selected: Option<usize>, key: NavKey) -> Option<(usize, i32)> {
        if self.count == 0 || matches!(key, NavKey::Next | NavKey::Previous) {
            return None;
        }
        let index = match selected {
            Some(selected) => step(self.count, self.columns, selected, key, self.page_rows()),
            None if key == NavKey::Last => self.count - 1,
            None => 0,
        };
        let moved = selected != Some(index);
        let paged = matches!(key, NavKey::First | NavKey::Last | NavKey::PageUp | NavKey::PageDown);
        (moved || paged).then(|| (index, self.offset_showing(index, self.offset)))
    }

    /// How many whole rows a page moves: the rows the viewport shows, at least one.
    fn page_rows(&self) -> usize {
        (self.viewport_h / (self.row + self.gap).max(1)).max(1) as usize
    }

    /// The whole content's height.
    pub fn content_height(&self) -> i32 {
        grid_height(rows(self.count, self.columns), self.row, self.gap)
    }

    /// The offset nearest `offset` at which the row of `index` shows whole (its top, when it is
    /// taller than the viewport).
    pub fn offset_showing(&self, index: usize, offset: i32) -> i32 {
        let row = (index / self.columns.max(1) as usize) as i32;
        let top = row * (self.row + self.gap);
        let bottom = top + self.row;
        let max = (self.content_height() - self.viewport_h).max(0);
        offset.max(bottom - self.viewport_h).min(top).clamp(0, max)
    }
}

/// How many rows `count` items make at `columns` to a row.
fn rows(count: usize, columns: i32) -> i32 {
    let columns = columns.max(1) as usize;
    count.div_ceil(columns) as i32
}

/// The index `key` moves `selected` to in a grid of `count` items, `columns` to a row, whose
/// pages are `page` rows: Left and Right in reading order (not in a single column: a list's
/// Left and Right are the focus's), Up and Down by a row (Down from the
/// row above a short last row goes to the last item), pages by `page` rows in the same column
/// (stopping in the first or last row), Home and End to the ends. The same index when it cannot
/// move.
fn step(count: usize, columns: i32, selected: usize, key: NavKey, page: usize) -> usize {
    use crate::ui::kit::nav::Direction::{Down, Left, Right, Up};
    let last = count - 1;
    let columns = columns.max(1) as usize;
    let index = selected.min(last);
    let (row, column, last_row) = (index / columns, index % columns, last / columns);
    match key {
        NavKey::Arrow(Left | Right) if columns == 1 => index,
        NavKey::Arrow(Left) => index.saturating_sub(1),
        NavKey::Arrow(Right) => (index + 1).min(last),
        NavKey::Arrow(Up) => index.checked_sub(columns).unwrap_or(index),
        NavKey::Arrow(Down) if index + columns <= last => index + columns,
        NavKey::Arrow(Down) if row < last_row => last,
        NavKey::Arrow(Down) => index,
        NavKey::PageUp => row.saturating_sub(page) * columns + column,
        NavKey::PageDown => ((row + page).min(last_row) * columns + column).min(last),
        NavKey::First => 0,
        NavKey::Last => last,
        NavKey::Next | NavKey::Previous => index,
    }
}

/// A grid of `count` cells of `cell`, `gap` apart both ways, as many to a row as the viewport's
/// width holds, scrolled vertically (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualGrid {
    pub id: WidgetId,
    pub count: usize,
    pub cell: Size<i32, Logical>,
    pub gap: i32,
}

impl VirtualGrid {
    /// How many cells a row of `width` holds (at least one, [`columns`]).
    pub fn columns(&self, width: i32) -> i32 {
        columns(width, self.cell.w, self.gap)
    }

    /// The whole content's height at `width`.
    pub fn content_height(&self, width: i32) -> i32 {
        grid_height(rows(self.count, self.columns(width)), self.cell.h, self.gap)
    }

    /// The navigation record of the grid in `viewport` scrolled to `offset`.
    fn area(&self, width: i32, viewport_h: i32, offset: i32) -> VirtualArea {
        VirtualArea {
            id: self.id,
            count: self.count,
            columns: self.columns(width),
            row: self.cell.h,
            gap: self.gap,
            viewport_h,
            offset,
        }
    }

    /// The indexes of the cells in the rows that intersect `viewport` at `offset`, and one row
    /// either side of them.
    pub fn visible(&self, viewport: Rect, offset: i32) -> Range<usize> {
        if self.count == 0 || viewport.size.h <= 0 {
            return 0..0;
        }
        let columns = self.columns(viewport.size.w) as usize;
        let pitch = (self.cell.h + self.gap).max(1);
        let first = (offset / pitch - 1).max(0) as usize;
        let last = ((offset + viewport.size.h - 1).max(0) / pitch + 1) as usize;
        let start = (first * columns).min(self.count);
        let end = ((last + 1) * columns).min(self.count);
        start..end
    }

    /// Where cell `index` is when the grid's content starts at `origin_y` (the viewport's top
    /// minus the offset) and its rows at `x`.
    fn cell_rect(&self, index: usize, x: i32, origin_y: i32, columns: i32) -> Rect {
        let columns = columns.max(1) as usize;
        let (row, column) = ((index / columns) as i32, (index % columns) as i32);
        rect(
            x + column * (self.cell.w + self.gap),
            origin_y + row * (self.cell.h + self.gap),
            self.cell.w,
            self.cell.h,
        )
    }

    /// Lays out only the rows intersecting the viewport ± one row: `item(frame, index, rect)`
    /// draws cell `index` at `rect`, cut to the viewport. The grid is one focus stop (the
    /// viewport), a scroll view with a scrollbar when its content does not fit, and a
    /// [`VirtualArea`] for the keyboard.
    pub fn layout(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        viewport: Rect,
        item: &mut dyn FnMut(&mut Frame, usize, Rect),
    ) {
        let columns = self.columns(viewport.size.w);
        let content_height = self.content_height(viewport.size.w);
        let mut scroll = ScrollArea {
            id: self.id,
            viewport,
            content_height,
            offset: 0,
            axis: Axis::Vertical,
            content_width: viewport.size.w,
        };
        scroll.offset = ctx.state.scroll_offset(self.id).clamp(0, scroll.max_offset());
        let (offset, max) = (scroll.offset, scroll.max_offset());
        frame.scrolls.push(scroll);
        frame.stop(self.id, viewport);
        frame.virtuals.push(self.area(viewport.size.w, viewport.size.h, offset));
        let visible = self.visible(viewport, offset);
        frame.clipped(self.id, viewport, |frame| {
            for index in visible {
                let r = self.cell_rect(index, viewport.loc.x, viewport.loc.y - offset, columns);
                item(frame, index, r);
            }
        });
        scrollbar(frame, ctx, self.id, viewport, content_height, offset, max);
    }

    /// Keyboard: the index `key` moves `selected` to, and the offset that shows it, for the grid
    /// `width` wide in a viewport `viewport_h` high scrolled to `offset`. The same index (and an
    /// offset that shows it) when the key does not move it.
    pub fn navigate(&self, selected: usize, key: NavKey, width: i32, viewport_h: i32, offset: i32) -> (usize, i32) {
        let area = self.area(width, viewport_h, offset);
        area.navigate(Some(selected), key).unwrap_or_else(|| {
            (
                selected,
                area.offset_showing(selected.min(self.count.saturating_sub(1)), offset),
            )
        })
    }
}

/// The selected item of virtual list or grid `id` in `state`, clamped to its `count` items.
pub fn selected(state: &WidgetState, id: WidgetId, count: usize) -> Option<usize> {
    state
        .selected(id)
        .filter(|_| count > 0)
        .map(|index| index.min(count - 1))
}

/// A 4 px scrollbar at the viewport's right edge when the content does not fit, as
/// [`scroll_view`](super::scroll_view) draws it.
pub(super) fn scrollbar(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    id: WidgetId,
    viewport: Rect,
    content_height: i32,
    offset: i32,
    max: i32,
) {
    if max <= 0 {
        return;
    }
    let h = viewport.size.h;
    let bar = (h * h / content_height.max(1)).clamp(24.min(h), h);
    let y = viewport.loc.y + ((h - bar) as i64 * offset as i64 / max as i64) as i32;
    frame.fill(
        (id, PART_BODY),
        rect(viewport.loc.x + viewport.size.w - SCROLLBAR - 2, y, SCROLLBAR, bar),
        ctx.theme.text_dim.with_alpha(0x80),
        radii(SCROLLBAR as f32 / 2.0),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{
            nav::{self, Direction},
            widget_id, Theme,
        },
    };

    /// 10 000 cells of 100 × 80, 8 apart, in a viewport of 440 × 300 (four to a row, 2 500
    /// rows, 3.4 rows in view).
    const COUNT: usize = 10_000;

    fn big() -> VirtualGrid {
        VirtualGrid {
            id: widget_id("grid"),
            count: COUNT,
            cell: (100, 80).into(),
            gap: 8,
        }
    }

    fn viewport() -> Rect {
        rect(20, 40, 440, 300)
    }

    /// The grid laid out with `state`; the indexes the owner was asked to draw.
    fn laid(grid: &VirtualGrid, state: &WidgetState) -> (Frame, Vec<(usize, Rect)>) {
        let theme = Theme::new(&DecorationsConfig::default(), 1);
        let ctx = Ctx { theme: &theme, state };
        let mut frame = Frame::new((500, 400).into());
        let mut drawn = Vec::new();
        grid.layout(&mut frame, &ctx, viewport(), &mut |_, index, r| drawn.push((index, r)));
        (frame, drawn)
    }

    #[test]
    fn only_the_rows_in_view_and_one_either_side_are_laid_out() {
        let grid = big();
        assert_eq!(grid.columns(440), 4);
        assert_eq!(grid.content_height(440), 2_500 * 88 - 8);
        // At the top: rows 0..=3 show (0..300 over rows of 88), plus one below.
        assert_eq!(grid.visible(viewport(), 0), 0..20);
        let (frame, drawn) = laid(&grid, &WidgetState::default());
        assert_eq!(drawn.len(), 20);
        assert_eq!(drawn[0], (0, rect(20, 40, 100, 80)));
        assert_eq!(drawn[5], (5, rect(20 + 108, 40 + 88, 100, 80)));
        assert_eq!(frame.stops.len(), 1, "the whole grid is one stop");
        assert_eq!(frame.stops[0].rect, viewport());
        assert_eq!(
            frame.scroll_area(grid.id).map(|area| area.content_height),
            Some(219_992)
        );
        let area = frame.virtual_area(grid.id).expect("a virtual area");
        assert_eq!((area.count, area.columns, area.offset), (COUNT, 4, 0));

        // Deep down: row 1000 starts at 88 000; rows 999..=1004 are drawn (1003 is the last in
        // view).
        let mut state = WidgetState::default();
        state.scroll.insert(grid.id, 88_000);
        let (_, drawn) = laid(&grid, &state);
        let indexes: Vec<usize> = drawn.iter().map(|(index, _)| *index).collect();
        assert_eq!(indexes, (999 * 4..1005 * 4).collect::<Vec<_>>());
        // Row 1000 is at the viewport's top.
        assert_eq!(drawn[4].1, rect(20, 40, 100, 80));
        // Past the end the offset is clamped, and the last rows are drawn.
        state.scroll.insert(grid.id, i32::MAX);
        let (frame, drawn) = laid(&grid, &state);
        assert_eq!(frame.scroll_area(grid.id).unwrap().offset, 219_992 - 300);
        assert_eq!(drawn.last().map(|(index, _)| *index), Some(COUNT - 1));
        assert!(drawn.len() <= 24);
    }

    #[test]
    fn the_keys_move_the_selection_by_index_over_ten_thousand_items() {
        let grid = big();
        let go = |selected, key, offset| grid.navigate(selected, key, 440, 300, offset);
        // Along a row and to the next one, and back.
        assert_eq!(go(0, NavKey::Arrow(Direction::Right), 0), (1, 0));
        assert_eq!(go(3, NavKey::Arrow(Direction::Right), 0), (4, 0));
        assert_eq!(go(4, NavKey::Arrow(Direction::Left), 0), (3, 0));
        // Down to the row below, scrolled so its bottom shows: row 3 ends at 3 × 88 + 80 = 344.
        assert_eq!(go(9, NavKey::Arrow(Direction::Down), 0), (13, 344 - 300));
        // Up from the top row does not move, nor Left from the first cell.
        assert_eq!(go(2, NavKey::Arrow(Direction::Up), 0), (2, 0));
        assert_eq!(go(0, NavKey::Arrow(Direction::Left), 0), (0, 0));
        // End goes to the last cell, scrolled to the bottom; Home back to the top.
        let bottom = 219_992 - 300;
        assert_eq!(go(0, NavKey::Last, 0), (COUNT - 1, bottom));
        assert_eq!(go(COUNT - 1, NavKey::First, bottom), (0, 0));
        // A page is the three whole rows in view, in the same column.
        assert_eq!(go(1, NavKey::PageDown, 0), (13, 44));
        assert_eq!(go(13, NavKey::PageUp, 44), (1, 0));
        // Pages stop in the first and last rows.
        assert_eq!(go(COUNT - 3, NavKey::PageDown, bottom), (COUNT - 3, bottom));
        assert_eq!(go(6, NavKey::PageUp, 0), (2, 0));
        // Walking the whole grid down a column takes one step a row and never skips.
        let (mut index, mut offset) = (2, 0);
        let mut steps = 0;
        loop {
            let (next, scrolled) = go(index, NavKey::Arrow(Direction::Down), offset);
            if next == index {
                break;
            }
            assert_eq!(next, index + 4);
            // The selected row always shows.
            let top = (next / 4) as i32 * 88;
            assert!(scrolled <= top && top + 80 <= scrolled + 300, "{next} at {scrolled}");
            (index, offset) = (next, scrolled);
            steps += 1;
        }
        assert_eq!((steps, index, offset), (2_499, COUNT - 2, bottom));
    }

    #[test]
    fn a_short_last_row_is_reached_and_an_empty_grid_does_nothing() {
        // Ten cells, four to a row: the last row holds 8 and 9.
        let grid = VirtualGrid { count: 10, ..big() };
        let go = |selected, key| grid.navigate(selected, key, 440, 300, 0).0;
        assert_eq!(go(3, NavKey::Arrow(Direction::Down)), 7);
        // Nothing under 7: the last cell, as it is in the row below.
        assert_eq!(go(7, NavKey::Arrow(Direction::Down)), 9);
        assert_eq!(go(9, NavKey::Arrow(Direction::Down)), 9);
        assert_eq!(go(9, NavKey::Arrow(Direction::Right)), 9);
        assert_eq!(go(3, NavKey::PageDown), 9);
        // A selection past the count (the items went) is taken as the last.
        assert_eq!(go(40, NavKey::Arrow(Direction::Left)), 8);

        let empty = VirtualGrid { count: 0, ..big() };
        assert_eq!(empty.visible(viewport(), 0), 0..0);
        assert_eq!(empty.navigate(0, NavKey::Last, 440, 300, 0), (0, 0));
        let (frame, drawn) = laid(&empty, &WidgetState::default());
        assert!(drawn.is_empty());
        assert_eq!(frame.stops.len(), 1);
    }

    #[test]
    fn navigation_moves_the_selection_and_leaves_the_grid_at_its_edges() {
        let grid = big();
        let mut frame = laid(&grid, &WidgetState::default()).0;
        let search = widget_id("search");
        frame.text_stop(search, rect(20, 0, 440, 32));
        let mut state = WidgetState {
            focused: Some(grid.id),
            ..WidgetState::default()
        };
        // Nothing selected: the first arrow selects the first cell.
        assert!(nav::navigate(&frame, &mut state, NavKey::Arrow(Direction::Down)));
        assert_eq!(state.selected(grid.id), Some(0));
        assert!(nav::navigate(&frame, &mut state, NavKey::Arrow(Direction::Down)));
        assert_eq!((state.selected(grid.id), state.focused), (Some(4), Some(grid.id)));
        assert!(nav::navigate(&frame, &mut state, NavKey::Last));
        assert_eq!(state.selected(grid.id), Some(COUNT - 1));
        assert_eq!(state.scroll_offset(grid.id), 219_992 - 300);
        assert!(state.focus_visible);
        // Up from the first row leaves the grid for the field above it; the selection stays.
        let mut state = WidgetState {
            focused: Some(grid.id),
            ..WidgetState::default()
        };
        state.selected.insert(grid.id, 2);
        assert!(nav::navigate(&frame, &mut state, NavKey::Arrow(Direction::Up)));
        assert_eq!((state.focused, state.selected(grid.id)), (Some(search), Some(2)));
        // Tab leaves it too.
        state.focused = Some(grid.id);
        nav::navigate(&frame, &mut state, NavKey::Next);
        assert_eq!(state.focused, Some(search));
        assert_eq!(selected(&state, grid.id, 1), Some(0), "clamped to the items there are");
        assert_eq!(selected(&state, grid.id, 0), None);
    }
}
