//! Match patterns of the rule tables: a regular expression matched against the whole value
//! (contract EFX §0.1 L7, §2.3).
//!
//! `app_id = "kitty"` is the regular expression `^(?:kitty)$`, so a plain word means exactly that
//! word and `"org\\.mozilla\\..*"` means a prefix; the match is case-sensitive unless the pattern
//! says `(?i)`. The anchors are added around the user's text as `\A(?:…)\z`, which no inline flag
//! (`(?m)`) can loosen, and the user's text is compiled alone first so that an unbalanced group
//! (`a)|(b`) is an error and cannot escape the wrapper. The regex crate matches in time linear in
//! the subject, so a pattern cannot stall the compositor; the limits below bound the compile cost
//! and the work of one evaluation (a rule is a handful of matches against short strings).
//!
//! A [`PatternList`] is any-of. Both types read a single string where a list is allowed and
//! serialise as the file would write them (a one-element list as the bare string), so `config-get`
//! reads back as written.

use std::fmt;

use regex::{Error as RegexError, Regex, RegexBuilder};
use serde::{
    de::{self, SeqAccess, Visitor},
    ser::SerializeSeq,
    Deserialize, Deserializer, Serialize, Serializer,
};

/// The longest pattern, in bytes of its source.
pub const MAX_PATTERN_BYTES: usize = 512;
/// The most patterns one field may list.
pub const MAX_PATTERNS: usize = 16;
/// The compiled size one pattern may reach, in bytes (the regex crate's default is 10 MiB).
pub const SIZE_LIMIT: usize = 64 * 1024;

/// One compiled pattern and the text it was written as.
#[derive(Clone)]
pub struct Pattern {
    source: String,
    regex: Regex,
}

impl Pattern {
    /// Compiles `source` for whole-value matching, or says in one line why it cannot.
    pub fn new(source: &str) -> Result<Pattern, String> {
        if source.len() > MAX_PATTERN_BYTES {
            return Err(format!(
                "pattern of {} bytes is over the limit of {MAX_PATTERN_BYTES}",
                source.len()
            ));
        }
        let compile = |text: &str| RegexBuilder::new(text).size_limit(SIZE_LIMIT).build();
        // The bare text first: its errors talk about what the user wrote, and a stray `)` cannot
        // close the wrapping group below.
        compile(source).map_err(|err| format!("invalid pattern {source:?}: {}", explain(&err)))?;
        let regex = compile(&format!(r"\A(?:{source})\z"))
            .map_err(|err| format!("invalid pattern {source:?}: {}", explain(&err)))?;
        Ok(Pattern {
            source: source.to_owned(),
            regex,
        })
    }

    /// Whether the whole of `value` matches.
    pub fn is_match(&self, value: &str) -> bool {
        self.regex.is_match(value)
    }

    /// The pattern as written.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The pattern with its implied anchors, as `--check-config` shows it (`^(?:kitty)$`).
    pub fn anchored(&self) -> String {
        format!("^(?:{})$", self.source)
    }
}

/// The regex crate's message without its multi-line rendering of the pattern and the caret: the
/// last `error:` line of a syntax error, the error's own text otherwise.
fn explain(err: &RegexError) -> String {
    match err {
        RegexError::Syntax(text) => text
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("error: "))
            .unwrap_or(text)
            .trim()
            .to_owned(),
        RegexError::CompiledTooBig(_) => format!("too complex (compiles to over {} KiB)", SIZE_LIMIT / 1024),
        other => other.to_string(),
    }
}

impl fmt::Debug for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pattern({:?})", self.source)
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Pattern) -> bool {
        self.source == other.source
    }
}

impl Serialize for Pattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.source)
    }
}

impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Pattern, D::Error> {
        let source = String::deserialize(deserializer)?;
        Pattern::new(&source).map_err(de::Error::custom)
    }
}

/// Any-of: a value matches when one of the patterns does. Never empty.
#[derive(Clone, Debug, PartialEq)]
pub struct PatternList(Vec<Pattern>);

impl PatternList {
    /// A list of one pattern.
    pub fn one(source: &str) -> Result<PatternList, String> {
        Ok(PatternList(vec![Pattern::new(source)?]))
    }

    /// A list, for a test or a caller that builds rules in code.
    pub fn new(sources: &[&str]) -> Result<PatternList, String> {
        PatternList::from_patterns(
            sources
                .iter()
                .map(|source| Pattern::new(source))
                .collect::<Result<_, _>>()?,
        )
    }

    fn from_patterns(patterns: Vec<Pattern>) -> Result<PatternList, String> {
        if patterns.is_empty() {
            return Err("an empty list matches nothing: list at least one pattern or leave the key out".to_owned());
        }
        if patterns.len() > MAX_PATTERNS {
            return Err(format!(
                "{} patterns are over the limit of {MAX_PATTERNS} per key",
                patterns.len()
            ));
        }
        Ok(PatternList(patterns))
    }

    /// Whether the whole of `value` matches any pattern.
    pub fn is_match(&self, value: &str) -> bool {
        self.0.iter().any(|pattern| pattern.is_match(value))
    }

    pub fn patterns(&self) -> &[Pattern] {
        &self.0
    }

    /// `^(?:kitty)$` or `[^(?:a)$, ^(?:b)$]`, for `--check-config`.
    pub fn describe(&self) -> String {
        match self.0.as_slice() {
            [one] => one.anchored(),
            many => format!(
                "[{}]",
                many.iter().map(Pattern::anchored).collect::<Vec<_>>().join(", ")
            ),
        }
    }
}

impl Serialize for PatternList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => {
                let mut seq = serializer.serialize_seq(Some(many.len()))?;
                for pattern in many {
                    seq.serialize_element(pattern)?;
                }
                seq.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for PatternList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<PatternList, D::Error> {
        struct Reader;
        impl<'de> Visitor<'de> for Reader {
            type Value = PatternList;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a pattern or a list of patterns")
            }

            fn visit_str<E: de::Error>(self, source: &str) -> Result<PatternList, E> {
                PatternList::one(source).map_err(E::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PatternList, A::Error> {
                let mut patterns = Vec::new();
                while let Some(pattern) = seq.next_element::<Pattern>()? {
                    // Stop reading at the limit: a hostile array costs the limit, not its length.
                    if patterns.len() == MAX_PATTERNS {
                        return Err(de::Error::custom(format!(
                            "more than {MAX_PATTERNS} patterns in one key"
                        )));
                    }
                    patterns.push(pattern);
                }
                PatternList::from_patterns(patterns).map_err(de::Error::custom)
            }
        }
        deserializer.deserialize_any(Reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(source: &str, value: &str) -> bool {
        Pattern::new(source).unwrap().is_match(value)
    }

    #[test]
    fn a_plain_word_matches_the_whole_value() {
        assert!(matches("kitty", "kitty"));
        assert!(!matches("kitty", "kitty-2"));
        assert!(!matches("kitty", "xkitty"));
        assert!(!matches("kitty", ""));
        assert!(matches("", ""));
        assert_eq!(Pattern::new("kitty").unwrap().anchored(), "^(?:kitty)$");
    }

    #[test]
    fn regular_expressions_are_whole_value_and_case_sensitive() {
        assert!(matches(r"org\.mozilla\..*", "org.mozilla.firefox"));
        assert!(!matches(r"org\.mozilla\..*", "x.org.mozilla.firefox"));
        assert!(matches("a|b", "b"));
        assert!(!matches("a|b", "ab"), "alternation stays inside the anchors");
        assert!(!matches("Kitty", "kitty"));
        assert!(matches("(?i)Kitty", "kITTY"));
        assert!(matches(r"\d+", "42"), "unicode-perl classes are available");
        assert!(!matches(r"foo.*", "foo\nbar"), "`.` does not cross a newline");
    }

    #[test]
    fn a_multiline_flag_cannot_loosen_the_anchors() {
        assert!(!matches("(?m)a", "a\nb"));
        assert!(!matches("(?m)^a$", "b\na\nc"));
    }

    #[test]
    fn a_stray_parenthesis_cannot_escape_the_wrapper() {
        let err = Pattern::new("a)|(b").unwrap_err();
        assert!(err.starts_with("invalid pattern \"a)|(b\": "), "{err}");
    }

    #[test]
    fn errors_are_one_line() {
        let err = Pattern::new("(").unwrap_err();
        assert_eq!(err, "invalid pattern \"(\": unclosed group");
        let err = Pattern::new("[").unwrap_err();
        assert!(!err.contains('\n') && err.contains("unclosed character class"), "{err}");
    }

    #[test]
    fn the_size_limits_hold() {
        assert!(Pattern::new(&"a".repeat(MAX_PATTERN_BYTES)).is_ok());
        let err = Pattern::new(&"a".repeat(MAX_PATTERN_BYTES + 1)).unwrap_err();
        assert!(err.contains("513 bytes"), "{err}");
        // Small source, enormous program: bounded by the compiled-size limit.
        let err = Pattern::new(r"(\w{100}){100}").unwrap_err();
        assert!(
            err.contains("too complex") || err.contains("too big") || err.contains("limit"),
            "{err}"
        );
    }

    #[test]
    fn lists_are_any_of_and_bounded() {
        let list = PatternList::new(&["a", "b.*"]).unwrap();
        assert!(list.is_match("a") && list.is_match("bcd") && !list.is_match("c"));
        assert_eq!(list.describe(), "[^(?:a)$, ^(?:b.*)$]");
        assert!(PatternList::new(&[]).unwrap_err().contains("empty list"));
        let many = vec!["a"; MAX_PATTERNS + 1];
        assert!(PatternList::new(&many).unwrap_err().contains("17 patterns"));
        assert!(PatternList::new(&many[..MAX_PATTERNS]).is_ok());
    }

    #[test]
    fn serde_reads_a_string_or_a_list_and_writes_what_it_read() {
        let one: PatternList = serde_json::from_str("\"kitty\"").unwrap();
        assert_eq!(serde_json::to_string(&one).unwrap(), "\"kitty\"");
        let two: PatternList = serde_json::from_str(r#"["a","b"]"#).unwrap();
        assert_eq!(serde_json::to_string(&two).unwrap(), r#"["a","b"]"#);
        let single: PatternList = serde_json::from_str(r#"["a"]"#).unwrap();
        assert_eq!(serde_json::to_string(&single).unwrap(), "\"a\"");
        assert_eq!(single, serde_json::from_str("\"a\"").unwrap());
        assert!(serde_json::from_str::<PatternList>("[]").is_err());
        assert!(serde_json::from_str::<PatternList>("3").is_err());
        assert!(serde_json::from_str::<PatternList>("\"(\"").is_err());
        let huge = format!("[{}]", vec!["\"a\""; 1000].join(","));
        assert!(serde_json::from_str::<PatternList>(&huge)
            .unwrap_err()
            .to_string()
            .contains("more than 16"));
    }
}
