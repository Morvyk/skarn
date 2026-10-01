//! Text measurement at layout time (02 §3.4, §4.3).
//!
//! The dialogs lay out without measuring: text gets the line its style reserves and is fitted
//! into its rectangle when painted. The panel sizes things to their text (tray titles, chips,
//! menus, tooltips, the clock), so its layouts ask a [`TextMeasure`] how wide a line is.
//!
//! # Never waiting for the fonts
//!
//! The fonts load on a thread ([`Decorations::text_ready`]). Until they are there a measure
//! does not wait: it estimates (0.6 of the size per character, a monospace advance) and says so
//! ([`TextMeasure::provisional`]), and the owner lays the surface out again when the fonts
//! arrive. Estimates are never cached.
//!
//! # The guard
//!
//! Layout measures in logical pixels and the painter rasterises at the output's scale into the
//! physical width of the rectangle, whose corners are rounded separately. Advances scale
//! linearly (cosmic-text positions glyphs from unhinted shaping), but the rounding could still
//! leave the raster a pixel wider than its rectangle and shorten a label that fits, so a width is
//! `ceil(advance) + 1`: at scale `s >= 1` the rectangle is then at least `advance * s` pixels
//! wide wherever it lands.

// The panel's surfaces lay out with it (KIT.7, CMP.*).
#![allow(dead_code)]

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};

use super::{
    rect,
    text::{estimate_paragraph, line_height, LinkHit, ParagraphMetrics, RichText},
    Font, FontFamily,
};
use crate::decor::{
    text::{FontSpec, TextRenderer},
    Decorations,
};

/// How many widths a [`MeasureCache`] keeps before it starts again: a panel shows a few hundred
/// strings, and a cache that only grows would keep every title a window ever had.
const MAX_ENTRIES: usize = 4096;

/// A character's width while the fonts load, relative to the size: a monospace advance.
const ESTIMATE: f32 = 0.6;

/// How many paragraphs a [`MeasureCache`] keeps before it starts again: a popup shows a few.
const MAX_PARAGRAPHS: usize = 256;

/// What a width depends on: the text, the size (in 1/64 px), the weight and the family.
type WidthKey = (String, u32, bool, FontFamily);

/// What a paragraph's metrics depend on: a hash of the text (the entry keeps the text itself, to
/// compare), the size (in 1/64 px), the weight, the family, the width and the most lines.
type ParagraphKey = (u64, u32, bool, FontFamily, i32, u16);

/// The widths measured so far, kept by the owner of the layouts between them, and forgotten when
/// the decorations' generation (fonts and families) moves.
#[derive(Debug, Default)]
pub struct MeasureCache {
    widths: HashMap<WidthKey, f32>,
    paragraphs: HashMap<ParagraphKey, (RichText, ParagraphMetrics)>,
    generation: u64,
}

impl MeasureCache {
    /// An empty cache.
    pub fn new() -> MeasureCache {
        MeasureCache::default()
    }

    /// How many widths it holds.
    pub fn len(&self) -> usize {
        self.widths.len()
    }

    /// Whether it holds none.
    pub fn is_empty(&self) -> bool {
        self.widths.is_empty()
    }

    /// Forgets everything measured with the fonts of another generation.
    fn follow(&mut self, generation: u64) {
        if generation != self.generation {
            self.widths.clear();
            self.paragraphs.clear();
            self.generation = generation;
        }
    }
}

/// Measures lines of text for one layout: the text renderer if the fonts are loaded, the cache,
/// and the family names of this generation.
pub struct TextMeasure<'a> {
    renderer: Option<&'a mut TextRenderer>,
    cache: &'a mut MeasureCache,
    /// The names of [`FontFamily::Ui`], [`FontFamily::Panel`] and [`FontFamily::Glyphs`].
    families: [Option<String>; 3],
    provisional: bool,
}

impl std::fmt::Debug for TextMeasure<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextMeasure")
            .field("ready", &self.ready())
            .field("cached", &self.cache.len())
            .field("provisional", &self.provisional)
            .finish()
    }
}

impl<'a> TextMeasure<'a> {
    /// Measures with the fonts of `deco`, never waiting for them, keeping widths in `cache`.
    pub fn new(deco: &'a mut Decorations, cache: &'a mut MeasureCache) -> TextMeasure<'a> {
        cache.follow(deco.generation());
        // Asked first: once the fonts are there it also resolves the glyphs' family.
        let ready = deco.text_ready();
        let families = [FontFamily::Ui, FontFamily::Panel, FontFamily::Glyphs].map(|family| deco.family_name(family));
        let renderer = if ready { deco.text_renderer() } else { None };
        TextMeasure {
            renderer,
            cache,
            families,
            provisional: false,
        }
    }

    /// Measures by estimate only, as while the fonts load: for tests of layouts.
    pub fn estimating(cache: &'a mut MeasureCache) -> TextMeasure<'a> {
        TextMeasure {
            renderer: None,
            cache,
            families: [None, None, None],
            provisional: false,
        }
    }

    /// Whether the fonts are loaded: when not, every width is an estimate.
    pub fn ready(&self) -> bool {
        self.renderer.is_some()
    }

    /// Whether any width measured so far was an estimate: the layout is to be done again when the
    /// fonts arrive.
    pub fn provisional(&self) -> bool {
        self.provisional
    }

    /// The width in logical pixels that one line of `text` in `font` needs to be drawn without
    /// being shortened: `ceil(advance) + 1` (see the module documentation), 0 for text of only
    /// whitespace.
    pub fn width(&mut self, text: &str, font: Font) -> i32 {
        if text.trim().is_empty() {
            return 0;
        }
        guarded(self.advance(text, font))
    }

    /// How `text` in `font` wraps at `width` logical pixels, at most `max_lines` lines (02 §4.2):
    /// its lines, their height, the widest and the links' boxes. It is measured a pixel narrower
    /// (the guard, see the module documentation), so the painter, which wraps at the rectangle's
    /// physical width, never needs more lines at any scale. While the fonts load it is an
    /// estimate without link boxes, and the layout is provisional.
    pub fn paragraph(&mut self, text: &RichText, font: Font, width: i32, max_lines: u16) -> ParagraphMetrics {
        if width <= 0 || max_lines == 0 || text.is_blank() {
            return ParagraphMetrics::default();
        }
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let key: ParagraphKey = (
            hasher.finish(),
            (font.size * 64.0).round() as u32,
            font.bold,
            font.family,
            width,
            max_lines,
        );
        if let Some((cached, metrics)) = self.cache.paragraphs.get(&key) {
            if cached == text {
                return metrics.clone();
            }
        }
        let Some(renderer) = self.renderer.as_deref_mut() else {
            self.provisional = true;
            return estimate_paragraph(text, font, width, max_lines);
        };
        let spec = FontSpec {
            family: self.families[family_index(font.family)].clone(),
            size_px: font.size,
            bold: font.bold,
        };
        let narrower = (width - 1).max(1) as u32;
        let metrics = match renderer.measure_paragraph(text, &spec, narrower, max_lines) {
            Some(paragraph) => ParagraphMetrics {
                lines: paragraph.lines as u16,
                height: paragraph.lines as i32 * line_height(font),
                width: guarded(paragraph.width).min(width),
                links: paragraph
                    .links
                    .iter()
                    .map(|link| {
                        let (x, y) = (link.x.floor() as i32, link.y.floor() as i32);
                        let (right, bottom) = ((link.x + link.w).ceil() as i32, (link.y + link.h).ceil() as i32);
                        LinkHit {
                            link: link.link,
                            rect: rect(x, y, right - x, bottom - y),
                        }
                    })
                    .collect(),
                truncated: paragraph.truncated,
            },
            None => ParagraphMetrics::default(),
        };
        if self.cache.paragraphs.len() >= MAX_PARAGRAPHS {
            self.cache.paragraphs.clear();
        }
        self.cache.paragraphs.insert(key, (text.clone(), metrics.clone()));
        metrics
    }

    /// The advance of `text` in `font`, in logical pixels, measured or estimated.
    fn advance(&mut self, text: &str, font: Font) -> f32 {
        let key: WidthKey = (
            text.to_owned(),
            (font.size * 64.0).round() as u32,
            font.bold,
            font.family,
        );
        if let Some(width) = self.cache.widths.get(&key) {
            return *width;
        }
        let Some(renderer) = self.renderer.as_deref_mut() else {
            self.provisional = true;
            return estimate(text, font);
        };
        let spec = FontSpec {
            family: self.families[family_index(font.family)].clone(),
            size_px: font.size,
            bold: font.bold,
        };
        let width = renderer.measure(text, &spec);
        if self.cache.widths.len() >= MAX_ENTRIES {
            self.cache.widths.clear();
        }
        self.cache.widths.insert(key, width);
        width
    }
}

/// Where the name of `family` is in a [`TextMeasure`]'s families.
fn family_index(family: FontFamily) -> usize {
    match family {
        FontFamily::Ui => 0,
        FontFamily::Panel => 1,
        FontFamily::Glyphs => 2,
    }
}

/// The logical width that holds an advance of `advance` wherever it lands (see the module
/// documentation).
fn guarded(advance: f32) -> i32 {
    if advance.is_finite() && advance > 0.0 {
        advance.ceil() as i32 + 1
    } else {
        0
    }
}

/// The advance of `text` while the fonts load: 0.6 of the size per character.
fn estimate(text: &str, font: Font) -> f32 {
    text.trim().chars().count() as f32 * font.size * ESTIMATE
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::*;
    use crate::{
        decor::{physical_rect, Rgba},
        ui::kit::rect,
    };

    /// One shared renderer, as the text renderer's own tests: loading the fonts takes a while.
    fn renderer() -> &'static Mutex<TextRenderer> {
        static RENDERER: OnceLock<Mutex<TextRenderer>> = OnceLock::new();
        RENDERER.get_or_init(|| Mutex::new(TextRenderer::new()))
    }

    fn font(size: f32, family: FontFamily) -> Font {
        Font {
            size,
            bold: false,
            family,
        }
    }

    #[test]
    fn estimates_while_the_fonts_load_and_never_caches_them() {
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        assert!(!measure.ready() && !measure.provisional());
        assert_eq!(measure.width("   ", font(13.0, FontFamily::Panel)), 0);
        assert!(!measure.provisional(), "nothing measured");
        // 5 characters at 13 px: 39 px, guarded.
        assert_eq!(measure.width("hello", font(13.0, FontFamily::Panel)), 40);
        assert_eq!(measure.width(" åäö ", font(10.0, FontFamily::Ui)), 19);
        assert!(measure.provisional());
        drop(measure);
        assert!(cache.is_empty());
    }

    #[test]
    fn the_guard_rounds_up_and_adds_a_pixel() {
        assert_eq!(guarded(0.0), 0);
        assert_eq!(guarded(f32::NAN), 0);
        assert_eq!(guarded(10.0), 11);
        assert_eq!(guarded(10.01), 12);
    }

    #[test]
    fn widths_are_cached_by_font_and_forgotten_with_the_generation() {
        let mut r = renderer().lock().unwrap();
        let mut cache = MeasureCache::new();
        cache.follow(1);
        let mut measure = TextMeasure {
            renderer: Some(&mut r),
            cache: &mut cache,
            families: [None, Some("monospace".into()), Some("monospace".into())],
            provisional: false,
        };
        let a = measure.width("Hello", font(13.0, FontFamily::Ui));
        if a == 0 {
            // No fonts on this machine (the text renderer's tests skip likewise).
            return;
        }
        assert!(measure.ready() && !measure.provisional());
        let b = measure.width("Hello", font(26.0, FontFamily::Ui));
        assert!(b > a, "{a} {b}");
        let _ = measure.width("Hello", font(13.0, FontFamily::Panel));
        assert_eq!(measure.width("Hello", font(13.0, FontFamily::Ui)), a);
        drop(measure);
        assert_eq!(cache.len(), 3);
        cache.follow(1);
        assert_eq!(cache.len(), 3);
        cache.follow(2);
        assert!(cache.is_empty());
    }

    #[test]
    fn paragraphs_are_measured_a_pixel_narrower_in_logical_pixels() {
        use crate::ui::kit::text::Span;

        let text = RichText {
            spans: vec![
                Span {
                    text: "Your download is ready: ".into(),
                    ..Span::default()
                },
                Span {
                    text: "open the folder".into(),
                    link: Some(0),
                    underline: true,
                    ..Span::default()
                },
                Span {
                    text: " or dismiss this notification to keep going with whatever you were doing.".into(),
                    ..Span::default()
                },
            ],
        };
        let font = font(13.0, FontFamily::Panel);
        // Estimated while the fonts load, never cached.
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let estimate = measure.paragraph(&text, font, 200, 3);
        assert!(measure.provisional() && estimate.lines == 3 && estimate.links.is_empty());
        assert_eq!(measure.paragraph(&RichText::plain(" "), font, 200, 3), ParagraphMetrics::default());
        drop(measure);
        assert!(cache.paragraphs.is_empty());

        let mut r = renderer().lock().unwrap();
        let mut measure = TextMeasure {
            renderer: Some(&mut r),
            cache: &mut cache,
            families: [None, Some("monospace".into()), None],
            provisional: false,
        };
        let metrics = measure.paragraph(&text, font, 200, 3);
        if metrics.lines == 0 {
            return; // No fonts on this machine.
        }
        assert!(!measure.provisional());
        assert_eq!(metrics.height, i32::from(metrics.lines) * 17);
        assert!(metrics.width <= 200);
        assert!(!metrics.links.is_empty() && metrics.links.iter().all(|hit| hit.link == 0));
        for hit in &metrics.links {
            assert_eq!(hit.rect.size.h, 17);
            assert!(hit.rect.loc.x >= 0 && hit.rect.loc.x + hit.rect.size.w <= 200, "{hit:?}");
        }
        // Cached, and the same answer again; another width is another entry.
        assert_eq!(measure.paragraph(&text, font, 200, 3), metrics);
        let wide = measure.paragraph(&text, font, 2000, 3);
        assert_eq!(wide.lines, 1);
        drop(measure);
        assert_eq!(cache.paragraphs.len(), 2);
        cache.follow(cache.generation + 1);
        assert!(cache.paragraphs.is_empty());
    }

    /// 02 §4.3: a width measured at layout time is never too narrow for the raster, at any of the
    /// scales and wherever the rectangle lands. The corpus is the panel's kind of strings: labels,
    /// digits, a tray title, Swedish.
    #[test]
    fn a_measured_width_never_shortens_its_text() {
        let mut r = renderer().lock().unwrap();
        let corpus = [
            "Notifications",
            "Do not disturb",
            "Clear all",
            "0123456789",
            "12:34",
            "Sat 27 Sep 2026",
            "Volume 100 %",
            "Firefox — Mozilla Firefox (Private Browsing)",
            "Skärmdump från 2026-09-27 kl. 14.05",
            "Åsa, Ödön, Ärlig",
            "WiFi 5 GHz",
            "iiiiiiiiiiiiiiiiiiiiii",
            "WWWWWWWWWWWWWWWWWWWW",
        ];
        let families = [
            (None, FontFamily::Ui),
            (Some("monospace".to_owned()), FontFamily::Panel),
            (Some("JetBrainsMono Nerd Font".to_owned()), FontFamily::Panel),
        ];
        let white = Rgba::rgb(255, 255, 255);
        for (name, family) in families {
            let mut cache = MeasureCache::new();
            let mut measure = TextMeasure {
                renderer: Some(&mut r),
                cache: &mut cache,
                families: [name.clone(), name.clone(), name.clone()],
                provisional: false,
            };
            let mut measured = Vec::new();
            for text in corpus {
                for (size, bold) in [(11.0, false), (13.0, false), (13.0, true), (16.0, true)] {
                    let font = Font { size, bold, family };
                    measured.push((text, font, measure.width(text, font)));
                }
            }
            drop(measure);
            if measured.iter().all(|(_, _, width)| *width == 0) {
                return;
            }
            for (text, font, width) in measured {
                for sf in [1.0, 1.25, 1.5, 1.75, 2.0] {
                    let spec = FontSpec {
                        family: name.clone(),
                        size_px: font.size * sf as f32,
                        bold: font.bold,
                    };
                    let whole = r.render(text, &spec, 100_000, white).expect("the corpus renders");
                    for x in 0..4 {
                        // The painter's width: both corners rounded.
                        let max = physical_rect((x, 7).into(), rect(0, 0, width, 20), sf.into()).size.w;
                        let fitted = r.render(text, &spec, max as u32, white).expect("fits");
                        assert!(
                            fitted == whole,
                            "{text:?} in {font:?} ({name:?}): {width} px at {sf} (x {x}) shortens it to {} of {} px",
                            fitted.width,
                            whole.width
                        );
                    }
                }
            }
        }
    }
}
