//! Notification body markup (the Desktop Notifications specification §"Markup", 01 §7.3.3,
//! contract A9): the helper is the only place it is parsed. Skarn receives [`RichText`] spans
//! already within 01 §5.7's bounds, checks them and draws them; it never sees a tag.
//!
//! What is kept: `<b>`, `<i>`, `<u>` (and their HTML twins `<strong>`, `<em>`) as span styles,
//! `<a href="…">` as a link when the target is `http`, `https` or `mailto` (anything else keeps its
//! text and loses the link), and an `<img>`'s `alt` text (the image itself is dropped: the server
//! does not advertise `body-images`, which would mean fetching what a sender names). Every other
//! tag is stripped with its content kept, comments and processing instructions go whole, and the
//! five XML entities, `&nbsp;` and numeric references are decoded.
//!
//! Senders are careless: plenty send plain text with a bare `<` or `&` in it (`a < b`, `Tom &
//! Jerry`). A `<` that does not start a well-formed tag, and an `&` that does not start a known
//! entity, are text. Nothing here can fail or panic, whatever the input ([`fuzzing::markup`]).
//!
//! **The property the fuzz target checks:** the text of the spans is always a subsequence of the
//! input with its entities decoded ([`decode_entities`] over the whole input): parsing only ever
//! drops characters, it never invents one. Control characters other than new lines and tabs are
//! dropped (they would draw as boxes, or reorder the line).

use std::borrow::Cow;

use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{RichText, Span};

/// The longest entity reference looked at, `&` and `;` included (`&#x10FFFF;` is 10).
const MAX_ENTITY: usize = 12;

/// Parses a notification body into spans within 01 §5.7's bounds: at most [`bounds::NOTIF_BODY`]
/// bytes of text (cut at a character boundary), [`bounds::NOTIF_SPANS`] spans (the text beyond
/// the last one joins it) and [`bounds::NOTIF_LINKS`] links of at most [`bounds::NOTIF_LINK`]
/// bytes (a link beyond those keeps its text, without the link).
pub fn parse(markup: &str) -> RichText {
    let mut out = Builder::default();
    let mut style = Style::default();
    let bytes = markup.as_bytes();
    let mut text_start = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'<' {
            at += 1;
            continue;
        }
        let Some((tag, end)) = tag(markup, at) else {
            at += 1;
            continue;
        };
        out.text(&markup[text_start..at], &style);
        match tag {
            Tag::Open { name, attrs } => match name.as_str() {
                "b" | "strong" => style.bold += 1,
                "i" | "em" => style.italic += 1,
                "u" => style.underline += 1,
                "a" => {
                    let href = attribute(attrs, "href").map(|href| decode_entities(&href).trim().to_owned());
                    style.links.push(href.filter(|href| allowed_link(href)));
                }
                "img" => {
                    if let Some(alt) = attribute(attrs, "alt") {
                        out.text(&alt, &style);
                    }
                }
                _ => {}
            },
            Tag::Close { name } => match name.as_str() {
                "b" | "strong" => style.bold = style.bold.saturating_sub(1),
                "i" | "em" => style.italic = style.italic.saturating_sub(1),
                "u" => style.underline = style.underline.saturating_sub(1),
                "a" => {
                    style.links.pop();
                }
                _ => {}
            },
            Tag::Other => {}
        }
        at = end;
        text_start = end;
    }
    out.text(&markup[text_start..], &style);
    out.finish()
}

/// Whether a link may be offered: `http`, `https` and `mailto` only (01 §7.3.3), within
/// [`bounds::NOTIF_LINK`], with no white space or control character in it.
pub fn allowed_link(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let scheme_ok = ["http", "https", "mailto"]
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed));
    scheme_ok
        && !rest.is_empty()
        && url.len() <= bounds::NOTIF_LINK
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Replaces entity references with their characters: `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`,
/// `&nbsp;` and `&#NNN;`/`&#xHH;` (a valid scalar value other than NUL). Anything else, a bare `&`
/// included, stays as it is.
pub fn decode_entities(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        match entity(rest) {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The character an entity reference at the start of `text` (which starts with `&`) stands for,
/// and the reference's length.
fn entity(text: &str) -> Option<(char, usize)> {
    let body = &text[1..];
    // The name runs up to `;` over letters, digits and `#`: a `<`, a space or anything else ends
    // it, so a reference never spans a tag.
    let len = body
        .bytes()
        .take(MAX_ENTITY)
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'#'))?;
    if body.as_bytes()[len] != b';' {
        return None;
    }
    let name = &body[..len];
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        _ => {
            let number = name.strip_prefix('#')?;
            let value = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(value).filter(|c| *c != '\0')?
        }
    };
    Some((c, len + 2))
}

/// A tag the parser recognised.
enum Tag<'a> {
    Open {
        name: String,
        attrs: &'a str,
    },
    Close {
        name: String,
    },
    /// A comment, a processing instruction or a declaration: dropped whole.
    Other,
}

/// The tag starting at `at` (a `<`) and the index just past it, or `None` when what follows is
/// not a well-formed tag (the `<` is then text).
fn tag(markup: &str, at: usize) -> Option<(Tag<'_>, usize)> {
    let rest = &markup[at + 1..];
    if let Some(comment) = rest.strip_prefix("!--") {
        let end = comment.find("-->")?;
        return Some((Tag::Other, at + 4 + end + 3));
    }
    if rest.starts_with(['!', '?']) {
        let end = rest.find('>')?;
        return Some((Tag::Other, at + 1 + end + 1));
    }
    let (closing, body) = match rest.strip_prefix('/') {
        Some(body) => (true, body),
        None => (false, rest),
    };
    if !body.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let name_len = body
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == ':'))
        .unwrap_or(body.len());
    let name = body[..name_len].to_ascii_lowercase();
    let after_name = &body[name_len..];
    // What follows the name is white space, `/`, `>` or attributes; `<b3>` or `<a<b>` is text.
    if !after_name.starts_with(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>') {
        return None;
    }
    let close = closing_bracket(after_name)?;
    let end = at + 1 + usize::from(closing) + name_len + close + 1;
    let tag = if closing {
        Tag::Close { name }
    } else {
        Tag::Open {
            name,
            attrs: &after_name[..close],
        }
    };
    Some((tag, end))
}

/// The index of the `>` that ends a tag's attributes, skipping quoted values; `None` when the tag
/// never ends, or another `<` comes first outside quotes (the first `<` was then text).
fn closing_bracket(attrs: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in attrs.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            (None, '<') => return None,
            (None, _) => {}
        }
    }
    None
}

/// The value of attribute `wanted` in a tag's attribute text, entities decoded; `None` when the
/// tag does not have it.
fn attribute(attrs: &str, wanted: &str) -> Option<String> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let name_len = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = &rest[..name_len];
        rest = rest[name_len..].trim_start();
        let value = if let Some(after) = rest.strip_prefix('=') {
            let after = after.trim_start();
            match after.chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let inner = &after[1..];
                    let end = inner.find(q).unwrap_or(inner.len());
                    rest = inner.get(end + 1..).unwrap_or("");
                    &inner[..end]
                }
                _ => {
                    let end = after.find(|c: char| c.is_ascii_whitespace()).unwrap_or(after.len());
                    rest = &after[end..];
                    &after[..end]
                }
            }
        } else {
            ""
        };
        // Every turn consumes a name or, for a stray `=`, the `=` and a value: the loop ends.
        if name_len > 0 && name.eq_ignore_ascii_case(wanted) {
            return Some(decode_entities(value).into_owned());
        }
    }
}

/// The style in force: counts, so that `<b><b>x</b>y</b>` keeps `y` bold, and the open links,
/// innermost last (`None` for an `<a>` whose target is refused).
#[derive(Default)]
struct Style {
    bold: u32,
    italic: u32,
    underline: u32,
    links: Vec<Option<String>>,
}

/// Collects spans within the bounds.
#[derive(Default)]
struct Builder {
    spans: Vec<Span>,
    links: Vec<String>,
    len: usize,
}

impl Builder {
    /// Appends `raw` (entities not yet decoded) in `style`.
    fn text(&mut self, raw: &str, style: &Style) {
        if raw.is_empty() || self.len >= bounds::NOTIF_BODY {
            return;
        }
        let decoded = decode_entities(raw);
        let mut text: String = decoded.chars().filter(|c| !unwanted(*c)).collect();
        let room = bounds::NOTIF_BODY - self.len;
        if text.len() > room {
            let mut cut = room;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        if text.is_empty() {
            return;
        }
        self.len += text.len();
        let link = style.links.last().cloned().flatten().and_then(|url| self.link(url));
        let span = Span {
            text,
            bold: style.bold > 0,
            italic: style.italic > 0,
            underline: style.underline > 0,
            link,
        };
        let full = self.spans.len() >= bounds::NOTIF_SPANS;
        match self.spans.last_mut() {
            Some(last) if full || same_style(last, &span) => {
                last.text.push_str(&span.text);
            }
            _ => self.spans.push(span),
        }
    }

    /// The index of `url` among the links, added if there is room.
    fn link(&mut self, url: String) -> Option<u16> {
        if let Some(index) = self.links.iter().position(|known| *known == url) {
            return u16::try_from(index).ok();
        }
        if self.links.len() >= bounds::NOTIF_LINKS {
            return None;
        }
        self.links.push(url);
        u16::try_from(self.links.len() - 1).ok()
    }

    fn finish(self) -> RichText {
        RichText {
            spans: self.spans,
            links: self.links,
        }
    }
}

fn same_style(a: &Span, b: &Span) -> bool {
    a.bold == b.bold && a.italic == b.italic && a.underline == b.underline && a.link == b.link
}

/// Characters dropped from the text: controls other than new lines and tabs, and the
/// bidirectional overrides and isolates, which would let a sender reorder what is drawn after
/// them.
fn unwanted(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t') || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` fit for a plain field (an app name, a summary, an action's label): the characters
/// [`parse`] drops dropped, cut to `max` bytes at a character boundary.
pub fn clean(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    for c in text.chars().filter(|c| !unwanted(*c)) {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// The text of `rich`'s spans, joined.
pub fn plain(rich: &RichText) -> String {
    rich.spans.iter().map(|span| span.text.as_str()).collect()
}

/// The body of the `markup` fuzz target (`panel-helper/fuzz`), which the tests also run over
/// mutated fixtures on machines without `cargo fuzz`.
pub mod fuzzing {
    use skarn_panel_proto::common::Validate;

    use super::{decode_entities, parse, plain};

    /// Parses `data` (as UTF-8, lossily) and checks the parser's promises: the result is within
    /// 01 §5.7's bounds (Skarn would call a violation a protocol error), and its text is a
    /// subsequence of the input with its entities decoded. Panics when either is broken, which is
    /// what the fuzzer looks for. Returns the text's length.
    pub fn markup(data: &[u8]) -> usize {
        let input = String::from_utf8_lossy(data);
        let rich = parse(&input);
        if let Err(err) = rich.validate() {
            panic!("the parsed markup breaks a bound: {err:?}");
        }
        let text = plain(&rich);
        let decoded = decode_entities(&input);
        let mut source = decoded.chars();
        for c in text.chars() {
            assert!(
                source.any(|s| s == c),
                "the parsed text is not a subsequence of the input"
            );
        }
        text.len()
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::common::Validate;

    use super::*;

    fn span(text: &str) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }

    fn bold(text: &str) -> Span {
        Span {
            bold: true,
            ..span(text)
        }
    }

    /// The fixtures of 01 §14.2 HLP.3: what real senders send, and what they get.
    #[test]
    fn fixtures() {
        let cases: Vec<(&str, Vec<Span>, Vec<&str>)> = vec![
            ("plain text", vec![span("plain text")], vec![]),
            ("<b>Bold</b> and not", vec![bold("Bold"), span(" and not")], vec![]),
            (
                "<i>it</i><u>under</u>",
                vec![
                    Span {
                        italic: true,
                        ..span("it")
                    },
                    Span {
                        underline: true,
                        ..span("under")
                    },
                ],
                vec![],
            ),
            (
                "<b>a<i>b</i></b>",
                vec![
                    bold("a"),
                    Span {
                        italic: true,
                        ..bold("b")
                    },
                ],
                vec![],
            ),
            ("Tom &amp; Jerry &lt;3", vec![span("Tom & Jerry <3")], vec![]),
            ("Tom & Jerry", vec![span("Tom & Jerry")], vec![]),
            ("a < b > c", vec![span("a < b > c")], vec![]),
            ("1 <2 and 3<4", vec![span("1 <2 and 3<4")], vec![]),
            ("&#65;&#x42;&#0;&bogus;", vec![span("AB&#0;&bogus;")], vec![]),
            (
                "see <a href=\"https://example.org/?a=1&amp;b=2\">this</a>!",
                vec![
                    span("see "),
                    Span {
                        link: Some(0),
                        ..span("this")
                    },
                    span("!"),
                ],
                vec!["https://example.org/?a=1&b=2"],
            ),
            (
                "<a href='javascript:alert(1)'>no</a> <a href=file:///etc/passwd>nor</a>",
                vec![span("no nor")],
                vec![],
            ),
            (
                "<A HREF=\"mailto:a@b.c\">mail</A>",
                vec![Span {
                    link: Some(0),
                    ..span("mail")
                }],
                vec!["mailto:a@b.c"],
            ),
            (
                "<img src=\"http://tracker/x.png\" alt=\"[cat]\"/> meow",
                vec![span("[cat] meow")],
                vec![],
            ),
            ("<img src='x'>", vec![], vec![]),
            (
                "<font color=\"red\">red</font><span>x</span><br/>y",
                vec![span("redxy")],
                vec![],
            ),
            ("a<!-- hidden <b> -->b<?pi?>c", vec![span("abc")], vec![]),
            ("unclosed <b", vec![span("unclosed <b")], vec![]),
            ("<b>unterminated bold", vec![bold("unterminated bold")], vec![]),
            ("</b>stray close", vec![span("stray close")], vec![]),
            ("line\none\u{7}\r\ttab", vec![span("line\none\ttab")], vec![]),
            ("\u{202e}evil", vec![span("evil")], vec![]),
            ("<b title=\"a>b\">q</b>", vec![bold("q")], vec![]),
        ];
        for (input, spans, links) in cases {
            let rich = parse(input);
            assert_eq!(rich.spans, spans, "{input:?}");
            assert_eq!(rich.links, links, "{input:?}");
            fuzzing::markup(input.as_bytes());
        }
    }

    #[test]
    fn links_are_shared_and_bounded() {
        let body: String = (0..40)
            .map(|i| format!("<a href=\"https://x.org/{}\">{i}</a> ", i % 35))
            .collect();
        let rich = parse(&body);
        assert_eq!(rich.links.len(), bounds::NOTIF_LINKS);
        assert!(rich.validate().is_ok());
        // Link 0 is used twice (i = 0 and i = 35).
        let zero: Vec<&Span> = rich.spans.iter().filter(|span| span.link == Some(0)).collect();
        assert_eq!(zero.len(), 2);
        let long = format!("<a href=\"https://x.org/{}\">long</a>", "y".repeat(bounds::NOTIF_LINK));
        let rich = parse(&long);
        assert!(rich.links.is_empty());
        assert_eq!(plain(&rich), "long");
    }

    #[test]
    fn text_and_spans_are_bounded() {
        let long = "é".repeat(bounds::NOTIF_BODY);
        let rich = parse(&long);
        assert!(plain(&rich).len() <= bounds::NOTIF_BODY);
        assert!(plain(&rich).len() > bounds::NOTIF_BODY - 2);
        let many: String = (0..2000).map(|i| if i % 2 == 0 { "<b>x</b>" } else { "y" }).collect();
        let rich = parse(&many);
        assert_eq!(rich.spans.len(), bounds::NOTIF_SPANS);
        assert_eq!(plain(&rich).len(), 2000, "the text beyond the last span joins it");
        assert!(rich.validate().is_ok());
    }

    #[test]
    fn clean_fields_are_bounded() {
        assert_eq!(clean("a\u{7}b\u{202e}c", 10), "abc");
        assert_eq!(clean("ééé", 5), "éé");
        assert_eq!(clean("line\nnext", 64), "line\nnext");
    }

    #[test]
    fn allowed_links() {
        for good in ["http://a", "HTTPS://a.org/x?y#z", "mailto:x@y.z"] {
            assert!(allowed_link(good), "{good}");
        }
        for bad in [
            "",
            "https:",
            "ftp://a",
            "javascript:x",
            "file:///x",
            "https://a b",
            "data:text/html,x",
        ] {
            assert!(!allowed_link(bad), "{bad}");
        }
    }

    /// A small xorshift, so the mutations are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// The fuzz target's body over mutated fixtures: never a panic, never a broken bound, never an
    /// invented character.
    #[test]
    fn mutated_markup_keeps_the_promises() {
        let seeds: [&[u8]; 6] = [
            b"<b>bold</b> <i>it<u>u</u></i> &amp; &lt;x&gt; &#x1F600;",
            b"<a href=\"https://example.org/a?b=1&amp;c\">link</a> <img alt='alt &quot;t&quot;' src=x>",
            b"<!-- c --><?x?><!DOCTYPE html><p class=\"a>b\">text</p>",
            b"a < b && c > d; <3 &#; &#x; &#99999999;",
            b"<a href=mailto:x@y><b><a href=http://z>nested</a></b></a>",
            "\u{202e}ünïcödé <b>ß</b>\n\t\u{7}".as_bytes(),
        ];
        let mut rng = Rng(0x6d61_726b_7570);
        let alphabet = b"<>/&;#x=\"' abiu!-?";
        for round in 0..20_000 {
            let mut data = seeds[rng.below(seeds.len())].to_vec();
            if round % 7 == 0 {
                data = (0..rng.below(200))
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect();
            }
            for _ in 0..1 + rng.below(6) {
                let len = data.len().max(1);
                match rng.below(4) {
                    0 if !data.is_empty() => data[rng.below(len)] = rng.next() as u8,
                    1 if !data.is_empty() => data.truncate(rng.below(len)),
                    2 => data.insert(rng.below(len).min(data.len()), alphabet[rng.below(alphabet.len())]),
                    _ => {
                        let from = rng.below(len).min(data.len());
                        let piece: Vec<u8> = data[from..].iter().take(8).copied().collect();
                        data.splice(from..from, piece);
                    }
                }
            }
            fuzzing::markup(&data);
        }
    }
}
