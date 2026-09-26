//! The list's order: folders first, then by name, size or time (04 §11.3).
//!
//! Names sort naturally: a run of digits compares by its value, so `file2` comes before
//! `file10`, as in GTK's and KDE's dialogs. The rest compares by the lower-cased name, then
//! the name as shown, then its bytes, so no two names of a folder compare equal and the order
//! does not depend on the order the files were read in. Non-ASCII letters compare by code
//! point (`é` after `z`): there is no locale collation without a collation library.
//!
//! A folder arrives from the scanner in batches ([`crate::scan`]). Sorting the whole list for
//! every batch of a 100k-file folder would cost seconds on the way; [`merge_batch`] sorts only
//! the batch and merges it into the sorted list in one pass.

use std::cmp::Ordering;
use std::os::unix::ffi::OsStrExt;

use serde::{Deserialize, Serialize};

use super::entry::Entry;

/// The column the list is sorted by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortColumn {
    #[default]
    Name,
    Size,
    Modified,
}

/// How the list is sorted. Folders come first either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SortOrder {
    pub column: SortColumn,
    /// Largest, newest or last name first.
    pub descending: bool,
}

impl SortOrder {
    /// The order after a click on `column`'s header: the other direction when the list is
    /// sorted by `column` already, else `column` ascending.
    pub fn clicked(self, column: SortColumn) -> SortOrder {
        SortOrder {
            column,
            descending: self.column == column && !self.descending,
        }
    }

    /// Where `a` goes relative to `b`. Folders (and links to them) come before everything
    /// else. Sizes and times compare by value, an unknown time as the oldest, and equal ones
    /// fall back to the names, which always read A to Z: a descending size order lists the
    /// biggest files first, and files of one size alphabetically.
    ///
    /// A total order: only an entry compares equal to itself (a folder never has two entries
    /// of the same name).
    pub fn compare(self, a: &Entry, b: &Entry) -> Ordering {
        let folders_first = b.is_dir().cmp(&a.is_dir());
        folders_first.then_with(|| {
            let (by_column, by_name) = match self.column {
                SortColumn::Name => return directed(compare_names(a, b), self.descending),
                SortColumn::Size => (a.size.cmp(&b.size), compare_names(a, b)),
                SortColumn::Modified => (a.mtime.cmp(&b.mtime), compare_names(a, b)),
            };
            directed(by_column, self.descending).then(by_name)
        })
    }
}

fn directed(ordering: Ordering, descending: bool) -> Ordering {
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

/// The names of `a` and `b` compared: naturally by the sort key, then by the text shown (upper
/// case first), then by the raw bytes, which tells apart names whose shown text is the same
/// (bytes that are not UTF-8 all show as U+FFFD).
fn compare_names(a: &Entry, b: &Entry) -> Ordering {
    natural_cmp(&a.sort_key, &b.sort_key)
        .then_with(|| a.display.cmp(&b.display))
        .then_with(|| a.name.as_bytes().cmp(b.name.as_bytes()))
}

/// Compares `a` and `b` naturally, as GLib's `g_utf8_collate_key_for_filename` orders digits:
/// runs of ASCII digits compare by value (`2` < `10`, a run of any length), everything else by
/// code point. Of two values that are equal, the one written with more leading zeros comes
/// later, and only when nothing after it differs: `a1` < `a01` < `a001`, but `a01a` < `a1b`.
///
/// Equal only for equal strings.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    // What the two have in common compares equal, digits or not, so the comparison starts at
    // the first difference, or where the run of digits it falls into starts. Names in one
    // folder often share long prefixes (`IMG_2026…`). ASCII bytes never occur inside the
    // UTF-8 sequence of another character, and the order of UTF-8 bytes is that of code
    // points, so the bytes can be compared as they are.
    let mut start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while start > 0 && a[start - 1].is_ascii_digit() {
        start -= 1;
    }
    let (mut a, mut b) = (&a[start..], &b[start..]);
    let mut zeros = Ordering::Equal;
    loop {
        match (a.first(), b.first()) {
            (None, None) => return zeros,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (a_digits, a_rest) = split_digits(a);
                let (b_digits, b_rest) = split_digits(b);
                let a_value = trim_zeros(a_digits);
                let b_value = trim_zeros(b_digits);
                // Without leading zeros, the longer run is the greater value.
                let by_value = a_value
                    .len()
                    .cmp(&b_value.len())
                    .then_with(|| a_value.cmp(b_value));
                if by_value != Ordering::Equal {
                    return by_value;
                }
                if zeros == Ordering::Equal {
                    zeros = a_digits.len().cmp(&b_digits.len());
                }
                (a, b) = (a_rest, b_rest);
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                (a, b) = (&a[1..], &b[1..]);
            }
        }
    }
}

/// The leading run of ASCII digits of `text`, and the rest.
fn split_digits(text: &[u8]) -> (&[u8], &[u8]) {
    let len = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    text.split_at(len)
}

/// `digits` without its leading zeros (empty for zero).
fn trim_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&digit| digit == b'0').count();
    &digits[zeros..]
}

/// Adds `batch` to `sorted`, which is in the order of `compare`, keeping it in that order:
/// sorts the batch, then merges the two runs from the back, in place. That moves each element
/// at most once, O(n + m), where sorting everything again would be O(n log n) per batch.
///
/// Of elements that compare equal, those already in `sorted` stay first, so merging batches
/// one after another gives the order a stable sort of all of them would give. The elements are
/// meant to be small handles such as [`EntryId`](super::entry::EntryId)s, with `compare`
/// looking up what they refer to.
pub fn merge_batch<T: Copy>(
    sorted: &mut Vec<T>,
    mut batch: Vec<T>,
    mut compare: impl FnMut(&T, &T) -> Ordering,
) {
    batch.sort_by(&mut compare);
    let mut kept = sorted.len();
    // The batch's copies are placeholders: every slot from the end down to the last
    // element that stays where it is is written below.
    sorted.extend_from_slice(&batch);
    let mut slot = sorted.len();
    let mut rest = batch.len();
    while rest > 0 {
        slot -= 1;
        if kept > 0 && compare(&sorted[kept - 1], &batch[rest - 1]) == Ordering::Greater {
            kept -= 1;
            sorted[slot] = sorted[kept];
        } else {
            rest -= 1;
            sorted[slot] = batch[rest];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsStr;
    use std::time::{Duration, SystemTime};

    use crate::mime::MimeId;
    use crate::model::entry::{EntryId, Kind};

    /// `names` sorted naturally.
    fn sorted<'a>(names: &[&'a str]) -> Vec<&'a str> {
        let mut names = names.to_vec();
        names.sort_by(|a, b| natural_cmp(a, b));
        names
    }

    #[test]
    fn digit_runs_compare_by_value() {
        assert_eq!(
            sorted(&["file10", "file2", "file1", "file100", "file", "file1a", "file20b"]),
            ["file", "file1", "file1a", "file2", "file10", "file20b", "file100"]
        );
        assert_eq!(
            sorted(&["2026-10-01", "2026-9-30", "2026-09-29"]),
            ["2026-09-29", "2026-9-30", "2026-10-01"]
        );
        assert_eq!(
            sorted(&["v1.10.0", "v1.9.2", "v1.9.10"]),
            ["v1.9.2", "v1.9.10", "v1.10.0"]
        );
        // Runs longer than any integer type.
        assert_eq!(
            sorted(&[
                "x100000000000000000000000000000",
                "x99999999999999999999999999999"
            ]),
            [
                "x99999999999999999999999999999",
                "x100000000000000000000000000000"
            ]
        );
        assert_eq!(natural_cmp("0", "00"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a0"), Ordering::Less);
        assert_eq!(natural_cmp("a0", "ab"), Ordering::Less);
    }

    #[test]
    fn leading_zeros_decide_last() {
        // As GLib's collation key for file names orders them.
        assert_eq!(
            sorted(&["a001", "a01", "a1", "a2", "a01a", "a1b", "a10"]),
            ["a1", "a01", "a001", "a01a", "a1b", "a2", "a10"]
        );
        // The first run with a difference in zeros decides. GLib's keys make these two
        // equal, but the list needs a total order.
        assert_eq!(natural_cmp("a01b1", "a1b01"), Ordering::Greater);
        assert_eq!(natural_cmp("a1b01", "a01b1"), Ordering::Less);
        // A common prefix that ends inside a run of digits.
        assert_eq!(natural_cmp("img_0100", "img_099"), Ordering::Greater);
        assert_eq!(natural_cmp("img_10", "img_1"), Ordering::Greater);
    }

    #[test]
    fn natural_order_is_equal_only_for_equal_strings() {
        let names = [
            "", "0", "00", "1", "01", "a", "a0", "a00", "a1", "a01", "a1b", "a01b", "b", "é", "z",
            " ", ".", "a.b", "a b", "a-b", "9z", "09z",
        ];
        for a in names {
            for b in names {
                let ordering = natural_cmp(a, b);
                assert_eq!(ordering == Ordering::Equal, a == b, "{a:?} {b:?}");
                assert_eq!(ordering, natural_cmp(b, a).reverse(), "{a:?} {b:?}");
                for c in names {
                    if ordering == Ordering::Less && natural_cmp(b, c) == Ordering::Less {
                        assert_eq!(natural_cmp(a, c), Ordering::Less, "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
    }

    fn entry(id: u32, name: &str, kind: Kind) -> Entry {
        let mime = match kind {
            Kind::Dir => MimeId::DIRECTORY,
            _ => MimeId::OCTET_STREAM,
        };
        Entry::new(EntryId(id), name.into(), kind, mime)
    }

    /// The names of `entries` sorted by `order`.
    fn sorted_by(order: SortOrder, entries: &[Entry]) -> Vec<String> {
        let mut entries: Vec<&Entry> = entries.iter().collect();
        entries.sort_by(|a, b| order.compare(a, b));
        entries
            .iter()
            .map(|entry| entry.display.to_string())
            .collect()
    }

    fn order(column: SortColumn, descending: bool) -> SortOrder {
        SortOrder { column, descending }
    }

    #[test]
    fn folders_come_first_and_names_ignore_case() {
        let entries = [
            entry(0, "b.txt", Kind::File),
            entry(1, "Zeta", Kind::Dir),
            entry(2, "A.txt", Kind::File),
            entry(3, "alpha", Kind::Dir),
            entry(4, "a.txt", Kind::File),
            entry(5, "fifo", Kind::Other),
        ];
        assert_eq!(
            sorted_by(SortOrder::default(), &entries),
            ["alpha", "Zeta", "A.txt", "a.txt", "b.txt", "fifo"]
        );
        assert_eq!(
            sorted_by(order(SortColumn::Name, true), &entries),
            ["Zeta", "alpha", "fifo", "b.txt", "a.txt", "A.txt"]
        );
    }

    #[test]
    fn names_that_show_alike_still_differ() {
        use std::os::unix::ffi::OsStrExt;
        let a = Entry::new(
            EntryId(0),
            OsStr::from_bytes(b"\xfe").into(),
            Kind::File,
            MimeId::OCTET_STREAM,
        );
        let b = Entry::new(
            EntryId(1),
            OsStr::from_bytes(b"\xff").into(),
            Kind::File,
            MimeId::OCTET_STREAM,
        );
        assert_eq!(a.display, b.display);
        assert_eq!(SortOrder::default().compare(&a, &b), Ordering::Less);
        assert_eq!(SortOrder::default().compare(&b, &a), Ordering::Greater);
        assert_eq!(SortOrder::default().compare(&a, &a), Ordering::Equal);
    }

    #[test]
    fn sizes_and_times_compare_by_value_then_name() {
        let day = Duration::from_secs(86_400);
        let epoch = SystemTime::UNIX_EPOCH;
        let file = |id, name, size, days: Option<u32>| {
            let mut entry = entry(id, name, Kind::File);
            entry.size = size;
            entry.mtime = days.map(|days| epoch + day * days);
            entry
        };
        let mut dir = entry(9, "dir", Kind::Dir);
        dir.mtime = Some(epoch);
        let entries = [
            file(0, "big", 5000, Some(3)),
            file(1, "small", 10, Some(1)),
            file(2, "b-mid", 300, Some(2)),
            file(3, "a-mid", 300, Some(2)),
            file(4, "unknown", 0, None),
            dir,
        ];
        assert_eq!(
            sorted_by(order(SortColumn::Size, false), &entries),
            ["dir", "unknown", "small", "a-mid", "b-mid", "big"]
        );
        // Descending, and ties still A to Z.
        assert_eq!(
            sorted_by(order(SortColumn::Size, true), &entries),
            ["dir", "big", "a-mid", "b-mid", "small", "unknown"]
        );
        assert_eq!(
            sorted_by(order(SortColumn::Modified, false), &entries),
            ["dir", "unknown", "small", "a-mid", "b-mid", "big"]
        );
        assert_eq!(
            sorted_by(order(SortColumn::Modified, true), &entries),
            ["dir", "big", "a-mid", "b-mid", "small", "unknown"]
        );
    }

    #[test]
    fn a_second_click_flips_the_direction() {
        let name = SortOrder::default();
        assert_eq!(name, order(SortColumn::Name, false));
        assert_eq!(
            name.clicked(SortColumn::Name),
            order(SortColumn::Name, true)
        );
        assert_eq!(
            name.clicked(SortColumn::Name).clicked(SortColumn::Name),
            order(SortColumn::Name, false)
        );
        let size = order(SortColumn::Name, true).clicked(SortColumn::Size);
        assert_eq!(size, order(SortColumn::Size, false));
        assert_eq!(
            size.clicked(SortColumn::Size),
            order(SortColumn::Size, true)
        );
        assert_eq!(
            order(SortColumn::Size, true).clicked(SortColumn::Modified),
            order(SortColumn::Modified, false)
        );
    }

    #[test]
    fn sort_orders_are_remembered_by_name() {
        let json = serde_json::to_string(&order(SortColumn::Modified, true)).unwrap();
        assert_eq!(json, r#"{"column":"modified","descending":true}"#);
        let read: SortOrder = serde_json::from_str(r#"{"column":"size"}"#).unwrap();
        assert_eq!(read, order(SortColumn::Size, false));
    }

    #[test]
    fn merging_places_the_batch() {
        let mut list = vec![1, 3, 5, 7];
        merge_batch(&mut list, vec![6, 0, 4], u32::cmp);
        assert_eq!(list, [0, 1, 3, 4, 5, 6, 7]);
        merge_batch(&mut list, vec![], u32::cmp);
        assert_eq!(list, [0, 1, 3, 4, 5, 6, 7]);
        merge_batch(&mut list, vec![9, 8], u32::cmp);
        assert_eq!(list, [0, 1, 3, 4, 5, 6, 7, 8, 9]);
        let mut empty = Vec::new();
        merge_batch(&mut empty, vec![2, 1], u32::cmp);
        assert_eq!(empty, [1, 2]);
    }

    /// xorshift64: the same "random" numbers on every run.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    #[test]
    fn merging_batches_equals_a_stable_sort_of_all() {
        let mut rng = XorShift(0x5EED_CAFE_F00D_D00D);
        for round in 0..300 {
            // (key, arrival): only the key is compared, so the arrivals show whether
            // equal keys keep their order.
            let mut list: Vec<(u64, u32)> = Vec::new();
            let mut all = Vec::new();
            let range = 1 + rng.below(if round % 2 == 0 { 8 } else { 1000 });
            for _ in 0..rng.below(20) {
                let mut batch = Vec::new();
                for _ in 0..rng.below(40) {
                    let item = (rng.below(range), all.len() as u32);
                    batch.push(item);
                    all.push(item);
                }
                merge_batch(&mut list, batch, |a, b| a.0.cmp(&b.0));
            }
            // A batch arrives unsorted and is sorted stably before the merge, so arrival
            // order breaks ties, exactly as in a stable sort of everything.
            all.sort_by_key(|item| item.0);
            assert_eq!(list, all, "round {round}");
        }
    }

    #[test]
    fn merging_entry_batches_equals_sorting_them() {
        let mut rng = XorShift(0xDEC0_DED0_0BAD_5EED);
        let stems = ["IMG_", "img_", "Notes ", "notes", "a", "B", "", "report-v"];
        let mut entries = Vec::new();
        for id in 0..2000 {
            let stem = stems[rng.below(stems.len() as u64) as usize];
            let zeros = "0".repeat(rng.below(3) as usize);
            let name = format!("{stem}{zeros}{}.{}", rng.below(300), id);
            let kind = if rng.below(8) == 0 {
                Kind::Dir
            } else {
                Kind::File
            };
            let mut entry = entry(id, &name, kind);
            entry.size = rng.below(50);
            entry.mtime = (rng.below(4) != 0)
                .then(|| SystemTime::UNIX_EPOCH + Duration::from_secs(rng.below(50)));
            entries.push(entry);
        }
        for column in [SortColumn::Name, SortColumn::Size, SortColumn::Modified] {
            for descending in [false, true] {
                let order = order(column, descending);
                let compare = |a: &EntryId, b: &EntryId| {
                    order.compare(&entries[a.index()], &entries[b.index()])
                };
                let mut list = Vec::new();
                for batch in entries.chunks(256) {
                    merge_batch(
                        &mut list,
                        batch.iter().map(|entry| entry.id).collect(),
                        compare,
                    );
                }
                let mut all: Vec<EntryId> = entries.iter().map(|entry| entry.id).collect();
                all.sort_by(compare);
                assert_eq!(list, all, "{order:?}");
            }
        }
    }
}
