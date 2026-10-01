//! The helper's own desktop-entry parser (01 §7.1, the Desktop Entry Specification 1.5): groups,
//! keys, localised values, the string escapes, lists, booleans, and the `Exec` key's quoting and
//! field codes. It is the helper's rather than a crate's because the crate that exists is MPL and
//! does more than the launcher needs ([HS §11]).
//!
//! The parser is lenient where real files are sloppy (a line that is not `key=value` is skipped, a
//! repeated key keeps its first value, single quotes in `Exec` work as a shell's) and strict where
//! leniency would run the wrong program: an `Exec` whose quoting does not close, or that uses a
//! field code the specification does not list, is an error, and the entry is dropped (the
//! specification's "must not be processed").

use std::fmt;

/// The group every desktop entry starts with.
pub const MAIN_GROUP: &str = "Desktop Entry";

/// The prefix of an action's group (`[Desktop Action new-window]`).
pub const ACTION_GROUP: &str = "Desktop Action ";

// ---------------------------------------------------------------------------------------------
// Locales
// ---------------------------------------------------------------------------------------------

/// A `LC_MESSAGES` locale, `lang_COUNTRY.ENCODING@MODIFIER` with the encoding dropped: the
/// specification matches keys on the other three parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locale {
    lang: String,
    country: Option<String>,
    modifier: Option<String>,
}

impl Locale {
    /// Parses a locale name; `C`, `POSIX` and empty names have no translations (`None`).
    pub fn parse(name: &str) -> Option<Locale> {
        let name = name.trim();
        if name.is_empty() || name == "C" || name == "POSIX" || name.starts_with("C.") {
            return None;
        }
        let (rest, modifier) = match name.split_once('@') {
            Some((rest, modifier)) => (rest, Some(modifier)),
            None => (name, None),
        };
        let rest = rest.split('.').next().unwrap_or(rest);
        let (lang, country) = match rest.split_once('_') {
            Some((lang, country)) => (lang, Some(country)),
            None => (rest, None),
        };
        let part = |part: &str| (!part.is_empty()).then(|| part.to_owned());
        Some(Locale {
            lang: part(lang)?,
            country: country.and_then(part),
            modifier: modifier.and_then(part),
        })
    }

    /// The locale gettext would use for messages: the first of `LC_ALL`, `LC_MESSAGES` and `LANG`
    /// that is set and not empty.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Option<Locale> {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .find_map(|name| var(name).filter(|value| !value.trim().is_empty()))
            .and_then(|value| Locale::parse(&value))
    }

    /// The key suffixes to try, best first (the specification's order): `lang_COUNTRY@MODIFIER`,
    /// `lang_COUNTRY`, `lang@MODIFIER`, `lang`.
    pub fn candidates(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(4);
        let lang = &self.lang;
        if let (Some(country), Some(modifier)) = (&self.country, &self.modifier) {
            out.push(format!("{lang}_{country}@{modifier}"));
        }
        if let Some(country) = &self.country {
            out.push(format!("{lang}_{country}"));
        }
        if let Some(modifier) = &self.modifier {
            out.push(format!("{lang}@{modifier}"));
        }
        out.push(lang.clone());
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Files, groups and values
// ---------------------------------------------------------------------------------------------

/// Why a file is not a desktop entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Something other than a comment before the first group.
    ContentBeforeGroup,
    /// The first group is not `[Desktop Entry]`.
    NoMainGroup,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::ContentBeforeGroup => f.write_str("a key before the first group"),
            ParseError::NoMainGroup => write!(f, "the first group is not [{MAIN_GROUP}]"),
        }
    }
}

/// One `key[locale]=value` line, the value still escaped.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    key: String,
    locale: Option<String>,
    value: String,
}

/// A group of a desktop file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    entries: Vec<Entry>,
}

/// A parsed desktop file: its groups in file order, the first one `[Desktop Entry]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopFile {
    groups: Vec<Group>,
}

impl DesktopFile {
    /// Parses `text`. Comments, blank lines and lines that are not `key=value` with a valid key
    /// are skipped; of a repeated group or key, the first counts.
    pub fn parse(text: &str) -> Result<DesktopFile, ParseError> {
        let mut groups: Vec<Group> = Vec::new();
        // Whether the lines being read belong to a repeated group, which is ignored.
        let mut ignoring = false;
        for line in text.lines() {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line
                .trim_end()
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                if groups.is_empty() && name != MAIN_GROUP {
                    return Err(ParseError::NoMainGroup);
                }
                ignoring = groups.iter().any(|group| group.name == name);
                if !ignoring {
                    groups.push(Group {
                        name: name.to_owned(),
                        entries: Vec::new(),
                    });
                }
                continue;
            }
            let Some(group) = groups.last_mut() else {
                return Err(ParseError::ContentBeforeGroup);
            };
            if ignoring {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim_end();
            let (key, locale) = match key.strip_suffix(']').and_then(|key| key.split_once('[')) {
                Some((key, locale)) => (key, Some(locale)),
                None => (key, None),
            };
            let valid_key = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            if !valid_key || locale.is_some_and(str::is_empty) {
                continue;
            }
            let locale = locale.map(str::to_owned);
            if group
                .entries
                .iter()
                .any(|entry| entry.key == key && entry.locale == locale)
            {
                continue;
            }
            group.entries.push(Entry {
                key: key.to_owned(),
                locale,
                value: value.trim_start().to_owned(),
            });
        }
        if groups.is_empty() {
            return Err(ParseError::NoMainGroup);
        }
        Ok(DesktopFile { groups })
    }

    /// `[Desktop Entry]`.
    pub fn main(&self) -> &Group {
        &self.groups[0]
    }

    /// A group by its name.
    pub fn group(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|group| group.name == name)
    }

    /// The group of the action `id` (`[Desktop Action <id>]`).
    pub fn action(&self, id: &str) -> Option<&Group> {
        self.groups
            .iter()
            .find(|group| group.name.strip_prefix(ACTION_GROUP) == Some(id))
    }
}

impl Group {
    /// A key's unlocalised value, still escaped.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.key == key && entry.locale.is_none())
            .map(|entry| entry.value.as_str())
    }

    /// A key's value for `locale`: the best of the locale's candidates, else the unlocalised
    /// one; still escaped.
    fn raw_localised(&self, key: &str, locale: Option<&Locale>) -> Option<&str> {
        if let Some(locale) = locale {
            for candidate in locale.candidates() {
                let found = self
                    .entries
                    .iter()
                    .find(|entry| entry.key == key && entry.locale.as_deref() == Some(candidate.as_str()));
                if let Some(entry) = found {
                    return Some(&entry.value);
                }
            }
        }
        self.raw(key)
    }

    /// A `string` or `iconstring` value, unescaped.
    pub fn string(&self, key: &str) -> Option<String> {
        self.raw(key).map(unescape)
    }

    /// A `localestring` value for `locale`, unescaped.
    pub fn locale_string(&self, key: &str, locale: Option<&Locale>) -> Option<String> {
        self.raw_localised(key, locale).map(unescape)
    }

    /// A list of strings (`a;b;c;`), unescaped; empty items are dropped.
    pub fn list(&self, key: &str) -> Vec<String> {
        self.raw(key).map(split_list).unwrap_or_default()
    }

    /// A localised list of strings for `locale`.
    pub fn locale_list(&self, key: &str, locale: Option<&Locale>) -> Vec<String> {
        self.raw_localised(key, locale).map(split_list).unwrap_or_default()
    }

    /// A boolean: `true` only for `true` (the specification's only true value; `1` is accepted
    /// as older files use it).
    pub fn boolean(&self, key: &str) -> bool {
        self.raw(key).is_some_and(|value| matches!(value.trim(), "true" | "1"))
    }
}

/// Undoes the string escapes `\s`, `\n`, `\t`, `\r` and `\\`; any other backslash is kept, as the
/// `Exec` quoting that comes after needs it (`\"`, `\$`).
pub fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Splits a list at the semicolons not escaped as `\;`, and unescapes each item.
fn split_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut item = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(';') => item.push(';'),
                Some(other) => {
                    item.push('\\');
                    item.push(other);
                }
                None => item.push('\\'),
            },
            ';' => items.push(std::mem::take(&mut item)),
            _ => item.push(c),
        }
    }
    items.push(item);
    items
        .into_iter()
        .map(|item| unescape(item.trim()))
        .filter(|item| !item.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Exec
// ---------------------------------------------------------------------------------------------

/// Why an `Exec` value cannot be run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// A double or single quote that does not close.
    UnclosedQuote,
    /// A backslash at the very end.
    TrailingBackslash,
    /// `%` followed by a character that is not a field code of the specification, or by nothing.
    UnknownFieldCode(Option<char>),
    /// Nothing to run once the field codes are expanded.
    Empty,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::UnclosedQuote => f.write_str("a quote does not close"),
            ExecError::TrailingBackslash => f.write_str("a backslash at the end"),
            ExecError::UnknownFieldCode(Some(code)) => write!(f, "unknown field code %{code}"),
            ExecError::UnknownFieldCode(None) => f.write_str("a % at the end"),
            ExecError::Empty => f.write_str("nothing to run"),
        }
    }
}

/// A piece of an argument: text as it is, or a field code.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    Code(char),
}

/// An argument before its field codes are expanded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Arg {
    pieces: Vec<Piece>,
    /// Whether any part of it was quoted: a quoted argument that expands to nothing is kept (it
    /// was written as `""`).
    quoted: bool,
}

impl Arg {
    fn text(&mut self, c: char) {
        match self.pieces.last_mut() {
            Some(Piece::Text(text)) => text.push(c),
            _ => self.pieces.push(Piece::Text(c.to_string())),
        }
    }
}

/// The field codes the specification lists, the deprecated ones included (they expand to
/// nothing).
const FIELD_CODES: &str = "fFuUickdDnNvm%";

/// Splits an unescaped `Exec` value into arguments: whitespace separates them, double quotes
/// quote (with `\"`, `` \` ``, `\$` and `\\` escaped inside), single quotes quote as in a shell
/// (lenient: the specification reserves them, but files use them and GLib accepts them), and a
/// backslash outside quotes takes the next character literally.
fn split_exec(exec: &str) -> Result<Vec<Arg>, ExecError> {
    let mut args = Vec::new();
    let mut chars = exec.chars().peekable();
    loop {
        while chars.next_if(|c| matches!(c, ' ' | '\t' | '\n')).is_some() {}
        if chars.peek().is_none() {
            return Ok(args);
        }
        let mut arg = Arg::default();
        while let Some(c) = chars.next_if(|c| !matches!(c, ' ' | '\t' | '\n')) {
            match c {
                '"' => {
                    arg.quoted = true;
                    loop {
                        match chars.next().ok_or(ExecError::UnclosedQuote)? {
                            '"' => break,
                            '\\' => match chars.next().ok_or(ExecError::UnclosedQuote)? {
                                escaped @ ('"' | '`' | '$' | '\\') => arg.text(escaped),
                                other => {
                                    arg.text('\\');
                                    arg.text(other);
                                }
                            },
                            '%' => arg.pieces.push(Piece::Code(field_code(chars.next())?)),
                            other => arg.text(other),
                        }
                    }
                }
                '\'' => {
                    arg.quoted = true;
                    loop {
                        match chars.next().ok_or(ExecError::UnclosedQuote)? {
                            '\'' => break,
                            '%' => arg.pieces.push(Piece::Code(field_code(chars.next())?)),
                            other => arg.text(other),
                        }
                    }
                }
                '\\' => arg.text(chars.next().ok_or(ExecError::TrailingBackslash)?),
                '%' => arg.pieces.push(Piece::Code(field_code(chars.next())?)),
                other => arg.text(other),
            }
        }
        args.push(arg);
    }
}

fn field_code(code: Option<char>) -> Result<char, ExecError> {
    match code {
        Some(code) if FIELD_CODES.contains(code) => Ok(code),
        other => Err(ExecError::UnknownFieldCode(other)),
    }
}

/// What the field codes of an `Exec` expand to when it is launched without files.
#[derive(Clone, Copy, Debug, Default)]
pub struct Expansion<'a> {
    /// `Icon=`, for `%i`.
    pub icon: Option<&'a str>,
    /// The translated `Name=`, for `%c`.
    pub name: &'a str,
    /// The desktop file's path, for `%k`.
    pub path: &'a str,
}

/// Expands an `Exec` value (still escaped as the file has it) into an argv for a launch without
/// files (01 §6.3.1): the file codes (`%f %F %u %U`) and the deprecated ones go, `%i` becomes
/// `--icon <Icon>` (nothing without an icon), `%c` the name, `%k` the path, `%%` a `%`. An argument
/// that was only file codes disappears; one that is quoted stays even when empty.
pub fn expand_exec(exec: &str, with: &Expansion<'_>) -> Result<Vec<String>, ExecError> {
    let args = split_exec(&unescape(exec))?;
    let mut argv = Vec::with_capacity(args.len());
    for arg in args {
        if let [Piece::Code('i')] = arg.pieces.as_slice() {
            if let Some(icon) = with.icon.filter(|icon| !icon.is_empty()) {
                argv.push("--icon".to_owned());
                argv.push(icon.to_owned());
            }
            continue;
        }
        let mut out = String::new();
        for piece in &arg.pieces {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Code('%') => out.push('%'),
                Piece::Code('i') => out.push_str(with.icon.unwrap_or("")),
                Piece::Code('c') => out.push_str(with.name),
                Piece::Code('k') => out.push_str(with.path),
                // The file codes without files, and the deprecated codes.
                Piece::Code(_) => {}
            }
        }
        if !out.is_empty() || arg.quoted {
            argv.push(out);
        }
    }
    if argv.first().is_none_or(|program| program.is_empty()) {
        return Err(ExecError::Empty);
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIREFOX: &str = "\
# A comment
[Desktop Entry]
Version=1.0
Type=Application
Name=Firefox
Name[sv]=Firefox svenska
Name[sv_SE]=Firefox Sverige
Name[de@euro]=Firefox Euro
Name = second one is ignored
GenericName=Web Browser
Comment=Browse the\\sWorld\\nand more
Keywords=Internet;WWW;Browser\\;Web;;
Keywords[sv]=Webb;Surfa;
Exec=firefox %u
Icon=firefox
Categories=Network;WebBrowser;
Terminal=false
Actions=new-window;new-private-window;
not a key value line
Bad Key=ignored

[Desktop Action new-window]
Name=New Window
Name[sv]=Nytt fönster
Exec=firefox --new-window %u

[Desktop Action new-private-window]
Name=New Private Window
Exec=firefox --private-window %u

[Desktop Entry]
Name=A repeated group is ignored
";

    fn locale(name: &str) -> Locale {
        Locale::parse(name).unwrap()
    }

    #[test]
    fn locales_parse_and_order_their_candidates() {
        assert_eq!(Locale::parse("C"), None);
        assert_eq!(Locale::parse("POSIX"), None);
        assert_eq!(Locale::parse("C.UTF-8"), None);
        assert_eq!(Locale::parse(""), None);
        assert_eq!(
            locale("sv_SE.UTF-8@euro").candidates(),
            ["sv_SE@euro", "sv_SE", "sv@euro", "sv"]
        );
        assert_eq!(locale("en_SE.UTF-8").candidates(), ["en_SE", "en"]);
        assert_eq!(locale("de@euro").candidates(), ["de@euro", "de"]);
        assert_eq!(locale("fi").candidates(), ["fi"]);
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert_eq!(
            Locale::from_vars(vars(&[("LANG", "de_DE.UTF-8"), ("LC_MESSAGES", "sv_SE.UTF-8")])),
            Some(locale("sv_SE"))
        );
        assert_eq!(
            Locale::from_vars(vars(&[("LC_ALL", "C"), ("LC_MESSAGES", "sv_SE")])),
            None,
            "LC_ALL wins, even as C"
        );
        assert_eq!(
            Locale::from_vars(vars(&[("LC_ALL", ""), ("LANG", "fi_FI")])),
            Some(locale("fi_FI"))
        );
    }

    #[test]
    fn values_are_localised_by_the_best_candidate() {
        let file = DesktopFile::parse(FIREFOX).unwrap();
        let main = file.main();
        assert_eq!(main.locale_string("Name", None).as_deref(), Some("Firefox"));
        assert_eq!(
            main.locale_string("Name", Some(&locale("sv_SE.UTF-8"))).as_deref(),
            Some("Firefox Sverige")
        );
        assert_eq!(
            main.locale_string("Name", Some(&locale("sv_FI"))).as_deref(),
            Some("Firefox svenska")
        );
        assert_eq!(
            main.locale_string("Name", Some(&locale("de_DE@euro"))).as_deref(),
            Some("Firefox Euro")
        );
        assert_eq!(
            main.locale_string("Name", Some(&locale("fr_FR"))).as_deref(),
            Some("Firefox")
        );
        assert_eq!(
            main.locale_string("GenericName", Some(&locale("sv_SE"))).as_deref(),
            Some("Web Browser"),
            "an untranslated key falls back"
        );
        assert_eq!(main.locale_list("Keywords", Some(&locale("sv"))), ["Webb", "Surfa"]);
    }

    #[test]
    fn strings_lists_and_booleans_unescape() {
        let file = DesktopFile::parse(FIREFOX).unwrap();
        let main = file.main();
        assert_eq!(main.string("Comment").as_deref(), Some("Browse the World\nand more"));
        assert_eq!(main.locale_list("Keywords", None), ["Internet", "WWW", "Browser;Web"]);
        assert_eq!(main.list("Categories"), ["Network", "WebBrowser"]);
        assert_eq!(main.list("Missing"), Vec::<String>::new());
        assert!(!main.boolean("Terminal"));
        assert!(!main.boolean("NoDisplay"));
        assert_eq!(main.string("Bad Key"), None);
        assert_eq!(unescape(r"a\\b\tc\qd\"), "a\\b\tc\\qd\\");
    }

    #[test]
    fn groups_actions_and_repeats() {
        let file = DesktopFile::parse(FIREFOX).unwrap();
        assert_eq!(file.main().name, MAIN_GROUP);
        assert_eq!(
            file.main().locale_string("Name", None).as_deref(),
            Some("Firefox"),
            "the first of a repeated key, not the repeated group's"
        );
        let action = file.action("new-window").unwrap();
        assert_eq!(
            action.locale_string("Name", Some(&locale("sv_SE"))).as_deref(),
            Some("Nytt fönster")
        );
        assert_eq!(action.string("Exec").as_deref(), Some("firefox --new-window %u"));
        assert!(file.action("missing").is_none());
        assert!(file.group("Desktop Action new-private-window").is_some());
    }

    #[test]
    fn files_must_start_with_the_main_group() {
        assert_eq!(
            DesktopFile::parse("[Other]\nName=x\n[Desktop Entry]\nName=y"),
            Err(ParseError::NoMainGroup)
        );
        assert_eq!(
            DesktopFile::parse("Name=x\n[Desktop Entry]\n"),
            Err(ParseError::ContentBeforeGroup)
        );
        assert_eq!(DesktopFile::parse("# only a comment\n"), Err(ParseError::NoMainGroup));
        assert!(DesktopFile::parse("\n# c\n  [Desktop Entry]  \n  Name=x").is_ok());
    }

    fn expand(exec: &str) -> Result<Vec<String>, ExecError> {
        expand_exec(
            exec,
            &Expansion {
                icon: Some("org.app.icon"),
                name: "The App",
                path: "/usr/share/applications/org.app.desktop",
            },
        )
    }

    #[test]
    fn field_codes_expand_for_no_files() {
        assert_eq!(expand("firefox %u").unwrap(), ["firefox"]);
        assert_eq!(
            expand("vlc --started-from-file %U").unwrap(),
            ["vlc", "--started-from-file"]
        );
        assert_eq!(expand("gimp %F %f").unwrap(), ["gimp"]);
        assert_eq!(
            expand("app %i --name %c -f %k").unwrap(),
            [
                "app",
                "--icon",
                "org.app.icon",
                "--name",
                "The App",
                "-f",
                "/usr/share/applications/org.app.desktop"
            ]
        );
        assert_eq!(expand("app --file=%f 100%%").unwrap(), ["app", "--file=", "100%"]);
        assert_eq!(expand("app %d %D %n %N %v %m").unwrap(), ["app"], "deprecated codes go");
        assert_eq!(
            expand_exec("app %i", &Expansion::default()).unwrap(),
            ["app"],
            "no icon, no --icon"
        );
    }

    #[test]
    fn exec_quoting_follows_the_specification() {
        // The specification's own example of a quoted argument with escapes.
        assert_eq!(
            expand(r#""/opt/My App/bin/app" "a \"quoted\" \$HOME \`x\`""#).unwrap(),
            ["/opt/My App/bin/app", "a \"quoted\" $HOME `x`"]
        );
        // The string escape comes first: `\\\\` in the file is one literal backslash when quoted.
        assert_eq!(expand(r#"app "back\\\\slash""#).unwrap(), ["app", r"back\slash"]);
        assert_eq!(
            expand(r"app a\sb").unwrap(),
            ["app", "a", "b"],
            "\\s is a space, which separates"
        );
        assert_eq!(expand(r#"app "a\sb""#).unwrap(), ["app", "a b"]);
        assert_eq!(
            expand("sh -c 'echo \"hi\" %u; exit'").unwrap(),
            ["sh", "-c", "echo \"hi\" ; exit"]
        );
        assert_eq!(
            expand(r#"app "" end"#).unwrap(),
            ["app", "", "end"],
            "a quoted empty argument stays"
        );
        assert_eq!(expand("  app\t  -x   ").unwrap(), ["app", "-x"]);
        assert_eq!(expand(r"app a\ b").unwrap(), ["app", "a b"]);
        assert_eq!(expand(r#"env "FOO=a b" app"#).unwrap(), ["env", "FOO=a b", "app"]);
    }

    #[test]
    fn broken_exec_values_are_refused() {
        assert_eq!(expand(r#"app "unclosed"#), Err(ExecError::UnclosedQuote));
        assert_eq!(expand("app 'unclosed"), Err(ExecError::UnclosedQuote));
        assert_eq!(expand("app %x"), Err(ExecError::UnknownFieldCode(Some('x'))));
        assert_eq!(expand("app 100%"), Err(ExecError::UnknownFieldCode(None)));
        assert_eq!(expand(r"app \"), Err(ExecError::TrailingBackslash));
        assert_eq!(expand(""), Err(ExecError::Empty));
        assert_eq!(expand("%U"), Err(ExecError::Empty));
        assert_eq!(expand(r#""" app"#), Err(ExecError::Empty));
    }
}
