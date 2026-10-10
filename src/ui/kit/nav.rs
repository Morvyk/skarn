//! Input on a laid-out [`Frame`]: keyboard focus navigation, hit testing, pressing and
//! scrolling. Everything works on the frame as it was last laid out and only changes the
//! [`WidgetState`]; the caller lays the frame out again when the state changed.
//!
//! **Keyboard.** Tab and Shift+Tab walk the focus stops in the order the dialog added them.
//! The arrows pick the stop whose centre lies in the pressed direction, minimising the distance
//! along that direction plus twice the distance across it (the way browsers navigate
//! spatially), so a grid of tiles, the switches under it and the buttons at the bottom are one
//! space to move around in. Within a group of widgets laid out in rows (the tiles of a picker,
//! [`Frame::grouped`]) Left and Right instead go to the previous and the next widget of the
//! group, from the end of one row to the start of the next, and stop at the group's ends: at
//! the end of a row of tiles the user wants the next tile, not the button that happens to lie
//! furthest that way. Home and End go to the first and the last stop; Page Up and Page
//! Down scroll the focused widget's scroll view by 80 % of its height and move the focus to the
//! widget that ends up where the focused one was. The focused widget is scrolled into view, and
//! any keyboard navigation shows the focus ring.
//!
//! A virtual list or grid ([`widgets::grid`](super::widgets::grid)) is one stop whose items are
//! not all laid out: while it has the focus, the arrows, Page Up and Down, Home and End move its
//! selected index ([`WidgetState::selected`]) and scroll it to show the selected item; an arrow
//! that cannot move within it (Up in its first row) moves the focus out of it as above.
//!
//! **Pointer.** The front-most [`Hit`](super::Hit) under the pointer is hovered and decides the
//! pointer's shape. A button press on a widget focuses it (without a focus ring) and marks it
//! pressed; the release clicks it if the pointer is still over it. A press on a
//! [`DragArea`](super::DragArea) starts a drag ([`drag_start`]), whose moves are reported in the
//! area's coordinates wherever the pointer goes ([`drag_point`]). The wheel scrolls the innermost
//! scroll view of its axis under the pointer, vertical or horizontal ([`scroll_along`]).

use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Point},
};

use super::{Axis, DragArea, FocusStop, Frame, Rect, ScrollArea, WidgetId, WidgetState};

/// A direction of the arrow keys.
// Made from key presses by the modal manager, which does not exist yet.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// A navigation key.
// Made from key presses by the modal manager, which does not exist yet.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    /// Tab: the next stop.
    Next,
    /// Shift+Tab: the previous stop.
    Previous,
    /// An arrow key.
    Arrow(Direction),
    /// Home: the first stop.
    First,
    /// End: the last stop.
    Last,
    PageUp,
    PageDown,
}

/// How much of a viewport Page Up and Page Down scroll.
const PAGE: f64 = 0.8;

/// How much space is kept around a widget scrolled into view, so its rings show.
const SCROLL_MARGIN: i32 = 8;

fn centre(r: Rect) -> (f64, f64) {
    (
        f64::from(r.loc.x) + f64::from(r.size.w) / 2.0,
        f64::from(r.loc.y) + f64::from(r.size.h) / 2.0,
    )
}

/// The stop after (or, `backwards`, before) `current` in tab order, wrapping around; the first
/// (last) stop without a current one.
pub fn tab(stops: &[FocusStop], current: Option<WidgetId>, backwards: bool) -> Option<WidgetId> {
    if stops.is_empty() {
        return None;
    }
    let len = stops.len();
    let index = match current.and_then(|id| stops.iter().position(|stop| stop.id == id)) {
        Some(index) if backwards => (index + len - 1) % len,
        Some(index) => (index + 1) % len,
        None if backwards => len - 1,
        None => 0,
    };
    Some(stops[index].id)
}

/// The stop an arrow in `direction` moves to from `current`: of the stops whose centre lies
/// beyond the current one's edge on that side, the one nearest along the direction plus twice
/// across it (centre to centre). `None` when nothing lies that way; the first stop without a
/// current one. Left and Right from a stop in a group go to the previous and the next stop of
/// the group in tab order instead, `None` past its ends.
///
/// Measuring the side from the edge rather than the centre keeps a wider widget in the next
/// row from counting as "left" of the first tile of a row above it.
pub fn spatial(stops: &[FocusStop], current: Option<WidgetId>, direction: Direction) -> Option<WidgetId> {
    let Some(from) = current.and_then(|id| stops.iter().find(|stop| stop.id == id)) else {
        return stops.first().map(|stop| stop.id);
    };
    if let (Some(group), Direction::Left | Direction::Right) = (from.group, direction) {
        let members = stops.iter().filter(|stop| stop.group == Some(group));
        return if direction == Direction::Right {
            members.skip_while(|stop| stop.id != from.id).nth(1)
        } else {
            members.take_while(|stop| stop.id != from.id).last()
        }
        .map(|stop| stop.id);
    }
    let (cx, cy) = centre(from.rect);
    let r = from.rect.to_f64();
    let (left, top, right, bottom) = (r.loc.x, r.loc.y, r.loc.x + r.size.w, r.loc.y + r.size.h);
    stops
        .iter()
        .filter(|stop| stop.id != from.id)
        .filter_map(|stop| {
            let (x, y) = centre(stop.rect);
            let (beyond, along, across) = match direction {
                Direction::Left => (x < left, cx - x, (y - cy).abs()),
                Direction::Right => (x > right, x - cx, (y - cy).abs()),
                Direction::Up => (y < top, cy - y, (x - cx).abs()),
                Direction::Down => (y > bottom, y - cy, (x - cx).abs()),
            };
            beyond.then_some((along + 2.0 * across, stop.id))
        })
        // The first of equally near stops in tab order.
        .fold(None, |best: Option<(f64, WidgetId)>, (score, id)| match best {
            Some((best_score, _)) if best_score <= score => best,
            _ => Some((score, id)),
        })
        .map(|(_, id)| id)
}

/// Scrolls the scroll view widget `id` is in so that all of it shows, with a margin. Returns
/// whether an offset changed.
pub fn scroll_into_view(frame: &Frame, state: &mut WidgetState, id: WidgetId) -> bool {
    let Some(stop) = frame.stop_of(id) else {
        return false;
    };
    let Some(area) = stop.scroll.and_then(|scroll| frame.scroll_area(scroll)) else {
        return false;
    };
    if area.axis == Axis::Horizontal {
        let viewport = area.viewport;
        let right = stop.rect.loc.x + stop.rect.size.w + SCROLL_MARGIN;
        let lowest = right + area.offset - (viewport.loc.x + viewport.size.w);
        let highest = stop.rect.loc.x - SCROLL_MARGIN + area.offset - viewport.loc.x;
        let offset = area.offset.max(lowest).min(highest).clamp(0, area.max_offset());
        return set_offset(state, area, offset);
    }
    // At offset `o` the widget is `area.offset - o` lower than laid out. The smallest offset
    // that shows its bottom and the largest that shows its top; a widget taller than the
    // viewport shows its top.
    let viewport = area.viewport;
    let bottom = stop.rect.loc.y + stop.rect.size.h + SCROLL_MARGIN;
    let lowest = bottom + area.offset - (viewport.loc.y + viewport.size.h);
    let highest = stop.rect.loc.y - SCROLL_MARGIN + area.offset - viewport.loc.y;
    let offset = area.offset.max(lowest).min(highest).clamp(0, area.max_offset());
    set_offset(state, area, offset)
}

/// Sets the offset of scroll view `area` if it differs from the one it was laid out at;
/// returns whether it did.
fn set_offset(state: &mut WidgetState, area: &ScrollArea, offset: i32) -> bool {
    if offset == area.offset {
        return false;
    }
    state.scroll.insert(area.id, offset);
    true
}

/// Handles a navigation key: moves the focus, shows the focus ring and scrolls. Returns
/// whether the state changed.
pub fn navigate(frame: &Frame, state: &mut WidgetState, key: NavKey) -> bool {
    let before = state.clone();
    state.focus_visible = true;
    if let Some(area) = state.focused.and_then(|id| frame.virtual_area(id)) {
        if let Some((index, offset)) = area.navigate(state.selected(area.id), key) {
            state.selected.insert(area.id, index);
            if let Some(scroll) = frame.scroll_area(area.id) {
                set_offset(state, scroll, offset);
            }
            return *state != before;
        }
    }
    let target = match key {
        NavKey::Next => tab(&frame.stops, state.focused, false),
        NavKey::Previous => tab(&frame.stops, state.focused, true),
        NavKey::Arrow(direction) => spatial(&frame.stops, state.focused, direction).or(state.focused),
        NavKey::First => frame.stops.first().map(|stop| stop.id),
        NavKey::Last => frame.stops.last().map(|stop| stop.id),
        NavKey::PageUp | NavKey::PageDown => {
            // The page scroll already put the new focus where the old one was.
            if let Some(target) = page(frame, state, key == NavKey::PageDown) {
                state.focused = Some(target);
            }
            None
        }
    };
    if let Some(target) = target {
        state.focused = Some(target);
        scroll_into_view(frame, state, target);
    }
    *state != before
}

/// Scrolls a page up or down in the scroll view of the focused widget (else the first one) and
/// returns the widget to focus: the one that ends up where the focused one was.
fn page(frame: &Frame, state: &mut WidgetState, down: bool) -> Option<WidgetId> {
    let focused = state.focused.and_then(|id| frame.stop_of(id));
    let area = focused
        .and_then(|stop| stop.scroll)
        .and_then(|id| frame.scroll_area(id))
        .filter(|area| area.axis == Axis::Vertical)
        .or_else(|| frame.scrolls.iter().find(|area| area.axis == Axis::Vertical))?;
    let page = (f64::from(area.viewport.size.h) * PAGE).round() as i32;
    let offset = (area.offset + if down { page } else { -page }).clamp(0, area.max_offset());
    let delta = offset - area.offset;
    set_offset(state, area, offset);
    let Some(focused) = focused.filter(|stop| stop.scroll == Some(area.id)) else {
        return state.focused;
    };
    // After the scroll, the stop now `delta` further down is where the focused one is.
    let (x, y) = centre(focused.rect);
    let target = (x, y + f64::from(delta));
    frame
        .stops
        .iter()
        .filter(|stop| stop.scroll == Some(area.id))
        .min_by(|a, b| {
            let distance = |stop: &FocusStop| {
                let (sx, sy) = centre(stop.rect);
                (sx - target.0).powi(2) + (sy - target.1).powi(2)
            };
            distance(a).total_cmp(&distance(b))
        })
        .map(|stop| stop.id)
}

/// The pointer is at `point` (card-local; `None`: it left the card's output). Updates the hover
/// and returns the pointer shape there.
pub fn pointer_motion(frame: &Frame, state: &mut WidgetState, point: Option<Point<f64, Logical>>) -> CursorIcon {
    let hit = point.and_then(|point| frame.hit_at(point));
    state.hover = hit.map(|hit| hit.id);
    hit.map_or(CursorIcon::Default, |hit| hit.cursor)
}

/// A button went down at `point`: the widget there is pressed and focused, without a focus
/// ring. Returns the widget.
pub fn press(frame: &Frame, state: &mut WidgetState, point: Point<f64, Logical>) -> Option<WidgetId> {
    let id = frame.hit_at(point).map(|hit| hit.id);
    state.pressed = id;
    if let Some(id) = id {
        if frame.stop_of(id).is_some() {
            state.focused = Some(id);
        }
        state.focus_visible = false;
    }
    id
}

/// The button came up at `point`: returns the widget clicked (the pressed one, if the pointer
/// is still over it).
pub fn release(frame: &Frame, state: &mut WidgetState, point: Point<f64, Logical>) -> Option<WidgetId> {
    let pressed = state.pressed.take()?;
    (frame.hit_at(point).map(|hit| hit.id) == Some(pressed)).then_some(pressed)
}

/// Scrolls the scroll view under `point` by `delta` logical pixels (positive: down). Returns
/// whether its offset changed.
pub fn scroll(frame: &Frame, state: &mut WidgetState, point: Point<f64, Logical>, delta: f64) -> bool {
    scroll_along(frame, state, point, Axis::Vertical, delta) == Some(true)
}

/// Scrolls the innermost scroll view of `axis` under `point` by `delta` logical pixels
/// (positive: down, or right). `None` when there is no such view there; else whether its offset
/// changed (a view already at its end keeps the wheel all the same, as a browser's does).
pub fn scroll_along(
    frame: &Frame,
    state: &mut WidgetState,
    point: Point<f64, Logical>,
    axis: Axis,
    delta: f64,
) -> Option<bool> {
    let area = frame
        .scrolls
        .iter()
        .rev()
        .find(|area| area.axis == axis && area.viewport.to_f64().contains(point))?;
    let offset = (f64::from(area.offset) + delta).round() as i32;
    Some(set_offset(state, area, offset.clamp(0, area.max_offset())))
}

/// A button went down at `point` on a drag area: the area, and where in it the drag starts
/// (area-local); `None` when there is no drag area there.
pub fn drag_start(frame: &Frame, point: Point<f64, Logical>) -> Option<(&DragArea, Point<f64, Logical>)> {
    let area = frame.drag_at(point)?;
    Some((area, point - area.rect.loc.to_f64()))
}

/// Where `point` (card-local, anywhere) is on drag area `area`: area-local, clamped to it, so a
/// slider dragged past its end stays at its end (unless the area is
/// [`unclamped`](DragArea::unclamped)).
pub fn drag_point(area: &DragArea, point: Point<f64, Logical>) -> Point<f64, Logical> {
    let local = point - area.rect.loc.to_f64();
    if area.unclamped {
        return local;
    }
    let (w, h) = (f64::from(area.rect.size.w), f64::from(area.rect.size.h));
    (local.x.clamp(0.0, w), local.y.clamp(0.0, h)).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::{grid, rect, widget_id};

    /// Three monitor tiles, five window tiles in two rows under them (narrower, so the columns
    /// do not line up) and two buttons at the bottom right.
    fn dialog() -> (Frame, Vec<WidgetId>) {
        let mut frame = Frame::new((1000, 700).into());
        let mut ids = Vec::new();
        for (i, r) in grid((24, 24).into(), (232, 180).into(), 16, 3, 3)
            .into_iter()
            .enumerate()
        {
            let id = widget_id(&format!("monitor/{i}"));
            frame.stop(id, r);
            ids.push(id);
        }
        for (i, r) in grid((24, 230).into(), (196, 160).into(), 16, 4, 5)
            .into_iter()
            .enumerate()
        {
            let id = widget_id(&format!("window/{i}"));
            frame.stop(id, r);
            ids.push(id);
        }
        for (i, r) in [rect(780, 640, 96, 36), rect(884, 640, 96, 36)].into_iter().enumerate() {
            let id = widget_id(&format!("button/{i}"));
            frame.stop(id, r);
            ids.push(id);
        }
        (frame, ids)
    }

    #[test]
    fn arrows_move_through_the_grid() {
        let (frame, ids) = dialog();
        let go = |from: usize, direction| spatial(&frame.stops, Some(ids[from]), direction);
        let index = |id: Option<WidgetId>| id.map(|id| ids.iter().position(|i| *i == id).unwrap());
        // Along the first row and back.
        assert_eq!(index(go(0, Direction::Right)), Some(1));
        assert_eq!(index(go(1, Direction::Right)), Some(2));
        assert_eq!(index(go(1, Direction::Left)), Some(0));
        // Nothing left of the first tile (the window under it, whose centre is further left, is
        // not beside it) or above the first row.
        assert_eq!(go(0, Direction::Left), None);
        assert_eq!(go(1, Direction::Up), None);
        // Down from a monitor tile to the window tile nearest under it: the second monitor's
        // centre (388) is closest to the second window's (342).
        assert_eq!(index(go(1, Direction::Down)), Some(4));
        assert_eq!(index(go(0, Direction::Down)), Some(3));
        // Everything on the pressed side counts: right of the last window of the first row
        // there is only the second button. Down from the second row reaches the buttons too,
        // and the buttons lead back up.
        assert_eq!(index(go(6, Direction::Right)), Some(9));
        assert_eq!(index(go(7, Direction::Down)), Some(8));
        assert_eq!(index(go(8, Direction::Right)), Some(9));
        assert_eq!(index(go(9, Direction::Up)), Some(6), "the window over the buttons");
        // From nothing, an arrow starts at the first stop.
        assert_eq!(index(spatial(&frame.stops, None, Direction::Down)), Some(0));
        assert_eq!(spatial(&[], None, Direction::Down), None);
    }

    #[test]
    fn left_and_right_walk_a_group_of_tiles_in_reading_order() {
        // The dialog above with its tiles in one group, as the screencast picker lays them out.
        let mut frame = Frame::new((1000, 700).into());
        let mut ids = Vec::new();
        frame.grouped(widget_id("tiles"), |frame| {
            let monitors = grid((24, 24).into(), (232, 180).into(), 16, 3, 3);
            let windows = grid((24, 230).into(), (196, 160).into(), 16, 4, 5);
            for (i, r) in monitors.into_iter().chain(windows).enumerate() {
                let id = widget_id(&format!("tile/{i}"));
                frame.stop(id, r);
                ids.push(id);
            }
        });
        for (i, r) in [rect(780, 640, 96, 36), rect(884, 640, 96, 36)].into_iter().enumerate() {
            let id = widget_id(&format!("button/{i}"));
            frame.stop(id, r);
            ids.push(id);
        }
        let tiles = Some(widget_id("tiles"));
        assert!(frame.stops[..8].iter().all(|stop| stop.group == tiles));
        assert_eq!(frame.stops[8].group, None, "the group ends with its content");
        let go = |from: usize, direction| spatial(&frame.stops, Some(ids[from]), direction);
        let index = |id: Option<WidgetId>| id.map(|id| ids.iter().position(|i| *i == id).unwrap());

        // Along a row, from the end of a row to the start of the next (also into the next
        // grid), and back.
        assert_eq!(index(go(0, Direction::Right)), Some(1));
        assert_eq!(index(go(2, Direction::Right)), Some(3), "not the button right of it");
        assert_eq!(index(go(6, Direction::Right)), Some(7));
        assert_eq!(index(go(7, Direction::Left)), Some(6));
        assert_eq!(index(go(3, Direction::Left)), Some(2));
        // The group's ends stop the focus.
        assert_eq!(go(0, Direction::Left), None);
        assert_eq!(go(7, Direction::Right), None);
        let mut state = WidgetState {
            focused: Some(ids[7]),
            ..Default::default()
        };
        navigate(&frame, &mut state, NavKey::Arrow(Direction::Right));
        assert_eq!(state.focused, Some(ids[7]), "the focus stays");
        // Up and Down stay spatial, out of the group too; the buttons are not in it.
        assert_eq!(index(go(1, Direction::Down)), Some(4));
        assert_eq!(index(go(7, Direction::Down)), Some(8));
        assert_eq!(index(go(8, Direction::Right)), Some(9));
        assert_eq!(index(go(8, Direction::Up)), Some(6));
    }

    #[test]
    fn tab_walks_in_order_and_wraps() {
        let (frame, ids) = dialog();
        assert_eq!(tab(&frame.stops, None, false), Some(ids[0]));
        assert_eq!(tab(&frame.stops, None, true), Some(ids[9]));
        assert_eq!(tab(&frame.stops, Some(ids[3]), false), Some(ids[4]));
        assert_eq!(tab(&frame.stops, Some(ids[9]), false), Some(ids[0]));
        assert_eq!(tab(&frame.stops, Some(ids[0]), true), Some(ids[9]));
        assert_eq!(tab(&[], None, false), None);

        let mut state = WidgetState::default();
        assert!(navigate(&frame, &mut state, NavKey::Last));
        assert_eq!(state.focused, Some(ids[9]));
        assert!(state.focus_visible);
        assert!(navigate(&frame, &mut state, NavKey::First));
        assert_eq!(state.focused, Some(ids[0]));
        // Against the edge the focus stays, and nothing changes.
        assert!(!navigate(&frame, &mut state, NavKey::Arrow(Direction::Left)));
        assert!(navigate(&frame, &mut state, NavKey::Next));
        assert_eq!(state.focused, Some(ids[1]));
        assert!(navigate(&frame, &mut state, NavKey::Previous));
        assert!(navigate(&frame, &mut state, NavKey::Previous));
        assert_eq!(state.focused, Some(ids[9]), "Shift+Tab wraps to the end");
    }

    /// A scroll view 200 high over 20 rows of 50 (1000 high), laid out at `offset`.
    fn list(offset: i32) -> (Frame, WidgetId, Vec<WidgetId>) {
        let view = widget_id("list");
        let mut frame = Frame::new((300, 400).into());
        frame.scrolls.push(ScrollArea {
            id: view,
            viewport: rect(0, 100, 300, 200),
            content_height: 1000,
            offset,
            axis: Axis::Vertical,
            content_width: 300,
        });
        let mut ids = Vec::new();
        frame.clipped(view, rect(0, 100, 300, 200), |frame| {
            for row in 0..20 {
                let id = widget_id(&format!("row/{row}"));
                frame.stop(id, rect(0, 100 - offset + row * 50, 300, 50));
                ids.push(id);
            }
        });
        let ok = widget_id("ok");
        frame.stop(ok, rect(200, 350, 90, 36));
        ids.push(ok);
        (frame, view, ids)
    }

    #[test]
    fn the_focused_widget_is_scrolled_into_view() {
        let (frame, view, ids) = list(0);
        let mut state = WidgetState {
            focused: Some(ids[4]),
            ..Default::default()
        };
        // Row 5 (250..300 in the content) is below the viewport: scrolled up to its bottom
        // plus the margin.
        assert!(navigate(&frame, &mut state, NavKey::Next));
        assert_eq!(state.focused, Some(ids[5]));
        assert_eq!(state.scroll_offset(view), 250 + 50 + 8 - 200);
        // Scrolled down to row 10, going back to row 2 brings its top in, with the margin.
        let (frame, view, ids) = list(450);
        let mut state = WidgetState {
            focused: Some(ids[10]),
            ..Default::default()
        };
        assert!(scroll_into_view(&frame, &mut state, ids[2]));
        assert_eq!(state.scroll_offset(view), 100 - 8);
        // Something outside the scroll view needs no scrolling.
        assert!(!scroll_into_view(&frame, &mut state, ids[20]));
        // A visible row does not scroll.
        let mut state = WidgetState::default();
        assert!(!scroll_into_view(&frame, &mut state, ids[10]));
    }

    #[test]
    fn page_keys_scroll_and_keep_the_focus_in_place() {
        let (frame, view, ids) = list(0);
        let mut state = WidgetState {
            focused: Some(ids[1]),
            ..Default::default()
        };
        assert!(navigate(&frame, &mut state, NavKey::PageDown));
        // 80 % of 200 is 160: the row 160 further down (row 4, from 50..100 to 210..260 in the
        // content) is where row 1 was.
        assert_eq!(state.scroll_offset(view), 160);
        assert_eq!(state.focused, Some(ids[4]));
        // At the end the offset stops at the bottom.
        let (frame, view, ids) = list(780);
        let mut state = WidgetState {
            focused: Some(ids[18]),
            ..Default::default()
        };
        navigate(&frame, &mut state, NavKey::PageDown);
        assert_eq!(state.scroll_offset(view), 800);
        navigate(&frame, &mut state, NavKey::PageUp);
        assert!(
            state.scroll_offset(view) <= 800 - 160 + 50,
            "{}",
            state.scroll_offset(view)
        );
        // Without a focused widget in a scroll view, the first view scrolls.
        let (frame, view, _) = list(0);
        let mut state = WidgetState::default();
        navigate(&frame, &mut state, NavKey::PageDown);
        assert_eq!(state.scroll_offset(view), 160);
        assert_eq!(state.focused, None);
    }

    #[test]
    fn the_pointer_hovers_presses_clicks_and_scrolls() {
        let (a, b) = (widget_id("a"), widget_id("b"));
        let mut frame = Frame::new((400, 300).into());
        frame.hit(a, rect(0, 0, 100, 50), CursorIcon::Pointer);
        frame.stop(a, rect(0, 0, 100, 50));
        frame.hit(b, rect(200, 0, 100, 50), CursorIcon::Pointer);
        let mut state = WidgetState {
            focus_visible: true,
            ..Default::default()
        };

        assert_eq!(
            pointer_motion(&frame, &mut state, Some((10.0, 10.0).into())),
            CursorIcon::Pointer
        );
        assert_eq!(state.hover, Some(a));
        assert_eq!(
            pointer_motion(&frame, &mut state, Some((150.0, 10.0).into())),
            CursorIcon::Default
        );
        assert_eq!(state.hover, None);
        pointer_motion(&frame, &mut state, None);
        assert_eq!(state.hover, None);

        // Press and release on the same widget clicks it and focuses it without a ring.
        assert_eq!(press(&frame, &mut state, (10.0, 10.0).into()), Some(a));
        assert_eq!(
            (state.pressed, state.focused, state.focus_visible),
            (Some(a), Some(a), false)
        );
        assert_eq!(release(&frame, &mut state, (20.0, 20.0).into()), Some(a));
        assert_eq!(state.pressed, None);
        // Released elsewhere: no click.
        press(&frame, &mut state, (10.0, 10.0).into());
        assert_eq!(release(&frame, &mut state, (250.0, 10.0).into()), None);
        // A widget without a focus stop is clicked without taking the focus.
        press(&frame, &mut state, (250.0, 10.0).into());
        assert_eq!(state.focused, Some(a));
        assert_eq!(release(&frame, &mut state, (250.0, 10.0).into()), Some(b));
        assert_eq!(
            release(&frame, &mut state, (250.0, 10.0).into()),
            None,
            "nothing pressed"
        );

        // The wheel scrolls the view under the pointer, within its content.
        let (frame, view, _) = list(0);
        let mut state = WidgetState::default();
        assert!(scroll(&frame, &mut state, (10.0, 150.0).into(), 45.0));
        assert_eq!(state.scroll_offset(view), 45);
        assert!(
            !scroll(&frame, &mut state, (10.0, 50.0).into(), 45.0),
            "above the viewport"
        );
        assert!(
            !scroll(&frame, &mut state, (10.0, 150.0).into(), -45.0),
            "already at the top"
        );
    }

    #[test]
    fn the_wheel_scrolls_the_view_of_its_axis_and_a_drag_is_clamped_to_its_area() {
        // A row of chips 600 wide in a 300 wide view, over a vertical list.
        let (mut frame, list, _) = list(0);
        let chips = widget_id("chips");
        frame.scrolls.push(ScrollArea {
            id: chips,
            viewport: rect(0, 100, 300, 40),
            content_height: 40,
            offset: 0,
            axis: Axis::Horizontal,
            content_width: 600,
        });
        let mut state = WidgetState::default();
        // Over the chips each axis finds its own view.
        let over = Point::from((10.0, 110.0));
        assert_eq!(
            scroll_along(&frame, &mut state, over, Axis::Horizontal, 500.0),
            Some(true)
        );
        assert_eq!(state.scroll_offset(chips), 300, "clamped to the content");
        assert_eq!(scroll_along(&frame, &mut state, over, Axis::Vertical, 30.0), Some(true));
        assert_eq!(state.scroll_offset(list), 30);
        assert!(
            scroll(&frame, &mut state, over, 20.0),
            "the vertical wheel still scrolls the list"
        );
        // Off every view of that axis: nothing.
        assert_eq!(
            scroll_along(&frame, &mut state, (10.0, 350.0).into(), Axis::Horizontal, 5.0),
            None
        );

        let slider = widget_id("slider");
        frame.drag(slider, rect(20, 350, 100, 20), CursorIcon::Pointer, Axis::Horizontal);
        let (area, at) = drag_start(&frame, (30.0, 355.0).into()).expect("a drag area");
        assert_eq!((area.id, at), (slider, Point::from((10.0, 5.0))));
        assert_eq!(frame.hit_at((30.0, 355.0).into()).map(|hit| hit.id), Some(slider));
        assert_eq!(drag_point(area, (500.0, 0.0).into()), Point::from((100.0, 0.0)));
        assert_eq!(drag_point(area, (-5.0, 400.0).into()), Point::from((0.0, 20.0)));
        assert!(drag_start(&frame, (5.0, 355.0).into()).is_none());
    }
}
