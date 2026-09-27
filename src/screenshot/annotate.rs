//! The screenshot editor's annotations (03 §7.7): the shapes, their undo history, and one
//! rasteriser used both for the live layer on each output (the main thread, a dirty rectangle
//! at a time) and for the exported image (the worker, the whole image at once), so what is saved
//! is what was drawn.
//!
//! Shapes are kept in global logical coordinates and widths in logical pixels; [`ToPixels`] maps
//! them into a target's pixels (an output's still, or the export grid). Drawing is tiny-skia's,
//! anti-aliased, source-over in the image's sRGB-encoded values, as the compositor blends on SDR
//! targets.

use resvg::tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, PixmapMut, PixmapPaint, Rect, Stroke, Transform,
};
use smithay::utils::{Logical, Point, Rectangle, Size};

use crate::decor::{
    image::Rgba,
    text::{FontSpec, TextBlock},
};

/// At most this many annotations (03 §7.7); [`Annotations::add`] refuses more.
pub const MAX_ANNOTATIONS: usize = 1024;
/// Points per pen stroke; the editor continues a longer stroke as a new annotation, and
/// [`Annotations::add`] cuts one that is longer still.
pub const MAX_PEN_POINTS: usize = 8192;
/// Bytes per text box.
pub const MAX_TEXT_BYTES: usize = 4000;

/// The arrow head's half-angle.
const ARROW_HALF_ANGLE: f32 = 25.0 * std::f32::consts::PI / 180.0;

/// The editor's tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Select,
    Pen,
    Arrow,
    Rectangle,
    Ellipse,
    Text,
}

/// One drawn thing: a shape with the colour and width it was started with.
#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    pub shape: Shape,
    pub color: Rgba,
    /// Stroke width in logical pixels (text has its own size).
    pub width: f32,
}

/// The shapes, in global logical coordinates.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// A freehand stroke through the points.
    Pen(Vec<Point<f64, Logical>>),
    /// A line with a filled head at `to`.
    Arrow {
        from: Point<f64, Logical>,
        to: Point<f64, Logical>,
    },
    /// A stroked rectangle.
    Rectangle(Rectangle<f64, Logical>),
    /// A stroked ellipse inside the rectangle.
    Ellipse(Rectangle<f64, Logical>),
    /// A text box: `at` is its top-left corner, `size` the font size in logical pixels.
    Text {
        at: Point<f64, Logical>,
        text: String,
        size: f32,
    },
}

/// The family and weight of text boxes (`[screenshot] text_font`, else `[decorations] font`, and
/// `text_bold`); each box brings its size.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontSpecTemplate {
    pub family: Option<String>,
    pub bold: bool,
}

impl FontSpecTemplate {
    /// The font of a box drawn `size_px` pixels high.
    pub fn spec(&self, size_px: f32) -> FontSpec {
        FontSpec {
            family: self.family.clone(),
            size_px,
            bold: self.bold,
        }
    }
}

/// Lays out and rasterises text boxes: [`crate::decor::text::TextRenderer`] (the main thread's
/// and the worker's own), or a stand-in in tests.
pub trait TextRaster {
    fn block(&mut self, text: &str, font: &FontSpec, color: Rgba) -> Option<TextBlock>;
}

/// Draws no text: for rasterising what has none without loading fonts.
pub struct NoText;

impl TextRaster for NoText {
    fn block(&mut self, _: &str, _: &FontSpec, _: Rgba) -> Option<TextBlock> {
        None
    }
}

impl Annotation {
    /// Where the annotation may have drawn, in global logical coordinates: the shape grown by
    /// what its stroke, head or anti-aliasing adds. For text, which needs fonts to measure, it is
    /// a generous estimate (1.25 em per char, 1.25 em per line), so a redraw of it is never short.
    pub fn bounds(&self) -> Rectangle<f64, Logical> {
        let width = f64::from(self.width.max(0.0));
        // Half the stroke, and one pixel of anti-aliasing at any scale up to 1.
        let stroke = width / 2.0 + 1.0;
        match &self.shape {
            Shape::Pen(points) => grow(extent(points.iter().copied()), stroke),
            Shape::Arrow { from, to } => grow(extent([*from, *to].into_iter()), arrow_head(width) + 1.0),
            // A miter corner of a right angle reaches half the width out on both axes.
            Shape::Rectangle(rect) | Shape::Ellipse(rect) => grow(*rect, stroke),
            Shape::Text { at, text, size } => {
                let em = f64::from(size.max(0.0)) * 1.25;
                let lines = text.split('\n');
                let columns = lines.clone().map(|line| line.chars().count()).max().unwrap_or(0);
                let rows = lines.count().max(1);
                grow(
                    Rectangle::new(*at, Size::from((columns as f64 * em, rows as f64 * em))),
                    1.0,
                )
            }
        }
    }

    /// The annotation cut to the limits: a pen stroke to [`MAX_PEN_POINTS`], a text box to
    /// [`MAX_TEXT_BYTES`] (at a char boundary).
    fn limited(mut self) -> Annotation {
        match &mut self.shape {
            Shape::Pen(points) => points.truncate(MAX_PEN_POINTS),
            Shape::Text { text, .. } if text.len() > MAX_TEXT_BYTES => {
                let mut end = MAX_TEXT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            _ => {}
        }
        self
    }
}

/// The arrow head's length for a stroke `width`: `max(4 × width, 12)` logical pixels.
fn arrow_head(width: f64) -> f64 {
    (4.0 * width).max(12.0)
}

/// The smallest rectangle holding `points` (a point's rectangle is empty).
fn extent(mut points: impl Iterator<Item = Point<f64, Logical>>) -> Rectangle<f64, Logical> {
    let Some(first) = points.next() else {
        return Rectangle::default();
    };
    let (mut min, mut max) = (first, first);
    for p in points {
        min = Point::from((min.x.min(p.x), min.y.min(p.y)));
        max = Point::from((max.x.max(p.x), max.y.max(p.y)));
    }
    Rectangle::new(min, Size::from((max.x - min.x, max.y - min.y)))
}

/// `rect` grown by `by` on every side.
fn grow(rect: Rectangle<f64, Logical>, by: f64) -> Rectangle<f64, Logical> {
    Rectangle::new(
        Point::from((rect.loc.x - by, rect.loc.y - by)),
        Size::from((rect.size.w + 2.0 * by, rect.size.h + 2.0 * by)),
    )
}

/// The committed annotations and their undo and redo history. Nothing is ever deleted except by
/// undoing its addition; a new edit clears what could be redone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Annotations {
    items: Vec<Annotation>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

/// One step of the history.
#[derive(Clone, Debug, PartialEq)]
enum Edit {
    /// (Undo:) the annotation at this index was added. The additions are undone last in, first
    /// out, so it is always the last one then.
    Add(usize),
    /// (Redo:) this annotation's addition was undone.
    Removed(Annotation),
    /// The annotation at this index was changed; this is what it was before (on the undo
    /// stack) or after (on the redo stack).
    Change(usize, Annotation),
}

impl Annotations {
    pub fn items(&self) -> &[Annotation] {
        &self.items
    }

    /// Commits a new annotation; its index, or `None` past [`MAX_ANNOTATIONS`].
    pub fn add(&mut self, annotation: Annotation) -> Option<usize> {
        if self.items.len() >= MAX_ANNOTATIONS {
            return None;
        }
        self.items.push(annotation.limited());
        let index = self.items.len() - 1;
        self.undo.push(Edit::Add(index));
        self.redo.clear();
        Some(index)
    }

    /// Replaces the annotation at `index` (a text box edited again); nothing for an index that
    /// does not exist.
    pub fn change(&mut self, index: usize, annotation: Annotation) {
        let Some(slot) = self.items.get_mut(index) else {
            return;
        };
        let before = std::mem::replace(slot, annotation.limited());
        if *slot == before {
            return;
        }
        self.undo.push(Edit::Change(index, before));
        self.redo.clear();
    }

    /// Undoes the last edit; what to redraw (the bounds of what it touched).
    pub fn undo(&mut self) -> Option<Rectangle<f64, Logical>> {
        let (bounds, redo) = self.apply(self.undo.last()?.clone())?;
        self.undo.pop();
        self.redo.push(redo);
        Some(bounds)
    }

    /// Redoes the last undone edit; what to redraw.
    pub fn redo(&mut self) -> Option<Rectangle<f64, Logical>> {
        let (bounds, undo) = self.apply(self.redo.last()?.clone())?;
        self.redo.pop();
        self.undo.push(undo);
        Some(bounds)
    }

    /// Whether [`undo`](Self::undo) and [`redo`](Self::redo) have anything to do.
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Applies `edit`, returning what it touched and the edit that reverses it.
    fn apply(&mut self, edit: Edit) -> Option<(Rectangle<f64, Logical>, Edit)> {
        match edit {
            Edit::Add(index) => {
                if index >= self.items.len() {
                    return None;
                }
                let removed = self.items.remove(index);
                Some((removed.bounds(), Edit::Removed(removed)))
            }
            Edit::Removed(annotation) => {
                let bounds = annotation.bounds();
                self.items.push(annotation);
                Some((bounds, Edit::Add(self.items.len() - 1)))
            }
            Edit::Change(index, other) => {
                let slot = self.items.get_mut(index)?;
                let before = std::mem::replace(slot, other);
                let bounds = before.bounds().merge(slot.bounds());
                Some((bounds, Edit::Change(index, before)))
            }
        }
    }

    /// The topmost text box under `p` (for editing it again), measured with `fonts` at scale 1.
    pub fn text_at(
        &self,
        p: Point<f64, Logical>,
        fonts: &mut dyn TextRaster,
        font: &FontSpecTemplate,
    ) -> Option<usize> {
        self.items.iter().enumerate().rev().find_map(|(index, annotation)| {
            let Shape::Text { at, text, size } = &annotation.shape else {
                return None;
            };
            let block = fonts.block(text, &font.spec(*size), annotation.color)?;
            let size = Size::from((f64::from(block.image.width), f64::from(block.image.height)));
            let rect = Rectangle::new(*at, size);
            let inside = p.x >= rect.loc.x
                && p.y >= rect.loc.y
                && p.x < rect.loc.x + rect.size.w
                && p.y < rect.loc.y + rect.size.h;
            inside.then_some(index)
        })
    }
}

/// Global logical coordinates to the pixels of a target: `(p − origin) × scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToPixels {
    pub origin: Point<f64, Logical>,
    pub scale: f64,
}

impl ToPixels {
    /// `p` in the target's pixels, less `offset` (the target's top-left pixel).
    fn point(&self, p: Point<f64, Logical>, offset: (i32, i32)) -> (f32, f32) {
        (
            ((p.x - self.origin.x) * self.scale - f64::from(offset.0)) as f32,
            ((p.y - self.origin.y) * self.scale - f64::from(offset.1)) as f32,
        )
    }

    /// A logical length in pixels.
    fn length(&self, logical: f64) -> f32 {
        (logical * self.scale) as f32
    }

    /// `rect` in pixels (global logical to the target's pixel space), rounded outwards: the
    /// pixels a redraw of it has to cover.
    pub fn rect(&self, rect: Rectangle<f64, Logical>) -> Rectangle<i32, smithay::utils::Physical> {
        let x0 = ((rect.loc.x - self.origin.x) * self.scale).floor();
        let y0 = ((rect.loc.y - self.origin.y) * self.scale).floor();
        let x1 = ((rect.loc.x + rect.size.w - self.origin.x) * self.scale).ceil();
        let y1 = ((rect.loc.y + rect.size.h - self.origin.y) * self.scale).ceil();
        Rectangle::new(
            Point::from((x0 as i32, y0 as i32)),
            Size::from(((x1 - x0) as i32, (y1 - y0) as i32)),
        )
    }
}

/// Draws `items` into `target`, whose top-left pixel is `offset` in `map`'s pixel space (a dirty
/// rectangle, or (0, 0) for a whole image). Premultiplied RGBA8, source-over, anti-aliased. Text
/// boxes use `font`'s family and weight, laid out by `fonts`.
pub fn rasterise(
    items: &[Annotation],
    map: ToPixels,
    offset: (i32, i32),
    target: &mut PixmapMut<'_>,
    fonts: &mut dyn TextRaster,
    font: &FontSpecTemplate,
) {
    for annotation in items {
        draw(annotation, map, offset, target, fonts, font);
    }
}

/// Draws one annotation (03 §7.7's table).
fn draw(
    annotation: &Annotation,
    map: ToPixels,
    offset: (i32, i32),
    target: &mut PixmapMut<'_>,
    fonts: &mut dyn TextRaster,
    font: &FontSpecTemplate,
) {
    let Rgba { r, g, b, a } = annotation.color;
    let mut paint = Paint::default();
    paint.set_color_rgba8(r, g, b, a);
    paint.anti_alias = true;
    let width = map.length(f64::from(annotation.width)).max(0.0);
    let stroke = |cap: LineCap, join: LineJoin| Stroke {
        width,
        line_cap: cap,
        line_join: join,
        ..Stroke::default()
    };
    let point = |p: Point<f64, Logical>| map.point(p, offset);
    let identity = Transform::identity();

    match &annotation.shape {
        Shape::Pen(points) => {
            let Some(&first) = points.first() else {
                return;
            };
            let (x0, y0) = point(first);
            if points.iter().all(|&p| p == first) {
                // A click: a dot as wide as the stroke.
                if let Some(dot) = PathBuilder::from_circle(x0, y0, width / 2.0) {
                    target.fill_path(&dot, &paint, FillRule::Winding, identity, None);
                }
                return;
            }
            // Through the midpoints, with each point as the control of a quadratic curve: smooth,
            // and it passes the ends exactly.
            let mut path = PathBuilder::new();
            path.move_to(x0, y0);
            let mapped: Vec<(f32, f32)> = points.iter().map(|&p| point(p)).collect();
            let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
            let (mx, my) = mid(mapped[0], mapped[1]);
            path.line_to(mx, my);
            for pair in mapped.windows(2).skip(1) {
                let (cx, cy) = pair[0];
                let (mx, my) = mid(pair[0], pair[1]);
                path.quad_to(cx, cy, mx, my);
            }
            let (lx, ly) = mapped[mapped.len() - 1];
            path.line_to(lx, ly);
            if let Some(path) = path.finish() {
                target.stroke_path(&path, &paint, &stroke(LineCap::Round, LineJoin::Round), identity, None);
            }
        }
        Shape::Arrow { from, to } => {
            let (fx, fy) = point(*from);
            let (tx, ty) = point(*to);
            let (dx, dy) = (tx - fx, ty - fy);
            let length = (dx * dx + dy * dy).sqrt();
            if !length.is_finite() || length <= 0.0 {
                return;
            }
            let (ux, uy) = (dx / length, dy / length);
            let head = map.length(arrow_head(f64::from(annotation.width))).min(length);
            let (bx, by) = (tx - ux * head, ty - uy * head);
            if head < length {
                let mut line = PathBuilder::new();
                line.move_to(fx, fy);
                line.line_to(bx, by);
                if let Some(line) = line.finish() {
                    target.stroke_path(&line, &paint, &stroke(LineCap::Butt, LineJoin::Miter), identity, None);
                }
            }
            let half = head * ARROW_HALF_ANGLE.tan();
            let mut triangle = PathBuilder::new();
            triangle.move_to(tx, ty);
            triangle.line_to(bx - uy * half, by + ux * half);
            triangle.line_to(bx + uy * half, by - ux * half);
            triangle.close();
            if let Some(triangle) = triangle.finish() {
                target.fill_path(&triangle, &paint, FillRule::Winding, identity, None);
            }
        }
        Shape::Rectangle(rect) => {
            let (x0, y0) = point(rect.loc);
            let (x1, y1) = point(Point::from((rect.loc.x + rect.size.w, rect.loc.y + rect.size.h)));
            let mut path = PathBuilder::new();
            path.move_to(x0, y0);
            path.line_to(x1, y0);
            path.line_to(x1, y1);
            path.line_to(x0, y1);
            path.close();
            if let Some(path) = path.finish() {
                target.stroke_path(&path, &paint, &stroke(LineCap::Butt, LineJoin::Miter), identity, None);
            }
        }
        Shape::Ellipse(rect) => {
            let (x0, y0) = point(rect.loc);
            let (x1, y1) = point(Point::from((rect.loc.x + rect.size.w, rect.loc.y + rect.size.h)));
            let oval = Rect::from_ltrb(x0, y0, x1, y1).and_then(PathBuilder::from_oval);
            let path = oval.or_else(|| {
                // Flat: the line it collapsed to.
                let mut line = PathBuilder::new();
                line.move_to(x0, y0);
                line.line_to(x1, y1);
                line.finish()
            });
            if let Some(path) = path {
                target.stroke_path(&path, &paint, &stroke(LineCap::Round, LineJoin::Round), identity, None);
            }
        }
        Shape::Text { at, text, size } => {
            let size_px = map.length(f64::from(*size));
            let Some(block) = fonts.block(text, &font.spec(size_px), annotation.color) else {
                return;
            };
            let pixmap = block.to_rgba_pixmap();
            let (x, y) = point(*at);
            // Whole pixels: glyphs stay as crisp as the text renderer made them.
            target.draw_pixmap(
                x.round() as i32,
                y.round() as i32,
                pixmap.as_ref(),
                &PixmapPaint::default(),
                identity,
                None,
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};

    use resvg::tiny_skia::Pixmap;

    use super::*;
    use crate::{
        decor::image::Image,
        screenshot::{config::PngCompression, png},
    };

    fn p(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new(p(x, y), Size::from((w, h)))
    }

    fn annotation(shape: Shape) -> Annotation {
        Annotation {
            shape,
            color: Rgba::rgb(0xda, 0x44, 0x53),
            width: 2.0,
        }
    }

    fn text(at: Point<f64, Logical>, text: &str, size: f32) -> Annotation {
        annotation(Shape::Text {
            at,
            text: text.into(),
            size,
        })
    }

    /// A stand-in for the text renderer: a block of 0.5 em per char and 1.25 em per line, filled
    /// with the colour in stripes, so text goldens need no fonts.
    struct Blocks;

    impl TextRaster for Blocks {
        fn block(&mut self, text: &str, font: &FontSpec, color: Rgba) -> Option<TextBlock> {
            let columns = text.split('\n').map(|line| line.chars().count()).max()?;
            let rows = text.split('\n').count() as u32;
            let line_height = (font.size_px * 1.25).ceil() as u32;
            let width = (columns as f32 * font.size_px * 0.5).ceil() as u32;
            if width == 0 {
                return None;
            }
            let mut image = Image::new(width, line_height * rows);
            let pixel = color.premultiplied_bytes();
            for y in 0..image.height {
                for x in 0..image.width {
                    if (x / 2 + y / 3) % 2 == 0 {
                        image.blend(x, y, pixel, if font.bold { 255 } else { 128 });
                    }
                }
            }
            Some(TextBlock {
                image,
                line_height,
                lines: Vec::new(),
            })
        }
    }

    #[test]
    fn undo_redo_and_a_new_edit_clearing_redo() {
        let mut list = Annotations::default();
        assert!(list.undo().is_none() && list.redo().is_none());
        let a = annotation(Shape::Rectangle(r(0.0, 0.0, 10.0, 10.0)));
        let b = annotation(Shape::Arrow {
            from: p(0.0, 0.0),
            to: p(50.0, 0.0),
        });
        assert_eq!(list.add(a.clone()), Some(0));
        assert_eq!(list.add(b.clone()), Some(1));
        // Undoing b redraws its bounds, head included.
        let bounds = list.undo().unwrap();
        assert!(
            bounds.loc.x <= -12.0 && bounds.loc.x + bounds.size.w >= 62.0,
            "{bounds:?}"
        );
        assert_eq!(list.items(), std::slice::from_ref(&a));
        assert!(list.can_redo());
        list.redo().unwrap();
        assert_eq!(list.items(), [a.clone(), b.clone()]);
        list.undo().unwrap();
        list.undo().unwrap();
        assert!(list.items().is_empty());
        assert!(!list.can_undo());
        list.redo().unwrap();
        assert_eq!(list.items(), std::slice::from_ref(&a));
        // A new edit clears what could be redone.
        let c = annotation(Shape::Ellipse(r(5.0, 5.0, 3.0, 3.0)));
        list.add(c.clone());
        assert!(!list.can_redo());
        assert!(list.redo().is_none());
        assert_eq!(list.items(), [a, c]);
    }

    #[test]
    fn a_re_edited_text_box_is_a_change() {
        let mut list = Annotations::default();
        let before = text(p(10.0, 10.0), "hello", 18.0);
        let after = text(p(10.0, 10.0), "hello world", 24.0);
        let index = list.add(before.clone()).unwrap();
        list.change(index, after.clone());
        assert_eq!(list.items(), std::slice::from_ref(&after));
        // Undo covers both the old and the new text.
        let bounds = list.undo().unwrap();
        let wide = after.bounds();
        assert!(bounds.contains_rect(wide) && bounds.contains_rect(before.bounds()));
        assert_eq!(list.items(), std::slice::from_ref(&before));
        list.redo().unwrap();
        assert_eq!(list.items(), std::slice::from_ref(&after));
        // Changing nothing records nothing; a missing index is ignored.
        list.change(index, after.clone());
        list.change(7, before.clone());
        list.undo().unwrap();
        assert_eq!(list.items(), std::slice::from_ref(&before));
        list.undo().unwrap();
        assert!(list.items().is_empty());
    }

    #[test]
    fn limits() {
        let mut list = Annotations::default();
        let dot = annotation(Shape::Pen(vec![p(1.0, 1.0)]));
        for i in 0..MAX_ANNOTATIONS {
            assert_eq!(list.add(dot.clone()), Some(i));
        }
        assert_eq!(list.add(dot.clone()), None);
        assert_eq!(list.items().len(), MAX_ANNOTATIONS);

        let mut list = Annotations::default();
        let long: Vec<_> = (0..MAX_PEN_POINTS + 10).map(|i| p(i as f64, 0.0)).collect();
        list.add(annotation(Shape::Pen(long)));
        let Shape::Pen(points) = &list.items()[0].shape else {
            unreachable!()
        };
        assert_eq!(points.len(), MAX_PEN_POINTS);
        // Cut at a char boundary: "å" is two bytes.
        list.add(text(p(0.0, 0.0), &"å".repeat(MAX_TEXT_BYTES), 18.0));
        let Shape::Text { text, .. } = &list.items()[1].shape else {
            unreachable!()
        };
        assert_eq!(text.len(), MAX_TEXT_BYTES);
        list.change(
            1,
            self::text(p(0.0, 0.0), &format!("a{}", "å".repeat(MAX_TEXT_BYTES)), 18.0),
        );
        let Shape::Text { text, .. } = &list.items()[1].shape else {
            unreachable!()
        };
        assert_eq!(text.len(), MAX_TEXT_BYTES - 1);
    }

    #[test]
    fn text_at_finds_the_topmost_box() {
        let mut list = Annotations::default();
        list.add(text(p(0.0, 0.0), "abcdefgh", 20.0)); // 80 × 25
        list.add(annotation(Shape::Rectangle(r(0.0, 0.0, 100.0, 100.0))));
        list.add(text(p(40.0, 10.0), "ab", 20.0)); // 20 × 25 at (40, 10)
        let font = FontSpecTemplate::default();
        assert_eq!(list.text_at(p(45.0, 20.0), &mut Blocks, &font), Some(2));
        assert_eq!(list.text_at(p(5.0, 5.0), &mut Blocks, &font), Some(0));
        assert_eq!(list.text_at(p(79.0, 24.0), &mut Blocks, &font), Some(0));
        assert_eq!(list.text_at(p(80.0, 5.0), &mut Blocks, &font), None);
        assert_eq!(list.text_at(p(5.0, 50.0), &mut Blocks, &font), None);
        // Without fonts, no box can be hit.
        assert_eq!(list.text_at(p(5.0, 5.0), &mut NoText, &font), None);
    }

    #[test]
    fn bounds_hold_what_is_drawn() {
        let background = [0u8, 0, 0, 0];
        for (name, item) in shapes() {
            for scale in [1.0, 1.5] {
                let map = ToPixels {
                    origin: p(0.0, 0.0),
                    scale,
                };
                let pixmap = raster(std::slice::from_ref(&item), map, (0, 0), 64, 48, background);
                let bounds = map.rect(item.bounds());
                for y in 0..48 {
                    for x in 0..64 {
                        let i = (y * 64 + x) as usize * 4;
                        if pixmap.data()[i + 3] != 0 {
                            assert!(
                                bounds.contains((x, y)),
                                "{name} at {scale}: ({x}, {y}) outside {bounds:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// One of each shape, inside 42 × 32 logical pixels (64 × 48 at scale 1.5).
    fn shapes() -> Vec<(&'static str, Annotation)> {
        let mut pen = annotation(Shape::Pen(vec![
            p(4.0, 20.0),
            p(8.0, 8.0),
            p(14.0, 5.0),
            p(20.0, 12.0),
            p(26.0, 26.0),
            p(34.0, 22.0),
            p(38.0, 6.0),
        ]));
        pen.width = 3.0;
        let mut arrow = annotation(Shape::Arrow {
            from: p(4.0, 28.0),
            to: p(36.0, 6.0),
        });
        arrow.color = Rgba::rgb(0x27, 0xae, 0x60);
        let mut rectangle = annotation(Shape::Rectangle(r(6.0, 6.0, 30.0, 20.0)));
        rectangle.color = Rgba::rgba(0x3d, 0xae, 0xe9, 0xc0);
        rectangle.width = 4.0;
        let ellipse = annotation(Shape::Ellipse(r(5.0, 4.0, 32.0, 22.0)));
        let mut text = text(p(3.5, 4.0), "Skarn\nåäö", 10.0);
        text.color = Rgba::rgb(0x23, 0x26, 0x29);
        vec![
            ("pen", pen),
            ("arrow", arrow),
            ("rectangle", rectangle),
            ("ellipse", ellipse),
            ("text", text),
        ]
    }

    fn raster(items: &[Annotation], map: ToPixels, offset: (i32, i32), w: u32, h: u32, fill: [u8; 4]) -> Pixmap {
        let mut pixmap = Pixmap::new(w, h).unwrap();
        for pixel in pixmap.data_mut().chunks_exact_mut(4) {
            pixel.copy_from_slice(&fill);
        }
        let font = FontSpecTemplate {
            family: None,
            bold: true,
        };
        rasterise(items, map, offset, &mut pixmap.as_mut(), &mut Blocks, &font);
        pixmap
    }

    fn golden_path(name: &str, scale: f64) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/screenshot/testdata")
            .join(format!("annotate-{name}-{scale}x.png"))
    }

    /// Every shape but text, which the worker draws with real fonts (03 §16.1 `screenshot::worker`).
    pub(crate) fn golden_shapes() -> Vec<Annotation> {
        shapes()
            .into_iter()
            .filter(|(name, _)| *name != "text")
            .map(|(_, item)| item)
            .collect()
    }

    /// The map of the goldens at 1.5.
    pub(crate) fn golden_pixels() -> ToPixels {
        ToPixels {
            origin: p(0.0, 0.0),
            scale: 1.5,
        }
    }

    /// The golden `name` at `scale`, as opaque RGBA.
    pub(crate) fn read_golden(name: &str, scale: f64) -> Vec<u8> {
        read_golden_file(&golden_path(name, scale))
    }

    /// Decodes a golden (RGB) into RGBA.
    fn read_golden_file(path: &Path) -> Vec<u8> {
        let bytes =
            std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err} (SKARN_BLESS=1 writes it)", path.display()));
        let mut reader = ::png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        assert_eq!(
            (frame.width, frame.height, frame.color_type),
            (64, 48, ::png::ColorType::Rgb)
        );
        buf[..frame.buffer_size()]
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    }

    /// Per channel ±2, and at most 0.1 % of the pixels beyond that (tiny-skia's anti-aliasing may
    /// change between versions, 03 §18 item 14).
    pub(crate) fn assert_matches(actual: &[u8], golden: &[u8], what: &str) {
        assert_eq!(actual.len(), golden.len(), "{what}");
        let differing = actual
            .chunks_exact(4)
            .zip(golden.chunks_exact(4))
            .filter(|(a, g)| a.iter().zip(g.iter()).any(|(&a, &g)| a.abs_diff(g) > 2))
            .count();
        let allowed = actual.len() / 4 / 1000;
        assert!(
            differing <= allowed,
            "{what}: {differing} pixels differ (at most {allowed} may)"
        );
    }

    /// Compares `pixels` (opaque RGBA) with the golden `name`, or with `SKARN_BLESS=1` writes it.
    pub(crate) fn golden(name: &str, scale: f64, pixels: &[u8]) {
        let path = golden_path(name, scale);
        if std::env::var_os("SKARN_BLESS").is_some_and(|v| v == "1") {
            let image = png::RgbaImage {
                width: 64,
                height: 48,
                pixels: pixels.to_vec(),
                opaque: true,
            };
            let file = std::fs::File::create(&path).unwrap();
            png::encode(&image, PngCompression::High, file).unwrap();
            return;
        }
        assert_matches(pixels, &read_golden_file(&path), &path.display().to_string());
    }

    /// The opaque background of the goldens: light grey, so blending shows.
    pub(crate) const BACKGROUND: [u8; 4] = [0xe8, 0xe8, 0xe8, 0xff];

    /// Each shape rasterised into 64 × 48 at scales 1 and 1.5 (03 §16.1).
    #[test]
    fn goldens() {
        for (name, item) in shapes() {
            for scale in [1.0, 1.5] {
                let map = ToPixels {
                    origin: p(0.0, 0.0),
                    scale,
                };
                let pixmap = raster(std::slice::from_ref(&item), map, (0, 0), 64, 48, BACKGROUND);
                golden(name, scale, pixmap.data());
            }
        }
        // All of them but text together, in order: also what the worker's test saves.
        let pixmap = raster(&golden_shapes(), golden_pixels(), (0, 0), 64, 48, BACKGROUND);
        golden("all", 1.5, pixmap.data());
    }

    /// A dirty rectangle drawn with its offset is the same part of the whole image, up to
    /// anti-aliasing: the live layer can redraw any part of itself.
    #[test]
    fn a_dirty_rectangle_is_a_crop() {
        let items: Vec<Annotation> = shapes().into_iter().map(|(_, item)| item).collect();
        let map = ToPixels {
            origin: p(-3.0, -2.0),
            scale: 1.5,
        };
        let whole = raster(&items, map, (0, 0), 64, 48, BACKGROUND);
        let (ox, oy, w, h) = (13, 9, 30, 21);
        let part = raster(&items, map, (ox, oy), w, h, BACKGROUND);
        let crop: Vec<u8> = (0..h)
            .flat_map(|y| {
                let start = (((oy as u32 + y) * 64 + ox as u32) * 4) as usize;
                whole.data()[start..start + w as usize * 4].to_vec()
            })
            .collect();
        // tiny-skia's anti-aliasing is not exactly translation-invariant (its curve subdivision
        // and edge stepping see absolute coordinates): a few edge pixels differ by a few levels.
        let pairs = part.data().chunks_exact(4).zip(crop.chunks_exact(4));
        let worst = pairs
            .clone()
            .flat_map(|(a, b)| a.iter().zip(b).map(|(&a, &b)| a.abs_diff(b)))
            .max();
        assert!(worst.unwrap_or(0) <= 16, "a pixel differs by {worst:?}");
        let differing = pairs.filter(|(a, b)| a != b).count();
        assert!(differing * 50 <= (w * h) as usize, "{differing} pixels differ");
    }

    #[test]
    fn to_pixels_rounds_outwards() {
        let map = ToPixels {
            origin: p(10.0, 20.0),
            scale: 1.5,
        };
        let rect = map.rect(r(10.5, 20.5, 1.0, 1.0));
        assert_eq!(rect, Rectangle::new((0, 0).into(), (3, 3).into()));
        assert_eq!(map.point(p(12.0, 22.0), (1, 1)), (2.0, 2.0));
    }

    #[test]
    fn degenerate_shapes_draw_without_panicking() {
        let items = [
            annotation(Shape::Pen(Vec::new())),
            annotation(Shape::Pen(vec![p(5.0, 5.0), p(5.0, 5.0)])),
            annotation(Shape::Arrow {
                from: p(5.0, 5.0),
                to: p(5.0, 5.0),
            }),
            annotation(Shape::Arrow {
                from: p(5.0, 5.0),
                to: p(7.0, 5.0),
            }),
            annotation(Shape::Rectangle(r(5.0, 5.0, 0.0, 0.0))),
            annotation(Shape::Ellipse(r(5.0, 5.0, 10.0, 0.0))),
            text(p(1.0, 1.0), "", 12.0),
        ];
        let map = ToPixels {
            origin: p(0.0, 0.0),
            scale: 1.0,
        };
        let pixmap = raster(&items, map, (0, 0), 16, 16, [0; 4]);
        // The dot and the flat ellipse drew something.
        assert!(pixmap.data().chunks_exact(4).any(|px| px[3] != 0));
    }
}
