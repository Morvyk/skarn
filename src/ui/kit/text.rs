//! Rich text: wrapped paragraphs of styled spans, and secrets drawn as dots (02 §4.2, §4.5).
//!
//! # No parser here
//!
//! Notification bodies arrive as markup, which only the panel helper parses (contract A9): it
//! sends the spans and the link targets, bounded (01 §5.7), and Skarn checks the bounds when it
//! decodes the message. What reaches the kit is therefore already a list of [`Span`]s; this module
//! only copies them ([`RichText::from`] the helper's `RichText`) and never looks for a tag.
//! The link targets stay with the owner (the notification), which opens one only through Skarn's
//! spawn and its `http`/`https`/`mailto` allow-list: a paragraph only says which link was where.
//!
//! # Paragraphs
//!
//! A [`Prim::Paragraph`](super::Prim::Paragraph) wraps at word boundaries (or inside a word too
//! long for a line) to its rectangle's width, keeps at most `max_lines` lines and ellipsises the
//! last one it keeps when there is more ([`TextRenderer::render_paragraph`]). Layout asks
//! [`TextMeasure::paragraph`](super::measure::TextMeasure::paragraph) how many lines that is and
//! where the links are ([`ParagraphMetrics`]), so the owner can size the card and add a hit for
//! each link box. Layout measures one pixel narrower than it lays out (the guard of 02 §4.3), so a
//! paragraph painted at any scale never needs more lines than the layout reserved.
//!
//! # Secrets
//!
//! A password never becomes text the painter sees: its field draws a [`Prim::Dots`](super::Prim::Dots)
//! of the password's length, which the painter draws as one row of that many "●". So no text
//! cache, no texture key and no `Debug` output ever holds the secret itself.
//!
//! [`TextRenderer::render_paragraph`]: crate::decor::text::TextRenderer::render_paragraph

use skarn_panel_proto::panel as proto;

use super::{Font, Rect, LINE_HEIGHT_SCALE};

/// Text in styled runs: a notification body, as the helper parsed it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RichText {
    pub spans: Vec<Span>,
}

/// One run of a [`RichText`] in one style.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// The link this run is part of: an index into the owner's list of link targets. Links are
    /// drawn underlined in the link colour.
    pub link: Option<u16>,
}

impl RichText {
    /// `text` in one plain run.
    pub fn plain(text: impl Into<String>) -> RichText {
        RichText {
            spans: vec![Span {
                text: text.into(),
                ..Span::default()
            }],
        }
    }

    /// Whether there is nothing to draw: no span, or only whitespace.
    pub fn is_blank(&self) -> bool {
        self.spans.iter().all(|span| span.text.trim().is_empty())
    }

    /// The text of every run, one after the other, without the styles.
    pub fn to_plain(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// The helper's spans, copied (contract A9: bounds checked when the message was decoded, nothing
/// parsed here). The link targets are the owner's to keep: a span's `link` indexes them.
impl From<&proto::RichText> for RichText {
    fn from(text: &proto::RichText) -> RichText {
        RichText {
            spans: text
                .spans
                .iter()
                .map(|span| Span {
                    text: span.text.clone(),
                    bold: span.bold,
                    italic: span.italic,
                    underline: span.underline,
                    link: span.link,
                })
                .collect(),
        }
    }
}

/// Where one link of a paragraph is drawn on one line: the paragraph's top-left corner is the
/// origin (logical pixels). A link that wraps has a box on each of its lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkHit {
    /// The link: an index into the owner's link targets.
    pub link: u16,
    pub rect: Rect,
}

/// A paragraph laid out at a width (logical pixels).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParagraphMetrics {
    /// How many lines are drawn (at most the `max_lines` asked for; 0 for blank text).
    pub lines: u16,
    /// Their height: `lines` lines of the font's line height.
    pub height: i32,
    /// The widest line, guarded like [`TextMeasure::width`](super::measure::TextMeasure::width).
    pub width: i32,
    /// The links' boxes, line by line.
    pub links: Vec<LinkHit>,
    /// Whether text was left out: the last line drawn ends in "…".
    pub truncated: bool,
}

/// The most dots a [`Prim::Dots`](super::Prim::Dots) draws: a longer secret shows this many.
pub const MAX_DOTS: u16 = 64;

/// The character a secret's dots are drawn with.
pub const DOT: &str = "\u{25cf}";

/// The height of one line of `font`, as the text renderer draws it (logical pixels).
pub fn line_height(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// A paragraph's metrics while the fonts load: every character a monospace advance (0.6 of the
/// size, as [`TextMeasure`](super::measure::TextMeasure) estimates a line), wrapped greedily at
/// spaces or anywhere in a word longer than a line, and no link boxes.
pub fn estimate_paragraph(text: &RichText, font: Font, width: i32, max_lines: u16) -> ParagraphMetrics {
    let plain = text.to_plain();
    let plain = plain.trim();
    if plain.is_empty() || width <= 0 || max_lines == 0 {
        return ParagraphMetrics::default();
    }
    let advance = (font.size * 0.6).max(0.1);
    let per_line = ((width as f32 / advance).floor() as usize).max(1);
    let (mut lines, mut widest) = (0usize, 0usize);
    for hard in plain.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let mut used = 0usize;
        lines += 1;
        for word in hard.split(' ') {
            let len = word.chars().count();
            let need = if used == 0 { len } else { used + 1 + len };
            if need <= per_line {
                used = need;
                continue;
            }
            if used > 0 {
                widest = widest.max(used);
                lines += 1;
            }
            // A word longer than a line breaks anywhere.
            lines += (len.max(1) - 1) / per_line;
            used = len - (len.max(1) - 1) / per_line * per_line;
        }
        widest = widest.max(used);
    }
    let kept = lines.min(usize::from(max_lines));
    ParagraphMetrics {
        lines: kept as u16,
        height: kept as i32 * line_height(font),
        width: if widest == 0 {
            0
        } else {
            (widest as f32 * advance).ceil() as i32 + 1
        },
        links: Vec::new(),
        truncated: lines > kept,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::FontFamily;

    fn font() -> Font {
        Font {
            size: 10.0,
            bold: false,
            family: FontFamily::Panel,
        }
    }

    #[test]
    fn the_helpers_spans_are_copied_as_they_are() {
        let body = proto::RichText {
            spans: vec![
                proto::Span {
                    text: "<b>not a tag</b> ".into(),
                    bold: true,
                    ..proto::Span::default()
                },
                proto::Span {
                    text: "a link".into(),
                    underline: true,
                    link: Some(0),
                    ..proto::Span::default()
                },
            ],
            links: vec!["https://example.org/".into()],
        };
        let text = RichText::from(&body);
        assert_eq!(text.spans.len(), 2);
        // Nothing is parsed: what looks like markup is text.
        assert_eq!(text.spans[0].text, "<b>not a tag</b> ");
        assert!(text.spans[0].bold && !text.spans[0].italic);
        assert_eq!(text.spans[1].link, Some(0));
        assert!(text.spans[1].underline);
        assert_eq!(text.to_plain(), "<b>not a tag</b> a link");
        assert!(!text.is_blank());
        assert!(RichText::default().is_blank());
        assert!(RichText::plain(" \n\t").is_blank());
    }

    #[test]
    fn estimates_wrap_at_spaces_and_inside_long_words() {
        // 10 px: 6 px a character; 60 px hold 10.
        let metrics = estimate_paragraph(&RichText::plain("aaaa bbbb cccc"), font(), 60, 5);
        assert_eq!((metrics.lines, metrics.height, metrics.truncated), (2, 26, false));
        assert_eq!(metrics.width, 9 * 6 + 1, "\"aaaa bbbb\"");
        // A word of 25 characters takes three lines of 10.
        let long = estimate_paragraph(&RichText::plain("x".repeat(25)), font(), 60, 5);
        assert_eq!(long.lines, 3);
        // Hard breaks, and the lines kept.
        let hard = estimate_paragraph(&RichText::plain("a\nb\nc\nd"), font(), 60, 3);
        assert_eq!((hard.lines, hard.truncated), (3, true));
        assert_eq!(hard.height, 3 * line_height(font()));
        assert_eq!(
            estimate_paragraph(&RichText::plain("  "), font(), 60, 3),
            ParagraphMetrics::default()
        );
        assert_eq!(estimate_paragraph(&RichText::plain("a"), font(), 0, 3).lines, 0);
    }
}
