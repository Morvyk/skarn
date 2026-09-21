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
//! | Toplevel  | its window geometry (the client area)          | that of the output it is shown on      |
//! | Workspace | the bounding box of every output               | the largest output scale, lowered to fit [`WORKSPACE_MAX_SIDE`] |
//!
//! Everything here is plain arithmetic on Smithay's geometry types, so the compositor-facing code
//! only gathers the inputs and the maths is unit-tested on its own.

use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform};

/// The longest side a toplevel capture asks for. Every desktop GPU renders images of this size
/// (their `maxImageDimension2D` is 16384 or more); a window that would be larger is captured at
/// a lower scale instead.
pub const MAX_SIDE: i32 = 16384;

/// The longest side of a workspace capture (all outputs at the largest output scale): larger
/// streams cost more than the sharpness is worth to anyone watching them.
#[cfg_attr(not(test), allow(dead_code))]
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
    /// that neither side exceeds [`MAX_SIDE`].
    pub fn toplevel(geometry: Rectangle<i32, Logical>, scale: f64) -> Self {
        let scale = clamped_scale(geometry.size, scale, MAX_SIDE);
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
    // Used by workspace captures, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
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
    // Used by window captures while the window is resized, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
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

    #[test]
    fn a_toplevel_buffer_is_its_client_area_at_the_output_scale() {
        let window = SourceGeometry::toplevel(rect(100, 50, 1280, 800), 1.0);
        assert_eq!(window.buffer_size(), (1280, 800).into());
        assert_eq!(window.origin, Point::from((100.0, 50.0)));

        let hidpi = SourceGeometry::toplevel(rect(0, 0, 1280, 800), 1.5);
        assert_eq!(hidpi.buffer_size(), (1920, 1200).into());

        // An odd size rounds to the nearest pixel.
        let odd = SourceGeometry::toplevel(rect(0, 0, 333, 201), 1.25);
        assert_eq!(odd.buffer_size(), (416, 251).into());
    }

    #[test]
    fn a_huge_toplevel_is_captured_at_a_lower_scale() {
        let wide = SourceGeometry::toplevel(rect(0, 0, 10_000, 2_000), 2.0);
        assert_eq!(wide.buffer_size(), (MAX_SIDE, 3277).into());
        assert!(wide.scale.x < 2.0);
    }

    #[test]
    fn an_empty_source_still_has_a_buffer() {
        let empty = SourceGeometry::toplevel(rect(0, 0, 0, 0), 1.0);
        assert_eq!(empty.buffer_size(), (1, 1).into());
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
    fn letterboxing_scales_to_fit_and_centres() {
        let fit = Fit::new((1000, 500).into(), (800, 800).into());
        assert_eq!(fit.factor, 0.8);
        assert_eq!(fit.offset, Point::from((0, 200)));

        let taller = Fit::new((400, 1000).into(), (800, 500).into());
        assert_eq!(taller.factor, 0.5);
        assert_eq!(taller.offset, Point::from((300, 0)));

        // A window that grew is scaled down into the buffer it had; one that shrank is scaled
        // up (the buffer is never cropped).
        let window = SourceGeometry::toplevel(rect(0, 0, 1600, 900), 1.0);
        let boxed = window.letterboxed((1280, 720).into());
        assert_eq!(boxed.buffer_size(), (1280, 720).into());
        assert_eq!(boxed.fit, Some(Fit { factor: 0.8, offset: (0, 0).into() }));
        let grown = SourceGeometry::toplevel(rect(0, 0, 640, 480), 1.0).letterboxed((1280, 720).into());
        assert_eq!(grown.fit.unwrap().factor, 1.5);
        assert_eq!(grown.fit.unwrap().offset, Point::from((160, 0)));
        assert_eq!(window.letterboxed((1600, 900).into()), window, "same size: no fit");
    }

    #[test]
    fn points_map_into_the_buffer() {
        // Output at (1920, 0), scale 1.5: logical (2020, 100) is 100 × 100 logical px inside.
        let output = SourceGeometry::output((1920, 0).into(), (2880, 1620).into(), Transform::Normal, 1.5);
        assert_eq!(output.map_point((2020.0, 100.0).into()), (150, 150).into());
        // Left of the output: negative, as a cursor position may be.
        assert_eq!(output.map_point((1900.0, 0.0).into()), (-30, 0).into());

        // A letterboxed window: scaled by the fit, then offset.
        let window = SourceGeometry::toplevel(rect(100, 100, 1000, 500), 1.0).letterboxed((800, 800).into());
        assert_eq!(window.map_point((100.0, 100.0).into()), (0, 200).into());
        assert_eq!(window.map_point((600.0, 350.0).into()), (400, 400).into());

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
