//! The screenshot editor's selection (03 §7.4): a rectangle of the global layout, kept on the
//! export grid ([`compose::snap_region`]) so that what the editor shows is exactly what is
//! exported, kept inside the outputs' bounding box, with eight handles to resize it and the
//! frozen windows to snap it to.
//!
//! Everything here is geometry on plain values, so the tests pin it without a compositor.

use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Point, Rectangle, Size},
};

use crate::screenshot::{
    compose::{self, GridOutput},
    config::WindowSnap,
    freeze::FrozenWindow,
};

/// A press and a release further apart than this (logical pixels) are a drag; anything
/// shorter is a click.
pub const DRAG: f64 = 3.0;

/// The side of a handle's hit area, logical pixels, centred on the handle.
pub const HANDLE_HIT: f64 = 12.0;

/// How close to an edge of the selection the pointer grabs that edge, logical pixels.
pub const EDGE_HIT: f64 = 4.0;

/// The side of a handle as drawn, logical pixels (a 1 px outline around it).
pub const HANDLE: i32 = 8;

/// A global logical rectangle.
pub type Region = Rectangle<f64, Logical>;

/// The edges a resize moves: any of top, bottom, left and right.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Edges(u8);

impl Edges {
    pub const NONE: Edges = Edges(0);
    pub const TOP: Edges = Edges(1);
    pub const BOTTOM: Edges = Edges(2);
    pub const LEFT: Edges = Edges(4);
    pub const RIGHT: Edges = Edges(8);

    /// Both sets of edges.
    pub const fn union(self, other: Edges) -> Edges {
        Edges(self.0 | other.0)
    }

    /// Whether every edge of `other` is in this set.
    pub const fn contains(self, other: Edges) -> bool {
        self.0 & other.0 == other.0 && other.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// The eight handles, in drawing order: the corners clockwise from the top left, then the edge
/// midpoints clockwise from the top.
pub const HANDLES: [Edges; 8] = [
    Edges::TOP.union(Edges::LEFT),
    Edges::TOP.union(Edges::RIGHT),
    Edges::BOTTOM.union(Edges::RIGHT),
    Edges::BOTTOM.union(Edges::LEFT),
    Edges::TOP,
    Edges::RIGHT,
    Edges::BOTTOM,
    Edges::LEFT,
];

/// The pointer's shape over a handle or an edge, as for resizing a window by it.
pub fn cursor(edges: Edges) -> CursorIcon {
    let (top, bottom, left, right) = (
        edges.contains(Edges::TOP),
        edges.contains(Edges::BOTTOM),
        edges.contains(Edges::LEFT),
        edges.contains(Edges::RIGHT),
    );
    match (top, bottom, left, right) {
        (true, _, true, _) => CursorIcon::NwResize,
        (true, _, _, true) => CursorIcon::NeResize,
        (_, true, true, _) => CursorIcon::SwResize,
        (_, true, _, true) => CursorIcon::SeResize,
        (true, ..) => CursorIcon::NResize,
        (_, true, ..) => CursorIcon::SResize,
        (_, _, true, _) => CursorIcon::WResize,
        _ => CursorIcon::EResize,
    }
}

/// The right and bottom edges of `r`.
fn far(r: Region) -> Point<f64, Logical> {
    Point::from((r.loc.x + r.size.w, r.loc.y + r.size.h))
}

/// The rectangle with corners `a` and `b`, whichever way round.
pub fn span(a: Point<f64, Logical>, b: Point<f64, Logical>) -> Region {
    Rectangle::new(
        (a.x.min(b.x), a.y.min(b.y)).into(),
        ((a.x - b.x).abs(), (a.y - b.y).abs()).into(),
    )
}

/// Whether `r` holds `p`, its right and bottom edges excluded.
pub fn holds(r: Region, p: Point<f64, Logical>) -> bool {
    p.x >= r.loc.x && p.y >= r.loc.y && p.x < r.loc.x + r.size.w && p.y < r.loc.y + r.size.h
}

/// The smallest rectangle holding every output; `None` without outputs.
pub fn bounding_box(outputs: &[GridOutput]) -> Option<Region> {
    outputs
        .iter()
        .map(|output| output.area)
        .reduce(|a, b| a.merge(b))
        .map(|area| area.to_f64())
}

/// `r` cut to `bounds`; `None` when nothing is left.
pub fn clip(r: Region, bounds: Region) -> Option<Region> {
    let x0 = r.loc.x.max(bounds.loc.x);
    let y0 = r.loc.y.max(bounds.loc.y);
    let x1 = far(r).x.min(far(bounds).x);
    let y1 = far(r).y.min(far(bounds).y);
    (x1 > x0 && y1 > y0).then(|| Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()))
}

/// `r` moved (not resized) as little as it takes to lie inside `bounds`; one larger than
/// `bounds` keeps its top-left corner at the bounds'.
pub fn clamp_inside(r: Region, bounds: Region) -> Region {
    let x = r.loc.x.min(far(bounds).x - r.size.w).max(bounds.loc.x);
    let y = r.loc.y.min(far(bounds).y - r.size.h).max(bounds.loc.y);
    Rectangle::new((x, y).into(), r.size)
}

/// `r` cut to the outputs' bounding box and put on its export grid (03 §7.4); `None` when
/// nothing of it is on an output or it is narrower or lower than one logical pixel.
pub fn snap(r: Region, outputs: &[GridOutput], max_side: i32) -> Option<Region> {
    let bounds = bounding_box(outputs)?;
    let cut = clip(r, bounds)?;
    compose::snap_region(cut, outputs, max_side)
}

/// The size of the image `selection` exports to, in pixels: what the size label shows.
pub fn export_size(selection: Region, outputs: &[GridOutput], max_side: i32) -> Option<Size<i32, Logical>> {
    let grid = compose::export_grid(selection, outputs, max_side).ok()?;
    Some((grid.size.w, grid.size.h).into())
}

/// How many export pixels there are to a logical pixel of `selection` (the grid's scale); 1
/// when it has no grid.
pub fn export_scale(selection: Region, outputs: &[GridOutput], max_side: i32) -> f64 {
    compose::export_grid(selection, outputs, max_side).map_or(1.0, |grid| grid.scale)
}

/// Where each handle of `selection` is centred, in [`HANDLES`]' order.
pub fn handle_centres(selection: Region) -> [(Edges, Point<f64, Logical>); 8] {
    let (x0, y0) = (selection.loc.x, selection.loc.y);
    let (x1, y1) = (x0 + selection.size.w, y0 + selection.size.h);
    let (xm, ym) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let at = |edges: Edges| -> Point<f64, Logical> {
        let x = if edges.contains(Edges::LEFT) {
            x0
        } else if edges.contains(Edges::RIGHT) {
            x1
        } else {
            xm
        };
        let y = if edges.contains(Edges::TOP) {
            y0
        } else if edges.contains(Edges::BOTTOM) {
            y1
        } else {
            ym
        };
        (x, y).into()
    };
    HANDLES.map(|edges| (edges, at(edges)))
}

/// The handle or edges of `selection` under `p`: a handle within its [`HANDLE_HIT`] square, else
/// an edge within [`EDGE_HIT`] of it (a corner where two are). `None` elsewhere.
pub fn handle_at(selection: Region, p: Point<f64, Logical>) -> Option<Edges> {
    let half = HANDLE_HIT / 2.0;
    let handle = handle_centres(selection)
        .into_iter()
        .find(|(_, centre)| (p.x - centre.x).abs() <= half && (p.y - centre.y).abs() <= half);
    if let Some((edges, _)) = handle {
        return Some(edges);
    }
    let (x0, y0) = (selection.loc.x, selection.loc.y);
    let (x1, y1) = (x0 + selection.size.w, y0 + selection.size.h);
    let within_x = p.x >= x0 - EDGE_HIT && p.x <= x1 + EDGE_HIT;
    let within_y = p.y >= y0 - EDGE_HIT && p.y <= y1 + EDGE_HIT;
    if !within_x || !within_y {
        return None;
    }
    let mut edges = Edges::NONE;
    if (p.y - y0).abs() <= EDGE_HIT {
        edges = edges.union(Edges::TOP);
    } else if (p.y - y1).abs() <= EDGE_HIT {
        edges = edges.union(Edges::BOTTOM);
    }
    if (p.x - x0).abs() <= EDGE_HIT {
        edges = edges.union(Edges::LEFT);
    } else if (p.x - x1).abs() <= EDGE_HIT {
        edges = edges.union(Edges::RIGHT);
    }
    (!edges.is_empty()).then_some(edges)
}

/// `start` with its `edges` moved by the pointer's travel from `from` to `to`; an edge dragged
/// past the opposite one turns the rectangle over.
pub fn resized(start: Region, edges: Edges, from: Point<f64, Logical>, to: Point<f64, Logical>) -> Region {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let (mut x0, mut y0) = (start.loc.x, start.loc.y);
    let (mut x1, mut y1) = (x0 + start.size.w, y0 + start.size.h);
    if edges.contains(Edges::LEFT) {
        x0 += dx;
    }
    if edges.contains(Edges::RIGHT) {
        x1 += dx;
    }
    if edges.contains(Edges::TOP) {
        y0 += dy;
    }
    if edges.contains(Edges::BOTTOM) {
        y1 += dy;
    }
    span((x0, y0).into(), (x1, y1).into())
}

/// `start` moved by the pointer's travel from `from` to `to`, in whole export pixels (`scale`
/// of them to the logical pixel), so a moved selection keeps its size on the grid, and kept
/// inside `bounds`.
pub fn moved(start: Region, from: Point<f64, Logical>, to: Point<f64, Logical>, scale: f64, bounds: Region) -> Region {
    let step = |delta: f64| (delta * scale).round() / scale;
    let r = Rectangle::new(
        (start.loc.x + step(to.x - from.x), start.loc.y + step(to.y - from.y)).into(),
        start.size,
    );
    clamp_inside(r, bounds)
}

/// `selection` nudged by (`dx`, `dy`) export pixels (`scale` of them to the logical pixel): the
/// whole of it, or with `edge` only its right and bottom edges (never below one pixel).
pub fn nudged(selection: Region, dx: i32, dy: i32, scale: f64, edge: bool, bounds: Region) -> Region {
    let (dx, dy) = (f64::from(dx) / scale, f64::from(dy) / scale);
    if edge {
        let min = 1.0 / scale;
        let size = Size::from(((selection.size.w + dx).max(min), (selection.size.h + dy).max(min)));
        clip(Rectangle::new(selection.loc, size), bounds).unwrap_or(selection)
    } else {
        let r = Rectangle::new((selection.loc.x + dx, selection.loc.y + dy).into(), selection.size);
        clamp_inside(r, bounds)
    }
}

/// The output under `p` (index into `outputs`).
pub fn output_at(outputs: &[GridOutput], p: Point<f64, Logical>) -> Option<usize> {
    outputs.iter().position(|output| holds(output.area.to_f64(), p))
}

/// The topmost of `windows` (front to back) under `p`, by the rectangle window snap selects.
pub fn window_at(windows: &[FrozenWindow], p: Point<f64, Logical>, snap: WindowSnap) -> Option<usize> {
    windows
        .iter()
        .position(|window| holds(window_rect(window, snap).to_f64(), p))
}

/// The rectangle window snap selects of `window`: its frame, with Skarn's decoration, or its
/// client area (`[screenshot] window_snap`).
pub fn window_rect(window: &FrozenWindow, snap: WindowSnap) -> Rectangle<i32, Logical> {
    match snap {
        WindowSnap::Frame => window.frame,
        WindowSnap::Client => window.client,
    }
}

/// The point on `bottom`-centre of `selection`: what decides the output the toolbar goes on.
pub fn bottom_centre(selection: Region) -> Point<f64, Logical> {
    (
        selection.loc.x + selection.size.w / 2.0,
        selection.loc.y + selection.size.h,
    )
        .into()
}

/// The output the toolbar goes on for `selection` (03 §7.5): the one holding its bottom-centre
/// point (just inside it), else the one with the largest share of it.
pub fn host_for(selection: Region, outputs: &[GridOutput]) -> Option<usize> {
    let p = bottom_centre(selection);
    // The bottom edge itself belongs to the output above it.
    let inside = Point::from((p.x, p.y - 0.5));
    output_at(outputs, inside).or_else(|| {
        outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| {
                let shared = clip(selection, output.area.to_f64())?;
                Some((index, shared.size.w * shared.size.h))
            })
            .fold(None, |best: Option<(usize, f64)>, (index, area)| match best {
                Some((_, most)) if most >= area => best,
                _ => Some((index, area)),
            })
            .map(|(index, _)| index)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(x: i32, y: i32, w: i32, h: i32, scale: f64) -> GridOutput {
        GridOutput {
            area: Rectangle::new((x, y).into(), (w, h).into()),
            scale,
        }
    }

    fn r(x: f64, y: f64, w: f64, h: f64) -> Region {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn p(x: f64, y: f64) -> Point<f64, Logical> {
        (x, y).into()
    }

    #[test]
    fn a_selection_is_on_the_export_grid_and_on_the_outputs() {
        // The user's DP-1: 2560×1440 logical at 1.5.
        let outputs = [output(0, 0, 2560, 1440, 1.5)];
        let snapped = snap(r(100.2, 100.1, 801.0, 601.0), &outputs, 16384).unwrap();
        // Every edge on a physical pixel.
        for edge in [
            snapped.loc.x,
            snapped.loc.y,
            snapped.loc.x + snapped.size.w,
            snapped.loc.y + snapped.size.h,
        ] {
            let px = edge * 1.5;
            assert!((px - px.round()).abs() < 1e-9, "{edge} is not on the grid");
        }
        assert_eq!(snap(snapped, &outputs, 16384), Some(snapped), "idempotent");
        assert_eq!(export_size(snapped, &outputs, 16384), Some((1202, 902).into()));
        // Cut to the outputs; nothing on them is nothing.
        let cut = snap(r(-50.0, -50.0, 100.0, 100.0), &outputs, 16384).unwrap();
        assert_eq!(cut, r(0.0, 0.0, 50.0, 50.0));
        assert_eq!(snap(r(3000.0, 10.0, 50.0, 50.0), &outputs, 16384), None);
        assert_eq!(snap(r(10.0, 10.0, 0.4, 50.0), &outputs, 16384), None);
    }

    #[test]
    fn handles_and_edges_are_hit_near_them() {
        let selection = r(100.0, 100.0, 200.0, 100.0);
        assert_eq!(
            handle_at(selection, p(104.0, 95.0)),
            Some(Edges::TOP.union(Edges::LEFT))
        );
        assert_eq!(handle_at(selection, p(200.0, 200.0)), Some(Edges::BOTTOM));
        assert_eq!(handle_at(selection, p(300.0, 150.0)), Some(Edges::RIGHT));
        // An edge between handles, within 4 px.
        assert_eq!(handle_at(selection, p(150.0, 103.0)), Some(Edges::TOP));
        assert_eq!(handle_at(selection, p(97.0, 130.0)), Some(Edges::LEFT));
        // Inside and outside.
        assert_eq!(handle_at(selection, p(150.0, 150.0)), None);
        assert_eq!(handle_at(selection, p(150.0, 90.0)), None);
        assert_eq!(cursor(Edges::BOTTOM.union(Edges::RIGHT)), CursorIcon::SeResize);
        assert_eq!(cursor(Edges::LEFT), CursorIcon::WResize);
    }

    #[test]
    fn resizing_moves_the_grabbed_edges_and_turns_over() {
        let start = r(100.0, 100.0, 200.0, 100.0);
        let grown = resized(
            start,
            Edges::BOTTOM.union(Edges::RIGHT),
            p(300.0, 200.0),
            p(350.0, 260.0),
        );
        assert_eq!(grown, r(100.0, 100.0, 250.0, 160.0));
        // The left edge past the right one: the rectangle turns over.
        let over = resized(start, Edges::LEFT, p(100.0, 150.0), p(350.0, 150.0));
        assert_eq!(over, r(300.0, 100.0, 50.0, 100.0));
    }

    #[test]
    fn moving_keeps_the_size_and_stays_inside() {
        let bounds = r(0.0, 0.0, 2560.0, 1440.0);
        let start = r(100.0, 100.0, 200.0, 100.0);
        // In whole pixels at 1.5: 10.1 logical is 15 pixels.
        let moved_by = moved(start, p(0.0, 0.0), p(10.1, -3.0), 1.5, bounds);
        assert!((moved_by.loc.x - 110.0).abs() < 1e-9);
        assert!(
            (moved_by.loc.y - 96.666_667).abs() < 1e-3,
            "-4.5 pixels round away from zero"
        );
        assert_eq!(moved_by.size, start.size);
        // Clamped at the edges of the outputs.
        assert_eq!(
            moved(start, p(0.0, 0.0), p(-500.0, 5000.0), 1.0, bounds),
            r(0.0, 1340.0, 200.0, 100.0)
        );
        // Nudges: one export pixel, or the far edges only.
        let nudge = nudged(start, 1, 0, 1.5, false, bounds);
        assert!((nudge.loc.x - (100.0 + 1.0 / 1.5)).abs() < 1e-9);
        let edge = nudged(start, 0, -3, 1.0, true, bounds);
        assert_eq!(edge, r(100.0, 100.0, 200.0, 97.0));
    }

    #[test]
    fn windows_and_outputs_under_the_pointer() {
        let window = |frame: (i32, i32, i32, i32), client: (i32, i32, i32, i32)| FrozenWindow {
            identifier: None,
            frame: Rectangle::new((frame.0, frame.1).into(), (frame.2, frame.3).into()),
            client: Rectangle::new((client.0, client.1).into(), (client.2, client.3).into()),
        };
        // Front to back: the small one is in front of the large one.
        let windows = [
            window((200, 170, 100, 130), (200, 200, 100, 100)),
            window((0, 0, 500, 500), (0, 30, 500, 470)),
        ];
        assert_eq!(window_at(&windows, p(250.0, 180.0), WindowSnap::Frame), Some(0));
        assert_eq!(
            window_at(&windows, p(250.0, 180.0), WindowSnap::Client),
            Some(1),
            "the small one's titlebar is not its client area"
        );
        assert_eq!(window_at(&windows, p(600.0, 10.0), WindowSnap::Frame), None);
        let outputs = [output(0, 0, 1920, 1080, 1.0), output(1920, 0, 2560, 1440, 1.5)];
        assert_eq!(output_at(&outputs, p(1920.0, 5.0)), Some(1));
        assert_eq!(output_at(&outputs, p(1919.9, 5.0)), Some(0));
        assert_eq!(output_at(&outputs, p(100.0, 1200.0)), None);
    }

    #[test]
    fn the_toolbar_goes_where_the_bottom_centre_is() {
        let outputs = [output(0, 0, 1920, 1080, 1.0), output(1920, 0, 2560, 1440, 1.5)];
        // Its bottom centre on the second output.
        assert_eq!(host_for(r(1800.0, 100.0, 400.0, 200.0), &outputs), Some(1));
        assert_eq!(host_for(r(1500.0, 100.0, 400.0, 200.0), &outputs), Some(0));
        // A selection ending on the bottom edge of the first output.
        assert_eq!(host_for(r(100.0, 880.0, 400.0, 200.0), &outputs), Some(0));
        // Its bottom centre on no output: the one with most of it.
        assert_eq!(host_for(r(1000.0, 900.0, 1400.0, 400.0), &outputs), Some(1));
        assert_eq!(host_for(r(1000.0, 900.0, 1200.0, 400.0), &outputs), Some(0));
        assert_eq!(bounding_box(&outputs), Some(r(0.0, 0.0, 4480.0, 1440.0)));
    }
}
