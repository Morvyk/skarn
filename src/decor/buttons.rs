//! The line glyphs Skarn draws itself: the titlebar buttons (minimize, maximize/restore,
//! close) and the symbols of the compositor's own dialogs (check mark, monitor, window,
//! warning), drawn once per size and colour on the CPU with an analytic anti-aliased stroke
//! rasteriser and cached as textures.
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

/// Every glyph [`render_glyph`] draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Glyph {
    /// A horizontal line (the minimize button).
    Minimize,
    /// A square (the maximize button).
    Maximize,
    /// Two overlapping squares (the maximize button of a maximized window).
    Restore,
    /// A diagonal cross (the close button).
    Close,
    /// A check mark (a selected item).
    // This and the glyphs below are for the compositor's dialogs, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    Check,
    /// A monitor on its stand (a screen without a picture yet).
    #[cfg_attr(not(test), allow(dead_code))]
    Monitor,
    /// A window with its titlebar (a window without a picture yet).
    #[cfg_attr(not(test), allow(dead_code))]
    Window,
    /// A triangle with an exclamation mark (a conflict).
    #[cfg_attr(not(test), allow(dead_code))]
    Warning,
}

impl Glyph {
    /// The glyph of titlebar button `button`; `restore` for the maximize button of a
    /// maximized window.
    pub fn button(button: Button, restore: bool) -> Glyph {
        match button {
            Button::Minimize => Glyph::Minimize,
            Button::Maximize if restore => Glyph::Restore,
            Button::Maximize => Glyph::Maximize,
            Button::Close => Glyph::Close,
        }
    }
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

    /// A round dot as wide as the stroke, at `p`.
    const fn dot(p: (f32, f32)) -> Segment {
        Segment { a: p, b: p }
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

/// The four sides of the rectangle from (`x0`, `y0`) to (`x1`, `y1`).
fn rectangle(x0: f32, y0: f32, x1: f32, y1: f32) -> [Segment; 4] {
    [
        Segment::new((x0, y0), (x1, y0)),
        Segment::new((x1, y0), (x1, y1)),
        Segment::new((x1, y1), (x0, y1)),
        Segment::new((x0, y1), (x0, y0)),
    ]
}

/// The segments of a glyph. Each spans the whole box at least one way and is centred the
/// other way, so glyphs drawn into boxes of one size look the same size.
fn segments(glyph: Glyph) -> Vec<Segment> {
    const LO: f32 = 0.0;
    const HI: f32 = 1.0;
    match glyph {
        Glyph::Minimize => vec![Segment::new((LO, 0.5), (HI, 0.5))],
        Glyph::Maximize => rectangle(LO, LO, HI, HI).to_vec(),
        Glyph::Restore => {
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
        Glyph::Close => vec![Segment::new((LO, LO), (HI, HI)), Segment::new((HI, LO), (LO, HI))],
        Glyph::Check => vec![Segment::new((LO, 0.52), (0.36, 0.88)), Segment::new((0.36, 0.88), (HI, 0.16))],
        Glyph::Monitor => {
            // The screen, then the neck and the foot of the stand below it.
            let mut segments = rectangle(LO, 0.06, HI, 0.7).to_vec();
            segments.push(Segment::new((0.5, 0.7), (0.5, 0.94)));
            segments.push(Segment::new((0.25, 0.94), (0.75, 0.94)));
            segments
        }
        Glyph::Window => {
            // The outline, and the edge of the titlebar across its top.
            let mut segments = rectangle(LO, 0.1, HI, 0.9).to_vec();
            segments.push(Segment::new((LO, 0.32), (HI, 0.32)));
            segments
        }
        Glyph::Warning => vec![
            Segment::new((0.5, 0.03), (HI, 0.95)),
            Segment::new((HI, 0.95), (LO, 0.95)),
            Segment::new((LO, 0.95), (0.5, 0.03)),
            // The exclamation mark: a stem, then a dot with a gap above it that stays open
            // down to small sizes.
            Segment::new((0.5, 0.34), (0.5, 0.56)),
            Segment::dot((0.5, 0.77)),
        ],
    }
}

/// Rasterises `glyph` into a `size` x `size` image: the strokes span a centred box of
/// `glyph_px` pixels with a stroke width of `stroke` pixels.
pub fn render_glyph(glyph: Glyph, size: u32, glyph_px: u32, stroke: f32, color: Rgba) -> Image {
    let mut image = Image::new(size, size);
    if size == 0 || glyph_px == 0 {
        return image;
    }
    let glyph_box = glyph_px.min(size) as f32;
    let origin = (size as f32 - glyph_box) / 2.0;
    let segments = segments(glyph);
    let half = (stroke.max(0.75)) / 2.0;
    let src = color.premultiplied_bytes();
    // Pixels further than this from every segment are fully transparent.
    let reach = half + 1.0;
    for y in 0..size {
        let py = y as f32 + 0.5;
        if py < origin - reach || py > origin + glyph_box + reach {
            continue;
        }
        for x in 0..size {
            let px = x as f32 + 0.5;
            if px < origin - reach || px > origin + glyph_box + reach {
                continue;
            }
            let p = ((px - origin) / glyph_box, (py - origin) / glyph_box);
            let distance = segments
                .iter()
                .map(|segment| segment.distance(p) * glyph_box)
                .fold(f32::INFINITY, f32::min);
            let coverage = (0.5 + half - distance).clamp(0.0, 1.0);
            if coverage > 0.0 {
                image.blend(x, y, src, (coverage * 255.0 + 0.5) as u8);
            }
        }
    }
    image
}

/// [`render_glyph`] for titlebar button `button` (see [`Glyph::button`]).
pub fn render_button(button: Button, restore: bool, size: u32, glyph: u32, stroke: f32, color: Rgba) -> Image {
    render_glyph(Glyph::button(button, restore), size, glyph, stroke, color)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(image: &Image, x: u32, y: u32) -> u8 {
        image.pixels[image.offset(x, y) + 3]
    }

    const ALL_GLYPHS: [Glyph; 8] = [
        Glyph::Minimize,
        Glyph::Maximize,
        Glyph::Restore,
        Glyph::Close,
        Glyph::Check,
        Glyph::Monitor,
        Glyph::Window,
        Glyph::Warning,
    ];

    /// `glyph` in white, 20 px in a 24 px image (the box starts at pixel 2), 1.8 px strokes.
    fn white(glyph: Glyph) -> Image {
        render_glyph(glyph, 24, 20, 1.8, Rgba::rgb(255, 255, 255))
    }

    #[test]
    fn only_a_maximized_windows_maximize_button_shows_restore() {
        let glyphs: Vec<Glyph> = Button::ALL
            .iter()
            .flat_map(|button| [false, true].map(|restore| Glyph::button(*button, restore)))
            .collect();
        assert_eq!(
            glyphs,
            [Glyph::Minimize, Glyph::Minimize, Glyph::Maximize, Glyph::Restore, Glyph::Close, Glyph::Close]
        );
    }

    #[test]
    fn every_glyph_is_its_own_shape_inside_its_box() {
        let images: Vec<Image> = ALL_GLYPHS.iter().map(|glyph| white(*glyph)).collect();
        for (i, image) in images.iter().enumerate() {
            assert!(image.pixels.chunks_exact(4).any(|px| px[3] > 200), "{:?} draws something", ALL_GLYPHS[i]);
            // Nothing lands further out than half a stroke (and the anti-aliased pixel) from the box.
            for (x, y) in [(0, 0), (23, 0), (0, 23), (23, 23), (12, 0), (0, 12)] {
                assert_eq!(alpha_at(image, x, y), 0, "{:?} at {x},{y}", ALL_GLYPHS[i]);
            }
            for (j, other) in images.iter().enumerate().skip(i + 1) {
                assert_ne!(image.pixels, other.pixels, "{:?} and {:?}", ALL_GLYPHS[i], ALL_GLYPHS[j]);
            }
        }
        assert!(render_glyph(Glyph::Warning, 0, 0, 1.0, Rgba::rgb(0, 0, 0)).is_empty());
        assert!(render_glyph(Glyph::Check, 16, 0, 1.0, Rgba::rgb(0, 0, 0)).pixels.iter().all(|b| *b == 0));
    }

    #[test]
    fn check_mark_bends_at_the_bottom() {
        let check = white(Glyph::Check);
        // The short leg's start, the elbow near the bottom and the long leg's end at the top right.
        assert!(alpha_at(&check, 2, 12) > 100);
        assert!(alpha_at(&check, 9, 19) > 200);
        assert!(alpha_at(&check, 21, 5) > 100);
        // Open above the elbow and in the top-left corner.
        assert_eq!(alpha_at(&check, 9, 8), 0);
        assert_eq!(alpha_at(&check, 4, 4), 0);
    }

    #[test]
    fn monitor_is_a_screen_on_a_stand() {
        let monitor = white(Glyph::Monitor);
        // The top and the side of the screen, and nothing inside it.
        assert!(alpha_at(&monitor, 12, 3) > 200);
        assert!(alpha_at(&monitor, 2, 9) > 200);
        assert_eq!(alpha_at(&monitor, 12, 9), 0);
        // The neck below the middle of the screen, the foot below that, both narrower.
        assert!(alpha_at(&monitor, 11, 18) > 200 || alpha_at(&monitor, 12, 18) > 200);
        assert_eq!(alpha_at(&monitor, 5, 18), 0);
        assert!(alpha_at(&monitor, 8, 20) > 200);
        assert_eq!(alpha_at(&monitor, 3, 20), 0);
    }

    #[test]
    fn window_has_a_titlebar_and_warning_an_exclamation_mark() {
        let window = white(Glyph::Window);
        // The titlebar's edge runs across the outline, which a plain square does not have.
        assert!(alpha_at(&window, 12, 8) > 200);
        assert_eq!(alpha_at(&white(Glyph::Maximize), 12, 8), 0);
        assert_eq!(alpha_at(&window, 12, 14), 0);

        let warning = white(Glyph::Warning);
        // The apex and the base of the triangle.
        assert!(alpha_at(&warning, 11, 2) > 100 || alpha_at(&warning, 12, 2) > 100);
        assert!(alpha_at(&warning, 12, 20) > 200);
        // The stem, the gap under it and the dot.
        assert!(alpha_at(&warning, 11, 11) > 200 || alpha_at(&warning, 12, 11) > 200);
        assert_eq!(alpha_at(&warning, 11, 15), 0);
        assert_eq!(alpha_at(&warning, 12, 15), 0);
        assert!(alpha_at(&warning, 11, 17) > 100 || alpha_at(&warning, 12, 17) > 100);
        // Inside the triangle beside the mark.
        assert_eq!(alpha_at(&warning, 8, 16), 0);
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
