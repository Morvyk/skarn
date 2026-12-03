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
//!
//! The panel's paragraphs (notification bodies, 02 §4.2) wrap: [`TextRenderer::render_paragraph`]
//! lays styled spans out at a width, keeps at most so many lines and ellipsises the last one it
//! keeps, by the same binary search over that line alone, so the lines above it stay where the
//! wrap put them. Links and underlined runs get a line drawn under them here (cosmic-text draws
//! none), and the links' boxes are reported for hit testing.

use std::{ops::Range, time::Instant};

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, SwashContent, Weight, Wrap,
};

use super::image::{Image, Rgba};
use crate::ui::kit::{text::RichText, Align};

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

/// A line of text with the ink that lies outside its boxes ([`TextRenderer::render_inked`]).
#[derive(Debug)]
pub struct InkedLine {
    pub image: Image,
    /// Where the advance box's top-left corner is in `image`.
    pub origin: (i32, i32),
    /// The advance box: the advance width and the line height.
    pub advance: (u32, u32),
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
        self.render_line(text, spec, max_width, color, false)
            .map(|inked| inked.image)
    }

    /// [`render`](Self::render) for the panel: the image also holds the ink that lies outside
    /// the advance box and the line box (a Nerd Font icon is often wider than the advance it is
    /// given and taller than the line), so nothing of a glyph is cut off. Where the advance
    /// box's top-left corner is in the image, and its size, are in the result: the caller aligns
    /// the box as it does text without overflow and draws the image that much further up and left.
    pub fn render_inked(&mut self, text: &str, spec: &FontSpec, max_width: u32, color: Rgba) -> Option<InkedLine> {
        self.render_line(text, spec, max_width, color, true)
    }

    fn render_line(
        &mut self,
        text: &str,
        spec: &FontSpec,
        max_width: u32,
        color: Rgba,
        grow: bool,
    ) -> Option<InkedLine> {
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
        // The ink's overflow past the advance box on each side, when it is wanted.
        let (left, top, right, bottom) = match self.ink_bounds().filter(|_| grow) {
            Some((x0, y0, x1, y1)) => (
                (-x0).max(0),
                (-y0).max(0),
                (x1 - image_width as i32).max(0),
                (y1 - line_height as i32).max(0),
            ),
            None => (0, 0, 0, 0),
        };
        let mut image = Image::new(image_width + (left + right) as u32, line_height + (top + bottom) as u32);
        let ink = [Ink {
            color,
            underline: false,
        }];
        self.rasterise_runs(&mut image, 0..usize::MAX, (left, top), &ink, Underline::NONE)
            .then_some(InkedLine {
                image,
                origin: (left, top),
                advance: (image_width, line_height),
            })
    }

    /// The box (left, top, right, bottom; pixels from the layout's top-left corner) that holds
    /// the ink of every glyph of the current buffer contents; `None` without ink.
    fn ink_bounds(&mut self) -> Option<(i32, i32, i32, i32)> {
        let TextRenderer {
            font_system,
            cache,
            buffer,
            ..
        } = self;
        let mut bounds: Option<(i32, i32, i32, i32)> = None;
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
                let (x1, y1) = (x0 + placement.width as i32, y0 + placement.height as i32);
                bounds = Some(match bounds {
                    Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
                    None => (x0, y0, x1, y1),
                });
            }
        }
        bounds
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
        let ink = [Ink {
            color,
            underline: false,
        }];
        self.rasterise_runs(image, 0..usize::MAX, (0, 0), &ink, Underline::NONE)
    }

    /// Blends the glyphs of the layout runs (visual lines) `runs` of the current buffer contents
    /// into `image`, `offset` pixels right and lower than laid out. A glyph is drawn in the ink its
    /// metadata indexes (the last one when out of range), and the glyphs of an underlined ink get
    /// `underline` under them. Returns whether at least one glyph image was produced.
    fn rasterise_runs(
        &mut self,
        image: &mut Image,
        runs: Range<usize>,
        offset: (i32, i32),
        inks: &[Ink],
        underline: Underline,
    ) -> bool {
        let TextRenderer {
            font_system,
            cache,
            buffer,
            ..
        } = self;
        let ink_of = |metadata: usize| inks.get(metadata).or(inks.last()).copied();
        let mut drawn = false;
        for run in buffer.layout_runs().skip(runs.start).take(runs.len()) {
            let baseline = run.line_y.round() as i32 + offset.1;
            for glyph in run.glyphs {
                let Some(ink) = ink_of(glyph.metadata) else {
                    continue;
                };
                let physical = glyph.physical((0.0, 0.0), 1.0);
                let Some(glyph_image) = cache.get_image(font_system, physical.cache_key) else {
                    continue;
                };
                let placement = glyph_image.placement;
                if placement.width == 0 || placement.height == 0 {
                    continue;
                }
                let x0 = physical.x + placement.left + offset.0;
                let y0 = baseline + physical.y - placement.top;
                match glyph_image.content {
                    SwashContent::Mask => {
                        let src = ink.color.premultiplied_bytes();
                        blend_mask(image, &glyph_image.data, placement.width, placement.height, x0, y0, src);
                        drawn = true;
                    }
                    SwashContent::Color => {
                        let alpha = ink.color.a;
                        blend_color(image, &glyph_image.data, placement.width, placement.height, x0, y0, alpha);
                        drawn = true;
                    }
                    SwashContent::SubpixelMask => {
                        tracing::debug!("subpixel glyph masks are not supported");
                    }
                }
            }
            if underline.thickness == 0 {
                continue;
            }
            // One line under each stretch of underlined glyphs, in their colour.
            let top = baseline + underline.offset;
            let underlined = |metadata: usize| ink_of(metadata).filter(|ink| ink.underline).map(|ink| ink.color);
            for (from, to, color) in stretches(run.glyphs, underlined) {
                let src = color.premultiplied_bytes();
                let (x0, x1) = (
                    (from.floor() as i32 + offset.0).max(0) as u32,
                    ((to.ceil() as i32 + offset.0).max(0) as u32).min(image.width),
                );
                for y in top.max(0)..(top + underline.thickness as i32).min(image.height as i32) {
                    for x in x0..x1 {
                        image.blend(x, y as u32, src, 255);
                    }
                }
            }
        }
        drawn
    }

    /// Whether a font family called `name` is installed (compared without case). The generic
    /// names (`sans-serif`, `monospace`, …) are no family's name.
    pub fn has_family(&self, name: &str) -> bool {
        let name = name.trim();
        !name.is_empty()
            && self
                .font_system
                .db()
                .faces()
                .any(|face| face.families.iter().any(|(family, _)| family.eq_ignore_ascii_case(name)))
    }

    /// A SHA-256 (lower-case hex) over the bytes of the regular and bold faces that `families`
    /// resolve to, so a golden comparison can tell that the machine draws with other fonts than the
    /// machine that blessed the goldens (04 §2.5). Families the system does not have contribute
    /// nothing but their name; the digest covers the fonts, not fontconfig's fallbacks.
    pub fn font_digest(&self, families: &[Family<'_>]) -> String {
        use sha2::{Digest, Sha256};
        let db = self.font_system.db();
        let mut hasher = Sha256::new();
        let mut seen = Vec::new();
        for family in families {
            hasher.update(format!("{family:?}\n").as_bytes());
            for weight in [Weight::NORMAL, Weight::BOLD] {
                let query = cosmic_text::fontdb::Query {
                    families: std::slice::from_ref(family),
                    weight,
                    ..Default::default()
                };
                let Some(id) = db.query(&query) else { continue };
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                db.with_face_data(id, |data, index| {
                    hasher.update(index.to_le_bytes());
                    hasher.update(data);
                });
            }
        }
        hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The family to draw Nerd Font icon glyphs with when the panel font is `panel` (02 §4.4):
    /// the panel font if it is an installed Nerd Font, else the first installed of the Nerd
    /// symbol fonts; `None` when there is none of them (the caller draws with the panel font and
    /// cosmic-text's fallbacks, and says so once).
    pub fn glyphs_family(&self, panel: &str) -> Option<String> {
        let panel = panel.trim();
        if panel.to_ascii_lowercase().contains("nerd") && self.has_family(panel) {
            return Some(panel.to_owned());
        }
        NERD_SYMBOLS
            .into_iter()
            .find(|name| self.has_family(name))
            .map(str::to_owned)
    }

    /// Lays out `text` wrapped to `width_px` pixels, at most `max_lines` lines, the last one
    /// ellipsised when there is more, and rasterises it: the text in `color`, the links in
    /// `link_color` and underlined, the underlined runs underlined. Lines are aligned in the
    /// width as `align` says. `None` for blank text, a zero width or no line, or without fonts.
    ///
    /// The image is `width_px` wide and one [`line_height`](Self::line_height) per line drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn render_paragraph(
        &mut self,
        text: &RichText,
        spec: &FontSpec,
        width_px: u32,
        max_lines: u16,
        color: Rgba,
        link_color: Rgba,
        align: Align,
    ) -> Option<Paragraph> {
        self.paragraph(text, spec, width_px, max_lines, Some((color, link_color)), align)
    }

    /// What [`render_paragraph`](Self::render_paragraph) would draw, without drawing it: its
    /// lines, widest line and link boxes (`image` is `None`). Layout asks this.
    pub fn measure_paragraph(
        &mut self,
        text: &RichText,
        spec: &FontSpec,
        width_px: u32,
        max_lines: u16,
    ) -> Option<Paragraph> {
        self.paragraph(text, spec, width_px, max_lines, None, Align::Start)
    }

    /// [`render_paragraph`](Self::render_paragraph) (`colors` set) or
    /// [`measure_paragraph`](Self::measure_paragraph).
    fn paragraph(
        &mut self,
        text: &RichText,
        spec: &FontSpec,
        width_px: u32,
        max_lines: u16,
        colors: Option<(Rgba, Rgba)>,
        align: Align,
    ) -> Option<Paragraph> {
        if self.face_count == 0 || width_px == 0 || max_lines == 0 {
            return None;
        }
        let flat = Flat::new(text);
        if flat.text.is_empty() {
            return None;
        }
        let result = self.lay_out_paragraph(text, &flat, spec, width_px, max_lines, colors, align);
        // The other layouts expect one unwrapped line.
        self.buffer.set_wrap(&mut self.font_system, Wrap::None);
        result
    }

    /// The body of [`paragraph`](Self::paragraph), for `text` flattened as `flat`.
    #[allow(clippy::too_many_arguments)]
    fn lay_out_paragraph(
        &mut self,
        text: &RichText,
        flat: &Flat,
        spec: &FontSpec,
        width_px: u32,
        max_lines: u16,
        colors: Option<(Rgba, Rgba)>,
        align: Align,
    ) -> Option<Paragraph> {
        let line_height = self.line_height(spec);
        let width = width_px as f32;
        let base = spec.attrs();
        // One set of attributes per span (their metadata is the span's index), and a plain one
        // (index `spans.len()`) for the ellipsis.
        let plain = base.clone().metadata(text.spans.len());
        let attrs: Vec<Attrs<'_>> = text
            .spans
            .iter()
            .enumerate()
            .map(|(i, span)| {
                let mut attrs = base.clone().metadata(i);
                if span.bold {
                    attrs = attrs.weight(Weight::BOLD);
                }
                if span.italic {
                    attrs = attrs.style(Style::Italic);
                }
                attrs
            })
            .collect();
        let links: Vec<Option<u16>> = text.spans.iter().map(|span| span.link).collect();
        let inks: Vec<Ink> = match colors {
            Some((color, link_color)) => text
                .spans
                .iter()
                .map(|span| Ink {
                    color: if span.link.is_some() { link_color } else { color },
                    underline: span.underline || span.link.is_some(),
                })
                .chain(std::iter::once(Ink {
                    color,
                    underline: false,
                }))
                .collect(),
            None => Vec::new(),
        };
        let underline = Underline::for_size(spec.size());
        let alignment = match align {
            Align::Start => None,
            Align::Centre => Some(cosmic_text::Align::Center),
            Align::End => Some(cosmic_text::Align::Right),
        };

        self.buffer
            .set_metrics_and_size(&mut self.font_system, spec.metrics(line_height), Some(width), None);
        self.buffer.set_wrap(&mut self.font_system, Wrap::WordOrGlyph);
        let spans = flat
            .runs
            .iter()
            .map(|(range, i)| (&flat.text[range.clone()], attrs[*i].clone()));
        self.buffer
            .set_rich_text(&mut self.font_system, spans, &base, Shaping::Advanced, alignment);
        // Each visual line: its text line, where it starts in that line, its width.
        let lines: Vec<(usize, usize, f32)> = self
            .buffer
            .layout_runs()
            .map(|run| {
                let start = run.glyphs.iter().map(|glyph| glyph.start).min().unwrap_or(0);
                (run.line_i, start, run.line_w)
            })
            .collect();
        let kept = lines.len().min(usize::from(max_lines));
        if kept == 0 {
            return None;
        }
        let truncated = lines.len() > kept;
        // Drawn as laid out: every line kept, or all but the last when it is ellipsised.
        let whole = if truncated { kept - 1 } else { kept };
        let mut widest = lines[..whole].iter().map(|line| line.2).fold(0.0, f32::max);
        let mut image = colors.map(|_| Image::new(width_px, line_height * kept as u32));
        let mut drawn = false;
        if let Some(image) = &mut image {
            drawn |= self.rasterise_runs(image, 0..whole, (0, 0), &inks, underline);
        }
        let mut boxes = Vec::new();
        link_boxes(&self.buffer, 0..whole, 0.0, &links, &mut boxes);
        let mut count = whole;

        if truncated {
            // The last line kept, alone, shortened with "…" to the width: the longest prefix of
            // its text line, from where the wrap started the line, that fits with it.
            let (line_i, start, _) = lines[whole];
            let cut = flat.line_starts.get(line_i).map_or(flat.text.len(), |at| at + start);
            let line_end = flat.line_starts.get(line_i + 1).map_or(flat.text.len(), |next| next - 1);
            let chars: Vec<usize> = flat.text[cut..line_end].char_indices().map(|(i, _)| cut + i).collect();
            self.buffer.set_size(&mut self.font_system, None, None);
            self.buffer.set_wrap(&mut self.font_system, Wrap::None);
            let fits = |renderer: &mut TextRenderer, prefix_chars: usize, alignment| -> Option<f32> {
                let end = chars.get(prefix_chars).copied().unwrap_or(line_end);
                let end = cut + flat.text[cut..end].trim_end().len();
                let spans = flat
                    .clip(cut..end)
                    .map(|(range, i)| (&flat.text[range], attrs[i].clone()))
                    .chain(std::iter::once((ELLIPSIS, plain.clone())));
                renderer
                    .buffer
                    .set_rich_text(&mut renderer.font_system, spans, &base, Shaping::Advanced, alignment);
                let w: f32 = renderer.buffer.layout_runs().map(|run| run.line_w).sum();
                (w <= width).then_some(w)
            };
            // Not even "…" alone may fit.
            let best = fits(self, 0, None).map(|w| {
                let (mut lo, mut hi, mut best) = (0usize, chars.len(), w);
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    match fits(self, mid, None) {
                        Some(w) => {
                            lo = mid;
                            best = w;
                        }
                        None => hi = mid - 1,
                    }
                }
                (lo, best)
            });
            if let Some((prefix, w)) = best {
                // Laid out again at the width, so it is aligned like the lines above it.
                self.buffer.set_size(&mut self.font_system, Some(width), None);
                fits(self, prefix, alignment);
                let y = (whole as u32 * line_height) as i32;
                if let Some(image) = &mut image {
                    drawn |= self.rasterise_runs(image, 0..1, (0, y), &inks, underline);
                }
                link_boxes(&self.buffer, 0..1, y as f32, &links, &mut boxes);
                widest = widest.max(w);
                count += 1;
            }
        }
        if count == 0 || (colors.is_some() && !drawn) {
            return None;
        }
        let image = image.map(|mut image| {
            // Nothing fitted where the ellipsised line would be: as tall as the lines drawn.
            image.height = line_height * count as u32;
            image.pixels.truncate(image.width as usize * image.height as usize * 4);
            image
        });
        Some(Paragraph {
            image,
            lines: count as u32,
            line_height,
            width: widest,
            links: boxes,
            truncated,
        })
    }
}

/// Where the Nerd Font icon glyphs are when the panel font has none (02 §4.4), in order.
const NERD_SYMBOLS: [&str; 2] = ["Symbols Nerd Font Mono", "Symbols Nerd Font"];

/// How one span of a paragraph is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Ink {
    color: Rgba,
    underline: bool,
}

/// Where an underline goes below the baseline, and how thick it is (pixels; 0: none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Underline {
    offset: i32,
    thickness: u32,
}

impl Underline {
    const NONE: Underline = Underline {
        offset: 0,
        thickness: 0,
    };

    /// The underline of text of `size` pixels: an eighth of the size below the baseline, a
    /// fourteenth of it thick, at least a pixel each.
    fn for_size(size: f32) -> Underline {
        Underline {
            offset: (size / 8.0).round().max(1.0) as i32,
            thickness: (size / 14.0).round().max(1.0) as u32,
        }
    }
}

/// The stretches of consecutive `glyphs` whose metadata `key` maps to the same `Some` value, as
/// (left, right, value) in pixels.
fn stretches<T: Copy + PartialEq>(
    glyphs: &[cosmic_text::LayoutGlyph],
    key: impl Fn(usize) -> Option<T>,
) -> Vec<(f32, f32, T)> {
    let mut out: Vec<(f32, f32, T)> = Vec::new();
    let mut open = false;
    for glyph in glyphs {
        let Some(value) = key(glyph.metadata) else {
            open = false;
            continue;
        };
        let (from, to) = (glyph.x, glyph.x + glyph.w);
        match out.last_mut() {
            Some(last) if open && last.2 == value => {
                last.0 = last.0.min(from);
                last.1 = last.1.max(to);
            }
            _ => out.push((from, to, value)),
        }
        open = true;
    }
    out
}

/// Appends the boxes of the links on the layout runs `runs` of `buffer` to `out`, `y_offset`
/// pixels lower than laid out. `links` is each span's link.
fn link_boxes(buffer: &Buffer, runs: Range<usize>, y_offset: f32, links: &[Option<u16>], out: &mut Vec<LinkBox>) {
    let link_of = |metadata: usize| links.get(metadata).copied().flatten();
    for run in buffer.layout_runs().skip(runs.start).take(runs.len()) {
        for (from, to, link) in stretches(run.glyphs, link_of) {
            out.push(LinkBox {
                link,
                x: from,
                y: run.line_top + y_offset,
                w: to - from,
                h: run.line_height,
            });
        }
    }
}

/// A paragraph's spans as one text: '\r\n', '\r' and the Unicode line and paragraph separators
/// become '\n' (the only line break left for cosmic-text to find), other control characters
/// spaces, and the whitespace at either end is gone.
#[derive(Debug, PartialEq)]
struct Flat {
    text: String,
    /// Each span's part of `text` (non-empty, in order, together all of it) and the span's index.
    runs: Vec<(Range<usize>, usize)>,
    /// Where each line of `text` starts (0, and after each '\n').
    line_starts: Vec<usize>,
}

impl Flat {
    fn new(rich: &RichText) -> Flat {
        let mut text = String::new();
        let mut runs = Vec::new();
        for (i, span) in rich.spans.iter().enumerate() {
            let start = text.len();
            let mut chars = span.text.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\r' if chars.peek() == Some(&'\n') => {}
                    '\r' | '\n' | '\u{2028}' | '\u{2029}' => text.push('\n'),
                    c if c.is_control() => text.push(' '),
                    c => text.push(c),
                }
            }
            if text.len() > start {
                runs.push((start..text.len(), i));
            }
        }
        let end = text.trim_end().len();
        let begin = end - text[..end].trim_start().len();
        let runs = runs
            .into_iter()
            .filter_map(|(range, i)| {
                let (from, to) = (range.start.max(begin), range.end.min(end));
                (from < to).then(|| (from - begin..to - begin, i))
            })
            .collect();
        let text = text[begin..end].to_owned();
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Flat {
            text,
            runs,
            line_starts,
        }
    }

    /// The parts of the runs inside `range`, with their spans' indices.
    fn clip(&self, range: Range<usize>) -> impl Iterator<Item = (Range<usize>, usize)> + '_ {
        self.runs.iter().filter_map(move |(run, i)| {
            let (from, to) = (run.start.max(range.start), run.end.min(range.end));
            (from < to).then_some((from..to, *i))
        })
    }
}

/// A paragraph laid out by [`TextRenderer::render_paragraph`] or
/// [`TextRenderer::measure_paragraph`].
#[derive(Clone, Debug, PartialEq)]
pub struct Paragraph {
    /// Premultiplied ARGB8888 (B, G, R, A in memory), as [`TextRenderer::render`]'s: as wide as
    /// asked and `lines` lines tall. `None` when only measured.
    pub image: Option<Image>,
    /// How many lines are drawn.
    pub lines: u32,
    pub line_height: u32,
    /// The advance of the widest line drawn (pixels).
    pub width: f32,
    /// Where the links are, line by line.
    pub links: Vec<LinkBox>,
    /// Whether text was left out: the last line drawn ends in "…".
    pub truncated: bool,
}

/// Where a link is on one line of a paragraph (pixels from the paragraph's top-left corner).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkBox {
    /// The span's link: an index into the owner's link targets.
    pub link: u16,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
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
    use crate::ui::kit::text::Span;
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

    fn span(text: &str) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }

    const LOREM: &str = "The quick brown fox jumps over the lazy dog, and then it keeps running \
                         through the forest until the evening comes and the light fades away.";

    #[test]
    fn paragraphs_are_flattened_with_one_kind_of_line_break() {
        let text = RichText {
            spans: vec![
                span("  \r\nOne\r\ntwo\rthree\u{2029}"),
                span(""),
                Span {
                    bold: true,
                    ..span("four\tfive\u{85} ")
                },
                span(" \n "),
            ],
        };
        let flat = Flat::new(&text);
        assert_eq!(flat.text, "One\ntwo\nthree\nfour five");
        assert_eq!(flat.runs, vec![(0..14, 0), (14..23, 2)]);
        assert_eq!(flat.line_starts, vec![0, 4, 8, 14]);
        assert_eq!(flat.clip(10..16).collect::<Vec<_>>(), vec![(10..14, 0), (14..16, 2)]);
        assert!(Flat::new(&RichText::plain(" \n\t ")).text.is_empty());
    }

    #[test]
    fn paragraphs_wrap_to_their_width_and_keep_at_most_their_lines() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(14.0);
        let white = Rgba::rgb(255, 255, 255);
        let text = RichText::plain(LOREM);
        let Some(all) = r.render_paragraph(&text, &spec, 200, 20, white, white, Align::Start) else {
            return; // No fonts on this machine.
        };
        let lh = r.line_height(&spec);
        assert!(all.lines >= 3, "{} lines", all.lines);
        assert!(!all.truncated);
        assert!(all.width <= 200.0 && all.width > 150.0, "{}", all.width);
        let image = all.image.as_ref().unwrap();
        assert_eq!((image.width, image.height), (200, lh * all.lines));
        // Measuring agrees with drawing.
        let measured = r.measure_paragraph(&text, &spec, 200, 20).unwrap();
        assert_eq!((measured.lines, measured.width), (all.lines, all.width));
        assert!(measured.image.is_none());

        // Two lines of it: the second ellipsised, still within the width.
        let two = r.render_paragraph(&text, &spec, 200, 2, white, white, Align::Start).unwrap();
        assert_eq!(two.lines, 2);
        assert!(two.truncated && two.width <= 200.0);
        assert_eq!(two.image.as_ref().unwrap().height, 2 * lh);
        let first = &image.pixels[..image.offset(0, lh)];
        let two_first = &two.image.as_ref().unwrap().pixels[..image.offset(0, lh)];
        assert_eq!(first, two_first, "the first line is where the wrap put it");
        assert_eq!(r.measure_paragraph(&text, &spec, 200, 2).unwrap().lines, 2);

        // Hard breaks count as lines; the last one kept shows there is more.
        let lines = RichText::plain("one\ntwo\nthree");
        let hard = r.measure_paragraph(&lines, &spec, 400, 2).unwrap();
        assert_eq!((hard.lines, hard.truncated), (2, true));
        let short = r.measure_paragraph(&lines, &spec, 400, 3).unwrap();
        assert_eq!((short.lines, short.truncated), (3, false));
        let two_words = r.measure(&format!("two{ELLIPSIS}"), &spec);
        assert!((hard.width - two_words.max(r.measure("one", &spec))).abs() < 0.5);

        // A word longer than the width breaks inside it.
        let long = RichText::plain("x".repeat(80));
        let broken = r.measure_paragraph(&long, &spec, 100, 10).unwrap();
        assert!(broken.lines >= 4 && broken.width <= 100.0, "{broken:?}");

        // Nothing to draw.
        assert!(r.render_paragraph(&RichText::plain(" "), &spec, 200, 2, white, white, Align::Start).is_none());
        assert!(r.render_paragraph(&text, &spec, 0, 2, white, white, Align::Start).is_none());
        assert!(r.render_paragraph(&text, &spec, 200, 0, white, white, Align::Start).is_none());

        // The single-line layouts are unwrapped again afterwards.
        let line = r.render(LOREM, &spec, 10_000, white).unwrap();
        assert_eq!(line.height, lh);
        assert!(line.width > 400);
    }

    #[test]
    fn links_are_coloured_underlined_and_boxed() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(16.0);
        let (white, red) = (Rgba::rgb(255, 255, 255), Rgba::rgb(255, 0, 0));
        let text = RichText {
            spans: vec![
                span("Read "),
                Span {
                    link: Some(3),
                    ..span("the notes")
                },
                span(" and then all of the rest of it on the next line"),
            ],
        };
        let Some(paragraph) = r.render_paragraph(&text, &spec, 220, 4, white, red, Align::Start) else {
            return;
        };
        assert!(paragraph.lines >= 2);
        let lh = paragraph.line_height as f32;
        let [link] = paragraph.links[..] else {
            panic!("one box: {:?}", paragraph.links);
        };
        assert_eq!(link.link, 3);
        assert_eq!((link.y, link.h), (0.0, lh), "on the first line");
        // After "Read" and its space (a measured line leaves the space out).
        let (read, space) = (r.measure("Read", &spec), r.measure("a a", &spec) - r.measure("aa", &spec));
        assert!((link.x - read - space).abs() < 1.0, "{} vs {read} + {space}", link.x);
        assert!((link.w - r.measure("the notes", &spec)).abs() < 1.0);
        // Red inside the box (the glyphs and the underline), white text outside it, and the
        // underline: a row of solid red under the baseline across the link.
        let image = paragraph.image.unwrap();
        let pixel = |x: u32, y: u32| {
            let at = image.offset(x, y);
            [image.pixels[at + 2], image.pixels[at + 1], image.pixels[at], image.pixels[at + 3]]
        };
        let (x0, x1) = (link.x.ceil() as u32 + 1, (link.x + link.w).floor() as u32 - 1);
        let solid_row = (0..paragraph.line_height).find(|&y| (x0..x1).all(|x| pixel(x, y) == [255, 0, 0, 255]));
        assert!(solid_row.is_some(), "an underline under the link");
        for y in 0..paragraph.line_height {
            for x in 0..image.width {
                let [r_, g, b, a] = pixel(x, y);
                if a == 0 {
                    continue;
                }
                let inside = (x as f32) >= link.x.floor() && (x as f32) < (link.x + link.w).ceil();
                if !inside && x + 1 < link.x as u32 {
                    assert!(r_ == g && g == b, "white text at ({x}, {y}): {:?}", [r_, g, b, a]);
                }
                if inside && x > x0 && x < x1 {
                    assert!(g == 0 && b == 0, "red link at ({x}, {y}): {:?}", [r_, g, b, a]);
                }
            }
        }
        // Measured, the same box.
        let measured = r.measure_paragraph(&text, &spec, 220, 4).unwrap();
        assert_eq!(measured.links, paragraph.links);
    }

    #[test]
    fn families_are_found_by_name() {
        let r = renderer().lock().unwrap();
        let Some(installed) = r
            .font_system
            .db()
            .faces()
            .find_map(|face| face.families.first().map(|(name, _)| name.clone()))
        else {
            return;
        };
        assert!(r.has_family(&installed));
        assert!(r.has_family(&installed.to_uppercase()));
        assert!(!r.has_family("No Such Font Family 12345"));
        assert!(!r.has_family(""));
        assert!(!r.has_family("monospace"), "a generic name is no family");
        // The glyphs: a Nerd Font panel font if installed, else the symbol fonts, else none.
        let symbols = NERD_SYMBOLS.into_iter().find(|name| r.has_family(name));
        assert_eq!(r.glyphs_family("No Such Font Family 12345").as_deref(), symbols);
        assert_eq!(r.glyphs_family(&installed).as_deref(), {
            if installed.to_ascii_lowercase().contains("nerd") {
                Some(installed.as_str())
            } else {
                symbols
            }
        });
        if r.has_family("JetBrainsMono Nerd Font") {
            assert_eq!(
                r.glyphs_family("JetBrainsMono Nerd Font").as_deref(),
                Some("JetBrainsMono Nerd Font")
            );
        }
    }

    /// The alpha of every glyph bitmap of the current buffer contents, summed: what a canvas
    /// large enough for all the ink would hold.
    fn glyph_alpha_total(r: &mut TextRenderer) -> u64 {
        let TextRenderer {
            font_system,
            cache,
            buffer,
            ..
        } = r;
        let mut total = 0u64;
        for run in buffer.layout_runs() {
            for glyph in run.glyphs {
                let physical = glyph.physical((0.0, 0.0), 1.0);
                if let Some(image) = cache.get_image(font_system, physical.cache_key) {
                    if image.content == SwashContent::Mask {
                        total += image.data.iter().map(|&a| u64::from(a)).sum::<u64>();
                    }
                }
            }
        }
        total
    }

    fn alpha_total(image: &Image) -> u64 {
        image.pixels.chunks_exact(4).map(|p| u64::from(p[3])).sum()
    }

    #[test]
    fn icon_glyphs_keep_all_their_ink_where_they_overflow_the_advance() {
        // The panel's Nerd Font icons at the sizes the bar draws them (16 px at scales 1 to 2.5),
        // in the families a machine may resolve them to: the ink of a glyph wider or taller than
        // its advance and line box must not be cut at the image's edge.
        let mut r = renderer().lock().unwrap();
        let glyphs = "\u{f003b} \u{f08c7} \u{f0f3} \u{f057e} \u{f0581} \u{f075f} \u{f04ad} \u{f1064} \u{f0425} \
                      \u{f0709} \u{f0e08} \u{f303} \u{f1f6} \u{f110} \u{f062e} \u{f0a7a} \u{f0349}";
        let families = [
            None,
            Some("monospace"),
            Some("JetBrainsMono Nerd Font"),
            Some("Noto Sans Mono"),
        ];
        let mut cut_by_plain = 0;
        for family in families {
            for size in [14.0, 16.0, 20.0, 24.0, 28.0, 32.0, 40.0] {
                let spec = FontSpec {
                    family: family.map(str::to_owned),
                    size_px: size,
                    bold: false,
                };
                for glyph in glyphs.split(' ') {
                    let Some(inked) = r.render_inked(glyph, &spec, 1000, Rgba::rgb(255, 255, 255)) else {
                        continue;
                    };
                    let all = glyph_alpha_total(&mut r);
                    assert_eq!(
                        alpha_total(&inked.image),
                        all,
                        "{glyph:?} at {size} px in {family:?} lost ink"
                    );
                    // The advance box is where `render` puts it, inside the image.
                    let plain = r.render(glyph, &spec, 1000, Rgba::rgb(255, 255, 255)).unwrap();
                    assert_eq!(inked.advance, (plain.width, plain.height));
                    assert!(inked.origin.0 >= 0 && inked.origin.1 >= 0);
                    assert!(inked.image.width >= plain.width && inked.image.height >= plain.height);
                    cut_by_plain += usize::from(alpha_total(&plain) < all);
                }
            }
        }
        eprintln!("{cut_by_plain} renders were cut by the advance box");
    }

    #[test]
    fn text_without_overflow_is_the_size_it_was() {
        let mut r = renderer().lock().unwrap();
        let spec = spec(16.0);
        let plain = r.render("Hello", &spec, 400, Rgba::rgb(255, 255, 255)).unwrap();
        let inked = r.render_inked("Hello", &spec, 400, Rgba::rgb(255, 255, 255)).unwrap();
        assert_eq!(inked.advance, (plain.width, plain.height));
        assert_eq!(alpha_total(&inked.image), glyph_alpha_total(&mut r));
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
