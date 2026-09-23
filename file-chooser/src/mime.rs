//! The shared-mime-info database, read for fast lookups by file name.
//!
//! The dialog needs a MIME type for every file it lists, for MIME filters (`image/*`) and for
//! icons. It guesses from the name alone, as GIO's fast content type does, and never reads a
//! file's content (04 R5). The guess comes from the database `update-mime-database` writes into
//! the `mime/` directory of every XDG data directory: `globs2` (the name patterns), `aliases`,
//! `subclasses`, `icons` and `generic-icons`.
//!
//! xdg-mime tries all ~1500 patterns of a system database in turn, 21 µs per name or 2 s for a
//! folder of 100k files. Here the patterns are indexed once, when the database loads (about a
//! millisecond): literal names (`makefile`) and a `*` followed by plain text (`*.tar.gz`, nearly
//! all of them) go into two tries of reversed text, one matched as written and one ignoring
//! case, so a lookup reads the end of the name once. The few complex globs (`*.so.[0-9]*`) are
//! tried best first, and only while they could still beat the best match found.
//!
//! Matching follows the specification's recommended order: a literal name wins over every
//! pattern, then the higher weight, then the longer pattern; a pattern ignores case unless its
//! `cs` flag says otherwise. Of equals, the one from the more important directory wins, then
//! the earlier line. A name nothing matches is `application/octet-stream`, and so is every name
//! when no database is installed.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use tracing::{debug, warn};

/// A MIME type of one [`MimeDb`]: an index into its table of canonical types (aliases resolved).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MimeId(u32);

impl MimeId {
    /// `application/octet-stream`: a file whose name matches no pattern.
    pub const OCTET_STREAM: MimeId = MimeId(0);
    /// `inode/directory`: every directory.
    pub const DIRECTORY: MimeId = MimeId(1);
    /// `text/plain`, which every `text/*` type is a subclass of.
    pub const TEXT_PLAIN: MimeId = MimeId(2);

    /// The type's position in its database, for tables with an entry per type
    /// ([`MimeDb::type_count`] of them).
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// The types every database has, installed or not, at the ids of [`MimeId`]'s constants.
const WELL_KNOWN: [&str; 3] = ["application/octet-stream", "inode/directory", "text/plain"];

/// How globs match names, the database's and the applications' filters' alike: `*` also
/// matches a leading dot, as `fnmatch` without flags does, and case counts (a pattern that
/// ignores case is lower-cased and matched against the lower-cased name). File names never
/// contain a `/`.
pub const GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// `pattern` as a glob; `None` for one the glob crate refuses (an unclosed `[`).
///
/// Runs of `*` become one: `fnmatch` reads `**` as `*`, while the glob crate takes it for a
/// recursive wildcard, which must be a whole path component.
pub fn compile_glob(pattern: &str) -> Option<glob::Pattern> {
    let pattern = if pattern.contains("**") {
        let mut single = String::with_capacity(pattern.len());
        for c in pattern.chars() {
            if !(c == '*' && single.ends_with('*')) {
                single.push(c);
            }
        }
        Cow::Owned(single)
    } else {
        Cow::Borrowed(pattern)
    };
    glob::Pattern::new(&pattern).ok()
}

/// Whether `text` starts with `start`, compared only when `start` is not empty: an empty
/// string's address is dangling (`0x1`), and a zero-length `memcmp` there takes some 55 ns
/// (glibc on an AVX-512 machine, measured) against 1 ns at a real address. That is more than
/// a whole lookup, and patterns have many empty ends.
pub fn starts_with(text: &str, start: &str) -> bool {
    start.is_empty() || text.as_bytes().starts_with(start.as_bytes())
}

/// Whether `text` ends with `end`; see [`starts_with`].
pub fn ends_with(text: &str, end: &str) -> bool {
    end.is_empty() || text.as_bytes().ends_with(end.as_bytes())
}

/// Whether `text` has a glob metacharacter. The glob crate knows no backslash escapes, so `\`
/// is plain text.
pub fn has_wildcards(text: &str) -> bool {
    text.contains(['*', '?', '['])
}

/// The MIME database of the XDG data directories, indexed for lookups by name.
///
/// Immutable once loaded, so the directory scanners share it with the dialog (`Arc<MimeDb>`).
pub struct MimeDb {
    types: Vec<MimeType>,
    /// Every canonical name and every alias, to its type.
    ids: HashMap<Box<str>, MimeId>,
    /// The literal and `*text` globs matched as written.
    exact: Trie,
    /// The literal and `*text` globs that ignore case, lower-cased.
    folded: Trie,
    /// Every other glob, best rank first.
    complex: Vec<ComplexGlob>,
    /// How many globs were indexed.
    globs: usize,
}

struct MimeType {
    name: Box<str>,
    /// The types this one is a subclass of, from `subclasses`. The implicit parents
    /// (`text/plain`, `application/octet-stream`) are not listed.
    parents: Vec<MimeId>,
    /// From `icons`: the icon of this very type, which the user or a package chose.
    icon: Option<Box<str>>,
    /// From `generic-icons`: the icon of the kind of file (`x-office-document`).
    generic_icon: Option<Box<str>>,
}

impl MimeDb {
    /// The user's and the system's database: `mime/` under `$XDG_DATA_HOME`, then under every
    /// directory of `$XDG_DATA_DIRS`. Without any, every file is `application/octet-stream`,
    /// which is logged.
    pub fn load() -> MimeDb {
        let dirs = data_dirs(
            std::env::var_os("XDG_DATA_HOME"),
            std::env::var_os("XDG_DATA_DIRS"),
            std::env::var_os("HOME"),
        );
        let start = Instant::now();
        let db = MimeDb::load_from(&dirs);
        if db.globs == 0 {
            warn!(
                ?dirs,
                "no MIME database (shared-mime-info) found: every file is application/octet-stream"
            );
        } else {
            debug!(
                types = db.types.len(),
                globs = db.globs,
                elapsed = ?start.elapsed(),
                "MIME database loaded"
            );
        }
        db
    }

    /// The databases in the `mime/` directories of `data_dirs`, the most important first.
    pub fn load_from(data_dirs: &[PathBuf]) -> MimeDb {
        let mut sources = Sources::default();
        for dir in data_dirs {
            sources.read_dir(&dir.join("mime"));
        }
        MimeDb::build(&sources)
    }

    fn build(sources: &Sources) -> MimeDb {
        let mut db = MimeDb {
            types: Vec::new(),
            ids: HashMap::new(),
            exact: Trie::new(),
            folded: Trie::new(),
            complex: Vec::new(),
            globs: 0,
        };
        for name in WELL_KNOWN {
            db.intern(name);
        }

        // Every file names types by their canonical names in practice; aliases are resolved
        // anyway, so a type is one id whatever a line calls it. The first entry of an alias
        // counts, as everywhere: the more important directory's. The well-known types stay
        // types, whatever a broken package says.
        let mut aliases = HashMap::new();
        for (alias, target) in &sources.aliases {
            if !WELL_KNOWN.contains(&alias.as_str()) {
                aliases.entry(alias.as_str()).or_insert(target.as_str());
            }
        }
        let canonical =
            |name: &str| -> String { aliases.get(name).map_or(name, |target| *target).to_owned() };

        for glob in &sources.globs {
            let mime = db.intern(&canonical(&glob.mime));
            db.add_glob(glob, mime);
        }
        db.complex.sort_by_key(|glob| Reverse(glob.rank));

        for (child, parent) in &sources.parents {
            let child = db.intern(&canonical(child));
            let parent = db.intern(&canonical(parent));
            let parents = &mut db.types[child.index()].parents;
            if child != parent && !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        for (mime, icon) in &sources.icons {
            let mime = db.intern(&canonical(mime));
            db.types[mime.index()]
                .icon
                .get_or_insert_with(|| icon.as_str().into());
        }
        for (mime, icon) in &sources.generic_icons {
            let mime = db.intern(&canonical(mime));
            db.types[mime.index()]
                .generic_icon
                .get_or_insert_with(|| icon.as_str().into());
        }
        for (alias, target) in &sources.aliases {
            let target = db.intern(&canonical(target));
            db.ids.entry(alias.as_str().into()).or_insert(target);
        }
        db
    }

    /// The id of the canonical type `name`, created if new.
    fn intern(&mut self, name: &str) -> MimeId {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let id = MimeId(self.types.len() as u32);
        self.types.push(MimeType {
            name: name.into(),
            parents: Vec::new(),
            icon: None,
            generic_icon: None,
        });
        self.ids.insert(name.into(), id);
        id
    }

    fn add_glob(&mut self, glob: &RawGlob, mime: MimeId) {
        let text = if glob.case_sensitive {
            Cow::Borrowed(glob.pattern.as_str())
        } else {
            Cow::Owned(glob.pattern.to_lowercase())
        };
        let literal = !has_wildcards(&text);
        let rank = Rank::new(literal, glob.weight, glob.pattern.len());
        // A literal name, or `*` and the text a matching name ends with.
        let trie_text = if literal {
            Some(&*text)
        } else {
            text.strip_prefix('*').filter(|suffix| !has_wildcards(suffix))
        };
        if let Some(trie_text) = trie_text {
            let trie = if glob.case_sensitive {
                &mut self.exact
            } else {
                &mut self.folded
            };
            trie.insert(trie_text, TrieEnd { literal, rank, mime });
        } else if let Some(pattern) = compile_glob(&text) {
            let runs = plain_runs(&text);
            let inner = runs.get(1..runs.len() - 1).unwrap_or_default();
            let infix = inner.iter().max_by_key(|run| run.len());
            self.complex.push(ComplexGlob {
                pattern,
                prefix: runs[0].as_str().into(),
                infix: infix.map_or("", String::as_str).into(),
                suffix: runs[runs.len() - 1].as_str().into(),
                fold_case: !glob.case_sensitive,
                rank,
                mime,
            });
        } else {
            debug!(
                pattern = glob.pattern,
                mime = glob.mime,
                "MIME glob ignored: not a valid pattern"
            );
            return;
        }
        self.globs += 1;
    }

    /// The type of a file called `name` (a name, not a path), from the name alone.
    pub fn lookup(&self, name: impl AsRef<OsStr>) -> MimeId {
        // A name that is not UTF-8 is matched as its lossy text: the extension that decides
        // is nearly always ASCII.
        let name = name.as_ref().to_string_lossy();
        let mut best = Best::default();
        self.exact.search(name.as_bytes(), &mut best);
        let folded = fold_case(&name);
        self.folded.search(folded.as_bytes(), &mut best);
        for glob in &self.complex {
            if best.beats(glob.rank) {
                break;
            }
            let subject: &str = if glob.fold_case { &folded } else { &name };
            if glob.may_match(subject) && glob.pattern.matches_with(subject, GLOB_OPTIONS) {
                best.offer(glob.rank, glob.mime);
            }
        }
        best.0.map_or(MimeId::OCTET_STREAM, |(_, mime)| mime)
    }

    /// The canonical name of `mime`, an id of this database.
    pub fn name(&self, mime: MimeId) -> &str {
        &self.types[mime.index()].name
    }

    /// The type `name` names, itself or as an alias (`application/x-pdf` is
    /// `application/pdf`); `None` for a type the database does not know.
    pub fn unalias(&self, name: &str) -> Option<MimeId> {
        self.ids.get(name).copied()
    }

    /// Whether `mime` is `parent` or a subclass of it, as GIO's `g_content_type_is_a` says:
    /// following aliases, the `subclasses` file and the implicit rules that every `text/*` type
    /// is a `text/plain` and everything but `inode/*` an `application/octet-stream`. `parent`
    /// may also be a whole media type, `image/*`. A `parent` the database does not know has
    /// no subclasses.
    pub fn is_a(&self, mime: MimeId, parent: &str) -> bool {
        let parent = match parent.strip_suffix("/*") {
            Some(media) => Parent::Media(media),
            None => match self.unalias(parent) {
                Some(parent) => Parent::Type(parent),
                None => return false,
            },
        };
        // Depth first through the parents, each type once: a broken package can install a
        // cycle.
        let mut todo = vec![mime];
        let mut done = Vec::new();
        while let Some(mime) = todo.pop() {
            if done.contains(&mime) {
                continue;
            }
            done.push(mime);
            if self.is_directly(mime, parent) {
                return true;
            }
            todo.extend_from_slice(&self.types[mime.index()].parents);
        }
        false
    }

    /// Whether `mime` is `parent` without looking at its listed parents.
    fn is_directly(&self, mime: MimeId, parent: Parent<'_>) -> bool {
        let media = media_type(self.name(mime));
        match parent {
            Parent::Media(wanted) => media == wanted,
            Parent::Type(parent) => {
                mime == parent
                    || (parent == MimeId::TEXT_PLAIN && media == "text")
                    || (parent == MimeId::OCTET_STREAM && media != "inode")
            }
        }
    }

    /// The icon names for a file of type `mime`, best first, as GIO's `g_content_type_get_icon`
    /// gives them: the type's own icon from `icons`, then `media-subtype` (`image-png`), the
    /// generic icon from `generic-icons` and `media-x-generic`. Every theme has the last one
    /// for the common media types; the icon resolver appends its own last resorts.
    pub fn icon_names(&self, mime: MimeId) -> Vec<String> {
        let ty = &self.types[mime.index()];
        let candidates = [
            ty.icon.as_deref().map(Cow::Borrowed),
            Some(Cow::Owned(ty.name.replace('/', "-"))),
            ty.generic_icon.as_deref().map(Cow::Borrowed),
            Some(Cow::Owned(format!("{}-x-generic", media_type(&ty.name)))),
        ];
        let mut names: Vec<String> = Vec::with_capacity(candidates.len());
        for name in candidates.into_iter().flatten() {
            if !names.iter().any(|known| *known == name) {
                names.push(name.into_owned());
            }
        }
        names
    }

    /// How many types the database has: every [`MimeId::index`] is below.
    pub fn type_count(&self) -> usize {
        self.types.len()
    }

    /// How many globs the database has; 0 when no database is installed.
    #[cfg(test)]
    pub fn glob_count(&self) -> usize {
        self.globs
    }
}

impl fmt::Debug for MimeDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MimeDb")
            .field("types", &self.types.len())
            .field("globs", &self.globs)
            .finish_non_exhaustive()
    }
}

/// What [`MimeDb::is_a`] compares with.
#[derive(Clone, Copy)]
enum Parent<'a> {
    Type(MimeId),
    /// Every type of a media type (`image` for `image/*`).
    Media(&'a str),
}

/// The media type of a MIME type: `image` of `image/png`.
fn media_type(name: &str) -> &str {
    name.split_once('/').map_or(name, |(media, _)| media)
}

/// `name` lower-cased, as the case-insensitive globs are stored; borrowed when that changes
/// nothing, which is the common case.
fn fold_case(name: &str) -> Cow<'_, str> {
    if !name.is_ascii() {
        Cow::Owned(name.to_lowercase())
    } else if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

/// The runs of plain text of a glob, split at every wildcard (`*`, `?`, a `[…]` class, read as
/// the glob crate reads it): the first run is the text every match starts with, the last the
/// text every match ends with, and every match contains each run between them. A `*.ext`
/// pattern is `["", ".ext"]`, `*.so.[0-9]*` is `["", ".so.", "", ""]`.
fn plain_runs(pattern: &str) -> Vec<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut runs = vec![String::new()];
    let mut i = 0;
    while i < chars.len() {
        let class_end = (chars[i] == '[')
            .then(|| {
                // `[!…]` and `[…]` hold at least one character, so a `]` right after the
                // opening is one of them.
                let from = if chars.get(i + 1) == Some(&'!') {
                    i + 3
                } else {
                    i + 2
                };
                chars
                    .get(from..)?
                    .iter()
                    .position(|&c| c == ']')
                    .map(|end| from + end)
            })
            .flatten();
        match (chars[i], class_end) {
            (_, Some(end)) => {
                runs.push(String::new());
                i = end + 1;
            }
            ('*' | '?', None) => {
                runs.push(String::new());
                i += 1;
            }
            (c, None) => {
                runs.last_mut().expect("never empty").push(c);
                i += 1;
            }
        }
    }
    runs
}

/// How strongly a matching glob speaks for its type; the greater rank wins. In the
/// specification's recommended order: a literal name beats every pattern, then the higher
/// weight wins, then the longer pattern (`*.tar.gz` over `*.gz`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rank(u32);

impl Rank {
    fn new(literal: bool, weight: u8, len: usize) -> Rank {
        let len = len.min(usize::from(u16::MAX)) as u32;
        Rank((u32::from(literal) << 24) | (u32::from(weight) << 16) | len)
    }
}

/// The best match so far. A match of equal rank does not replace it: of equals, the one
/// offered first wins, which is the one from the more important directory or the earlier line.
#[derive(Default)]
struct Best(Option<(Rank, MimeId)>);

impl Best {
    fn offer(&mut self, rank: Rank, mime: MimeId) {
        if self.0.is_none_or(|(best, _)| rank > best) {
            self.0 = Some((rank, mime));
        }
    }

    /// Whether a match of `rank` would lose to the best so far.
    fn beats(&self, rank: Rank) -> bool {
        self.0.is_some_and(|(best, _)| best >= rank)
    }
}

/// Literal names and `*text` patterns, stored as their reversed text: walking a name from its
/// end meets every pattern that matches it, and only those.
struct Trie {
    /// `nodes[0]` is the root, the empty text.
    nodes: Vec<Node>,
}

#[derive(Default)]
struct Node {
    /// The children, by the byte before this node's text, sorted.
    edges: Vec<(u8, u32)>,
    /// The patterns whose text this node's is.
    ends: Vec<TrieEnd>,
}

#[derive(Clone, Copy)]
struct TrieEnd {
    /// A literal name, which must be the whole name; else a `*text` pattern, which the name
    /// must end with.
    literal: bool,
    rank: Rank,
    mime: MimeId,
}

impl Trie {
    fn new() -> Trie {
        Trie {
            nodes: vec![Node::default()],
        }
    }

    fn insert(&mut self, text: &str, end: TrieEnd) {
        let mut node = 0;
        for &byte in text.as_bytes().iter().rev() {
            node = match self.nodes[node]
                .edges
                .binary_search_by_key(&byte, |&(byte, _)| byte)
            {
                Ok(i) => self.nodes[node].edges[i].1 as usize,
                Err(i) => {
                    let child = self.nodes.len();
                    self.nodes[node].edges.insert(i, (byte, child as u32));
                    self.nodes.push(Node::default());
                    child
                }
            };
        }
        self.nodes[node].ends.push(end);
    }

    /// Offers `best` every pattern that matches `name`.
    fn search(&self, name: &[u8], best: &mut Best) {
        let mut node = &self.nodes[0];
        // The bytes of `name` before `node`'s text.
        let mut rest = name.len();
        loop {
            for end in &node.ends {
                if !end.literal || rest == 0 {
                    best.offer(end.rank, end.mime);
                }
            }
            let Some(before) = rest.checked_sub(1) else {
                return;
            };
            let byte = name[before];
            match node.edges.binary_search_by_key(&byte, |&(byte, _)| byte) {
                Ok(i) => node = &self.nodes[node.edges[i].1 as usize],
                Err(_) => return,
            }
            rest = before;
        }
    }
}

/// A glob that is neither a literal name nor `*text`.
struct ComplexGlob {
    pattern: glob::Pattern,
    /// The plain text of the pattern that a matching name has too ([`plain_runs`]): its first
    /// run, its longest inner one and its last.
    prefix: Box<str>,
    infix: Box<str>,
    suffix: Box<str>,
    /// Matched against the lower-cased name (the pattern is lower-cased).
    fold_case: bool,
    rank: Rank,
    mime: MimeId,
}

impl ComplexGlob {
    /// Whether `name` has the pattern's plain text: a test of a few nanoseconds that turns
    /// nearly every name away before the pattern runs.
    fn may_match(&self, name: &str) -> bool {
        let infix = self.infix.as_bytes();
        starts_with(name, &self.prefix)
            && ends_with(name, &self.suffix)
            && (infix.is_empty()
                || name
                    .as_bytes()
                    .windows(infix.len())
                    .any(|window| window == infix))
    }
}

/// A line of a `globs2` file.
struct RawGlob {
    weight: u8,
    mime: String,
    pattern: String,
    case_sensitive: bool,
}

/// The lines of every directory's files, the most important directory's first, before the
/// types are interned.
#[derive(Default)]
struct Sources {
    globs: Vec<RawGlob>,
    /// The types whose globs a more important directory deleted.
    deleted: HashSet<String>,
    /// The (pattern, type) pairs of `globs`.
    seen: HashSet<(String, String)>,
    /// (alias, canonical type).
    aliases: Vec<(String, String)>,
    /// (type, parent type).
    parents: Vec<(String, String)>,
    /// (type, icon name).
    icons: Vec<(String, String)>,
    generic_icons: Vec<(String, String)>,
}

impl Sources {
    /// Adds the files of one `mime/` directory, which is less important than those before it.
    /// Every file is optional: most data directories have none of them.
    fn read_dir(&mut self, dir: &Path) {
        if let Some(text) = read_file(&dir.join("globs2")) {
            self.read_globs(&text);
        }
        let pairs = |file: &str, separator: char| {
            let text = read_file(&dir.join(file)).unwrap_or_default();
            text.lines()
                .filter_map(|line| split_pair(line, separator))
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect::<Vec<_>>()
        };
        self.aliases.extend(pairs("aliases", ' '));
        self.parents.extend(pairs("subclasses", ' '));
        self.icons.extend(pairs("icons", ':'));
        self.generic_icons.extend(pairs("generic-icons", ':'));
    }

    fn read_globs(&mut self, text: &str) {
        // `__NOGLOBS__` (a `<glob-deleteall/>` in the package's XML) drops the type's globs of
        // the less important directories, which are read later; this directory's own globs
        // for it stay.
        let mut deleted = Vec::new();
        for line in text.lines() {
            let Some(glob) = parse_glob_line(line) else {
                continue;
            };
            if glob.pattern == "__NOGLOBS__" {
                deleted.push(glob.mime);
                continue;
            }
            // update-mime-database writes every case-sensitive glob twice, with `cs` and
            // without. As in xdgmime, and so in GIO and GTK's dialogs, only the first line of a
            // pattern and type counts: `core:cs` is a core dump, `Core` is not.
            if self.deleted.contains(&glob.mime)
                || !self.seen.insert((glob.pattern.clone(), glob.mime.clone()))
            {
                continue;
            }
            self.globs.push(glob);
        }
        self.deleted.extend(deleted);
    }
}

/// `weight:type:pattern[:flags[:…]]`, where the flags are comma-separated and `cs`
/// (case-sensitive) is the only one there is. Unknown flags and further fields are ignored, as
/// the specification asks; comments and malformed lines give `None`.
fn parse_glob_line(line: &str) -> Option<RawGlob> {
    if line.starts_with('#') {
        return None;
    }
    let mut fields = line.split(':');
    let weight = fields.next()?.parse().ok()?;
    let mime = fields.next().filter(|mime| !mime.is_empty())?;
    let pattern = fields.next().filter(|pattern| !pattern.is_empty())?;
    let case_sensitive = fields
        .next()
        .is_some_and(|flags| flags.split(',').any(|flag| flag == "cs"));
    Some(RawGlob {
        weight,
        mime: mime.to_owned(),
        pattern: pattern.to_owned(),
        case_sensitive,
    })
}

/// A line `a b` of `aliases` or `subclasses` (`separator` ` `), or `type:icon` of `icons` and
/// `generic-icons` (`:`); `None` for a comment or a malformed line.
fn split_pair(line: &str, separator: char) -> Option<(&str, &str)> {
    if line.starts_with('#') {
        return None;
    }
    let (a, b) = line.split_once(separator)?;
    let (a, b) = (a.trim(), b.trim());
    (!a.is_empty() && !b.is_empty()).then_some((a, b))
}

/// The text of `path`, or `None` when it cannot be read. A missing file is normal and not
/// logged.
fn read_file(path: &Path) -> Option<String> {
    match fs::read(path) {
        Ok(bytes) => Some(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!(path = %path.display(), "cannot read the MIME database: {err}");
            None
        }
    }
}

/// The XDG data directories, the most important first: `$XDG_DATA_HOME` (default
/// `~/.local/share`), then the entries of `$XDG_DATA_DIRS` (default
/// `/usr/local/share:/usr/share`). Relative entries are ignored, as the base directory
/// specification asks, and a directory listed twice is read once.
fn data_dirs(
    data_home: Option<OsString>,
    data_dirs: Option<OsString>,
    home: Option<OsString>,
) -> Vec<PathBuf> {
    let absolute = |path: PathBuf| path.is_absolute().then_some(path);
    let data_home = data_home.map(PathBuf::from).and_then(absolute).or_else(|| {
        home.map(|home| PathBuf::from(home).join(".local/share"))
            .and_then(absolute)
    });
    let data_dirs = data_dirs
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs = Vec::new();
    for dir in data_home
        .into_iter()
        .chain(std::env::split_paths(&data_dirs).filter_map(absolute))
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

#[cfg(test)]
impl MimeDb {
    /// The database of `tests/fixtures/mime`: `user/` over `system/`.
    pub fn fixture() -> MimeDb {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mime");
        MimeDb::load_from(&[fixtures.join("user"), fixtures.join("system")])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    fn type_of<'a>(db: &'a MimeDb, name: &str) -> &'a str {
        db.name(db.lookup(name))
    }

    fn is_a(db: &MimeDb, mime: &str, parent: &str) -> bool {
        db.is_a(db.unalias(mime).expect(mime), parent)
    }

    #[test]
    fn literal_names_win() {
        let db = MimeDb::fixture();
        assert_eq!(type_of(&db, "Makefile"), "text/x-makefile");
        assert_eq!(type_of(&db, "makefile"), "text/x-makefile");
        assert_eq!(type_of(&db, "GNUmakefile"), "text/x-makefile");
        // A literal is the whole name, not a suffix.
        assert_eq!(type_of(&db, "not-a-makefile"), "application/octet-stream");
        assert_eq!(type_of(&db, "rules.mk"), "text/x-makefile");
    }

    #[test]
    fn the_longest_suffix_wins() {
        let db = MimeDb::fixture();
        assert_eq!(type_of(&db, "src.tar.gz"), "application/x-compressed-tar");
        assert_eq!(type_of(&db, "src.gz"), "application/gzip");
        assert_eq!(type_of(&db, "src.tar"), "application/x-tar");
        assert_eq!(type_of(&db, "src.tgz"), "application/x-compressed-tar");
        // `*` matches nothing as well.
        assert_eq!(type_of(&db, ".gz"), "application/gzip");
        assert_eq!(type_of(&db, "notes.txt~"), "application/x-trash");
    }

    #[test]
    fn case_is_ignored_unless_the_glob_says_otherwise() {
        let db = MimeDb::fixture();
        assert_eq!(type_of(&db, "IMAGE.PNG"), "image/png");
        assert_eq!(type_of(&db, "Photo.JpEg"), "image/jpeg");
        assert_eq!(type_of(&db, "ФОТО.PNG"), "image/png");
        assert_eq!(type_of(&db, "MAKEFILE"), "text/x-makefile");
        // `*.c` and `*.C` are case-sensitive, and their duplicates without `cs` are ignored.
        assert_eq!(type_of(&db, "main.c"), "text/x-csrc");
        assert_eq!(type_of(&db, "MAIN.c"), "text/x-csrc");
        assert_eq!(type_of(&db, "main.C"), "text/x-c++src");
        assert_eq!(type_of(&db, "core"), "application/x-core");
        assert_eq!(type_of(&db, "Core"), "application/octet-stream");
    }

    #[test]
    fn complex_globs_are_the_fallback() {
        let db = MimeDb::fixture();
        assert_eq!(type_of(&db, "libz.so.1"), "application/x-sharedlib");
        assert_eq!(type_of(&db, "libz.so.1.3.1"), "application/x-sharedlib");
        assert_eq!(type_of(&db, "LIBZ.SO.1"), "application/x-sharedlib");
        assert_eq!(type_of(&db, "libz.so"), "application/x-sharedlib");
        assert_eq!(type_of(&db, "libz.so.x"), "application/octet-stream");
        assert_eq!(type_of(&db, "ls.1"), "text/x-troff-man");
        assert_eq!(type_of(&db, "ls.0"), "application/octet-stream");
        assert_eq!(type_of(&db, "README"), "text/x-readme");
        assert_eq!(type_of(&db, "readme.first"), "text/x-readme");
    }

    #[test]
    fn weights_come_before_length() {
        let db = MimeDb::fixture();
        // The same pattern at weights 80 and 50.
        assert_eq!(type_of(&db, "slides.key"), "application/vnd.apple.keynote");
        // `readme*` is longer than `*.md`, but weighs 10.
        assert_eq!(type_of(&db, "README.md"), "text/markdown");
        // A complex glob of weight 60 beats `*.gz` at 50.
        assert_eq!(type_of(&db, "libz.so.1.gz"), "application/x-sharedlib");
    }

    #[test]
    fn noglobs_deletes_the_less_important_globs() {
        let db = MimeDb::fixture();
        assert_eq!(type_of(&db, "fix.diff"), "application/octet-stream");
        assert_eq!(type_of(&db, "fix.patch"), "text/x-patch");
        assert_eq!(type_of(&db, "a.loop"), "application/x-loop-a");

        // The system database alone still has `*.diff`.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mime");
        let system = MimeDb::load_from(&[fixtures.join("system")]);
        assert_eq!(type_of(&system, "fix.diff"), "text/x-patch");
        assert_eq!(type_of(&system, "a.loop"), "application/octet-stream");
    }

    #[test]
    fn aliases_name_the_canonical_type() {
        let db = MimeDb::fixture();
        let pdf = db.unalias("application/pdf").unwrap();
        assert_eq!(db.unalias("application/acrobat"), Some(pdf));
        assert_eq!(db.unalias("application/x-pdf"), Some(pdf));
        assert_eq!(db.name(pdf), "application/pdf");
        assert_eq!(db.unalias("application/x-nothing"), None);
        assert!(db.is_a(db.lookup("a.pdf"), "application/acrobat"));
        assert!(is_a(&db, "image/x-icon", "image/vnd.microsoft.icon"));
        // An alias among the subclasses: compressed tar lists `application/x-gzip`.
        assert!(is_a(
            &db,
            "application/x-compressed-tar",
            "application/gzip"
        ));
        assert!(is_a(
            &db,
            "application/x-compressed-tar",
            "application/x-gzip"
        ));
    }

    #[test]
    fn subclasses_are_followed() {
        let db = MimeDb::fixture();
        assert!(is_a(&db, "image/svg+xml", "application/xml"));
        assert!(is_a(&db, "image/svg+xml", "text/plain"));
        assert!(is_a(&db, "image/svg+xml", "image/*"));
        assert!(is_a(&db, "text/x-chdr", "text/x-csrc"));
        assert!(is_a(&db, "text/x-c++src", "text/x-c"));
        assert!(is_a(&db, "application/x-shellscript", "text/plain"));
        assert!(is_a(
            &db,
            "application/x-shellscript",
            "application/x-executable"
        ));
        assert!(!is_a(&db, "text/x-csrc", "text/x-chdr"));
        assert!(!is_a(&db, "application/xml", "image/svg+xml"));
        assert!(!is_a(&db, "application/pdf", "image/*"));
        // A cycle ends.
        assert!(is_a(&db, "application/x-loop-a", "application/x-loop-b"));
        assert!(!is_a(&db, "application/x-loop-a", "text/plain"));
    }

    #[test]
    fn text_plain_and_octet_stream_are_implicit_parents() {
        let db = MimeDb::fixture();
        assert!(is_a(&db, "text/csv", "text/plain"));
        assert!(is_a(&db, "text/plain", "text/plain"));
        assert!(!is_a(&db, "application/pdf", "text/plain"));
        assert!(is_a(&db, "application/pdf", "application/octet-stream"));
        assert!(is_a(&db, "image/png", "application/octet-stream"));
        assert!(db.is_a(MimeId::OCTET_STREAM, "application/octet-stream"));
        assert!(!db.is_a(MimeId::DIRECTORY, "application/octet-stream"));
        assert!(!db.is_a(MimeId::DIRECTORY, "text/plain"));
        assert!(db.is_a(MimeId::DIRECTORY, "inode/*"));
    }

    #[test]
    fn icon_names_go_from_specific_to_generic() {
        let db = MimeDb::fixture();
        let icons = |mime: &str| db.icon_names(db.unalias(mime).unwrap());
        assert_eq!(icons("image/png"), ["image-png", "image-x-generic"]);
        assert_eq!(
            icons("application/pdf"),
            [
                "application-pdf",
                "x-office-document",
                "application-x-generic"
            ]
        );
        assert_eq!(
            icons("application/x-core"),
            [
                "utilities-system-monitor",
                "application-x-core",
                "application-x-generic"
            ]
        );
        // The user's `icons` wins over the system's, and repeats are left out.
        assert_eq!(
            icons("image/svg+xml"),
            ["inkscape", "image-svg+xml", "image-x-generic"]
        );
        assert_eq!(
            icons("inode/directory"),
            ["inode-directory", "folder", "inode-x-generic"]
        );
    }

    #[test]
    fn names_that_are_not_utf8_are_looked_up() {
        let db = MimeDb::fixture();
        let name = OsStr::from_bytes(b"caf\xe9.PNG");
        assert_eq!(db.name(db.lookup(name)), "image/png");
        assert_eq!(db.lookup(OsStr::from_bytes(b"\xff")), MimeId::OCTET_STREAM);
    }

    #[test]
    fn without_a_database_everything_is_octet_stream() {
        let db = MimeDb::load_from(&[PathBuf::from("/nonexistent/skarn-file-chooser")]);
        assert_eq!(db.glob_count(), 0);
        assert_eq!(db.type_count(), WELL_KNOWN.len());
        assert_eq!(db.lookup("a.png"), MimeId::OCTET_STREAM);
        assert_eq!(db.lookup(""), MimeId::OCTET_STREAM);
        assert_eq!(db.name(MimeId::DIRECTORY), "inode/directory");
        assert!(db.is_a(MimeId::OCTET_STREAM, "application/octet-stream"));
        assert!(!db.is_a(MimeId::OCTET_STREAM, "image/png"));
        assert_eq!(
            db.icon_names(MimeId::OCTET_STREAM),
            ["application-octet-stream", "application-x-generic"]
        );
    }

    #[test]
    fn glob_lines_are_parsed_leniently() {
        let glob = parse_glob_line("50:text/x-csrc:*.c:cs,future:more").unwrap();
        assert_eq!(
            (glob.weight, glob.mime.as_str(), glob.pattern.as_str()),
            (50, "text/x-csrc", "*.c")
        );
        assert!(glob.case_sensitive);
        assert!(
            !parse_glob_line("50:text/plain:*.txt")
                .unwrap()
                .case_sensitive
        );
        assert!(
            !parse_glob_line("50:text/plain:*.txt:future")
                .unwrap()
                .case_sensitive
        );
        for line in [
            "",
            "# comment",
            "50:text/plain",
            "50::*.txt",
            "50:text/plain:",
            "x:text/plain:*.txt",
            "300:a/b:*.x",
        ] {
            assert!(parse_glob_line(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn globs_split_into_plain_runs() {
        let cases: &[(&str, &[&str])] = &[
            ("*.so.[0-9]*", &["", ".so.", "", ""]),
            ("readme*", &["readme", ""]),
            ("reaper*.ini", &["reaper", ".ini"]),
            ("[0-9][0-9][0-9].vdr", &["", "", "", ".vdr"]),
            ("*.anim[1-9j]", &["", ".anim", ""]),
            ("a]b*c]d", &["a]b", "c]d"]),
            ("x[]a]y", &["x", "y"]),
            ("x[!]a]y?z", &["x", "y", "z"]),
        ];
        for &(pattern, runs) in cases {
            assert_eq!(plain_runs(pattern), runs, "{pattern}");
        }
        // The glob crate reads a leading `]` as a member of the class too.
        let glob = compile_glob("x[]a]y").unwrap();
        assert!(glob.matches_with("x]y", GLOB_OPTIONS) && glob.matches_with("xay", GLOB_OPTIONS));
    }

    #[test]
    fn the_prefilter_never_turns_a_match_away() {
        let patterns = [
            "*.so.[0-9]*",
            "reaper*.ini",
            "[0-9][0-9][0-9].vdr",
            "*.anim[1-9j]",
            "x[]a]y*",
            "a?b*c",
            "*[.]tar*",
            "*[!~]",
        ];
        let globs = patterns.iter().map(|pattern| RawGlob {
            weight: 50,
            mime: "application/x-test".into(),
            pattern: (*pattern).into(),
            case_sensitive: true,
        });
        let db = MimeDb::build(&Sources {
            globs: globs.collect(),
            ..Sources::default()
        });
        assert_eq!(db.complex.len(), patterns.len());
        let names = [
            "libz.so.1", "libz.so.", "so.1", "reaper.ini", "reaper-7.ini", "001.vdr", "01.vdr",
            "a.anim1", "a.animj", "x]y", "xay.z", "xby", "aXbc", "abc", "a.tar.gz", ".tar", "tar",
            "backup~", "",
        ];
        let mut matches = 0;
        for glob in &db.complex {
            for name in names {
                if glob.pattern.matches_with(name, GLOB_OPTIONS) {
                    matches += 1;
                    assert!(glob.may_match(name), "{} on {name:?}", glob.pattern);
                }
            }
        }
        assert!(matches >= patterns.len(), "{matches}");
    }

    #[test]
    fn repeated_stars_are_one() {
        let glob = compile_glob("**.png").unwrap();
        assert!(glob.matches_with("a.png", GLOB_OPTIONS));
        assert!(compile_glob("a***b")
            .unwrap()
            .matches_with("axyb", GLOB_OPTIONS));
        assert!(compile_glob("*.[").is_none());
    }

    #[test]
    fn data_dirs_follow_the_base_directory_spec() {
        let dirs = |home: Option<&str>, data_home: Option<&str>, dirs: Option<&str>| {
            data_dirs(
                data_home.map(Into::into),
                dirs.map(Into::into),
                home.map(Into::into),
            )
        };
        let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            dirs(Some("/home/u"), None, None),
            paths(&["/home/u/.local/share", "/usr/local/share", "/usr/share"])
        );
        assert_eq!(
            dirs(Some("/home/u"), Some("/data"), Some("/a:/b")),
            paths(&["/data", "/a", "/b"])
        );
        // Relative entries are ignored, empty variables are unset, repeats are read once.
        assert_eq!(
            dirs(Some("/home/u"), Some("rel"), Some("")),
            paths(&["/home/u/.local/share", "/usr/local/share", "/usr/share"])
        );
        assert_eq!(
            dirs(None, None, Some("rel:/b::/b:/c")),
            paths(&["/b", "/c"])
        );
        assert_eq!(dirs(None, Some("/b"), Some("/b:/c")), paths(&["/b", "/c"]));
    }

    /// Name lookups against the system database stay below 2 µs each (04 FC-2), so a folder
    /// of 100k files costs at most 0.2 s of lookups; about 0.1 µs was measured. Run it
    /// optimised, as the dialog is built:
    /// `cargo test --release -p skarn-file-chooser -- --ignored --nocapture lookups_are_fast`.
    #[test]
    #[ignore = "benchmark against the system database; run it with --release"]
    fn lookups_are_fast() {
        let db = MimeDb::load();
        if db.glob_count() == 0 {
            eprintln!("no MIME database installed: nothing to measure");
            return;
        }
        let names = [
            "IMG_20240101_123456.jpg",
            "Document.PDF",
            "report-final-v2.docx",
            "linux-6.17.tar.xz",
            "archive.tar.gz",
            "libfoo.so.1.2.3",
            "README",
            "README.md",
            "Makefile",
            "CMakeLists.txt",
            "Cargo.toml",
            "notes.txt",
            "photo (1).png",
            "Movie.2024.1080p.mkv",
            "01 - Track.flac",
            "main.rs",
            "setup.py",
            ".bashrc",
            "no_extension_at_all",
            "résumé.odt",
            "data.csv",
            "backup~",
            "index.html",
            "styles.css",
            "a.out",
            "core",
            "font.ttf",
            "image.webp",
            "script.sh",
            "config.json",
            "thing.unknownextension",
            "ПРИВЕТ.TXT",
            "ls.1",
            "libz.so.1.gz",
            "Screenshot from 2024-05-01 10-11-12.png",
            "x",
        ];
        let rounds = 20_000;
        for name in names {
            std::hint::black_box(db.lookup(name));
        }
        let start = Instant::now();
        for _ in 0..rounds {
            for name in names {
                std::hint::black_box(db.lookup(std::hint::black_box(name)));
            }
        }
        let each = start.elapsed() / (rounds * names.len()) as u32;
        eprintln!("{each:?} per lookup ({} globs)", db.glob_count());
        assert!(each < Duration::from_micros(2), "{each:?} per lookup");
    }
}
