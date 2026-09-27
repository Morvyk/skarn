//! Titlebar text rasterisation on the CPU.
//!
//! Window titles change rarely (a few times a second at most while a document title updates,
//! usually never), so they are shaped and rasterised here with cosmic-text/swash into a
//! premultiplied [`Image`] and the compositor caches that image as a GPU texture; per-frame
//! work stays on the GPU. Everything in this module is therefore optimised for "cheap when
//! repeated, tolerable when cold":
//!
//! * [`TextRenderer::new`] loads the system font database once (via fontconfig; this is the
//!   slow part, ~100 ms and more, so the caller runs it on a thread).
//! * The swash glyph cache lives in the renderer, so repeated titles only pay for shaping and
//!   blending, not for rasterising glyphs again.
//! * One [`Buffer`] is reused for every layout, so the per-call allocations are the output
//!   image and (for long titles) the prefix strings tried while searching for the ellipsis
//!   point.
//!
//! Titles are one line: control characters are replaced with spaces before shaping. Text wider
//! than the available width is shortened with U+2026 "…" by a binary search over the character
//! prefixes, so only about `log2(len)` layouts happen instead of one per character.
//!
//! The screenshot tool's text boxes are the one multi-line use ([`TextRenderer::render_block`]):
//! '\n' breaks lines, nothing wraps, and the caret stops come from the laid-out glyphs.

use std::time::Instant;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, Weight, Wrap,
};

use super::image::{Image, Rgba};

/// The ellipsis used to shorten titles that do not fit.
const ELLIPSIS: &str = "\u{2026}";

/// Line height relative to the font size; rounded up to whole pixels in [`TextRenderer::line_height`].
const LINE_HEIGHT_SCALE: f32 = 1.25;

/// What font to render with.
#[derive(Clone, Debug, PartialEq)]
pub struct FontSpec {
    /// Font family name; `None` picks the fontconfig sans-serif default. The generic names
    /// `sans-serif`, `serif` and `monospace` pick fontconfig's defaults for them (the panel's
    /// `font = ""` is `monospace`).
    pub family: Option<String>,
    /// Font size in pixels (em size, already multiplied by the output scale).
    pub size_px: f32,
    /// Bold weight.
    pub bold: bool,
}

impl FontSpec {
    fn size(&self) -> f32 {
        if self.size_px.is_finite() {
            self.size_px.max(1.0)
        } else {
            1.0
        }
    }

    fn metrics(&self, line_height: u32) -> Metrics {
        Metrics::new(self.size(), line_height as f32)
    }

    fn attrs(&self) -> Attrs<'_> {
        let family = match self.family.as_deref() {
            None | Some("sans-serif") => Family::SansSerif,
            Some("serif") => Family::Serif,
            Some("monospace") => Family::Monospace,
            Some(name) => Family::Name(name),
        };
        Attrs::new()
            .family(family)
            .weight(if self.bold { Weight::BOLD } else { Weight::NORMAL })
    }
}

/// Rasterises single lines of text. Holds the font database and the glyph cache, both of which
/// are expensive to build and cheap to keep.
pub struct TextRenderer {
    font_system: FontSystem,
    cache: SwashCache,
    buffer: Buffer,
    face_count: usize,
}

impl TextRenderer {
    /// Loads the system fonts. Potentially slow (about 10 ms with a warm fontconfig cache,
    /// hundreds of ms to seconds otherwise); the caller should run it off the main thread.
    pub fn new() -> TextRenderer {
        let start = Instant::now();
        let mut font_system = FontSystem::new();
        let face_count = font_system.db().len();
        let mut buffer = Buffer::new(&mut font_system, Metrics::new(14.0, 18.0));
        buffer.set_wrap(&mut font_system, Wrap::None);
        tracing::info!(
            faces = face_count,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "font system loaded"
        );
        if face_count == 0 {
            tracing::warn!("no fonts found; window titles will not be rendered");
        }
        TextRenderer {
            font_system,
            cache: SwashCache::new(),
            buffer,
            face_count,
        }
    }

    /// The line height in pixels used for `spec` (font size times 1.25, rounded up).
    pub fn line_height(&self, spec: &FontSpec) -> u32 {
        (spec.size() * LINE_HEIGHT_SCALE).ceil().max(1.0) as u32
    }

    /// The advance width in pixels of `text` as one line at `spec.size_px` (what
    /// [`render`](Self::render) needs to draw it without shortening it), 0 for text of only
    /// whitespace or without fonts. Shaping only: nothing is rasterised.
    pub fn measure(&mut self, text: &str, spec: &FontSpec) -> f32 {
        if self.face_count == 0 {
            return 0.0;
        }
        let text = sanitise(text);
        if text.is_empty() {
            return 0.0;
        }
        let line_height = self.line_height(spec);
        self.buffer
            .set_metrics_and_size(&mut self.font_system, spec.metrics(line_height), None, None);
        self.layout(&text, &spec.attrs())
    }

    /// Rasterises one line of `text` at `spec.size_px` pixels in `color`, without wrapping. Text
    /// wider than `max_width` pixels is shortened with "…" so that it fits.
    ///
    /// The returned image is `advance width` x [`line_height`](Self::line_height) pixels (the
    /// width is at most `max_width`); the glyphs sit on the baseline cosmic-text places for a
    /// line box of that height, i.e. the ascent+descent extent is centred in the box, so the
    /// caller only has to centre the image box itself. Returns `None` for empty or
    /// whitespace-only text, when nothing fits or when no font is available.
    pub fn render(&mut self, text: &str, spec: &FontSpec, max_width: u32, color: Rgba) -> Option<Image> {
        if self.face_count == 0 || max_width == 0 {
            return None;
        }
        let text = sanitise(text);
        if text.is_empty() {
            return None;
        }

        let line_height = self.line_height(spec);
        let attrs = spec.attrs();
        self.buffer
            .set_metrics_and_size(&mut self.font_system, spec.metrics(line_height), None, None);

        let max = max_width as f32;
        let mut width = self.layout(&text, &attrs);
        if width > max {
            // Binary search for the longest character prefix such that prefix + "…" fits.
            let chars: Vec<(usize, char)> = text.char_indices().collect();
            let mut candidate = String::with_capacity(text.len() + ELLIPSIS.len());
            let mut fits = |renderer: &mut TextRenderer, prefix_chars: usize| -> Option<f32> {
                candidate.clear();
                let end = chars.get(prefix_chars).map_or(text.len(), |(i, _)| *i);
                candidate.push_str(text[..end].trim_end());
                candidate.push_str(ELLIPSIS);
                let w = renderer.layout(&candidate, &attrs);
                (w <= max).then_some(w)
            };
            let mut best = fits(self, 0)?; // Not even "…" alone fits.
            let (mut lo, mut hi) = (0usize, chars.len() - 1);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                match fits(self, mid) {
                    Some(w) => {
                        lo = mid;
                        best = w;
                    }
                    None => hi = mid - 1,
                }
            }
            // The buffer holds whatever the search laid out last; make it the chosen prefix.
            fits(self, lo)?;
            width = best;
        }

        let image_width = (width.ceil() as u32).clamp(1, max_width);
        let mut image = Image::new(image_width, line_height);
        self.rasterise(&mut image, color).then_some(image)
    }

    /// Rasterises `text` with its '\n' line breaks and no wrapping, for the screenshot tool's text
    /// boxes (03 §8.4). Control characters other than '\n' become spaces of the same byte length
    /// (U+00A0 for the two-byte C1 controls), so every byte offset of [`TextBlock::lines`] is one of
    /// `text` itself. `None` for text of only whitespace, or without fonts.
    ///
    /// The image is as wide as the widest line and one [`line_height`](Self::line_height) per
    /// line, a trailing empty line included, so a caret after a final '\n' has a line to stand on.
    pub fn render_block(&mut self, text: &str, spec: &FontSpec, color: Rgba) -> Option<TextBlock> {
        if self.face_count == 0 || text.trim().is_empty() {
            return None;
        }
        let text = block_text(text);
        let line_height = self.line_height(spec);
        let attrs = spec.attrs();
        self.buffer
            .set_metrics_and_size(&mut self.font_system, spec.metrics(line_height), None, None);
        self.layout(&text, &attrs);

        // The line ranges come from the text, not from the layout: whether cosmic-text lays out a
        // final empty line after a trailing '\n' does not change the block's height.
        let mut lines: Vec<BlockLine> = Vec::new();
        let mut start = 0;
        for line in text.split('\n') {
            lines.push((start..start + line.len(), Vec::new()));
            start += line.len() + 1;
        }
        let mut width = 0f32;
        for run in self.buffer.layout_runs() {
            width = width.max(run.line_w);
            let Some((range, stops)) = lines.get_mut(run.line_i) else {
                continue;
            };
            for glyph in run.glyphs {
                // A glyph covers the chars of its cluster (a ligature covers several): their
                // boundaries share its advance evenly.
                let (from, to) = if glyph.level.is_rtl() {
                    (glyph.x + glyph.w, glyph.x)
                } else {
                    (glyph.x, glyph.x + glyph.w)
                };
                let cluster = &text[range.start + glyph.start..range.start + glyph.end];
                let count = cluster.chars().count().max(1) as f32;
                for (i, (offset, _)) in cluster.char_indices().enumerate() {
                    stops.push((
                        range.start + glyph.start + offset,
                        from + (to - from) * i as f32 / count,
                    ));
                }
                stops.push((range.start + glyph.end, to));
            }
        }
        for (range, stops) in &mut lines {
            stops.push((range.start, 0.0));
            // Where two glyphs meet, both name the boundary; the first one found is kept.
            stops.sort_by_key(|&(offset, _)| offset);
            stops.dedup_by_key(|&mut (offset, _)| offset);
        }

        let height = line_height.checked_mul(lines.len() as u32)?;
        let mut image = Image::new((width.ceil() as u32).max(1), height);
        self.rasterise(&mut image, color).then_some(TextBlock {
            image,
            line_height,
            lines,
        })
    }

    /// Lays `text` out in the shared buffer and returns its advance width in pixels.
    fn layout(&mut self, text: &str, attrs: &Attrs<'_>) -> f32 {
        self.buffer
            .set_text(&mut self.font_system, text, attrs, Shaping::Advanced, None);
        self.buffer.layout_runs().map(|run| run.line_w).sum()
    }

    /// Blends the glyphs of the current buffer contents into `image`. Returns whether at least
    /// one glyph image was produced.
    fn rasterise(&mut self, image: &mut Image, color: Rgba) -> bool {
        let TextRenderer {
            font_system,
            cache,
            buffer,
            ..
        } = self;
        let src = color.premultiplied_bytes();
        let mut drawn = false;
        for run in buffer.layout_runs() {
            let baseline = run.line_y.round() as i32;
            for glyph in run.glyphs {
                let physical = glyph.physical((0.0, 0.0), 1.0);
                let Some(glyph_image) = cache.get_image(font_system, physical.cache_key) else {
                    continue;
                };
                let placement = glyph_image.placement;
                if placement.width == 0 || placement.height == 0 {
                    continue;
                }
                let x0 = physical.x + placement.left;
                let y0 = baseline + physical.y - placement.top;
                match glyph_image.content {
                    SwashContent::Mask => {
                        blend_mask(image, &glyph_image.data, placement.width, placement.height, x0, y0, src);
                        drawn = true;
                    }
                    SwashContent::Color => {
                        blend_color(image, &glyph_image.data, placement.width, placement.height, x0, y0, color.a);
                        drawn = true;
                    }
                    SwashContent::SubpixelMask => {
                        tracing::debug!("subpixel glyph masks are not supported");
                    }
                }
            }
        }
        drawn
    }
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// A text box's text for [`TextRenderer::render_block`]: control characters other than '\n' are
/// replaced by characters of the same byte length (a space, or U+00A0 for the C1 controls, which
/// take two bytes), so byte offsets into the result are offsets into `text`.
fn block_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(|c| c.is_control() && c != '\n') {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(
        text.chars()
            .map(|c| match c {
                '\n' => c,
                c if c.is_control() && c.len_utf8() == 1 => ' ',
                c if c.is_control() => '\u{a0}',
                c => c,
            })
            .collect(),
    )
}

/// One line of a [`TextBlock`]: its byte range in the text, and its caret stops (byte offset, x).
pub type BlockLine = (std::ops::Range<usize>, Vec<(usize, f32)>);

/// A multi-line text rasterised by [`TextRenderer::render_block`].
#[derive(Clone, Debug, PartialEq)]
pub struct TextBlock {
    /// Premultiplied ARGB8888 (B, G, R, A in memory), as [`TextRenderer::render`]'s.
    pub image: Image,
    pub line_height: u32,
    /// For each line: its byte range in the text, and the x in pixels of every char boundary in
    /// it (byte offsets into the text, sorted, the line's start and end included).
    pub lines: Vec<BlockLine>,
}

impl TextBlock {
    /// The image as a tiny-skia pixmap: premultiplied RGBA, so B and R swap places.
    pub fn to_rgba_pixmap(&self) -> resvg::tiny_skia::Pixmap {
        let mut data = self.image.pixels.clone();
        for pixel in data.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let size = resvg::tiny_skia::IntSize::from_wh(self.image.width, self.image.height)
            .expect("a text block is never empty");
        resvg::tiny_skia::Pixmap::from_vec(data, size).expect("the data is width × height pixels")
    }
}

impl crate::screenshot::annotate::TextRaster for TextRenderer {
    fn block(&mut self, text: &str, font: &FontSpec, color: Rgba) -> Option<TextBlock> {
        self.render_block(text, font, color)
    }
}

/// Replaces control characters (newlines, tabs, ...) with spaces and trims the ends. Returns
/// the text unchanged (borrowed) when nothing needs replacing.
fn sanitise(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().any(char::is_control) {
        let cleaned: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        std::borrow::Cow::Owned(cleaned.trim().to_owned())
    } else {
        std::borrow::Cow::Borrowed(text.trim())
    }
}

/// The rows and columns of a `w` x `h` glyph placed at (`x0`, `y0`) that lie inside `image`:
/// `(src_x_range, src_y_range)`, empty if the glyph is entirely outside.
fn clip(image: &Image, w: u32, h: u32, x0: i32, y0: i32) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let sx0 = (-x0).clamp(0, w as i32) as usize;
    let sy0 = (-y0).clamp(0, h as i32) as usize;
    let sx1 = (image.width as i32 - x0).clamp(0, w as i32) as usize;
    let sy1 = (image.height as i32 - y0).clamp(0, h as i32) as usize;
    (sx0..sx1.max(sx0), sy0..sy1.max(sy0))
}

/// Blends an 8-bit coverage mask in `src` (premultiplied B, G, R, A) onto `image`.
fn blend_mask(image: &mut Image, data: &[u8], w: u32, h: u32, x0: i32, y0: i32, src: [u8; 4]) {
    let (xs, ys) = clip(image, w, h, x0, y0);
    if xs.is_empty() || ys.is_empty() {
        return;
    }
    for sy in ys {
        let row = &data[sy * w as usize..(sy + 1) * w as usize];
        let y = (y0 + sy as i32) as u32;
        for (sx, &coverage) in row.iter().enumerate().take(xs.end).skip(xs.start) {
            if coverage != 0 {
                image.blend((x0 + sx as i32) as u32, y, src, coverage);
            }
        }
    }
}

/// Blends an RGBA colour bitmap (emoji, COLR glyphs) onto `image` with `alpha` as coverage.
/// swash produces premultiplied pixels for colour outlines and straight ones for embedded
/// bitmaps; a bitmap with any channel above its alpha is straight and gets premultiplied.
fn blend_color(image: &mut Image, data: &[u8], w: u32, h: u32, x0: i32, y0: i32, alpha: u8) {
    let (xs, ys) = clip(image, w, h, x0, y0);
    if xs.is_empty() || ys.is_empty() || alpha == 0 {
        return;
    }
    let straight = data
        .chunks_exact(4)
        .any(|p| p[0] > p[3] || p[1] > p[3] || p[2] > p[3]);
    let stride = w as usize * 4;
    for sy in ys {
        let row = &data[sy * stride..(sy + 1) * stride];
        let y = (y0 + sy as i32) as u32;
        for (sx, px) in row.chunks_exact(4).enumerate().take(xs.end).skip(xs.start) {
            let a = px[3];
            if a == 0 {
                continue;
            }
            let src = if straight {
                let mul = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
                [mul(px[2]), mul(px[1]), mul(px[0]), a]
            } else {
                [px[2], px[1], px[0], a]
            };
            image.blend((x0 + sx as i32) as u32, y, src, alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    /// One shared renderer: loading the font system takes a while.
    fn renderer() -> &'static Mutex<TextRenderer> {
        static RENDERER: OnceLock<Mutex<TextRenderer>> = OnceLock::new();
        RENDERER.get_or_init(|| Mutex::new(TextRenderer::new()))
    }

    fn spec(size_px: f32) -> FontSpec {
        FontSpec {
            family: None,
            size_px,
            bold: false,
        }
    }

    fn opaque_rows(image: &Image) -> (u32, u32) {
        let mut first = None;
        let mut last = 0;
        for y in 0..image.height {
            let row = &image.pixels[image.offset(0, y)..image.offset(0, y) + image.width as usize * 4];
            if row.chunks_exact(4).any(|p| p[3] != 0) {
                first.get_or_insert(y);
                last = y;
            }
        }
        (first.unwrap_or(0), last)
    }

    #[test]
    fn renders_hello() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(16.0);
        let image = r
            .render("Hello", &spec, 400, Rgba::rgb(255, 255, 255))
            .expect("Hello renders");
        assert_eq!(image.height, r.line_height(&spec));
        assert_eq!(r.line_height(&spec), 20);
        assert!(image.width > 10 && image.width <= 400, "width {}", image.width);
        assert!(image.pixels.iter().any(|&b| b != 0));
        // Cap height of "H" at 16 px is roughly 11-12 px; the ink must span most of it and
        // stay inside the line box, roughly centred.
        let (top, bottom) = opaque_rows(&image);
        let ink = bottom - top + 1;
        assert!((7..=16).contains(&ink), "ink height {ink} (rows {top}..={bottom})");
        assert!(top >= 1 && bottom <= image.height - 2, "not centred: rows {top}..={bottom}");
        // White text: every pixel is premultiplied grey with equal channels.
        for p in image.pixels.chunks_exact(4) {
            assert!(p[0] == p[1] && p[1] == p[2] && p[2] == p[3], "{p:?}");
        }
    }

    #[test]
    fn truncates_with_ellipsis() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        let text = "The quick brown fox jumps over the lazy dog and keeps on running";
        let full = r.render(text, &spec, 10_000, Rgba::rgb(0, 0, 0)).unwrap();
        let short = r.render(text, &spec, 80, Rgba::rgb(0, 0, 0)).unwrap();
        assert!(short.width <= 80, "width {}", short.width);
        assert!(short.width < full.width);
        assert!(short.pixels.iter().any(|&b| b != 0));
        // Wide enough for the ellipsis only.
        let tiny = r.render(text, &spec, 12, Rgba::rgb(0, 0, 0));
        assert!(tiny.is_none_or(|image| image.width <= 12));
        // Too narrow for anything.
        assert!(r.render(text, &spec, 2, Rgba::rgb(0, 0, 0)).is_none());
        assert!(r.render(text, &spec, 0, Rgba::rgb(0, 0, 0)).is_none());
    }

    #[test]
    fn empty_text_is_none() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        assert!(r.render("", &spec, 100, Rgba::rgb(0, 0, 0)).is_none());
        assert!(r.render("   \t\n ", &spec, 100, Rgba::rgb(0, 0, 0)).is_none());
    }

    #[test]
    fn control_characters_become_spaces() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        let image = r
            .render("line one\nline\ttwo\r\u{7}", &spec, 1000, Rgba::rgb(0, 0, 0))
            .expect("renders as one line");
        let one_line = r.render("line one line two", &spec, 1000, Rgba::rgb(0, 0, 0)).unwrap();
        assert_eq!(image.height, one_line.height);
        assert_eq!(image.width, one_line.width);
    }

    #[test]
    fn bold_and_named_family_render() {
        let mut r = renderer().lock().unwrap();
        let regular = spec(14.0);
        let bold = FontSpec {
            bold: true,
            ..spec(14.0)
        };
        let a = r.render("Title", &regular, 1000, Rgba::rgb(0, 0, 0)).unwrap();
        let b = r.render("Title", &bold, 1000, Rgba::rgb(0, 0, 0)).unwrap();
        assert!(b.width >= a.width);
        let named = FontSpec {
            family: Some("No Such Font Family 12345".into()),
            ..spec(14.0)
        };
        // Falls back to some font instead of failing.
        assert!(r.render("Title", &named, 1000, Rgba::rgb(0, 0, 0)).is_some());
    }

    #[test]
    fn measuring_matches_rendering() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        assert_eq!(r.measure("  \t", &spec), 0.0);
        let Some(image) = r.render("Hello, åäö", &spec, 10_000, Rgba::rgb(0, 0, 0)) else {
            return;
        };
        let width = r.measure("Hello, åäö", &spec);
        assert_eq!(image.width, width.ceil() as u32);
        assert_eq!(r.measure("Hello,\nåäö", &spec), width, "one line, as rendered");
        // Doubling the size doubles the advance (unhinted shaping), give or take rounding.
        let double = r.measure(
            "Hello, åäö",
            &FontSpec {
                size_px: 28.0,
                ..spec.clone()
            },
        );
        assert!((double - 2.0 * width).abs() < 1.0, "{width} {double}");
        // The generic names pick fontconfig's defaults: a monospace advance is the same for every
        // character.
        let monospace = FontSpec {
            family: Some("monospace".into()),
            ..spec
        };
        let mono = |text: &str, r: &mut TextRenderer| r.measure(text, &monospace);
        assert!((mono("iiii", &mut r) - mono("WWWW", &mut r)).abs() < 0.01);
    }

    #[test]
    fn block_lines_and_caret_stops() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(16.0);
        let text = "ab\n\nåäö test\n";
        let Some(block) = r.render_block(text, &spec, Rgba::rgb(255, 255, 255)) else {
            // No fonts on this machine: as the other text tests, nothing to check.
            return;
        };
        assert_eq!(block.line_height, 20);
        // Four lines, the empty one and the one after the final '\n' included.
        let ranges: Vec<_> = block.lines.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, [0..2, 3..3, 4..15, 16..16]);
        assert_eq!(block.image.height, 4 * 20);
        for (range, stops) in &block.lines {
            // Every char boundary of the line, from its start to its end, in order, x rising.
            let expected: Vec<usize> = text[range.clone()]
                .char_indices()
                .map(|(i, _)| range.start + i)
                .chain(std::iter::once(range.end))
                .collect();
            let offsets: Vec<usize> = stops.iter().map(|&(offset, _)| offset).collect();
            assert_eq!(offsets, expected, "line {range:?}");
            assert_eq!(stops[0].1, 0.0);
            assert!(stops.windows(2).all(|pair| pair[1].1 > pair[0].1), "{stops:?}");
        }
        // The widest line sets the width.
        let widest = block
            .lines
            .iter()
            .filter_map(|(_, stops)| stops.last())
            .map(|s| s.1)
            .fold(0.0, f32::max);
        assert_eq!(block.image.width, widest.ceil() as u32);
        // Ink on the first and third lines, none on the empty ones.
        let ink = |line: u32| {
            (line * 20..(line + 1) * 20).any(|y| {
                block.image.pixels[block.image.offset(0, y)..block.image.offset(0, y + 1)]
                    .iter()
                    .any(|&b| b != 0)
            })
        };
        assert!(ink(0) && !ink(1) && ink(2) && !ink(3));
        // Premultiplied BGRA to premultiplied RGBA.
        let red = r.render_block("x", &spec, Rgba::rgb(255, 0, 0)).unwrap();
        let pixmap = red.to_rgba_pixmap();
        assert_eq!((pixmap.width(), pixmap.height()), (red.image.width, red.image.height));
        let opaque = pixmap
            .data()
            .chunks_exact(4)
            .find(|p| p[3] == 255)
            .expect("a solid pixel");
        assert_eq!(opaque, [255, 0, 0, 255]);
    }

    #[test]
    fn block_control_characters_keep_offsets() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        assert!(r.render_block("", &spec, Rgba::rgb(0, 0, 0)).is_none());
        assert!(r.render_block(" \n\t ", &spec, Rgba::rgb(0, 0, 0)).is_none());
        assert_eq!(block_text("a\tb\u{85}c\nd"), "a b\u{a0}c\nd");
        assert!(matches!(block_text("a\nb"), std::borrow::Cow::Borrowed(_)));
        let text = "a\tb\u{85}c";
        let Some(block) = r.render_block(text, &spec, Rgba::rgb(0, 0, 0)) else {
            return;
        };
        assert_eq!(block.lines.len(), 1);
        let offsets: Vec<usize> = block.lines[0].1.iter().map(|&(offset, _)| offset).collect();
        assert_eq!(offsets, [0, 1, 2, 3, 5, 6]);
    }

    /// `cargo test decor::text::tests::timings -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn timings() {
        let start = Instant::now();
        let mut r = TextRenderer::new();
        println!("TextRenderer::new: {:?}", start.elapsed());
        let spec = spec(14.0);
        let long = "Some Document Title — Editor of Things (modified) and quite a lot more words after it";
        for (label, text, max) in [
            ("cold short", "Hello", 1000),
            ("warm short", "Hello", 1000),
            ("cold long", long, 10_000),
            ("warm long", long, 10_000),
            ("warm long truncated", long, 200),
        ] {
            let start = Instant::now();
            let image = r.render(text, &spec, max, Rgba::rgb(255, 255, 255)).unwrap();
            println!("{label}: {:?} ({}x{})", start.elapsed(), image.width, image.height);
        }
        let image = r.render("Hello, Ag!", &spec, 1000, Rgba::rgb(255, 255, 255)).unwrap();
        for y in 0..image.height {
            let row = &image.pixels[image.offset(0, y)..image.offset(0, y) + image.width as usize * 4];
            let line: String = row
                .chunks_exact(4)
                .map(|p| match p[3] {
                    0 => ' ',
                    1..=85 => '.',
                    86..=170 => '+',
                    _ => '#',
                })
                .collect();
            println!("|{line}|");
        }
    }

    #[test]
    fn sanitise_only_allocates_when_needed() {
        assert!(matches!(sanitise("  plain "), std::borrow::Cow::Borrowed("plain")));
        assert_eq!(sanitise("a\nb\tc").as_ref(), "a b c");
    }
}

#[cfg(test)]
mod send_check {
    fn assert_send<T: Send>() {}
    #[test]
    fn text_renderer_is_send() {
        assert_send::<super::TextRenderer>();
        assert_send::<super::super::icons::IconLoader>();
    }
}
