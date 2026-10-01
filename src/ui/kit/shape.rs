//! Vector shapes and gradients (02 §6.1): arcs and rings, lines, discs, rounded outlines and
//! gradient fills, rasterised on the CPU with tiny-skia at the output's exact scale and cached as
//! textures like text.
//!
//! The GPU draws solid fills with rounded corners and nothing else: a gradient in the solid
//! shader would have to be expressed in the frame's physical space, because the damage tracker
//! splits a draw into its damaged rectangles, and the push-constant block has no room left for
//! that. The panel's shapes are few and small (a 136 px ring at 1.5 is 204² px, well under a
//! millisecond to rasterise), so the CPU draws them once and the painter keeps the texture for as
//! long as the shape does not change.
//!
//! # Cache keys
//!
//! A shape is keyed by every one of its numbers quantised to 1/64 of a logical pixel (or of a
//! degree, or of a gradient's length), its rectangle's logical size and the physical size it is
//! drawn at ([`ShapeKey`]). An animated shape (a dial easing to a new value, the doughnut's second
//! hand) therefore makes one texture per distinct quantised value and none for a change too small
//! to see, and the texture is rasterised from the quantised numbers, so one key is always the same
//! pixels.
//!
//! # Coordinates
//!
//! Everything is relative to the primitive's rectangle, in logical pixels. The texture covers the
//! rectangle 1:1 at the physical size an element of that logical size has, and shapes are drawn
//! scaled to it: a circle stays round (its radius follows the shorter side) and strokes are as
//! wide at every scale.
//!
//! # Pixels
//!
//! Anti-aliased, source-over in the sRGB-encoded values of the colours (as the compositor blends
//! on SDR targets, and as the screenshot annotations are drawn), premultiplied, in the memory
//! order B, G, R, A of [`Image`].

use resvg::tiny_skia::{
    self, FillRule, GradientStop, LineCap, LinearGradient, PathBuilder, Pixmap, SpreadMode, Stroke, Transform,
};
use smithay::utils::{Logical, Physical, Size};

use crate::decor::{Image, Rgba};

/// The most colour stops a [`Paint::Linear`] keeps; more are dropped.
pub const MAX_STOPS: usize = 4;

/// The largest texture a shape is drawn into (pixels). A shape larger than this (nothing the
/// panel draws comes close: a whole popup's gradient at 2 is 1.6 M) is left out.
pub const MAX_PIXELS: i64 = 4096 * 4096;

/// The fraction of a unit every number of a shape is quantised to in its cache key.
const QUANTUM: f32 = 64.0;

/// How the ends of an arc's stroke look.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Caps {
    /// A half disc past each end (the dials).
    Round,
    /// Cut square at each end.
    Butt,
}

/// A few colour stops of a gradient: offsets from 0 (the gradient's start) to 1 (its end), in
/// order, each with its colour. At most [`MAX_STOPS`], kept inline so a shape stays `Copy`-sized
/// and cheap to compare.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmallStops {
    len: u8,
    stops: [(f32, Rgba); MAX_STOPS],
}

impl SmallStops {
    /// The first [`MAX_STOPS`] of `stops`.
    pub fn new(stops: &[(f32, Rgba)]) -> SmallStops {
        let mut kept = [(0.0, Rgba::default()); MAX_STOPS];
        let len = stops.len().min(MAX_STOPS);
        kept[..len].copy_from_slice(&stops[..len]);
        SmallStops {
            len: len as u8,
            stops: kept,
        }
    }

    /// The stops.
    pub fn as_slice(&self) -> &[(f32, Rgba)] {
        &self.stops[..usize::from(self.len)]
    }
}

/// What a shape is painted with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Paint {
    /// One colour.
    Solid(Rgba),
    /// A linear gradient from `from` to `to` (rect-local logical pixels) through `stops`, padded
    /// with the end colours before and after.
    Linear {
        from: (f32, f32),
        to: (f32, f32),
        stops: SmallStops,
    },
}

/// A vector shape, drawn in its primitive's rectangle ([`super::Prim::Shape`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    /// An arc of the largest circle centred in the rectangle that holds the stroke, from `start`
    /// clockwise over `sweep` (degrees, 0 = 12 o'clock), stroked `width` wide with `caps`; a
    /// sweep of 360 (or more) is a ring.
    Arc {
        start: f32,
        sweep: f32,
        width: f32,
        caps: Caps,
        paint: Paint,
    },
    /// A line from `a` to `b` (rect-local logical pixels), stroked `width` wide with round caps.
    /// A rotated needle is the caller's trigonometry.
    Line {
        a: (f32, f32),
        b: (f32, f32),
        width: f32,
        paint: Paint,
    },
    /// The largest disc centred in the rectangle (a needle's hub, the calendar's today dot).
    Disc { paint: Paint },
    /// The outline of the rectangle rounded with `radii` (top-left, top-right, bottom-right,
    /// bottom-left), `width` wide and inside the rectangle: a card's edge without nested fills.
    Stroke { radii: [f32; 4], width: f32, paint: Paint },
    /// The rectangle rounded with `radii`, filled with `paint` (a gradient: a fill of one colour
    /// is a [`super::Prim::Fill`], which the GPU draws).
    Gradient { radii: [f32; 4], paint: Paint },
}

/// A number quantised to 1/[`QUANTUM`] (NaN is 0, and the far ends saturate).
fn q(value: f32) -> i32 {
    (value * QUANTUM).round() as i32
}

/// The number a quantised one stands for.
fn dq(value: i32) -> f32 {
    value as f32 / QUANTUM
}

/// A point quantised.
fn qp((x, y): (f32, f32)) -> (i32, i32) {
    (q(x), q(y))
}

/// [`Paint`] quantised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum QPaint {
    Solid(Rgba),
    Linear {
        from: (i32, i32),
        to: (i32, i32),
        len: u8,
        stops: [(i32, Rgba); MAX_STOPS],
    },
}

impl QPaint {
    fn new(paint: &Paint) -> QPaint {
        match paint {
            Paint::Solid(colour) => QPaint::Solid(*colour),
            Paint::Linear { from, to, stops } => {
                let mut quantised = [(0, Rgba::default()); MAX_STOPS];
                for (slot, (offset, colour)) in quantised.iter_mut().zip(stops.as_slice()) {
                    *slot = (q(offset.clamp(0.0, 1.0)), *colour);
                }
                QPaint::Linear {
                    from: qp(*from),
                    to: qp(*to),
                    len: stops.len,
                    stops: quantised,
                }
            }
        }
    }
}

/// [`Shape`] quantised: angles normalised (a start in 0..360, a sweep in 0..=360), widths and
/// radii never negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum QShape {
    Arc {
        start: i32,
        sweep: i32,
        width: i32,
        caps: Caps,
        paint: QPaint,
    },
    Line {
        a: (i32, i32),
        b: (i32, i32),
        width: i32,
        paint: QPaint,
    },
    Disc {
        paint: QPaint,
    },
    Stroke {
        radii: [i32; 4],
        width: i32,
        paint: QPaint,
    },
    Gradient {
        radii: [i32; 4],
        paint: QPaint,
    },
}

/// What a shape's texture depends on: the shape with every number quantised to 1/64, its
/// rectangle's logical size and the physical size of its texture (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShapeKey {
    shape: QShape,
    logical: (i32, i32),
    physical: (i32, i32),
}

impl ShapeKey {
    /// The key of `shape` in a rectangle of `logical` size drawn at `physical` pixels.
    pub fn new(shape: &Shape, logical: Size<i32, Logical>, physical: Size<i32, Physical>) -> ShapeKey {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let length = |v: f32| q(finite(v).max(0.0));
        let radii = |radii: &[f32; 4]| radii.map(length);
        let shape = match shape {
            Shape::Arc {
                start,
                sweep,
                width,
                caps,
                paint,
            } => QShape::Arc {
                start: q(finite(*start).rem_euclid(360.0)).rem_euclid(q(360.0)),
                sweep: q(finite(*sweep).clamp(0.0, 360.0)),
                width: length(*width),
                caps: *caps,
                paint: QPaint::new(paint),
            },
            Shape::Line { a, b, width, paint } => QShape::Line {
                a: qp(*a),
                b: qp(*b),
                width: length(*width),
                paint: QPaint::new(paint),
            },
            Shape::Disc { paint } => QShape::Disc {
                paint: QPaint::new(paint),
            },
            Shape::Stroke { radii: r, width, paint } => QShape::Stroke {
                radii: radii(r),
                width: length(*width),
                paint: QPaint::new(paint),
            },
            Shape::Gradient { radii: r, paint } => QShape::Gradient {
                radii: radii(r),
                paint: QPaint::new(paint),
            },
        };
        ShapeKey {
            shape,
            logical: (logical.w, logical.h),
            physical: (physical.w, physical.h),
        }
    }

    /// The texture's size in pixels.
    pub fn size(&self) -> Size<i32, Physical> {
        self.physical.into()
    }

    /// The shape drawn into a texture of [`ShapeKey::size`], from the quantised numbers. A shape
    /// that draws nothing (a sweep of 0, a stroke of no width) is a transparent texture all the
    /// same, so its element stays in the list while it animates (02 §11.4). `None` for a size of
    /// no pixels or of more than [`MAX_PIXELS`].
    pub fn rasterise(&self) -> Option<Image> {
        let (w, h) = self.physical;
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > MAX_PIXELS {
            return None;
        }
        let mut pixmap = Pixmap::new(w as u32, h as u32)?;
        // Logical to physical, per axis (the texture covers the rectangle exactly), and one
        // factor for lengths.
        let (lw, lh) = (self.logical.0.max(1) as f32, self.logical.1.max(1) as f32);
        let (sx, sy) = (w as f32 / lw, h as f32 / lh);
        let s = (sx + sy) / 2.0;
        let map = |(x, y): (i32, i32)| (dq(x) * sx, dq(y) * sy);
        let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
        let identity = Transform::identity();
        match self.shape {
            QShape::Arc {
                start,
                sweep,
                width,
                caps,
                paint,
            } => {
                let width = dq(width) * s;
                let radius = (w.min(h) as f32 - width) / 2.0;
                if width > 0.0 && radius > 0.0 && sweep > 0 {
                    let path = if sweep >= q(360.0) {
                        PathBuilder::from_circle(cx, cy, radius)
                    } else {
                        arc_path(cx, cy, radius, dq(start), dq(sweep))
                    };
                    let cap = match caps {
                        Caps::Round => LineCap::Round,
                        Caps::Butt => LineCap::Butt,
                    };
                    if let (Some(path), Some(paint)) = (path, sk_paint(&paint, map)) {
                        let stroke = Stroke {
                            width,
                            line_cap: cap,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, identity, None);
                    }
                }
            }
            QShape::Line { a, b, width, paint } => {
                let width = dq(width) * s;
                let (a, b) = (map(a), map(b));
                let mut path = PathBuilder::new();
                path.move_to(a.0, a.1);
                path.line_to(b.0, b.1);
                if width > 0.0 {
                    if let (Some(path), Some(paint)) = (path.finish(), sk_paint(&paint, map)) {
                        let stroke = Stroke {
                            width,
                            line_cap: LineCap::Round,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, identity, None);
                    }
                }
            }
            QShape::Disc { paint } => {
                let path = PathBuilder::from_circle(cx, cy, w.min(h) as f32 / 2.0);
                if let (Some(path), Some(paint)) = (path, sk_paint(&paint, map)) {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, identity, None);
                }
            }
            QShape::Stroke { radii, width, paint } => {
                let width = dq(width) * s;
                // The stroke's middle, half its width inside the rectangle, rounded concentrically.
                let half = width / 2.0;
                let radii = radii.map(|r| (dq(r) * s - half).max(0.0));
                let path = rounded_rect(half, half, w as f32 - width, h as f32 - width, radii);
                if width > 0.0 {
                    if let (Some(path), Some(paint)) = (path, sk_paint(&paint, map)) {
                        let stroke = Stroke {
                            width,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, identity, None);
                    }
                }
            }
            QShape::Gradient { radii, paint } => {
                let radii = radii.map(|r| dq(r) * s);
                let path = rounded_rect(0.0, 0.0, w as f32, h as f32, radii);
                if let (Some(path), Some(paint)) = (path, sk_paint(&paint, map)) {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, identity, None);
                }
            }
        }
        // tiny-skia's premultiplied RGBA to the B, G, R, A order of `Image`.
        let mut pixels = pixmap.take();
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Some(Image {
            width: w as u32,
            height: h as u32,
            pixels,
        })
    }
}

/// `paint` as tiny-skia's, its gradient's ends mapped to pixels by `map`. `None` for a gradient
/// without stops or with both ends in one place.
fn sk_paint(paint: &QPaint, map: impl Fn((i32, i32)) -> (f32, f32)) -> Option<tiny_skia::Paint<'static>> {
    let colour = |c: Rgba| tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a);
    let shader = match paint {
        QPaint::Solid(c) => tiny_skia::Shader::SolidColor(colour(*c)),
        QPaint::Linear { from, to, len, stops } => {
            let (from, to) = (map(*from), map(*to));
            let stops = stops[..usize::from(*len)]
                .iter()
                .map(|(offset, c)| GradientStop::new(dq(*offset), colour(*c)))
                .collect();
            LinearGradient::new(
                tiny_skia::Point::from_xy(from.0, from.1),
                tiny_skia::Point::from_xy(to.0, to.1),
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            )?
        }
    };
    Some(tiny_skia::Paint {
        shader,
        anti_alias: true,
        ..tiny_skia::Paint::default()
    })
}

/// The point at `degrees` clockwise from 12 o'clock on the circle of `radius` around (`cx`, `cy`)
/// (y grows downwards).
fn on_circle(cx: f32, cy: f32, radius: f32, degrees: f32) -> (f32, f32) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    (cx + radius * sin, cy - radius * cos)
}

/// An arc from `start` clockwise over `sweep` degrees (less than 360), as cubic Béziers of at
/// most 90° each (the error of a quarter is 0.03 % of the radius).
fn arc_path(cx: f32, cy: f32, radius: f32, start: f32, sweep: f32) -> Option<tiny_skia::Path> {
    let pieces = (sweep / 90.0).ceil().max(1.0) as usize;
    let step = sweep / pieces as f32;
    // The control points' distance along the tangents, for a piece of `step` degrees.
    let k = 4.0 / 3.0 * (step.to_radians() / 4.0).tan() * radius;
    let mut path = PathBuilder::new();
    let (x, y) = on_circle(cx, cy, radius, start);
    path.move_to(x, y);
    for i in 0..pieces {
        let a = start + step * i as f32;
        let b = a + step;
        let (ax, ay) = on_circle(cx, cy, radius, a);
        let (bx, by) = on_circle(cx, cy, radius, b);
        // Clockwise tangents: the direction of growing angle at a and b.
        let (ta_sin, ta_cos) = a.to_radians().sin_cos();
        let (tb_sin, tb_cos) = b.to_radians().sin_cos();
        path.cubic_to(
            ax + k * ta_cos,
            ay + k * ta_sin,
            bx - k * tb_cos,
            by - k * tb_sin,
            bx,
            by,
        );
    }
    path.finish()
}

/// The rectangle at (`x`, `y`) of `w` × `h` with its corners rounded by `radii` (top-left,
/// top-right, bottom-right, bottom-left), each at most half the shorter side.
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, radii: [f32; 4]) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let most = w.min(h) / 2.0;
    let [tl, tr, br, bl] = radii.map(|r| r.clamp(0.0, most));
    // A quarter circle's control points are this fraction of its radius along the tangents.
    const K: f32 = 0.552_284_8;
    let (x1, y1) = (x + w, y + h);
    let mut path = PathBuilder::new();
    path.move_to(x + tl, y);
    path.line_to(x1 - tr, y);
    if tr > 0.0 {
        path.cubic_to(x1 - tr + tr * K, y, x1, y + tr - tr * K, x1, y + tr);
    }
    path.line_to(x1, y1 - br);
    if br > 0.0 {
        path.cubic_to(x1, y1 - br + br * K, x1 - br + br * K, y1, x1 - br, y1);
    }
    path.line_to(x + bl, y1);
    if bl > 0.0 {
        path.cubic_to(x + bl - bl * K, y1, x, y1 - bl + bl * K, x, y1 - bl);
    }
    path.line_to(x, y + tl);
    if tl > 0.0 {
        path.cubic_to(x, y + tl - tl * K, x + tl - tl * K, y, x + tl, y);
    }
    path.close();
    path.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Rgba = Rgba::rgb(255, 0, 0);
    const BLUE: Rgba = Rgba::rgb(0, 0, 255);

    fn key(shape: &Shape, logical: (i32, i32), physical: (i32, i32)) -> ShapeKey {
        ShapeKey::new(shape, logical.into(), physical.into())
    }

    fn arc(start: f32, sweep: f32, width: f32, caps: Caps) -> Shape {
        Shape::Arc {
            start,
            sweep,
            width,
            caps,
            paint: Paint::Solid(RED),
        }
    }

    /// The pixel (B, G, R, A) at (`x`, `y`).
    fn at(image: &Image, x: u32, y: u32) -> [u8; 4] {
        let i = image.offset(x, y);
        image.pixels[i..i + 4].try_into().unwrap()
    }

    /// 02 §18 KIT.4's acceptance: numbers closer than half a 1/64 share a key (and a texture),
    /// a 1/64 apart do not, and the physical size is part of it.
    #[test]
    fn cache_keys_quantise_to_a_sixty_fourth() {
        let base = key(&arc(240.0, 150.0, 8.0, Caps::Round), (136, 136), (204, 204));
        // An easing step too small to see: the same key.
        for nudge in [0.001, 0.005, -0.007, 1.0 / 200.0] {
            assert_eq!(
                key(&arc(240.0, 150.0 + nudge, 8.0, Caps::Round), (136, 136), (204, 204)),
                base
            );
            assert_eq!(
                key(&arc(240.0 + nudge, 150.0, 8.0, Caps::Round), (136, 136), (204, 204)),
                base
            );
            assert_eq!(
                key(&arc(240.0, 150.0, 8.0 + nudge, Caps::Round), (136, 136), (204, 204)),
                base
            );
        }
        // A sixty-fourth is a new texture, and so is anything else it is drawn from.
        let step = 1.0 / 64.0;
        assert_ne!(
            key(&arc(240.0, 150.0 + step, 8.0, Caps::Round), (136, 136), (204, 204)),
            base
        );
        assert_ne!(
            key(&arc(240.0 + step, 150.0, 8.0, Caps::Round), (136, 136), (204, 204)),
            base
        );
        assert_ne!(key(&arc(240.0, 150.0, 8.0, Caps::Butt), (136, 136), (204, 204)), base);
        assert_ne!(key(&arc(240.0, 150.0, 8.0, Caps::Round), (136, 136), (272, 272)), base);
        assert_ne!(key(&arc(240.0, 150.0, 8.0, Caps::Round), (137, 136), (204, 204)), base);

        // Angles are normalised: a start of -120 is 240, and a sweep past a full turn is a ring.
        assert_eq!(key(&arc(-120.0, 150.0, 8.0, Caps::Round), (136, 136), (204, 204)), base);
        assert_eq!(
            key(&arc(0.0, 360.0, 8.0, Caps::Round), (10, 10), (10, 10)),
            key(&arc(0.0, 400.0, 8.0, Caps::Round), (10, 10), (10, 10))
        );
        assert_eq!(
            key(&arc(360.0 - 0.001, 90.0, 8.0, Caps::Round), (10, 10), (10, 10)),
            key(&arc(0.0, 90.0, 8.0, Caps::Round), (10, 10), (10, 10)),
            "just under a full turn rounds to 0, not 360"
        );
        // Nothing that is not a number or is negative makes a key of its own.
        assert_eq!(
            key(&arc(f32::NAN, -5.0, f32::INFINITY, Caps::Butt), (10, 10), (10, 10)),
            key(&arc(0.0, 0.0, 0.0, Caps::Butt), (10, 10), (10, 10))
        );

        // A line's ends, a gradient's ends and stops, and radii quantise the same way.
        let line = |x: f32| Shape::Line {
            a: (x, 0.0),
            b: (20.0, 20.0),
            width: 2.0,
            paint: Paint::Solid(RED),
        };
        assert_eq!(
            key(&line(3.0), (20, 20), (30, 30)),
            key(&line(3.004), (20, 20), (30, 30))
        );
        assert_ne!(
            key(&line(3.0), (20, 20), (30, 30)),
            key(&line(3.0 + step), (20, 20), (30, 30))
        );
        let gradient = |to: f32, middle: f32| Shape::Gradient {
            radii: [8.0; 4],
            paint: Paint::Linear {
                from: (0.0, 0.0),
                to: (to, 0.0),
                stops: SmallStops::new(&[(0.0, RED), (middle, BLUE), (1.0, BLUE)]),
            },
        };
        let g = key(&gradient(100.0, 0.5), (100, 20), (150, 30));
        assert_eq!(g, key(&gradient(100.001, 0.501), (100, 20), (150, 30)));
        assert_ne!(g, key(&gradient(100.0 + step, 0.5), (100, 20), (150, 30)));
        assert_ne!(g, key(&gradient(100.0, 0.5 + step), (100, 20), (150, 30)));
    }

    #[test]
    fn stops_keep_the_first_four() {
        let colours = [RED, BLUE, RED, BLUE, RED, BLUE];
        let stops: Vec<(f32, Rgba)> = colours.iter().enumerate().map(|(i, c)| (i as f32 / 5.0, *c)).collect();
        let small = SmallStops::new(&stops);
        assert_eq!(small.as_slice(), &stops[..MAX_STOPS]);
        assert_eq!(SmallStops::new(&[]).as_slice(), &[]);
        assert_eq!(SmallStops::new(&stops[..2]).as_slice(), &stops[..2]);
    }

    #[test]
    fn a_ring_is_hollow_and_pixels_are_premultiplied_bgra() {
        // A 40 px ring, 8 px wide, at scale 1.5: 60 px, 12 px wide.
        let image = key(&arc(0.0, 360.0, 8.0, Caps::Butt), (40, 40), (60, 60))
            .rasterise()
            .unwrap();
        assert_eq!((image.width, image.height), (60, 60));
        assert_eq!(at(&image, 30, 30), [0; 4], "the middle is empty");
        // On the stroke's middle line, 6 px in from each side, at each quarter.
        for (x, y) in [(30, 6), (53, 30), (30, 53), (6, 30)] {
            assert_eq!(at(&image, x, y), [0, 0, 255, 255], "({x}, {y})");
        }
        assert_eq!(at(&image, 1, 1), [0; 4], "outside the ring");
        // Half-transparent: premultiplied.
        let half = Shape::Disc {
            paint: Paint::Solid(Rgba::rgba(200, 100, 0, 128)),
        };
        let image = key(&half, (10, 10), (10, 10)).rasterise().unwrap();
        let [b, g, r, a] = at(&image, 5, 5);
        assert_eq!(a, 128);
        assert!(
            r.abs_diff(100) <= 1 && g.abs_diff(50) <= 1 && b == 0,
            "{:?}",
            [b, g, r, a]
        );
    }

    #[test]
    fn arcs_run_clockwise_from_twelve_with_their_caps() {
        // A quarter from 12 to 3 o'clock on a 100 px circle, 10 px wide at scale 1.
        let quarter = |caps| {
            key(&arc(0.0, 90.0, 10.0, caps), (100, 100), (100, 100))
                .rasterise()
                .unwrap()
        };
        let butt = quarter(Caps::Butt);
        let on = |image: &Image, degrees: f32| {
            let (x, y) = on_circle(50.0, 50.0, 45.0, degrees);
            at(image, x as u32, y as u32)[3]
        };
        assert_eq!(on(&butt, 45.0), 255, "top right");
        assert_eq!(on(&butt, 135.0), 0, "bottom right");
        assert_eq!(on(&butt, 315.0), 0, "top left");
        // Past the end by 3 px along the circle: only a round cap reaches there.
        let past = 3.0_f32.to_degrees() / 45.0;
        let round = quarter(Caps::Round);
        assert_eq!(on(&butt, 90.0 + past), 0);
        assert_eq!(on(&round, 90.0 + past), 255);
        assert_eq!(on(&round, -past), 255);

        // A dial: 240° open at the bottom.
        let dial = key(&arc(240.0, 240.0, 10.0, Caps::Butt), (100, 100), (100, 100))
            .rasterise()
            .unwrap();
        assert_eq!(on(&dial, 0.0), 255);
        assert_eq!(on(&dial, 250.0), 255);
        assert_eq!(on(&dial, 180.0), 0, "open at the bottom");

        // No sweep, or no width: transparent, but a texture all the same.
        for shape in [arc(0.0, 0.0, 10.0, Caps::Round), arc(0.0, 90.0, 0.0, Caps::Round)] {
            let image = key(&shape, (100, 100), (150, 150)).rasterise().unwrap();
            assert_eq!((image.width, image.height), (150, 150));
            assert!(image.pixels.iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn lines_discs_outlines_and_gradients() {
        // A needle from the middle to the top right, 4 px wide, at scale 2.
        let needle = Shape::Line {
            a: (20.0, 20.0),
            b: (35.0, 5.0),
            width: 4.0,
            paint: Paint::Solid(RED),
        };
        let image = key(&needle, (40, 40), (80, 80)).rasterise().unwrap();
        assert_eq!(at(&image, 55, 25)[3], 255, "on the line");
        assert_eq!(at(&image, 60, 60)[3], 0, "off it");

        // A disc fills the circle in the shorter side.
        let disc = Shape::Disc {
            paint: Paint::Solid(BLUE),
        };
        let image = key(&disc, (30, 20), (30, 20)).rasterise().unwrap();
        assert_eq!(at(&image, 15, 10), [255, 0, 0, 255]);
        assert_eq!(at(&image, 2, 10)[3], 0, "outside the circle");

        // An outline: the edge, inside the rectangle; the middle stays empty.
        let outline = Shape::Stroke {
            radii: [6.0; 4],
            width: 2.0,
            paint: Paint::Solid(RED),
        };
        let image = key(&outline, (60, 40), (60, 40)).rasterise().unwrap();
        assert_eq!(at(&image, 30, 0)[3], 255);
        assert_eq!(at(&image, 30, 1)[3], 255);
        assert_eq!(at(&image, 59, 20)[3], 255);
        assert_eq!(at(&image, 30, 2)[3], 0);
        assert_eq!(at(&image, 30, 20)[3], 0);
        assert!(at(&image, 0, 0)[3] < 64, "the corner is rounded");

        // A gradient from red at x 10 to blue at x 90, padded, rounded.
        let gradient = Shape::Gradient {
            radii: [10.0; 4],
            paint: Paint::Linear {
                from: (10.0, 0.0),
                to: (90.0, 0.0),
                stops: SmallStops::new(&[(0.0, RED), (1.0, BLUE)]),
            },
        };
        let image = key(&gradient, (100, 40), (150, 60)).rasterise().unwrap();
        assert_eq!(at(&image, 12, 30), [0, 0, 255, 255], "red before its start");
        assert_eq!(at(&image, 140, 30), [255, 0, 0, 255], "blue after its end");
        let [b, _, r, a] = at(&image, 75, 30);
        assert!(
            a == 255 && r.abs_diff(128) <= 3 && b.abs_diff(128) <= 3,
            "halfway: {r} {b}"
        );
        assert_eq!(at(&image, 0, 0)[3], 0, "the corner is rounded");
        // A gradient with both ends in one place draws its last colour; one without stops nothing.
        let flat = Shape::Gradient {
            radii: [0.0; 4],
            paint: Paint::Linear {
                from: (5.0, 5.0),
                to: (5.0, 5.0),
                stops: SmallStops::new(&[(0.0, RED), (1.0, BLUE)]),
            },
        };
        assert_eq!(
            at(&key(&flat, (10, 10), (10, 10)).rasterise().unwrap(), 5, 5),
            [255, 0, 0, 255]
        );
        let empty = Shape::Gradient {
            radii: [0.0; 4],
            paint: Paint::Linear {
                from: (0.0, 0.0),
                to: (10.0, 0.0),
                stops: SmallStops::new(&[]),
            },
        };
        assert!(key(&empty, (10, 10), (10, 10))
            .rasterise()
            .unwrap()
            .pixels
            .iter()
            .all(|&b| b == 0));
    }

    #[test]
    fn sizes_without_pixels_or_too_many_draw_nothing() {
        let disc = Shape::Disc {
            paint: Paint::Solid(RED),
        };
        assert!(key(&disc, (0, 10), (0, 15)).rasterise().is_none());
        assert!(key(&disc, (10, 10), (10, 0)).rasterise().is_none());
        assert!(key(&disc, (5000, 5000), (10_000, 10_000)).rasterise().is_none());
        assert_eq!(key(&disc, (10, 10), (15, 15)).size(), Size::from((15, 15)));
    }
}
