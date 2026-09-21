//! The request's filters and choices, as the dialog applies them and returns them (04 §9.2,
//! §9.3).
//!
//! A filter is a name and a list of patterns, and a file passes when any pattern matches. A
//! glob (kind 0) is matched against the file name, case-sensitively as the FileChooser portal
//! documents (applications write `*.[iI][cC][oO]` for any case). A MIME pattern (kind 1) is a
//! type or one of its aliases, which the file's type must be or be a subclass of, a media type
//! (`image/*`), or `*/*` for everything. Directories are never filtered, and whether a file
//! that does not pass is hidden or only dimmed is the model's business.

use std::cell::Cell;
use std::sync::Arc;

use skarn_file_chooser::ipc::{Filter, Options};
use tracing::warn;

use crate::mime::{self, MimeDb, MimeId};

/// The kinds of a filter's `(kind, pattern)` pairs.
const GLOB: u32 = 0;
const MIME_TYPE: u32 = 1;

/// The filters a request offers, and the one in use.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    offered: Vec<CompiledFilter>,
    /// The index of the filter in use in `offered`, unless that is empty.
    current: usize,
}

impl Filters {
    /// The filters of `options` (04 §9.2):
    ///
    /// * with `filters`, those, the one in use being the one equal to `current_filter`, else
    ///   the one of the same name, else the first;
    /// * without, `current_filter` alone, which then applies unconditionally;
    /// * with neither, none: every file passes, and the dialog shows no filter.
    pub fn new(options: &Options, db: &Arc<MimeDb>) -> Filters {
        let filters = options.filters.as_deref().unwrap_or_default();
        let current = options.current_filter.as_ref();
        if filters.is_empty() {
            return Filters {
                offered: current
                    .map(|filter| CompiledFilter::new(filter, db))
                    .into_iter()
                    .collect(),
                current: 0,
            };
        }
        let current = current
            .and_then(|current| {
                let by_name = || filters.iter().position(|filter| filter.0 == current.0);
                filters
                    .iter()
                    .position(|filter| filter == current)
                    .or_else(by_name)
            })
            .unwrap_or(0);
        Filters {
            offered: filters
                .iter()
                .map(|filter| CompiledFilter::new(filter, db))
                .collect(),
            current,
        }
    }

    /// The filters to pick from, in request order.
    pub fn offered(&self) -> &[CompiledFilter] {
        &self.offered
    }

    /// The index of the filter in use in [`offered`](Self::offered); `None` without filters.
    pub fn current_index(&self) -> Option<usize> {
        (self.current < self.offered.len()).then_some(self.current)
    }

    /// The filter in use; `None` without filters.
    pub fn current(&self) -> Option<&CompiledFilter> {
        self.offered.get(self.current)
    }

    /// Puts `offered()[index]` in use. False, and nothing changes, when there is no such filter.
    pub fn select(&mut self, index: usize) -> bool {
        let exists = index < self.offered.len();
        if exists {
            self.current = index;
        }
        exists
    }

    /// Whether a file called `name`, of type `mime`, passes the filter in use (see
    /// [`CompiledFilter::matches`]). Every file passes without filters.
    pub fn matches(&self, name: &str, mime: MimeId) -> bool {
        self.current()
            .is_none_or(|filter| filter.matches(name, mime))
    }

    /// The `current_filter` result: the filter in use exactly as the request gave it, which the
    /// portal compares with what it sent (contract §4.4). `None` without filters.
    pub fn result(&self) -> Option<Filter> {
        self.current().map(|filter| filter.source.clone())
    }
}

/// One filter, compiled for testing a folder's files against it.
#[derive(Clone, Debug)]
pub struct CompiledFilter {
    /// The filter as the request gave it.
    source: Filter,
    globs: Vec<Glob>,
    /// The MIME patterns, lower-cased: MIME types ignore case, and the database's are lower
    /// case.
    types: Vec<Box<str>>,
    db: Arc<MimeDb>,
    /// Whether `types` matches, per type of `db`, worked out on first use: a MIME pattern walks
    /// the subclass graph, and a folder has many files but few types. Empty without MIME
    /// patterns.
    memo: Box<[Cell<Memo>]>,
}

#[derive(Clone, Copy, Debug)]
enum Memo {
    Unknown,
    No,
    Yes,
}

#[derive(Clone, Debug)]
enum Glob {
    /// `*` followed by plain text, the form of nearly every filter's globs (`*.png`, also `*`):
    /// the name ends with the text. `ends_with` agrees with the general matcher and is much
    /// cheaper.
    Suffix(Box<str>),
    Pattern(glob::Pattern),
}

impl Glob {
    fn compile(pattern: &str) -> Option<Glob> {
        match pattern.strip_prefix('*') {
            Some(suffix) if !mime::has_wildcards(suffix) => Some(Glob::Suffix(suffix.into())),
            _ => mime::compile_glob(pattern).map(Glob::Pattern),
        }
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Glob::Suffix(suffix) => mime::ends_with(name, suffix),
            Glob::Pattern(pattern) => pattern.matches_with(name, mime::GLOB_OPTIONS),
        }
    }
}

impl CompiledFilter {
    /// `filter`, with the MIME types of `db`. A glob the matcher refuses (an unclosed `[`) is
    /// left out and logged; the other patterns still count.
    pub fn new(filter: &Filter, db: &Arc<MimeDb>) -> CompiledFilter {
        let (name, patterns) = filter;
        let mut globs = Vec::new();
        let mut types = Vec::new();
        for (kind, pattern) in patterns {
            match *kind {
                GLOB => match Glob::compile(pattern) {
                    Some(glob) => globs.push(glob),
                    None => warn!(
                        filter = name.as_str(),
                        pattern = pattern.as_str(),
                        "filter pattern ignored: not a valid glob"
                    ),
                },
                MIME_TYPE => types.push(pattern.to_ascii_lowercase().into_boxed_str()),
                // `Request::sanitize` dropped the other kinds.
                _ => {}
            }
        }
        let memo = if types.is_empty() {
            Box::default()
        } else {
            vec![Cell::new(Memo::Unknown); db.type_count()].into_boxed_slice()
        };
        CompiledFilter {
            source: filter.clone(),
            globs,
            types,
            db: Arc::clone(db),
            memo,
        }
    }

    /// The name the user picks the filter by.
    pub fn name(&self) -> &str {
        &self.source.0
    }

    /// Whether a file called `name` (as text: lossy for a name that is not UTF-8) passes: one
    /// of the globs matches the name, or one of the MIME patterns its type `mime`, an id of the
    /// database the filter was compiled with.
    pub fn matches(&self, name: &str, mime: MimeId) -> bool {
        self.matches_glob(name) || self.matches_type(mime)
    }

    /// Whether one of the globs matches `name`, the MIME patterns aside. The Save mode swaps a
    /// name's extension on a filter change only when the previous filter's globs matched it
    /// (04 §9.2).
    pub fn matches_glob(&self, name: &str) -> bool {
        self.globs.iter().any(|glob| glob.matches(name))
    }

    fn matches_type(&self, mime: MimeId) -> bool {
        let Some(memo) = self.memo.get(mime.index()) else {
            return false;
        };
        match memo.get() {
            Memo::Yes => true,
            Memo::No => false,
            Memo::Unknown => {
                let matches = self.types.iter().any(|pattern| {
                    matches!(&**pattern, "*" | "*/*") || self.db.is_a(mime, pattern)
                });
                memo.set(if matches { Memo::Yes } else { Memo::No });
                matches
            }
        }
    }

    /// The extension of the first glob that is `*.` and plain text (`jpg` of `*.jpg`, `tar.gz`
    /// of `*.tar.gz`): the one the Save mode gives the name when the user switches to this
    /// filter (04 §9.2).
    pub fn extension(&self) -> Option<&str> {
        self.globs.iter().find_map(|glob| match glob {
            Glob::Suffix(suffix) => suffix
                .strip_prefix('.')
                .filter(|extension| !extension.is_empty()),
            Glob::Pattern(_) => None,
        })
    }
}

/// The request's choices with the user's picks, in request order (04 §9.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    items: Vec<ChoiceState>,
}

/// One choice, as the footer shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceState {
    pub id: String,
    pub label: String,
    pub value: ChoiceValue,
}

/// What the user chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceValue {
    /// A checkbox: the choice has no options.
    Toggle(bool),
    /// A list of `options`, (id, label) pairs and never empty, of which `selected` is chosen.
    Pick {
        options: Vec<(String, String)>,
        selected: usize,
    },
}

impl Choices {
    /// The choices of `options`, each at its initial value: a checkbox is on when the request
    /// said `"true"` and off otherwise, a list is at the option the request named, else at
    /// its first.
    pub fn new(options: &Options) -> Choices {
        let items = options
            .choices
            .iter()
            .flatten()
            .map(|(id, label, choice_options, initial)| {
                let value = if choice_options.is_empty() {
                    ChoiceValue::Toggle(initial == "true")
                } else {
                    let selected = choice_options
                        .iter()
                        .position(|(option, _)| option == initial);
                    ChoiceValue::Pick {
                        options: choice_options.clone(),
                        selected: selected.unwrap_or(0),
                    }
                };
                ChoiceState {
                    id: id.clone(),
                    label: label.clone(),
                    value,
                }
            })
            .collect();
        Choices { items }
    }

    /// The choices, in request order.
    pub fn items(&self) -> &[ChoiceState] {
        &self.items
    }

    /// Chooses option `option` of the list `choice`. Anything else is ignored.
    pub fn pick(&mut self, choice: usize, option: usize) {
        if let Some(ChoiceState {
            value: ChoiceValue::Pick { options, selected },
            ..
        }) = self.items.get_mut(choice)
        {
            if option < options.len() {
                *selected = option;
            }
        }
    }

    /// Turns the checkbox `choice` on or off. Anything else is ignored.
    pub fn toggle(&mut self, choice: usize, on: bool) {
        if let Some(ChoiceState {
            value: ChoiceValue::Toggle(value),
            ..
        }) = self.items.get_mut(choice)
        {
            *value = on;
        }
    }

    /// The `choices` result: every choice once, in request order, with the id of its option
    /// or `"true"`/`"false"`. `None` when the request had no choices.
    pub fn results(&self) -> Option<Vec<(String, String)>> {
        if self.items.is_empty() {
            return None;
        }
        let value = |value: &ChoiceValue| match value {
            ChoiceValue::Toggle(on) => on.to_string(),
            ChoiceValue::Pick { options, selected } => options[*selected].0.clone(),
        };
        Some(
            self.items
                .iter()
                .map(|item| (item.id.clone(), value(&item.value)))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use skarn_file_chooser::ipc::Choice;

    fn filter(name: &str, patterns: &[(u32, &str)]) -> Filter {
        let patterns = patterns
            .iter()
            .map(|&(kind, pattern)| (kind, pattern.to_owned()));
        (name.to_owned(), patterns.collect())
    }

    fn compile(patterns: &[(u32, &str)]) -> (CompiledFilter, Arc<MimeDb>) {
        let db = Arc::new(MimeDb::fixture());
        (CompiledFilter::new(&filter("Test", patterns), &db), db)
    }

    /// The files of `names` that pass `filter`, their types looked up in `db`.
    fn passing<'a>(filter: &CompiledFilter, db: &MimeDb, names: &[&'a str]) -> Vec<&'a str> {
        let passes = |name: &&str| filter.matches(name, db.lookup(name));
        names.iter().copied().filter(passes).collect()
    }

    fn options(filters: Option<Vec<Filter>>, current_filter: Option<Filter>) -> Options {
        Options {
            filters,
            current_filter,
            ..Options::default()
        }
    }

    const NAMES: &[&str] = &[
        "a.png", "B.PNG", "c.svg", "d.pdf", "e.txt", "f.c", "g.h", "h.xml", "i.sh", "j.zzz",
        "README",
    ];

    #[test]
    fn globs_are_case_sensitive() {
        let (png, db) = compile(&[(GLOB, "*.png")]);
        assert_eq!(passing(&png, &db, NAMES), ["a.png"]);
        let (ico, db) = compile(&[(GLOB, "*.[iI][cC][oO]")]);
        let names = ["favicon.ico", "FAVICON.ICO", "x.Ico", "x.icon", "ico"];
        assert_eq!(
            passing(&ico, &db, &names),
            ["favicon.ico", "FAVICON.ICO", "x.Ico"]
        );
        let (readme, db) = compile(&[(GLOB, "README")]);
        assert_eq!(
            passing(&readme, &db, &["README", "readme", "README.md"]),
            ["README"]
        );
    }

    #[test]
    fn the_suffix_fast_path_agrees_with_glob() {
        let patterns = [
            "*.png", "*.tar.gz", "*", "*~", "*.", "*ab", "*.PNG", "*.é", "*]",
        ];
        let names = [
            "a.png", "a.PNG", ".png", "png", "x.tar.gz", "tar.gz", "backup~", "a.", "", "ab",
            "cab", "é.é", "a.é", "]", "a]",
        ];
        for pattern in patterns {
            let glob = Glob::compile(pattern).unwrap();
            assert!(matches!(glob, Glob::Suffix(_)), "{pattern}");
            let reference = glob::Pattern::new(pattern).unwrap();
            for name in names {
                assert_eq!(
                    glob.matches(name),
                    reference.matches_with(name, mime::GLOB_OPTIONS),
                    "{pattern} on {name:?}"
                );
            }
        }
        for pattern in ["*.[pP][nN][gG]", "a*", "*.p?g", "*.so.*"] {
            assert!(
                matches!(Glob::compile(pattern), Some(Glob::Pattern(_))),
                "{pattern}"
            );
        }
    }

    #[test]
    fn broken_globs_are_left_out() {
        let (filter, db) = compile(&[(GLOB, "*.["), (GLOB, "**.txt"), (GLOB, "***")]);
        assert_eq!(filter.globs.len(), 2);
        assert_eq!(
            passing(&filter, &db, &["e.txt", "a.png"]),
            ["e.txt", "a.png"]
        );
        let (filter, db) = compile(&[(GLOB, "*.[")]);
        assert!(passing(&filter, &db, NAMES).is_empty());
    }

    #[test]
    fn mime_patterns_follow_the_database() {
        let pass = |patterns: &[(u32, &str)]| {
            let (filter, db) = compile(patterns);
            passing(&filter, &db, NAMES)
        };
        assert_eq!(pass(&[(MIME_TYPE, "image/*")]), ["a.png", "B.PNG", "c.svg"]);
        assert_eq!(pass(&[(MIME_TYPE, "*/*")]), NAMES);
        assert_eq!(pass(&[(MIME_TYPE, "*")]), NAMES);
        assert_eq!(pass(&[(MIME_TYPE, "image/png")]), ["a.png", "B.PNG"]);
        assert_eq!(pass(&[(MIME_TYPE, "Image/PNG")]), ["a.png", "B.PNG"]);
        // Subclasses: C sources and headers, XML, SVG and scripts are plain text.
        assert_eq!(
            pass(&[(MIME_TYPE, "text/plain")]),
            ["c.svg", "e.txt", "f.c", "g.h", "h.xml", "i.sh", "README"]
        );
        assert_eq!(pass(&[(MIME_TYPE, "text/x-csrc")]), ["f.c", "g.h"]);
        // An alias names its type.
        assert_eq!(pass(&[(MIME_TYPE, "application/x-pdf")]), ["d.pdf"]);
        // Every file is a byte stream, a file of no known type only that.
        assert_eq!(pass(&[(MIME_TYPE, "application/octet-stream")]), NAMES);
        assert!(pass(&[(MIME_TYPE, "application/x-unknown")]).is_empty());
        // Any pattern will do.
        assert_eq!(
            pass(&[(GLOB, "*.zzz"), (MIME_TYPE, "application/pdf")]),
            ["d.pdf", "j.zzz"]
        );
        assert!(pass(&[]).is_empty());
    }

    #[test]
    fn mime_results_are_remembered() {
        let (filter, db) = compile(&[(MIME_TYPE, "text/plain")]);
        let csrc = db.lookup("f.c");
        assert!(matches!(filter.memo[csrc.index()].get(), Memo::Unknown));
        assert!(filter.matches("f.c", csrc));
        assert!(matches!(filter.memo[csrc.index()].get(), Memo::Yes));
        assert!(filter.matches("other.c", csrc));
        let pdf = db.lookup("d.pdf");
        assert!(!filter.matches("d.pdf", pdf));
        assert!(matches!(filter.memo[pdf.index()].get(), Memo::No));
        // Without MIME patterns there is nothing to remember.
        let (globs, _) = compile(&[(GLOB, "*.c")]);
        assert!(globs.memo.is_empty());
    }

    #[test]
    fn the_initial_filter_is_current_filter_else_its_name_else_the_first() {
        let db = Arc::new(MimeDb::fixture());
        let images = filter("Images", &[(GLOB, "*.png"), (MIME_TYPE, "image/*")]);
        let text = filter("Text", &[(MIME_TYPE, "text/plain")]);
        let all = filter("All files", &[(GLOB, "*")]);
        let list = vec![images.clone(), text.clone(), all.clone()];

        let filters = Filters::new(&options(Some(list.clone()), Some(text.clone())), &db);
        assert_eq!(filters.current_index(), Some(1));
        assert_eq!(filters.result(), Some(text.clone()));
        let names: Vec<_> = filters.offered().iter().map(CompiledFilter::name).collect();
        assert_eq!(names, ["Images", "Text", "All files"]);

        // Same name, other patterns: the offered one, as the request listed it.
        let renamed = filter("All files", &[(GLOB, "*.*")]);
        let filters = Filters::new(&options(Some(list.clone()), Some(renamed)), &db);
        assert_eq!(filters.current_index(), Some(2));
        assert_eq!(filters.result(), Some(all));

        let unknown = filter("Other", &[(GLOB, "*.x")]);
        let filters = Filters::new(&options(Some(list.clone()), Some(unknown)), &db);
        assert_eq!(filters.current_index(), Some(0));
        let filters = Filters::new(&options(Some(list), None), &db);
        assert_eq!(filters.current_index(), Some(0));
        assert_eq!(filters.result(), Some(images));
        assert!(filters.matches("a.png", db.lookup("a.png")));
        assert!(!filters.matches("e.txt", db.lookup("e.txt")));
    }

    #[test]
    fn current_filter_alone_applies_unconditionally() {
        let db = Arc::new(MimeDb::fixture());
        let text = filter("Text", &[(MIME_TYPE, "text/plain")]);
        for filters in [None, Some(Vec::new())] {
            let filters = Filters::new(&options(filters, Some(text.clone())), &db);
            assert_eq!(filters.offered().len(), 1);
            assert_eq!(filters.current_index(), Some(0));
            assert!(filters.matches("e.txt", db.lookup("e.txt")));
            assert!(!filters.matches("a.png", db.lookup("a.png")));
            assert_eq!(filters.result(), Some(text.clone()));
        }
    }

    #[test]
    fn without_filters_every_file_passes() {
        let db = Arc::new(MimeDb::fixture());
        let mut filters = Filters::new(&Options::default(), &db);
        assert!(filters.offered().is_empty());
        assert_eq!(filters.current_index(), None);
        assert!(filters.current().is_none());
        assert!(filters.matches("j.zzz", db.lookup("j.zzz")));
        assert_eq!(filters.result(), None);
        assert!(!filters.select(0));
        assert_eq!(
            Filters::new(&options(Some(Vec::new()), None), &db).result(),
            None
        );
    }

    #[test]
    fn selecting_a_filter() {
        let db = Arc::new(MimeDb::fixture());
        let list = vec![
            filter("PNG", &[(GLOB, "*.png")]),
            filter("PDF", &[(GLOB, "*.pdf")]),
        ];
        let mut filters = Filters::new(&options(Some(list.clone()), None), &db);
        assert!(filters.select(1));
        assert_eq!(filters.result(), Some(list[1].clone()));
        assert!(filters.matches("d.pdf", db.lookup("d.pdf")));
        assert!(!filters.select(2));
        assert_eq!(filters.current_index(), Some(1));
    }

    #[test]
    fn extensions_for_the_save_mode() {
        let extension =
            |patterns: &[(u32, &str)]| compile(patterns).0.extension().map(str::to_owned);
        let jpeg = [
            (GLOB, "*.[jJ][pP][gG]"),
            (MIME_TYPE, "image/jpeg"),
            (GLOB, "*.jpg"),
            (GLOB, "*.jpeg"),
        ];
        assert_eq!(extension(&jpeg).as_deref(), Some("jpg"));
        assert_eq!(extension(&[(GLOB, "*.tar.gz")]).as_deref(), Some("tar.gz"));
        assert_eq!(
            extension(&[(GLOB, "*"), (GLOB, "*."), (GLOB, "*.md")]).as_deref(),
            Some("md")
        );
        assert_eq!(extension(&[(MIME_TYPE, "image/png")]), None);
        assert_eq!(extension(&[(GLOB, "*~")]), None);

        let (filter, _) = compile(&[(GLOB, "*.png"), (MIME_TYPE, "image/*")]);
        assert!(filter.matches_glob("report.png"));
        assert!(!filter.matches_glob("report.jpg"));
    }

    fn choice(id: &str, options: &[(&str, &str)], initial: &str) -> Choice {
        let options = options
            .iter()
            .map(|&(id, label)| (id.to_owned(), label.to_owned()));
        (
            id.to_owned(),
            format!("{id} label"),
            options.collect(),
            initial.to_owned(),
        )
    }

    #[test]
    fn choices_start_as_requested() {
        let options = Options {
            choices: Some(vec![
                choice(
                    "encoding",
                    &[("utf8", "Unicode"), ("latin15", "Western")],
                    "latin15",
                ),
                choice("eol", &[("lf", "Unix"), ("crlf", "Windows")], "unknown"),
                choice("reencode", &[], "true"),
                choice("backup", &[], ""),
                choice("strip", &[], "yes"),
            ]),
            ..Options::default()
        };
        let choices = Choices::new(&options);
        let items = choices.items();
        assert_eq!(items[0].label, "encoding label");
        assert_eq!(
            items[0].value,
            ChoiceValue::Pick {
                options: vec![
                    ("utf8".into(), "Unicode".into()),
                    ("latin15".into(), "Western".into())
                ],
                selected: 1
            }
        );
        let results = choices.results().unwrap();
        let results: Vec<_> = results
            .iter()
            .map(|(id, value)| (id.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            results,
            [
                ("encoding", "latin15"),
                ("eol", "lf"),
                ("reencode", "true"),
                ("backup", "false"),
                ("strip", "false")
            ]
        );
    }

    #[test]
    fn choices_change_as_the_user_picks() {
        let options = Options {
            choices: Some(vec![
                choice(
                    "encoding",
                    &[("utf8", "Unicode"), ("latin15", "Western")],
                    "",
                ),
                choice("reencode", &[], "false"),
            ]),
            ..Options::default()
        };
        let mut choices = Choices::new(&options);
        choices.pick(0, 1);
        choices.toggle(1, true);
        // Out of range, or the wrong kind of choice: ignored.
        choices.pick(0, 2);
        choices.pick(1, 0);
        choices.toggle(0, false);
        choices.toggle(2, false);
        let results = choices.results().unwrap();
        assert_eq!(
            results,
            [
                ("encoding".to_owned(), "latin15".to_owned()),
                ("reencode".to_owned(), "true".to_owned())
            ]
        );
        assert_eq!(choices.items()[1].id, "reencode");
    }

    #[test]
    fn no_choices_no_result() {
        assert_eq!(Choices::new(&Options::default()).results(), None);
        let options = Options {
            choices: Some(Vec::new()),
            ..Options::default()
        };
        assert_eq!(Choices::new(&options).results(), None);
    }
}
