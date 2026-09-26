//! Paths as the dialog's header shows and takes them (04 §9.7, §9.8): the breadcrumbs, the
//! location entry and its completion.
//!
//! Everything here is lexical and touches no disk. `..` takes back the component before it,
//! as a shell's `cd` and GTK's location entry do, so `link/..` is the folder holding `link`
//! and not the parent of the link's target. The names the completion offers come from a
//! listing the model already has or asks the completion lister for.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use skarn_file_chooser::uri;

use super::entry;
use crate::places::Place;

/// `path` with `.` components and repeated separators dropped and every `..` taking back the
/// component before it, without asking the file system (GLib's `g_canonicalize_filename`):
/// `/a/./b/../c` is `/a/c`, and `..` of the root is the root. A relative path keeps the `..`
/// it cannot take back, and is `.` when nothing is left.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(".."),
            },
            component => out.push(component),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// The deepest folder the breadcrumbs reach once `cwd` is on show, `previous` having been the
/// deepest before: `previous` while it is inside `cwd` (the user went up, and can click back
/// down, as in GTK), else `cwd`.
pub fn deepest(previous: &Path, cwd: &Path) -> PathBuf {
    if previous.starts_with(cwd) {
        previous.to_owned()
    } else {
        cwd.to_owned()
    }
}

/// One button of the breadcrumbs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crumb {
    /// The folder's name as the list shows names ([`entry::display_name`]), or the place's
    /// label.
    pub label: String,
    /// The folder it opens.
    pub path: PathBuf,
    /// The first crumb's icon (Home's, the volume's or Computer's); `None` for a folder.
    pub icon: Option<&'static str>,
    /// Whether it is the folder on show, which the header marks.
    pub current: bool,
}

/// The breadcrumbs of `cwd` (absolute and normalised), continued down to `deepest` while that
/// is inside `cwd` (see [`deepest`]).
///
/// They start at the place the user knows the folder by: Home when `cwd` is in `home`, else
/// the innermost of `mounts` holding it (the sidebar's devices, so `/mnt/HDD/Pictures` starts
/// at "HDD"), else Computer.
pub fn crumbs(cwd: &Path, deepest: &Path, home: &Path, mounts: &[Place]) -> Vec<Crumb> {
    let end = self::deepest(deepest, cwd);
    let mount = mounts
        .iter()
        .filter(|mount| cwd.starts_with(&mount.path))
        .max_by_key(|mount| mount.path.components().count());
    let (root, label, icon) = if cwd.starts_with(home) {
        (home, "Home", "user-home")
    } else if let Some(mount) = mount {
        (mount.path.as_path(), mount.label.as_str(), mount.icon)
    } else {
        (Path::new("/"), "Computer", "computer")
    };

    let mut crumbs = vec![Crumb {
        label: label.to_owned(),
        path: root.to_owned(),
        icon: Some(icon),
        current: root == cwd,
    }];
    let mut path = root.to_owned();
    for component in end.strip_prefix(root).unwrap_or(Path::new("")) {
        path.push(component);
        crumbs.push(Crumb {
            label: entry::display_name(component).into(),
            path: path.clone(),
            icon: None,
            current: path == cwd,
        });
    }
    crumbs
}

/// Why a location names no folder or file to go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationError {
    /// Nothing was typed.
    Empty,
    /// A URI of another scheme (`sftp://`) or host (`file://server/`), or a `file://` URI GLib
    /// refuses: the dialog opens local files only.
    NotLocal,
}

/// The file or folder the location entry names (04 §9.7), normalised: `~` and `~/…` in
/// `home`, an absolute path as it is, a `file://` URI decoded (a pasted one may carry spaces or
/// a line break around it), anything else relative to `cwd`.
///
/// Only text of the form `scheme://` is a URI, as in GTK's entry, so a relative name with a
/// colon (`notes:draft`) is a name.
pub fn parse_location(input: &str, cwd: &Path, home: &Path) -> Result<PathBuf, LocationError> {
    if input.is_empty() {
        return Err(LocationError::Empty);
    }
    let trimmed = input.trim();
    if has_uri_scheme(trimmed) {
        return uri::decode_file_uri(trimmed)
            .map(|path| normalize(&path))
            .ok_or(LocationError::NotLocal);
    }
    Ok(normalize(&expand(input, cwd, home)))
}

/// `input` as a path: `~` and `~/…` in `home`, a relative path in `cwd`.
fn expand(input: &str, cwd: &Path, home: &Path) -> PathBuf {
    match input.strip_prefix('~') {
        Some("") => home.to_owned(),
        // `join` would put an absolute rest in place of `home`.
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => cwd.join(input),
    }
}

/// Whether `text` starts with a URI scheme and `://` (GTK's `has_uri_scheme`).
fn has_uri_scheme(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// What the location entry's text asks to complete: the name being typed after the last `/`,
/// in the folder the text before it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionQuery {
    /// The text up to and including the last `/`, which a completion keeps as typed.
    pub head: String,
    /// The folder whose names complete `prefix`, normalised; the model reuses its listing when
    /// this is the folder on show.
    pub dir: PathBuf,
    /// The text after the last `/`.
    pub prefix: String,
}

/// A name that completes the typed prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The name, with a `/` after a folder's: what picking it puts after the head.
    pub text: String,
    /// What the popup shows: `text` as the list shows names ([`entry::display_name`]), so that
    /// a name cannot read otherwise there than in the list.
    pub display: String,
    pub is_dir: bool,
}

impl Candidate {
    /// The candidate that puts `text` in the entry, shown safely.
    pub fn new(text: String, is_dir: bool) -> Candidate {
        Candidate {
            display: entry::display_name(OsStr::new(&text)).into(),
            text,
            is_dir,
        }
    }
}

impl CompletionQuery {
    /// The completion `input` asks for, `~` and relative paths read as by [`parse_location`];
    /// `None` for a URI, which is pasted, not typed.
    pub fn new(input: &str, cwd: &Path, home: &Path) -> Option<CompletionQuery> {
        if has_uri_scheme(input.trim_start()) {
            return None;
        }
        let (head, prefix) = input.split_at(input.rfind('/').map_or(0, |slash| slash + 1));
        let dir = if head.is_empty() {
            cwd.to_owned()
        } else {
            normalize(&expand(head, cwd, home))
        };
        Some(CompletionQuery {
            head: head.to_owned(),
            dir,
            prefix: prefix.to_owned(),
        })
    }

    /// The names of `names` (a listing of [`dir`](Self::dir): name and whether a folder) that
    /// start with the prefix: those matching it as typed first, then those matching it only
    /// ignoring case, each group sorted by `order`, which is the file list's natural name
    /// order, so the popup lists names as the folder does.
    ///
    /// Hidden names (a leading `.` or a trailing `~`) are left out unless `show_hidden` or the
    /// prefix starts with a dot. So are names that are not UTF-8: the entry holds text, and
    /// the text of such a name would name another file.
    pub fn candidates<'a>(
        &self,
        names: impl IntoIterator<Item = (&'a OsStr, bool)>,
        show_hidden: bool,
        mut order: impl FnMut(&str, &str) -> Ordering,
    ) -> Vec<Candidate> {
        let show_hidden = show_hidden || self.prefix.starts_with('.');
        let folded_prefix = self.prefix.to_lowercase();
        let mut found: Vec<(bool, &str, bool)> = names
            .into_iter()
            .filter_map(|(name, is_dir)| {
                let name = name.to_str()?;
                if !show_hidden && (name.starts_with('.') || name.ends_with('~')) {
                    return None;
                }
                let folded_only = if name.starts_with(&self.prefix) {
                    false
                } else if name.to_lowercase().starts_with(&folded_prefix) {
                    true
                } else {
                    return None;
                };
                Some((folded_only, name, is_dir))
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| order(a.1, b.1)));
        found
            .into_iter()
            .map(|(_, name, is_dir)| {
                let text = if is_dir {
                    format!("{name}/")
                } else {
                    name.to_owned()
                };
                Candidate::new(text, is_dir)
            })
            .collect()
    }

    /// The entry's text after Tab: the head and the only candidate, or the head and what every
    /// candidate starts with (compared ignoring case, spelt as the first one); `None` when that
    /// adds nothing to the prefix.
    pub fn complete(&self, candidates: &[Candidate]) -> Option<String> {
        let completion = match candidates {
            [] => return None,
            [only] => only.text.as_str(),
            [first, rest @ ..] => {
                let len = rest.iter().fold(first.text.len(), |len, other| {
                    common_prefix_len(&first.text[..len], &other.text)
                });
                let common = &first.text[..len];
                if common.chars().count() <= self.prefix.chars().count() {
                    return None;
                }
                common
            }
        };
        (completion != self.prefix).then(|| format!("{}{completion}", self.head))
    }

    /// The entry's text with `candidate` picked.
    pub fn pick(&self, candidate: &Candidate) -> String {
        format!("{}{}", self.head, candidate.text)
    }
}

/// The length in bytes of the longest start of `a` that `b` starts with too, ignoring case.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x.to_lowercase().eq(y.to_lowercase()))
        .map(|(x, _)| x.len_utf8())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::ffi::OsStrExt;

    const HOME: &str = "/home/u";

    fn place(label: &str, path: &str, icon: &'static str) -> Place {
        Place {
            label: label.into(),
            path: path.into(),
            icon,
        }
    }

    /// The devices of a machine with a disk at `/mnt/HDD` and a backup disk inside it.
    fn mounts() -> Vec<Place> {
        vec![
            place("HDD", "/mnt/HDD", "drive-harddisk"),
            place("backup", "/mnt/HDD/backup", "drive-harddisk"),
            place("Computer", "/", "computer"),
        ]
    }

    /// The crumbs of `cwd` down to `deepest`, as (label, current) pairs.
    fn crumb_labels(cwd: &str, deepest: &str, mounts: &[Place]) -> Vec<(String, bool)> {
        crumbs(Path::new(cwd), Path::new(deepest), Path::new(HOME), mounts)
            .into_iter()
            .map(|crumb| (crumb.label, crumb.current))
            .collect()
    }

    fn owned(crumbs: &[(&str, bool)]) -> Vec<(String, bool)> {
        crumbs
            .iter()
            .map(|&(label, current)| (label.to_owned(), current))
            .collect()
    }

    #[test]
    fn normalizing_is_lexical() {
        let cases = [
            ("/a/./b//c/../d/", "/a/b/d"),
            ("/a/b/..", "/a"),
            ("/..", "/"),
            ("/../../x", "/x"),
            ("//x", "/x"),
            ("/", "/"),
            ("a/../..", ".."),
            ("a/..", "."),
            ("./a", "a"),
            ("../a/../b", "../b"),
        ];
        for (path, expected) in cases {
            assert_eq!(normalize(Path::new(path)), Path::new(expected), "{path}");
        }
    }

    #[test]
    fn crumbs_start_at_home() {
        let crumbs = crumbs(
            Path::new("/home/u/Pictures/2026"),
            Path::new("/home/u/Pictures/2026"),
            Path::new(HOME),
            &mounts(),
        );
        assert_eq!(
            crumbs,
            [
                Crumb {
                    label: "Home".into(),
                    path: HOME.into(),
                    icon: Some("user-home"),
                    current: false,
                },
                Crumb {
                    label: "Pictures".into(),
                    path: "/home/u/Pictures".into(),
                    icon: None,
                    current: false,
                },
                Crumb {
                    label: "2026".into(),
                    path: "/home/u/Pictures/2026".into(),
                    icon: None,
                    current: true,
                },
            ]
        );
        assert_eq!(
            crumb_labels(HOME, HOME, &mounts()),
            owned(&[("Home", true)])
        );
    }

    #[test]
    fn crumbs_start_at_the_innermost_mount() {
        let crumbs = crumbs(
            Path::new("/mnt/HDD/Pictures"),
            Path::new("/mnt/HDD/Pictures"),
            Path::new(HOME),
            &mounts(),
        );
        assert_eq!(crumbs[0].label, "HDD");
        assert_eq!(crumbs[0].path, Path::new("/mnt/HDD"));
        assert_eq!(crumbs[0].icon, Some("drive-harddisk"));
        assert_eq!(crumbs[1].path, Path::new("/mnt/HDD/Pictures"));
        assert_eq!(
            crumb_labels("/mnt/HDD/backup/2025", "/mnt/HDD/backup/2025", &mounts()),
            owned(&[("backup", false), ("2025", true)])
        );
        // /mnt/HDDx is not on /mnt/HDD.
        assert_eq!(
            crumb_labels("/mnt/HDDx", "/mnt/HDDx", &mounts()),
            owned(&[("Computer", false), ("mnt", false), ("HDDx", true)])
        );
    }

    #[test]
    fn crumbs_start_at_computer_elsewhere() {
        assert_eq!(
            crumb_labels("/etc/xdg", "/etc/xdg", &[]),
            owned(&[("Computer", false), ("etc", false), ("xdg", true)])
        );
        assert_eq!(crumb_labels("/", "/", &[]), owned(&[("Computer", true)]));
        let crumbs = crumbs(Path::new("/"), Path::new("/"), Path::new(HOME), &[]);
        assert_eq!(crumbs[0].icon, Some("computer"));
        // Above home: the path from the root, home's folders included.
        assert_eq!(
            crumb_labels("/home", "/home/u/x", &mounts()),
            owned(&[
                ("Computer", false),
                ("home", true),
                ("u", false),
                ("x", false)
            ])
        );
    }

    #[test]
    fn crumbs_keep_the_way_back_down() {
        // Up from /home/u/a/b/c to /home/u/a: b and c stay.
        assert_eq!(
            crumb_labels("/home/u/a", "/home/u/a/b/c", &mounts()),
            owned(&[("Home", false), ("a", true), ("b", false), ("c", false)])
        );
        // Sideways to /home/u/d: they go.
        let deepest = deepest(Path::new("/home/u/a/b/c"), Path::new("/home/u/d"));
        assert_eq!(deepest, Path::new("/home/u/d"));
        assert_eq!(
            crumb_labels("/home/u/d", "/home/u/a/b/c", &mounts()),
            owned(&[("Home", false), ("d", true)])
        );
        assert_eq!(
            super::deepest(Path::new("/home/u/a/b"), Path::new("/home/u/a")),
            Path::new("/home/u/a/b")
        );
        // /home/u/ab is not inside /home/u/a.
        assert_eq!(
            super::deepest(Path::new("/home/u/ab"), Path::new("/home/u/a")),
            Path::new("/home/u/a")
        );
    }

    #[test]
    fn crumbs_of_names_that_are_not_utf8() {
        let cwd = Path::new(OsStr::from_bytes(b"/srv/caf\xe9"));
        let crumbs = crumbs(cwd, cwd, Path::new(HOME), &[]);
        assert_eq!(crumbs[2].label, "caf\u{FFFD}");
        assert_eq!(crumbs[2].path, cwd);
    }

    /// A crumb shows its folder's name as the list shows it: a U+202E before `fdp.exe` would
    /// make it read `exe.pdf`, and a newline would break it in two.
    #[test]
    fn crumbs_are_shown_safely() {
        let cwd = Path::new("/home/u/Invoices\u{202E}fdp.exe/two\nlines");
        let crumbs = crumbs(cwd, cwd, Path::new(HOME), &[]);
        let labels: Vec<&str> = crumbs.iter().map(|crumb| crumb.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Home", "Invoices\u{FFFD}fdp.exe", "two\u{FFFD}lines"]
        );
        assert_eq!(crumbs[2].path, cwd);
    }

    fn parse(input: &str) -> Result<PathBuf, LocationError> {
        parse_location(input, Path::new("/srv/cwd"), Path::new(HOME))
    }

    #[test]
    fn locations_are_parsed() {
        let cases = [
            ("~", "/home/u"),
            ("~/", "/home/u"),
            ("~/Documents/../Music", "/home/u/Music"),
            ("~//x", "/home/u/x"),
            // Only `~` and `~/` stand for home.
            ("~other/x", "/srv/cwd/~other/x"),
            ("/etc/./xdg/..", "/etc"),
            ("//x", "/x"),
            ("sub/../other", "/srv/cwd/other"),
            ("..", "/srv"),
            ("../../../..", "/"),
            ("file.txt", "/srv/cwd/file.txt"),
            ("notes:draft", "/srv/cwd/notes:draft"),
            (" spaced ", "/srv/cwd/ spaced "),
            ("file:///tmp/a%20b", "/tmp/a b"),
            ("file://localhost/tmp/x/../y", "/tmp/y"),
            (" file:///tmp/x\n", "/tmp/x"),
        ];
        for (input, expected) in cases {
            assert_eq!(parse(input), Ok(PathBuf::from(expected)), "{input:?}");
        }
    }

    #[test]
    fn locations_that_name_nothing_local() {
        assert_eq!(parse(""), Err(LocationError::Empty));
        assert_eq!(parse("file://server/x"), Err(LocationError::NotLocal));
        assert_eq!(parse("sftp://server/x"), Err(LocationError::NotLocal));
        assert_eq!(parse("smb://nas/share"), Err(LocationError::NotLocal));
        assert_eq!(parse("file:///a%2Fb"), Err(LocationError::NotLocal));
        // Not a scheme: names.
        assert_eq!(parse("1a://x"), Ok(PathBuf::from("/srv/cwd/1a:/x")));
        assert_eq!(parse("a b://x"), Ok(PathBuf::from("/srv/cwd/a b:/x")));
    }

    fn query(input: &str) -> Option<(String, PathBuf, String)> {
        CompletionQuery::new(input, Path::new("/srv/cwd"), Path::new(HOME))
            .map(|query| (query.head, query.dir, query.prefix))
    }

    fn split(head: &str, dir: &str, prefix: &str) -> Option<(String, PathBuf, String)> {
        Some((head.into(), dir.into(), prefix.into()))
    }

    #[test]
    fn completion_splits_at_the_last_slash() {
        assert_eq!(query("/usr/sh"), split("/usr/", "/usr", "sh"));
        assert_eq!(query("/"), split("/", "/", ""));
        assert_eq!(query("~/Doc"), split("~/", HOME, "Doc"));
        assert_eq!(
            query("~/Documents/"),
            split("~/Documents/", "/home/u/Documents", "")
        );
        assert_eq!(query("a/b/c"), split("a/b/", "/srv/cwd/a/b", "c"));
        assert_eq!(query("../x"), split("../", "/srv", "x"));
        assert_eq!(query("foo"), split("", "/srv/cwd", "foo"));
        assert_eq!(query(""), split("", "/srv/cwd", ""));
        assert_eq!(query("~"), split("", "/srv/cwd", "~"));
        assert_eq!(query("file:///tmp/x"), None);
    }

    /// A folder's listing: (name, is a folder).
    const NAMES: &[(&str, bool)] = &[
        ("Documents", true),
        ("doc.txt", false),
        ("docs", true),
        (".dotfile", false),
        ("Downloads", true),
        ("dog~", false),
        ("other", false),
        ("DOC-2.txt", false),
    ];

    fn names() -> impl Iterator<Item = (&'static OsStr, bool)> {
        NAMES
            .iter()
            .map(|&(name, is_dir)| (OsStr::new(name), is_dir))
    }

    fn texts(candidates: &[Candidate]) -> Vec<&str> {
        candidates
            .iter()
            .map(|candidate| candidate.text.as_str())
            .collect()
    }

    fn candidates(input: &str, show_hidden: bool) -> Vec<Candidate> {
        let query = CompletionQuery::new(input, Path::new("/srv/cwd"), Path::new(HOME)).unwrap();
        query.candidates(names(), show_hidden, str::cmp)
    }

    #[test]
    fn candidates_matching_as_typed_come_first() {
        let found = candidates("do", false);
        assert_eq!(
            texts(&found),
            ["doc.txt", "docs/", "DOC-2.txt", "Documents/", "Downloads/"]
        );
        assert!(found[1].is_dir);
        assert!(!found[0].is_dir);
        assert_eq!(
            texts(&candidates("Do", false)),
            ["Documents/", "Downloads/", "DOC-2.txt", "doc.txt", "docs/"]
        );
        assert_eq!(texts(&candidates("x/zz", false)), Vec::<&str>::new());
    }

    #[test]
    fn candidates_are_in_the_callers_order() {
        let query = CompletionQuery::new("do", Path::new("/"), Path::new(HOME)).unwrap();
        let found = query.candidates(names(), false, |a, b| b.cmp(a));
        assert_eq!(
            texts(&found),
            ["docs/", "doc.txt", "Downloads/", "Documents/", "DOC-2.txt"]
        );
    }

    #[test]
    fn hidden_candidates_need_a_dot_or_show_hidden() {
        assert_eq!(
            texts(&candidates("", false)),
            [
                "DOC-2.txt",
                "Documents/",
                "Downloads/",
                "doc.txt",
                "docs/",
                "other"
            ]
        );
        assert_eq!(texts(&candidates(".", false)), [".dotfile"]);
        assert_eq!(texts(&candidates("dog", false)), Vec::<&str>::new());
        assert_eq!(texts(&candidates("dog", true)), ["dog~"]);
        assert_eq!(candidates("", true).len(), NAMES.len());
    }

    #[test]
    fn candidates_that_are_not_utf8_are_left_out() {
        let query = CompletionQuery::new("caf", Path::new("/"), Path::new(HOME)).unwrap();
        let names = [
            (OsStr::from_bytes(b"caf\xe9"), false),
            (OsStr::new("café"), false),
        ];
        assert_eq!(texts(&query.candidates(names, false, str::cmp)), ["café"]);
    }

    /// The popup shows a name as the list shows it, and picking it inserts the name itself,
    /// which is the file's.
    #[test]
    fn candidates_are_shown_safely_and_picked_as_they_are() {
        let query = CompletionQuery::new("inv", Path::new("/"), Path::new(HOME)).unwrap();
        let names = [
            (OsStr::new("invoice\u{202E}fdp.exe"), false),
            (OsStr::new("invoices\n"), true),
        ];
        let found = query.candidates(names, false, str::cmp);
        assert_eq!(texts(&found), ["invoices\n/", "invoice\u{202E}fdp.exe"]);
        let shown: Vec<&str> = found.iter().map(|found| &*found.display).collect();
        assert_eq!(shown, ["invoices\u{FFFD}/", "invoice\u{FFFD}fdp.exe"]);
        assert_eq!(query.pick(&found[1]), "invoice\u{202E}fdp.exe");
    }

    fn complete(input: &str, texts: &[&str]) -> Option<String> {
        let query = CompletionQuery::new(input, Path::new("/srv/cwd"), Path::new(HOME)).unwrap();
        let candidates: Vec<Candidate> = texts
            .iter()
            .map(|text| Candidate::new((*text).to_owned(), text.ends_with('/')))
            .collect();
        query.complete(&candidates)
    }

    #[test]
    fn tab_inserts_the_longest_common_prefix() {
        assert_eq!(
            complete("~/Doc", &["Documents/"]),
            Some("~/Documents/".into())
        );
        assert_eq!(complete("/usr/sh", &["share/"]), Some("/usr/share/".into()));
        // A lone candidate fixes the case.
        assert_eq!(complete("readme", &["README"]), Some("README".into()));
        assert_eq!(complete("README", &["README"]), None);
        assert_eq!(
            complete("x/D", &["Documents/", "Downloads/"]),
            Some("x/Do".into())
        );
        assert_eq!(
            complete("x/d", &["Documents/", "Downloads/"]),
            Some("x/Do".into())
        );
        assert_eq!(complete("x/Do", &["Documents/", "Downloads/"]), None);
        // Compared ignoring case, spelt as the first.
        assert_eq!(
            complete("rep", &["report-2.txt", "Report.txt"]),
            Some("report".into())
        );
        assert_eq!(complete("", &["abc", "abd", "ab"]), Some("ab".into()));
        assert_eq!(complete("é", &["été", "Été/"]), Some("été".into()));
        assert_eq!(complete("x", &[]), None);
        // Candidates whose case differs in a way that shortens the common part never cut the
        // prefix.
        assert_eq!(complete("i", &["Ix", "İx"]), None);
    }

    #[test]
    fn picking_keeps_the_head() {
        let query = CompletionQuery::new("~/Doc", Path::new("/"), Path::new(HOME)).unwrap();
        let candidate = Candidate::new("Documents/".into(), true);
        assert_eq!(query.pick(&candidate), "~/Documents/");
    }
}
