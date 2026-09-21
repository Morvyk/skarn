//! Where a capture source's pixels come from: the size of its buffers, the scale its content is
//! drawn at, where a point of the global layout lands in a buffer, and how the damage of a frame
//! is reported.
//!
//! Captures are always upright (the `transform` event is always `normal`), so buffer coordinates
//! are the physical coordinates of the capture with its origin at the buffer's top-left corner.
//! What each source looks like:
//!
//! | Source    | Buffer size                                    | Scale                                  |
//! |-----------|------------------------------------------------|----------------------------------------|
//! | Output    | its mode, upright (a rotated output's sides swap) | the output's                        |
//! | Toplevel  | its window geometry (the client area)          | that of its output ([`toplevel_scale`]) |
//! | Workspace | the bounding box of every output               | the largest output scale, lowered to fit [`WORKSPACE_MAX_SIDE`] |
//!
//! A window changes size far more often than an output: every step of an interactive resize is
//! one. A new buffer size makes the consumer reallocate (and a PipeWire stream renegotiate), so a
//! window's sessions are not told about each step. [`ResizeDebounce`] holds their size back until
//! the window's has settled, and in the meantime the window is drawn scaled to fit into the
//! buffers they have ([`SourceGeometry::letterboxed`]).
//!
//! Everything here is plain arithmetic on Smithay's geometry types, so the compositor-facing code
//! only gathers the inputs and the maths is unit-tested on its own.

use std::time::{Duration, Instant};

use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};

/// The longest side a toplevel capture asks for when the renderer does not say how large an
/// image it draws. Every desktop GPU renders images of this size (their `maxImageDimension2D` is
/// 16384 or more); a window that would be larger is captured at a lower scale instead.
pub const MAX_SIDE: i32 = 16384;

/// How long a window's size has to stay the same before its sessions get constraints of that
/// size: long enough to span the steps of an interactive resize, short enough to go unnoticed at
/// its end.
pub const RESIZE_SETTLE: Duration = Duration::from_millis(200);

/// How long after a window began to change size its sessions get the size it has then, however
/// much it still changes: a resize that goes on for seconds is not letterboxed all along.
pub const RESIZE_MAX_WAIT: Duration = Duration::from_secs(1);

/// The longest side of a workspace capture (all outputs at the largest output scale): larger
/// streams cost more than the sharpness is worth to anyone watching them.
pub const WORKSPACE_MAX_SIDE: i32 = 8192;

/// A frame reports at most this many damage rectangles; more are reported as their bounding
/// box. A consumer gains nothing from a long list of small rectangles it has to walk.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// How a source is drawn into its buffers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceGeometry {
    /// The buffer size (`buffer_size` of the session constraints).
    pub size: Size<i32, Physical>,
    /// The scale the source's elements are built at.
    pub scale: Scale<f64>,
    /// The point of the global logical layout shown at the buffer's top-left corner (before
    /// any [`Fit`]).
    pub origin: Point<f64, Logical>,
    /// Content of another size letterboxed into the buffer, while a resized window waits for
    /// its new constraints.
    pub fit: Option<Fit>,
}

/// Content scaled to fit into a buffer of another size, centred, with transparent bars around it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fit {
    /// Scale applied on top of the source scale (at most 1 in either direction's limit).
    pub factor: f64,
    /// Where the scaled content's top-left corner lands in the buffer.
    pub offset: Point<i32, Physical>,
}

impl Fit {
    /// How `content` fits into `buffer`: as large as possible without cropping, centred.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(content: Size<i32, Physical>, buffer: Size<i32, Physical>) -> Fit {
        let factor = (f64::from(buffer.w) / f64::from(content.w.max(1)))
            .min(f64::from(buffer.h) / f64::from(content.h.max(1)));
        let scaled = content.to_f64().upscale(factor);
        let offset = Point::from(((f64::from(buffer.w) - scaled.w) / 2.0, (f64::from(buffer.h) - scaled.h) / 2.0));
        Fit {
            factor,
            offset: offset.to_i32_round(),
        }
    }
}

impl SourceGeometry {
    /// An output at `location` in the global layout, showing `mode` pixels under `transform` at
    /// `scale`. The buffer is upright, so a rotated output's buffer has its sides swapped.
    pub fn output(location: Point<i32, Logical>, mode: Size<i32, Physical>, transform: Transform, scale: f64) -> Self {
        SourceGeometry {
            size: transform.transform_size(mode),
            scale: Scale::from(scale),
            origin: location.to_f64(),
            fit: None,
        }
    }

    /// A window whose geometry (its client area, without Skarn's decorations or client-side
    /// shadows) is `geometry` in the global layout, shown at `scale`. The scale is lowered so
    /// that neither side exceeds `max_side`, the longest image the renderer draws.
    pub fn toplevel(geometry: Rectangle<i32, Logical>, scale: f64, max_side: i32) -> Self {
        let scale = clamped_scale(geometry.size, scale, max_side);
        SourceGeometry {
            size: at_least_one(geometry.size.to_physical_precise_round(scale)),
            scale: Scale::from(scale),
            origin: geometry.loc.to_f64(),
            fit: None,
        }
    }

    /// Every output at once: the bounding box of `outputs` (each its rectangle in the global
    /// layout and its scale) at the largest of their scales, lowered so that neither side
    /// exceeds [`WORKSPACE_MAX_SIDE`]. `None` without outputs.
    ///
    /// Sides are rounded to the nearest pixel, so a bounding box that the lowered scale does not
    /// map to whole pixels loses or gains at most half a pixel at its right and bottom edges.
    pub fn workspace(outputs: impl IntoIterator<Item = (Rectangle<i32, Logical>, f64)>) -> Option<Self> {
        let mut outputs = outputs.into_iter();
        let (first, first_scale) = outputs.next()?;
        let (bbox, scale) = outputs.fold((first, first_scale), |(bbox, scale), (rect, rect_scale)| {
            (bbox.merge(rect), scale.max(rect_scale))
        });
        let scale = clamped_scale(bbox.size, scale, WORKSPACE_MAX_SIDE);
        Some(SourceGeometry {
            size: at_least_one(bbox.size.to_physical_precise_round(scale)),
            scale: Scale::from(scale),
            origin: bbox.loc.to_f64(),
            fit: None,
        })
    }

    /// This geometry drawn into buffers of `buffer` size instead of its own: the content is
    /// letterboxed (scaled to fit, centred) until the session's constraints catch up.
    pub fn letterboxed(self, buffer: Size<i32, Physical>) -> Self {
        if buffer == self.size {
            return self;
        }
        SourceGeometry {
            size: buffer,
            fit: Some(Fit::new(self.size, buffer)),
            ..self
        }
    }

    /// The size clients allocate their buffers at.
    pub fn buffer_size(&self) -> Size<i32, Buffer> {
        (self.size.w, self.size.h).into()
    }

    /// The scale the content is drawn at: the source's, times the [`Fit`] of letterboxed content.
    /// Elements are built at this scale, and the damage trackers that draw them work at it.
    pub fn content_scale(&self) -> Scale<f64> {
        match self.fit {
            Some(fit) => Scale::from(self.scale.x * fit.factor),
            None => self.scale,
        }
    }

    /// Where the content's top-left corner lands in the buffer: at the origin, unless the
    /// content is letterboxed.
    pub fn content_offset(&self) -> Point<i32, Physical> {
        self.fit.map(|fit| fit.offset).unwrap_or_default()
    }

    /// Where the global logical `point` lands in the buffer. The result may lie outside the
    /// buffer (a pointer on another output, for a cursor session).
    // Used by cursor sessions, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn map_point(&self, point: Point<f64, Logical>) -> Point<i32, Buffer> {
        let mut mapped = (point - self.origin).to_physical(self.scale);
        if let Some(fit) = self.fit {
            mapped = mapped.upscale(fit.factor) + fit.offset.to_f64();
        }
        let mapped = mapped.to_i32_round::<i32>();
        (mapped.x, mapped.y).into()
    }
}

/// The scale a window with `geometry` (global, logical) is captured at, from what is known of
/// where it is shown, in this order:
///
/// 1. `primary`, the scale of its primary scan-out output: the output the display last showed
///    most of it on, which its frame callbacks and preferred fractional scale follow as well;
/// 2. that of the output in `outputs` (each its area in the global layout and its scale) its
///    geometry overlaps most, the first of several that overlap it as much. A covered window has
///    no primary scan-out output, and neither has one the display has not drawn yet;
/// 3. `last`, the scale it was captured at so far: a minimized window, or one moved off every
///    output, keeps its size;
/// 4. the first output's, and 1 without outputs.
pub fn toplevel_scale(
    geometry: Rectangle<i32, Logical>,
    primary: Option<f64>,
    outputs: &[(Rectangle<i32, Logical>, f64)],
    last: Option<f64>,
) -> f64 {
    let overlap = |area: &Rectangle<i32, Logical>| {
        let shown = area.intersection(geometry).unwrap_or_default();
        i64::from(shown.size.w) * i64::from(shown.size.h)
    };
    let largest = outputs
        .iter()
        .map(|(area, scale)| (overlap(area), *scale))
        .filter(|(shown, _)| *shown > 0)
        .fold(None, |best: Option<(i64, f64)>, (shown, scale)| match best {
            Some((most, _)) if most >= shown => best,
            _ => Some((shown, scale)),
        });
    primary
        .or(largest.map(|(_, scale)| scale))
        .or(last)
        .or(outputs.first().map(|(_, scale)| *scale))
        .unwrap_or(1.0)
}

/// Holds back the buffer size a window's sessions are given while the window changes size.
///
/// The size published to the sessions changes once the window's has stayed the same for
/// [`RESIZE_SETTLE`], or [`RESIZE_MAX_WAIT`] after it first differed, whichever comes first; a
/// window that returns to the published size before then changes nothing at all. A change of
/// scale (the window moved to an output of another scale) is a change of size like any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeDebounce {
    /// The size the sessions have.
    published: Size<i32, Physical>,
    /// The size the window has instead, since when it differs and since when it is this one.
    pending: Option<PendingResize>,
}

/// A size the window has that its sessions do not have yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingResize {
    size: Size<i32, Physical>,
    /// When the window's size first differed from the published one.
    first: Instant,
    /// When it became `size`.
    last: Instant,
}

impl ResizeDebounce {
    /// The sessions of a window that is `size` large: they get that size at once.
    pub fn new(size: Size<i32, Physical>) -> Self {
        ResizeDebounce {
            published: size,
            pending: None,
        }
    }

    /// The window is `size` large at `now`: the size its sessions are to have, and, while that
    /// is not `size` yet, when this has to be asked again at the latest for them to get it.
    pub fn update(&mut self, size: Size<i32, Physical>, now: Instant) -> (Size<i32, Physical>, Option<Instant>) {
        if size == self.published {
            self.pending = None;
            return (size, None);
        }
        let pending = match self.pending {
            Some(pending) if pending.size == size => pending,
            Some(pending) => PendingResize {
                size,
                last: now,
                ..pending
            },
            None => PendingResize {
                size,
                first: now,
                last: now,
            },
        };
        let due = (pending.last + RESIZE_SETTLE).min(pending.first + RESIZE_MAX_WAIT);
        if now >= due {
            self.published = size;
            self.pending = None;
            return (size, None);
        }
        self.pending = Some(pending);
        (self.published, Some(due))
    }
}

/// `scale`, lowered where needed so that `size` at that scale has no side longer than `max`.
fn clamped_scale(size: Size<i32, Logical>, scale: f64, max: i32) -> f64 {
    let longest = f64::from(size.w.max(size.h).max(1));
    if longest * scale > f64::from(max) {
        f64::from(max) / longest
    } else {
        scale
    }
}

/// A buffer is never empty, even for a source that (for a moment) is.
fn at_least_one(size: Size<i32, Physical>) -> Size<i32, Physical> {
    (size.w.max(1), size.h.max(1)).into()
}

/// The damage a frame reports: `damage` clipped to a buffer of `size`, without empty rectangles
/// or rectangles another one already covers, and the bounding box of all of them when more than
/// [`MAX_DAMAGE_RECTS`] remain.
pub fn merge_damage(
    damage: impl IntoIterator<Item = Rectangle<i32, Buffer>>,
    size: Size<i32, Buffer>,
) -> Vec<Rectangle<i32, Buffer>> {
    let bounds = Rectangle::from_size(size);
    let clipped: Vec<Rectangle<i32, Buffer>> = damage
        .into_iter()
        .filter_map(|rect| rect.intersection(bounds))
        .filter(|rect| !rect.is_empty())
        .collect();
    let mut merged: Vec<Rectangle<i32, Buffer>> = Vec::with_capacity(clipped.len());
    for (index, rect) in clipped.iter().enumerate() {
        // Of two equal rectangles the first one stays.
        let covered = clipped
            .iter()
            .enumerate()
            .any(|(other, cover)| other != index && cover.contains_rect(*rect) && (cover != rect || other < index));
        if !covered {
            merged.push(*rect);
        }
    }
    if merged.len() > MAX_DAMAGE_RECTS {
        let bbox = merged.iter().copied().reduce(Rectangle::merge).unwrap_or_default();
        return vec![bbox];
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect<Kind>(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Kind> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn an_output_buffer_is_its_mode_upright() {
        let plain = SourceGeometry::output((0, 0).into(), (1920, 1080).into(), Transform::Normal, 1.0);
        assert_eq!(plain.buffer_size(), (1920, 1080).into());

        // Rotated by 90°: the output shows 1080 × 1920, and so does its buffer.
        let rotated = SourceGeometry::output((1920, 0).into(), (1920, 1080).into(), Transform::_90, 1.0);
        assert_eq!(rotated.buffer_size(), (1080, 1920).into());
        let flipped = SourceGeometry::output((0, 0).into(), (1920, 1080).into(), Transform::Flipped270, 1.0);
        assert_eq!(flipped.buffer_size(), (1080, 1920).into());

        // Fractional scale: the native resolution, whatever the logical size.
        let fractional = SourceGeometry::output((0, 0).into(), (2880, 1620).into(), Transform::Normal, 1.5);
        assert_eq!(fractional.buffer_size(), (2880, 1620).into());
        assert_eq!(fractional.scale, Scale::from(1.5));
    }

    /// A window at `scale`, under the fallback device limit.
    fn window(geometry: Rectangle<i32, Logical>, scale: f64) -> SourceGeometry {
        SourceGeometry::toplevel(geometry, scale, MAX_SIDE)
    }

    #[test]
    fn a_toplevel_buffer_is_its_client_area_at_the_output_scale() {
        let plain = window(rect(100, 50, 1280, 800), 1.0);
        assert_eq!(plain.buffer_size(), (1280, 800).into());
        assert_eq!(plain.origin, Point::from((100.0, 50.0)));

        let hidpi = window(rect(0, 0, 1280, 800), 1.5);
        assert_eq!(hidpi.buffer_size(), (1920, 1200).into());

        // An odd size rounds to the nearest pixel.
        let odd = window(rect(0, 0, 333, 201), 1.25);
        assert_eq!(odd.buffer_size(), (416, 251).into());
    }

    #[test]
    fn a_huge_toplevel_is_captured_at_a_lower_scale() {
        let wide = window(rect(0, 0, 10_000, 2_000), 2.0);
        assert_eq!(wide.buffer_size(), (MAX_SIDE, 3277).into());
        assert!(wide.scale.x < 2.0);

        // A device that draws smaller images lowers it further.
        let small_device = SourceGeometry::toplevel(rect(0, 0, 10_000, 2_000), 2.0, 8192);
        assert_eq!(small_device.buffer_size(), (8192, 1638).into());
        assert_eq!(small_device.scale, Scale::from(8192.0 / 10_000.0));
        // One that draws larger ones than the window needs changes nothing.
        let large_device = SourceGeometry::toplevel(rect(0, 0, 3000, 2000), 2.0, 32768);
        assert_eq!(large_device.buffer_size(), (6000, 4000).into());
    }

    #[test]
    fn an_empty_source_still_has_a_buffer() {
        let empty = window(rect(0, 0, 0, 0), 1.0);
        assert_eq!(empty.buffer_size(), (1, 1).into());
    }

    #[test]
    fn a_window_is_captured_at_the_scale_of_its_primary_output() {
        // A 1920 × 1080 output at scale 1 left of one of logical 1280 × 720 at scale 2.
        let outputs = [(rect(0, 0, 1920, 1080), 1.0), (rect(1920, 0, 1280, 720), 2.0)];
        // Mostly on the left output, but the display shows most of it on the right one (the
        // left part is covered): the primary scan-out output wins.
        let spanning = rect(1000, 100, 1200, 600);
        assert_eq!(toplevel_scale(spanning, Some(2.0), &outputs, Some(1.0)), 2.0);
        // Without one (covered everywhere, or not drawn yet): the largest overlap.
        assert_eq!(toplevel_scale(spanning, None, &outputs, Some(2.0)), 1.0);
        assert_eq!(toplevel_scale(rect(1800, 0, 400, 400), None, &outputs, None), 2.0);
        // As much on either: the first.
        assert_eq!(toplevel_scale(rect(1820, 0, 200, 100), None, &outputs, None), 1.0);
    }

    #[test]
    fn a_window_on_no_output_keeps_its_scale() {
        let outputs = [(rect(0, 0, 1920, 1080), 1.0), (rect(1920, 0, 1280, 720), 2.0)];
        // Moved off every output (or minimized away from them): the scale it was captured at.
        let off_screen = rect(-5000, -5000, 800, 600);
        assert_eq!(toplevel_scale(off_screen, None, &outputs, Some(2.0)), 2.0);
        // Never captured yet: the first output's.
        assert_eq!(toplevel_scale(off_screen, None, &outputs, None), 1.0);
        // Touching an output's edge is no overlap.
        assert_eq!(toplevel_scale(rect(3200, 0, 100, 100), None, &outputs, Some(1.5)), 1.5);
        // No outputs at all.
        assert_eq!(toplevel_scale(off_screen, None, &[], None), 1.0);
    }

    #[test]
    fn letterboxed_content_is_drawn_at_the_fitted_scale() {
        let plain = window(rect(0, 0, 1000, 500), 1.5);
        assert_eq!(plain.content_scale(), Scale::from(1.5));
        assert_eq!(plain.content_offset(), Point::from((0, 0)));

        // The window grew from 1000 × 500 to 1250 × 500 at scale 1.5 while its sessions still
        // have 1500 × 750 buffers: drawn at 1.5 × 0.8, centred vertically.
        let boxed = window(rect(0, 0, 1250, 500), 1.5).letterboxed((1500, 750).into());
        assert_eq!(boxed.size, Size::from((1500, 750)));
        assert!((boxed.content_scale().x - 1.2).abs() < 1e-9, "{:?}", boxed.content_scale());
        assert_eq!(boxed.content_offset(), Point::from((0, 75)));
        // The content at that scale fills the buffer's width and is centred in its height.
        let content = Size::<i32, Logical>::from((1250, 500)).to_physical_precise_round(boxed.content_scale());
        assert_eq!(content, Size::from((1500, 600)));
        assert_eq!(boxed.content_offset().y * 2 + content.h, 750);

        // Moved to an output of scale 1 (the new size is half the buffer): drawn at scale 1 × 2.
        let halved = window(rect(0, 0, 1000, 500), 1.0).letterboxed((2000, 1000).into());
        assert_eq!(halved.content_scale(), Scale::from(2.0));
        assert_eq!(halved.content_offset(), Point::from((0, 0)));
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_resize_is_published_once_it_settles() {
        let start = Instant::now();
        let old = Size::from((800, 600));
        let mut debounce = ResizeDebounce::new(old);
        assert_eq!(debounce.update(old, start), (old, None), "nothing changed");

        // An interactive resize: a new size every 16 ms for 100 ms, then nothing.
        let mut size = old;
        for step in 1..=6 {
            size = Size::from((800 + step * 10, 600));
            let now = start + ms(16 * step as u64);
            let (published, due) = debounce.update(size, now);
            assert_eq!(published, old, "step {step}: still letterboxed into the old size");
            assert_eq!(due, Some(now + RESIZE_SETTLE), "step {step}: 200 ms after the last change");
        }
        let last = start + ms(96);
        // Asked again with the same size before it settled: still held back, same deadline.
        assert_eq!(debounce.update(size, last + ms(150)), (old, Some(last + RESIZE_SETTLE)));
        // Settled: one change, to the final size.
        assert_eq!(debounce.update(size, last + RESIZE_SETTLE), (size, None));
        assert_eq!(debounce.update(size, last + ms(500)), (size, None), "and it stays");
    }

    #[test]
    fn a_long_resize_is_published_after_at_most_a_second() {
        let start = Instant::now();
        let old = Size::from((800, 600));
        let mut debounce = ResizeDebounce::new(old);
        // A new size every 50 ms, for more than two seconds.
        let mut published = Vec::new();
        for step in 1..=45u64 {
            let size = Size::from((800 + step as i32, 600));
            let now = start + ms(50 * step);
            let (size_now, due) = debounce.update(size, now);
            if size_now != published.last().copied().unwrap_or(old) {
                published.push(size_now);
            }
            if let Some(due) = due {
                assert!(due > now && due <= now + RESIZE_SETTLE, "step {step}");
            }
        }
        // The first change came at 50 ms: the size of the step a second later is published,
        // and the size a second after the next change (at 1.1 s) once more.
        assert_eq!(published, [Size::from((821, 600)), Size::from((842, 600))]);
    }

    #[test]
    fn a_window_back_at_its_size_changes_nothing() {
        let start = Instant::now();
        let old = Size::from((800, 600));
        let mut debounce = ResizeDebounce::new(old);
        assert_eq!(debounce.update(Size::from((900, 600)), start).0, old);
        // Back before it settled: nothing pending any more.
        assert_eq!(debounce.update(old, start + ms(100)), (old, None));
        // A later change waits the full settle time again, from its own start.
        let later = start + ms(900);
        assert_eq!(debounce.update(Size::from((700, 600)), later), (old, Some(later + RESIZE_SETTLE)));
        // A scale change (the same window moved to a scale 2 output) is one like any other.
        let moved = Size::from((1600, 1200));
        assert_eq!(debounce.update(moved, later + ms(10)), (old, Some(later + ms(10) + RESIZE_SETTLE)));
        assert_eq!(debounce.update(moved, later + ms(210)), (moved, None));
    }

    #[test]
    fn the_workspace_is_the_bounding_box_at_the_largest_scale() {
        // 1920 × 1080 at scale 1 left of a 3840 × 2160 output at scale 2 (logical 1920 × 1080).
        let outputs = [(rect(0, 0, 1920, 1080), 1.0), (rect(1920, 0, 1920, 1080), 2.0)];
        let workspace = SourceGeometry::workspace(outputs).unwrap();
        assert_eq!(workspace.buffer_size(), (7680, 2160).into());
        assert_eq!(workspace.scale, Scale::from(2.0));
        assert_eq!(workspace.origin, Point::from((0.0, 0.0)));
    }

    #[test]
    fn the_workspace_is_capped_at_8192_pixels_per_side() {
        // 2560 × 1440 at scale 1 beside an output of logical 1920 × 1080 at scale 2: the
        // bounding box 4480 × 1440 would be 8960 × 2880 at scale 2.
        let outputs = [(rect(0, 0, 2560, 1440), 1.0), (rect(2560, 0, 1920, 1080), 2.0)];
        let workspace = SourceGeometry::workspace(outputs).unwrap();
        assert_eq!(workspace.buffer_size(), (8192, 2633).into());
        assert_eq!(workspace.scale, Scale::from(8192.0 / 4480.0));
        // Where the outputs' mirrors go, their edges rounded as a texture element rounds them:
        // the first ends where the second begins, which ends at the buffer's right edge.
        let edge = |x: i32| (f64::from(x) * workspace.scale.x).round() as i32;
        assert_eq!([edge(0), edge(2560), edge(2560 + 1920)], [0, 4681, 8192]);
        assert_eq!(edge(1440), 2633, "the taller output fills the height");
    }

    #[test]
    fn the_workspace_starts_at_the_top_left_output_and_covers_gaps() {
        // Differently sized outputs, one above and left of the origin: the gaps are inside the
        // bounding box (drawn black).
        let outputs = [(rect(-1280, -200, 1280, 1024), 1.0), (rect(0, 0, 1920, 1080), 1.0)];
        let workspace = SourceGeometry::workspace(outputs).unwrap();
        assert_eq!(workspace.origin, Point::from((-1280.0, -200.0)));
        assert_eq!(workspace.buffer_size(), (3200, 1280).into());
        assert!(SourceGeometry::workspace([]).is_none());
    }

    #[test]
    fn a_rotated_output_stands_upright_in_the_workspace() {
        // A 2560 × 1440 output at scale 1, and right of it a 3840 × 2160 one at scale 2 turned by
        // 90°: logical 1080 × 1920, as the layout places it.
        let rotated = SourceGeometry::output((2560, 0).into(), (3840, 2160).into(), Transform::_90, 2.0);
        assert_eq!(rotated.buffer_size(), (2160, 3840).into(), "its mirror is upright");
        let outputs = [(rect(0, 0, 2560, 1440), 1.0), (rect(2560, 0, 1080, 1920), 2.0)];
        let workspace = SourceGeometry::workspace(outputs).unwrap();
        // 3640 × 1920 at scale 2: no side reaches 8192.
        assert_eq!(workspace.buffer_size(), (7280, 3840).into());
        assert_eq!(workspace.scale, Scale::from(2.0));
        // The rotated output's upright mirror fills its place exactly, at its own resolution.
        let place = rect::<Logical>(2560, 0, 1080, 1920).to_f64().to_physical(workspace.scale);
        assert_eq!(place.loc, Point::from((5120.0, 0.0)));
        assert_eq!(place.size.to_i32_round(), rotated.size);
        assert_eq!(place.loc.x + place.size.w, f64::from(workspace.size.w), "it ends at the right edge");

        // Both turned (a portrait pair at scale 1): 1440 + 1080 wide, as tall as the taller one.
        let portrait = [(rect(0, 0, 1440, 2560), 1.0), (rect(1440, 0, 1080, 1920), 1.0)];
        assert_eq!(SourceGeometry::workspace(portrait).unwrap().buffer_size(), (2520, 2560).into());
    }

    #[test]
    fn letterboxing_scales_to_fit_and_centres() {
        let fit = Fit::new((1000, 500).into(), (800, 800).into());
        assert_eq!(fit.factor, 0.8);
        assert_eq!(fit.offset, Point::from((0, 200)));

        let taller = Fit::new((400, 1000).into(), (800, 500).into());
        assert_eq!(taller.factor, 0.5);
        assert_eq!(taller.offset, Point::from((300, 0)));

        // A window that grew is scaled down into the buffer it had; one that shrank is scaled
        // up (the buffer is never cropped).
        let grew = window(rect(0, 0, 1600, 900), 1.0);
        let boxed = grew.letterboxed((1280, 720).into());
        assert_eq!(boxed.buffer_size(), (1280, 720).into());
        assert_eq!(boxed.fit, Some(Fit { factor: 0.8, offset: (0, 0).into() }));
        let shrank = window(rect(0, 0, 640, 480), 1.0).letterboxed((1280, 720).into());
        assert_eq!(shrank.fit.unwrap().factor, 1.5);
        assert_eq!(shrank.fit.unwrap().offset, Point::from((160, 0)));
        assert_eq!(grew.letterboxed((1600, 900).into()), grew, "same size: no fit");
    }

    #[test]
    fn points_map_into_the_buffer() {
        // Output at (1920, 0), scale 1.5: logical (2020, 100) is 100 × 100 logical px inside.
        let output = SourceGeometry::output((1920, 0).into(), (2880, 1620).into(), Transform::Normal, 1.5);
        assert_eq!(output.map_point((2020.0, 100.0).into()), (150, 150).into());
        // Left of the output: negative, as a cursor position may be.
        assert_eq!(output.map_point((1900.0, 0.0).into()), (-30, 0).into());

        // A letterboxed window: scaled by the fit, then offset.
        let boxed = window(rect(100, 100, 1000, 500), 1.0).letterboxed((800, 800).into());
        assert_eq!(boxed.map_point((100.0, 100.0).into()), (0, 200).into());
        assert_eq!(boxed.map_point((600.0, 350.0).into()), (400, 400).into());

        let outputs = [(rect(0, 0, 2560, 1440), 1.0), (rect(2560, 0, 1920, 1080), 2.0)];
        let workspace = SourceGeometry::workspace(outputs).unwrap();
        assert_eq!(workspace.map_point((4480.0, 1440.0).into()), (8192, 2633).into());
    }

    #[test]
    fn damage_is_clipped_and_covered_rectangles_are_dropped() {
        let size = (100, 100).into();
        let damage = [
            rect(-10, -10, 20, 20), // clipped to (0, 0, 10, 10)
            rect(50, 50, 100, 100), // clipped to (50, 50, 50, 50)
            rect(60, 60, 10, 10),   // inside the previous one
            rect(200, 200, 5, 5),   // outside
            rect(5, 5, 0, 3),       // empty
            rect(0, 0, 10, 10),     // equal to the first after clipping
        ];
        assert_eq!(merge_damage(damage, size), [rect(0, 0, 10, 10), rect(50, 50, 50, 50)]);
        assert!(merge_damage([], size).is_empty());
    }

    #[test]
    fn too_much_damage_is_one_bounding_box() {
        let size = (1000, 1000).into();
        let exactly: Vec<_> = (0..MAX_DAMAGE_RECTS as i32).map(|n| rect(n * 20, 0, 10, 10)).collect();
        assert_eq!(merge_damage(exactly.clone(), size), exactly);

        let many = (0..=MAX_DAMAGE_RECTS as i32).map(|n| rect(n * 20, n * 10, 10, 10));
        assert_eq!(merge_damage(many, size), [rect(0, 0, 330, 170)]);
    }
}
