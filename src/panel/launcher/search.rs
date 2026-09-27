//! The launcher's search and its categories (03 §6.2, the port's `services/Apps.qml:14-107`):
//! pure, so the ranking, its ties and its speed are tested without a popup.
//!
//! **Ranking.** The trimmed query is folded to Unicode lowercase and matched against each entry,
//! whose strings were folded once when the catalogue arrived ([`Entry::new`]). The first tier
//! an entry reaches ranks it: 0 its name starts with the query, 1 a later word of its name does,
//! 2 its name holds the query, 3 its generic name does, 4 a keyword starts with it, 5 its
//! comment or desktop id holds it; an entry reaching none is left out. The catalogue is kept
//! sorted by folded name, then desktop id, so putting each entry in its tier's bucket in that
//! order gives the ties as 03 wants them, in one pass: 5000 entries rank in well under the 2 ms
//! a keystroke may take (AP §4.7).
//!
//! **Categories.** The freedesktop main categories an entry lists map to the twelve rows of the
//! launcher's left pane, in the port's order and with its names; an entry that lists none is
//! "Other".

use skarn_panel_proto::panel::MainCategories;

/// What an entry is searched by, folded to lowercase once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    name: String,
    generic_name: String,
    keywords: Vec<String>,
    comment: String,
    id: String,
}

impl Entry {
    /// An entry of the catalogue: its name, generic name, keywords, comment and desktop id.
    pub fn new(name: &str, generic_name: &str, keywords: &[String], comment: &str, id: &str) -> Entry {
        Entry {
            name: fold(name),
            generic_name: fold(generic_name),
            keywords: keywords.iter().map(|keyword| fold(keyword)).collect(),
            comment: fold(comment),
            id: fold(id),
        }
    }

    /// The first tier `query` (folded, not empty) reaches for this entry (see the module
    /// documentation), or `None`.
    fn tier(&self, query: &str) -> Option<usize> {
        if self.name.starts_with(query) {
            Some(0)
        } else if word_prefix(&self.name, query) {
            Some(1)
        } else if self.name.contains(query) {
            Some(2)
        } else if self.generic_name.contains(query) {
            Some(3)
        } else if self.keywords.iter().any(|keyword| keyword.starts_with(query)) {
            Some(4)
        } else if self.comment.contains(query) || self.id.contains(query) {
            Some(5)
        } else {
            None
        }
    }
}

/// `text` case-folded as the search compares it: Unicode lowercase.
pub fn fold(text: &str) -> String {
    text.to_lowercase()
}

/// The order the catalogue is kept in (and ties are broken by): the folded name, then the
/// desktop id.
pub fn catalogue_order(a: (&str, &str), b: (&str, &str)) -> std::cmp::Ordering {
    fold(a.0).cmp(&fold(b.0)).then_with(|| a.1.cmp(b.1))
}

/// Whether a word of `name` other than the first starts with `query`: a word starts after
/// anything that is not a letter or a digit.
fn word_prefix(name: &str, query: &str) -> bool {
    let mut previous: Option<char> = None;
    for (at, c) in name.char_indices() {
        if previous.is_some_and(|previous| !previous.is_alphanumeric())
            && c.is_alphanumeric()
            && name[at..].starts_with(query)
        {
            return true;
        }
        previous = Some(c);
    }
    false
}

/// The entries `query` finds, best first (see the module documentation), as indexes into
/// `entries`, which are in catalogue order. An empty (or blank) query finds nothing: the pane's
/// list shows then.
pub fn rank(entries: &[Entry], query: &str) -> Vec<usize> {
    let query = fold(query.trim());
    if query.is_empty() {
        return Vec::new();
    }
    let mut tiers: [Vec<usize>; 6] = Default::default();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(tier) = entry.tier(&query) {
            tiers[tier].push(index);
        }
    }
    tiers.concat()
}

/// A row of the launcher's left pane below Favourites and All Apps (the port's categories).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    AudioVideo,
    Development,
    Education,
    Games,
    Graphics,
    Internet,
    Office,
    Science,
    Settings,
    System,
    Utilities,
    Other,
}

impl Category {
    /// Every category, in the pane's order.
    pub const ALL: [Category; 12] = [
        Category::AudioVideo,
        Category::Development,
        Category::Education,
        Category::Games,
        Category::Graphics,
        Category::Internet,
        Category::Office,
        Category::Science,
        Category::Settings,
        Category::System,
        Category::Utilities,
        Category::Other,
    ];

    /// The main category it stands for (none for Other).
    fn flag(self) -> MainCategories {
        match self {
            Category::AudioVideo => MainCategories::AUDIO_VIDEO,
            Category::Development => MainCategories::DEVELOPMENT,
            Category::Education => MainCategories::EDUCATION,
            Category::Games => MainCategories::GAME,
            Category::Graphics => MainCategories::GRAPHICS,
            Category::Internet => MainCategories::NETWORK,
            Category::Office => MainCategories::OFFICE,
            Category::Science => MainCategories::SCIENCE,
            Category::Settings => MainCategories::SETTINGS,
            Category::System => MainCategories::SYSTEM,
            Category::Utilities => MainCategories::UTILITY,
            Category::Other => MainCategories::empty(),
        }
    }

    /// Whether an entry listing `categories` is in it.
    pub fn holds(self, categories: MainCategories) -> bool {
        match self {
            Category::Other => categories.is_empty(),
            _ => categories.contains(self.flag()),
        }
    }

    /// A stable key for its anchor (`launcher:pane:audio-video`).
    pub fn key(self) -> &'static str {
        match self {
            Category::AudioVideo => "audio-video",
            Category::Development => "development",
            Category::Education => "education",
            Category::Games => "games",
            Category::Graphics => "graphics",
            Category::Internet => "internet",
            Category::Office => "office",
            Category::Science => "science",
            Category::Settings => "settings",
            Category::System => "system",
            Category::Utilities => "utilities",
            Category::Other => "other",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::panel::config::SearchUrl;

    fn entry(name: &str, generic: &str, keywords: &[&str], comment: &str, id: &str) -> Entry {
        let keywords: Vec<String> = keywords.iter().map(|keyword| keyword.to_string()).collect();
        Entry::new(name, generic, &keywords, comment, id)
    }

    /// Names of `entries` (kept alongside them) that `query` finds, in order.
    fn found<'a>(names: &[&'a str], entries: &[Entry], query: &str) -> Vec<&'a str> {
        rank(entries, query).into_iter().map(|index| names[index]).collect()
    }

    #[test]
    fn ranking_tiers_and_ties() {
        // In catalogue order (folded name, then id), as the launcher keeps them.
        let rows = [
            ("Audio Firewall", "", &[][..], "", "audio-fw"),
            (
                "Files",
                "File Manager",
                &["folder", "explorer"][..],
                "Browse the file system",
                "org.kde.dolphin",
            ),
            ("Firefox", "Web Browser", &["internet"][..], "Browse the web", "firefox"),
            ("firefox", "", &[][..], "", "firefox-nightly"),
            (
                "Konsole",
                "Terminal",
                &["shell", "prompt"][..],
                "Command line",
                "org.kde.konsole",
            ),
            ("Profiler", "", &[][..], "", "fire.profiler"),
            ("Spitfire", "", &[][..], "", "spitfire"),
        ];
        let names: Vec<&str> = rows.iter().map(|row| row.0).collect();
        let entries: Vec<Entry> = rows
            .iter()
            .map(|(name, generic, keywords, comment, id)| entry(name, generic, keywords, comment, id))
            .collect();
        // Tier 0 (both Firefoxes, tied by name then id), 1 (a later word), 2 (inside the name),
        // 5 (the desktop id).
        assert_eq!(
            found(&names, &entries, "fire"),
            ["Firefox", "firefox", "Audio Firewall", "Spitfire", "Profiler"]
        );
        // Case and the spaces around do not matter.
        assert_eq!(found(&names, &entries, "  FIREFOX "), ["Firefox", "firefox"]);
        // The generic name (3) after the names; a keyword prefix (4); the comment (5).
        assert_eq!(found(&names, &entries, "terminal"), ["Konsole"]);
        assert_eq!(found(&names, &entries, "man"), ["Files", "Konsole"]);
        assert_eq!(found(&names, &entries, "expl"), ["Files"]);
        assert_eq!(found(&names, &entries, "sys"), ["Files"]);
        // A keyword only matches from its start.
        assert!(found(&names, &entries, "plorer").is_empty());
        // Nothing, and a blank query finds nothing (the pane shows).
        assert!(found(&names, &entries, "zzz").is_empty());
        assert!(found(&names, &entries, "   ").is_empty());
        // Unicode lowercase.
        let accents = [entry("Éditeur", "", &[], "", "editeur")];
        assert_eq!(rank(&accents, "édi"), [0]);
        assert_eq!(rank(&accents, "ÉDI"), [0]);
    }

    #[test]
    fn catalogue_order_is_folded_name_then_id() {
        let mut rows = vec![("b", "2"), ("B", "1"), ("a", "9"), ("Ä", "0")];
        rows.sort_by(|a, b| catalogue_order(*a, *b));
        assert_eq!(rows, [("a", "9"), ("B", "1"), ("b", "2"), ("Ä", "0")]);
    }

    #[test]
    fn ranking_5000_entries_under_2ms() {
        let entries: Vec<Entry> = (0..5000)
            .map(|n| {
                entry(
                    &format!("Application number {n}"),
                    &format!("Generic tool {n}"),
                    &["alpha", "beta", "gamma"],
                    "A made-up program for the benchmark, with a longer comment than most",
                    &format!("org.example.app{n}"),
                )
            })
            .collect();
        // Warm, then the slowest of a few keystrokes: a debug build is many times slower than
        // the release the budget is for, so it gets a generous bound.
        let bound = if cfg!(debug_assertions) {
            Duration::from_millis(40)
        } else {
            Duration::from_millis(2)
        };
        let mut worst = Duration::ZERO;
        for query in ["a", "app", "number 49", "zzz", "gam", "comment", "example.app12"] {
            let started = Instant::now();
            let found = rank(&entries, query);
            worst = worst.max(started.elapsed());
            std::hint::black_box(found);
        }
        assert!(worst < bound, "{worst:?} for a keystroke over 5000 entries");
        assert_eq!(rank(&entries, "number 4999"), [4999]);
    }

    #[test]
    fn percent_encoding_of_query() {
        // The web row's URL: every byte but RFC 3986's unreserved ones as %XX.
        let url = SearchUrl::try_from("https://duckduckgo.com/?q=%s".to_owned()).unwrap();
        assert_eq!(url.for_query("1 + 5"), "https://duckduckgo.com/?q=1%20%2B%205");
        assert_eq!(url.for_query("å"), "https://duckduckgo.com/?q=%C3%A5");
        assert_eq!(url.for_query("a-b_c.d~e"), "https://duckduckgo.com/?q=a-b_c.d~e");
    }

    #[test]
    fn categories_follow_the_main_categories() {
        let dev_util = MainCategories::DEVELOPMENT | MainCategories::UTILITY;
        let held: Vec<Category> = Category::ALL.into_iter().filter(|c| c.holds(dev_util)).collect();
        assert_eq!(held, [Category::Development, Category::Utilities]);
        let none: Vec<Category> = Category::ALL
            .into_iter()
            .filter(|c| c.holds(MainCategories::empty()))
            .collect();
        assert_eq!(none, [Category::Other]);
        assert_eq!(Category::ALL.len(), 12);
        assert!(Category::ALL.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
