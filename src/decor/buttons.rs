//! The titlebar button glyphs (minimize, maximize/restore, close), drawn once per size and
//! colour on the CPU with an analytic anti-aliased stroke rasteriser and cached as textures.
//!
//! Each glyph is a handful of line segments. Coverage of a pixel is derived from the distance
//! of the pixel centre to the nearest segment: `clamp(0.5 + half_width - distance, 0, 1)`,
//! which gives smooth edges without supersampling. A glyph is a few hundred pixels, so the
//! whole thing costs microseconds and only runs when the size or colour changes.

use super::image::{Image, Rgba};

/// The three titlebar buttons, left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Minimize,
    Maximize,
    Close,
}

impl Button {
    /// All buttons in display order.
    pub const ALL: [Button; 3] = [Button::Minimize, Button::Maximize, Button::Close];
}

/// A line segment in glyph-local coordinates (0..1 across the glyph box).
#[derive(Clone, Copy)]
struct Segment {
    a: (f32, f32),
    b: (f32, f32),
}

impl Segment {
    const fn new(a: (f32, f32), b: (f32, f32)) -> Segment {
        Segment { a, b }
    }

    /// Distance from `p` to the segment.
    fn distance(&self, p: (f32, f32)) -> f32 {
        let (ax, ay) = self.a;
        let (bx, by) = self.b;
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = dx * dx + dy * dy;
        let t = if len2 <= f32::EPSILON {
            0.0
        } else {
            (((p.0 - ax) * dx + (p.1 - ay) * dy) / len2).clamp(0.0, 1.0)
        };
        let (cx, cy) = (ax + t * dx, ay + t * dy);
        ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
    }
}

/// The segments of a glyph. `restore` selects the two-squares "restore" shape for the
/// maximize button of a maximized window.
fn segments(button: Button, restore: bool) -> Vec<Segment> {
    const LO: f32 = 0.0;
    const HI: f32 = 1.0;
    match button {
        Button::Minimize => vec![Segment::new((LO, 0.5), (HI, 0.5))],
        Button::Maximize if !restore => vec![
            Segment::new((LO, LO), (HI, LO)),
            Segment::new((HI, LO), (HI, HI)),
            Segment::new((HI, HI), (LO, HI)),
            Segment::new((LO, HI), (LO, LO)),
        ],
        Button::Maximize => {
            // Front square bottom-left, back square offset to the top-right.
            let (f0, f1) = (0.0, 0.7);
            let (b0, b1) = (0.3, 1.0);
            vec![
                Segment::new((f0, 1.0 - f1), (f1, 1.0 - f1)),
                Segment::new((f1, 1.0 - f1), (f1, 1.0)),
                Segment::new((f1, 1.0), (f0, 1.0)),
                Segment::new((f0, 1.0), (f0, 1.0 - f1)),
                Segment::new((b0, 1.0 - b1 + 0.0), (b0, 1.0 - f1 - 0.0)),
                Segment::new((b0, 0.0), (b1, 0.0)),
                Segment::new((b1, 0.0), (b1, b1 - b0)),
                Segment::new((b1, b1 - b0), (f1, b1 - b0)),
            ]
        }
        Button::Close => vec![Segment::new((LO, LO), (HI, HI)), Segment::new((HI, LO), (LO, HI))],
    }
}

/// Rasterises `button` into a `size` x `size` image: the strokes span a centred box of
/// `glyph` pixels with a stroke width of `stroke` pixels.
pub fn render_button(button: Button, restore: bool, size: u32, glyph: u32, stroke: f32, color: Rgba) -> Image {
    let mut image = Image::new(size, size);
    if size == 0 || glyph == 0 {
        return image;
    }
    let glyph = glyph.min(size) as f32;
    let origin = (size as f32 - glyph) / 2.0;
    let segments = segments(button, restore);
    let half = (stroke.max(0.75)) / 2.0;
    let src = color.premultiplied_bytes();
    // Pixels further than this from every segment are fully transparent.
    let reach = half + 1.0;
    for y in 0..size {
        let py = y as f32 + 0.5;
        if py < origin - reach || py > origin + glyph + reach {
            continue;
        }
        for x in 0..size {
            let px = x as f32 + 0.5;
            if px < origin - reach || px > origin + glyph + reach {
                continue;
            }
            let p = ((px - origin) / glyph, (py - origin) / glyph);
            let distance = segments
                .iter()
                .map(|segment| segment.distance(p) * glyph)
                .fold(f32::INFINITY, f32::min);
            let coverage = (0.5 + half - distance).clamp(0.0, 1.0);
            if coverage > 0.0 {
                image.blend(x, y, src, (coverage * 255.0 + 0.5) as u8);
            }
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(image: &Image, x: u32, y: u32) -> u8 {
        image.pixels[image.offset(x, y) + 3]
    }

    #[test]
    fn minimize_is_a_horizontal_line() {
        let image = render_button(Button::Minimize, false, 20, 10, 1.5, Rgba::rgb(255, 255, 255));
        assert_eq!((image.width, image.height), (20, 20));
        // Solid on the middle row inside the glyph box, empty well above it.
        // The line sits on the boundary between rows 9 and 10, so each gets partial coverage.
        assert!(alpha_at(&image, 10, 10) > 150 && alpha_at(&image, 10, 9) > 150);
        assert_eq!(alpha_at(&image, 10, 2), 0);
        assert_eq!(alpha_at(&image, 1, 10), 0);
    }

    #[test]
    fn close_is_a_cross_and_maximize_a_square() {
        let close = render_button(Button::Close, false, 20, 10, 1.5, Rgba::rgb(255, 255, 255));
        // The centre of the cross is covered, the centre of the square is not.
        assert!(alpha_at(&close, 10, 10) > 100 || alpha_at(&close, 9, 9) > 100);
        let square = render_button(Button::Maximize, false, 20, 10, 1.5, Rgba::rgb(255, 255, 255));
        assert_eq!(alpha_at(&square, 10, 10), 0);
        assert!(alpha_at(&square, 5, 10) > 100 || alpha_at(&square, 6, 10) > 100);
        let restore = render_button(Button::Maximize, true, 20, 10, 1.5, Rgba::rgb(255, 255, 255));
        assert_ne!(restore.pixels, square.pixels);
    }

    #[test]
    fn colour_is_premultiplied() {
        let image = render_button(Button::Minimize, false, 12, 8, 3.0, Rgba::rgba(255, 0, 0, 128));
        let max_alpha = (0..12 * 12).map(|i| image.pixels[i * 4 + 3]).max().unwrap();
        assert!(max_alpha <= 128 && max_alpha > 100);
        assert!(render_button(Button::Close, false, 0, 0, 1.0, Rgba::rgb(0, 0, 0)).is_empty());
    }
}
