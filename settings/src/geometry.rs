//! Integer logical monitor geometry. No UI or compositor dependencies.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
impl Rect {
    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }
    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < self.right() as f64
            && y < self.bottom() as f64
    }
    pub fn valid(self) -> bool {
        self.width > 0
            && self.height > 0
            && self.right() <= i64::from(i32::MAX)
            && self.bottom() <= i64::from(i32::MAX)
    }
    pub fn overlaps(self, other: Self) -> bool {
        i64::from(self.x) < other.right()
            && i64::from(other.x) < self.right()
            && i64::from(self.y) < other.bottom()
            && i64::from(other.y) < self.bottom()
    }
    pub fn adjacent(self, other: Self) -> bool {
        ((self.right() == i64::from(other.x) || other.right() == i64::from(self.x))
            && i64::from(self.y).max(i64::from(other.y)) < self.bottom().min(other.bottom()))
            || ((self.bottom() == i64::from(other.y) || other.bottom() == i64::from(self.y))
                && i64::from(self.x).max(i64::from(other.x)) < self.right().min(other.right()))
    }
}

/// Shared-edge connectivity, with positive overlap along the edge. Corner contacts
/// cannot carry the pointer between monitors and do not connect the graph.
pub fn legal(rects: &[Rect]) -> bool {
    if rects.iter().any(|r| !r.valid()) {
        return false;
    }
    if rects
        .iter()
        .enumerate()
        .any(|(i, a)| rects[i + 1..].iter().any(|b| a.overlaps(*b)))
    {
        return false;
    }
    if rects.is_empty() {
        return true;
    }
    let mut seen = vec![false; rects.len()];
    let mut pending = vec![0];
    seen[0] = true;
    while let Some(i) = pending.pop() {
        for j in 0..rects.len() {
            if !seen[j] && rects[i].adjacent(rects[j]) {
                seen[j] = true;
                pending.push(j);
            }
        }
    }
    seen.into_iter().all(|v| v)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guide {
    Vertical(i32),
    Horizontal(i32),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub rect: Rect,
    pub guides: Vec<Guide>,
}

/// Nearest legal edge attachment, without moving any stationary monitor. An
/// impossible bridge relocation returns None, never an overlapping fallback.
pub fn place(
    moving: Rect,
    wanted: [i32; 2],
    stationary: &[Rect],
    attraction: f64,
) -> Option<Placement> {
    if stationary.len() > 32 || !moving.valid() || stationary.iter().any(|r| !r.valid()) {
        return None;
    }
    if stationary.is_empty() {
        let rect = Rect {
            x: wanted[0],
            y: wanted[1],
            ..moving
        };
        return rect.valid().then_some(Placement {
            rect,
            guides: vec![],
        });
    }
    if stationary
        .iter()
        .enumerate()
        .any(|(i, a)| stationary[i + 1..].iter().any(|b| a.overlaps(*b)))
    {
        return None;
    }
    let mut groups = Vec::new();
    let mut remaining: BTreeSet<_> = (0..stationary.len()).collect();
    while let Some(first) = remaining.pop_first() {
        let mut group = vec![first];
        let mut cursor = 0;
        while cursor < group.len() {
            let next: Vec<_> = remaining
                .iter()
                .copied()
                .filter(|j| stationary[group[cursor]].adjacent(stationary[*j]))
                .collect();
            for j in next {
                remaining.remove(&j);
                group.push(j);
            }
            cursor += 1;
        }
        groups.push(group);
    }
    let (w, h) = (i64::from(moving.width), i64::from(moving.height));
    let mut xs = BTreeSet::from([i64::from(wanted[0])]);
    let mut ys = BTreeSet::from([i64::from(wanted[1])]);
    for r in stationary {
        let (x, y) = (i64::from(r.x), i64::from(r.y));
        xs.extend([
            x - w,
            r.right(),
            x,
            r.right() - w,
            x + (i64::from(r.width) - w) / 2,
        ]);
        ys.extend([
            y - h,
            r.bottom(),
            y,
            r.bottom() - h,
            y + (i64::from(r.height) - h) / 2,
        ]);
        // Closest position with at least one integer pixel of shared edge.
        xs.insert(i64::from(wanted[0]).clamp(x - w + 1, r.right() - 1));
        ys.insert(i64::from(wanted[1]).clamp(y - h + 1, r.bottom() - 1));
    }
    let mut candidates = Vec::new();
    for x in xs {
        for &y in &ys {
            let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) else {
                continue;
            };
            let rect = Rect { x, y, ..moving };
            if !rect.valid()
                || stationary.iter().any(|r| rect.overlaps(*r))
                || !groups
                    .iter()
                    .all(|g| g.iter().any(|i| rect.adjacent(stationary[*i])))
            {
                continue;
            }
            let guides = guides(rect, stationary);
            let dx = f64::from(x) - f64::from(wanted[0]);
            let dy = f64::from(y) - f64::from(wanted[1]);
            candidates.push((dx.hypot(dy), Placement { rect, guides }));
        }
    }
    // Prefer an aligned edge within the attraction radius of the nearest legal
    // attachment. The stable coordinate tie-break makes repeated snaps idempotent.
    let nearest = candidates.iter().map(|(d, _)| *d).min_by(f64::total_cmp)?;
    candidates.sort_by(|(da, a), (db, b)| {
        let aligned_a = !a.guides.is_empty() && *da <= nearest + attraction.max(0.0);
        let aligned_b = !b.guides.is_empty() && *db <= nearest + attraction.max(0.0);
        aligned_b
            .cmp(&aligned_a)
            .then_with(|| da.total_cmp(db))
            .then_with(|| (a.rect.x, a.rect.y).cmp(&(b.rect.x, b.rect.y)))
    });
    Some(candidates.remove(0).1)
}

fn guides(rect: Rect, others: &[Rect]) -> Vec<Guide> {
    let mut guides = Vec::new();
    for r in others.iter().filter(|r| rect.adjacent(**r)) {
        if rect.right() == i64::from(r.x) || r.right() == i64::from(rect.x) {
            for (a, b, divisor) in [
                (i64::from(rect.y), i64::from(r.y), 1),
                (rect.bottom(), r.bottom(), 1),
                (
                    i64::from(rect.y) * 2 + i64::from(rect.height),
                    i64::from(r.y) * 2 + i64::from(r.height),
                    2,
                ),
            ] {
                if a == b {
                    if let Ok(y) = i32::try_from(a / divisor) {
                        guides.push(Guide::Horizontal(y));
                    }
                }
            }
        }
        if rect.bottom() == i64::from(r.y) || r.bottom() == i64::from(rect.y) {
            for (a, b, divisor) in [
                (i64::from(rect.x), i64::from(r.x), 1),
                (rect.right(), r.right(), 1),
                (
                    i64::from(rect.x) * 2 + i64::from(rect.width),
                    i64::from(r.x) * 2 + i64::from(r.width),
                    2,
                ),
            ] {
                if a == b {
                    if let Ok(x) = i32::try_from(a / divisor) {
                        guides.push(Guide::Vertical(x));
                    }
                }
            }
        }
    }
    guides
}

pub fn logical_size(mode: [i32; 2], scale: f64, transform: &str) -> Option<([i32; 2], bool)> {
    if !scale.is_finite() || !(0.5..=8.0).contains(&scale) || mode.iter().any(|n| *n <= 0) {
        return None;
    }
    let swap = matches!(transform, "90" | "270" | "flipped-90" | "flipped-270");
    let [w, h] = if swap { [mode[1], mode[0]] } else { mode };
    let (w, h) = (f64::from(w) / scale, f64::from(h) / scale);
    if w > f64::from(i32::MAX) || h > f64::from(i32::MAX) {
        return None;
    }
    Some((
        [w.round() as i32, h.round() as i32],
        w.fract().abs() > 1e-6 || h.fract().abs() > 1e-6,
    ))
}

/// One reversible world/canvas mapping. Pan never changes monitor coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub zoom: f64,
    pub pan: [f64; 2],
}
impl Default for Viewport {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: [0.0, 0.0],
        }
    }
}
impl Viewport {
    pub fn screen(self, world: [f64; 2]) -> [f64; 2] {
        [
            world[0] * self.zoom + self.pan[0],
            world[1] * self.zoom + self.pan[1],
        ]
    }
    pub fn world(self, screen: [f64; 2]) -> [f64; 2] {
        [
            (screen[0] - self.pan[0]) / self.zoom,
            (screen[1] - self.pan[1]) / self.zoom,
        ]
    }
    pub fn zoom_at(&mut self, factor: f64, cursor: [f64; 2]) {
        let world = self.world(cursor);
        self.zoom = (self.zoom * factor).clamp(1e-12, 8.0);
        self.pan = [
            cursor[0] - world[0] * self.zoom,
            cursor[1] - world[1] * self.zoom,
        ];
    }
    pub fn fit(rects: &[Rect], size: [f64; 2]) -> Self {
        let Some(min_x) = rects.iter().map(|r| i64::from(r.x)).min() else {
            return Self::default();
        };
        let min_y = rects.iter().map(|r| i64::from(r.y)).min().unwrap();
        let max_x = rects.iter().map(|r| r.right()).max().unwrap();
        let max_y = rects.iter().map(|r| r.bottom()).max().unwrap();
        let zoom = ((size[0] - 80.0).max(1.0) / (max_x - min_x).max(1) as f64)
            .min((size[1] - 80.0).max(1.0) / (max_y - min_y).max(1) as f64)
            .clamp(1e-12, 8.0);
        Self {
            zoom,
            pan: [
                size[0] / 2.0 - (min_x + max_x) as f64 / 2.0 * zoom,
                size[1] / 2.0 - (min_y + max_y) as f64 / 2.0 * zoom,
            ],
        }
    }
}
