//! The list's cursor and selection, and type-ahead (04 §10.1).
//!
//! The cursor is the row the keys act on, the selection what the default button takes. Both
//! hold entry ids rather than row numbers: a running scan inserts rows above them, and showing
//! hidden files or picking another filter renumbers every row, but an id stays with its file.
//! The rows are the list as it is shown, the model's sorted view. A row the mode does not let
//! the user choose (a file while choosing folders, shown dimmed for context) is passed over by
//! the cursor and never selected.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::entry::EntryId;
use super::keys::Mods;

/// How long type-ahead waits for the next key: a key after a longer pause starts a new search.
pub const TYPE_AHEAD_TIMEOUT: Duration = Duration::from_secs(1);

/// Where a key moves the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// What putting the cursor on a row does to the selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extend {
    /// The row alone is selected: a plain key or click.
    Replace,
    /// The rows from the anchor to the cursor are selected: Shift.
    Range,
    /// The selection stays as it is: Ctrl with a key, and type-ahead.
    Keep,
    /// The row is added to the selection or taken out of it: Ctrl with a click.
    Toggle,
}

impl Extend {
    /// What a key held with `mods` does. When only one entry can be chosen, every move selects
    /// the row it lands on.
    pub fn key(mods: Mods, multiple: bool) -> Extend {
        match (multiple, mods) {
            (true, Mods { shift: true, .. }) => Extend::Range,
            (true, Mods { ctrl: true, .. }) => Extend::Keep,
            _ => Extend::Replace,
        }
    }

    /// What a click with `mods` does.
    pub fn click(mods: Mods, multiple: bool) -> Extend {
        match (multiple, mods) {
            (true, Mods { ctrl: true, .. }) => Extend::Toggle,
            (true, Mods { shift: true, .. }) => Extend::Range,
            _ => Extend::Replace,
        }
    }
}

/// The cursor and the selection of one folder's list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Whether several entries can be chosen; without, at most one is selected.
    multiple: bool,
    cursor: Option<EntryId>,
    /// Where a Shift range starts: the row last placed on without Shift.
    anchor: Option<EntryId>,
    selected: HashSet<EntryId>,
    /// Whether the user has put the cursor anywhere since the folder opened.
    moved: bool,
    /// Whether the cursor only took the place of the entry it was on, gone from the list (see
    /// [`replace_cursor`](Self::replace_cursor)), and the user has not put it anywhere since.
    stand_in: bool,
}

impl Selection {
    pub fn new(multiple: bool) -> Selection {
        Selection {
            multiple,
            ..Selection::default()
        }
    }

    pub fn cursor(&self) -> Option<EntryId> {
        self.cursor
    }

    /// The cursor's row in `rows`; `None` without a cursor.
    pub fn cursor_row(&self, rows: &[EntryId]) -> Option<usize> {
        let cursor = self.cursor?;
        rows.iter().position(|&id| id == cursor)
    }

    /// Whether the user has put the cursor on a row since the folder opened: a folder dialog
    /// then takes the cursor's folder rather than the one on show (04 §9.4).
    pub fn moved(&self) -> bool {
        self.moved
    }

    /// Whether the cursor stands in for the entry the user put it on, which went: its row is
    /// none the user chose, and Enter is not for it (see [`replace_cursor`](Self::replace_cursor)).
    pub fn stand_in(&self) -> bool {
        self.stand_in
    }

    pub fn is_selected(&self, id: EntryId) -> bool {
        self.selected.contains(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    /// The selected entries in list order.
    pub fn selected(&self, rows: &[EntryId]) -> Vec<EntryId> {
        rows.iter()
            .copied()
            .filter(|id| self.selected.contains(id))
            .collect()
    }

    /// Forgets the cursor and the selection: another folder is on show.
    pub fn clear(&mut self) {
        *self = Selection::new(self.multiple);
    }

    /// Moves the cursor by `step`, `page` rows for a page, to the nearest row that can be
    /// chosen, and updates the selection as `extend` says. Without a cursor the move starts
    /// before the first row. Returns the cursor's new row; `None`, and nothing changes, when
    /// no row can be chosen.
    pub fn step(
        &mut self,
        rows: &[EntryId],
        step: Step,
        page: usize,
        extend: Extend,
        selectable: impl Fn(EntryId) -> bool,
    ) -> Option<usize> {
        let last = rows.len().checked_sub(1)?;
        let current = self.cursor_row(rows);
        let (target, forward) = match step {
            Step::Up => (current.map_or(0, |row| row.saturating_sub(1)), false),
            Step::Down => (current.map_or(0, |row| row + 1), true),
            Step::PageUp => (current.map_or(0, |row| row.saturating_sub(page)), false),
            Step::PageDown => (current.map_or(0, |row| row + page), true),
            Step::Home => (0, true),
            Step::End => (last, false),
        };
        let row = nearest(rows, target.min(last), forward, &selectable)?;
        self.place(rows, row, extend, selectable);
        Some(row)
    }

    /// Puts the cursor on `row`, as the user's doing, and updates the selection as `extend`
    /// says. A row that cannot be chosen gets the cursor but is never selected.
    pub fn place(
        &mut self,
        rows: &[EntryId],
        row: usize,
        extend: Extend,
        selectable: impl Fn(EntryId) -> bool,
    ) {
        let id = rows[row];
        let extend = if self.multiple {
            extend
        } else {
            Extend::Replace
        };
        match extend {
            Extend::Replace => {
                self.selected.clear();
                if selectable(id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            Extend::Range => {
                let anchor = self
                    .anchor
                    .and_then(|anchor| rows.iter().position(|&other| other == anchor))
                    .or_else(|| self.cursor_row(rows))
                    .unwrap_or(row);
                let (from, to) = (anchor.min(row), anchor.max(row));
                self.selected = rows[from..=to]
                    .iter()
                    .copied()
                    .filter(|&id| selectable(id))
                    .collect();
                self.anchor = Some(rows[anchor]);
            }
            Extend::Keep => {}
            Extend::Toggle => {
                if selectable(id) && !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
        }
        self.cursor = Some(id);
        self.moved = true;
        self.stand_in = false;
    }

    /// Space: adds the cursor's row to the selection or takes it out, or, when only one entry
    /// can be chosen, selects it alone. False without a cursor on a row that can be chosen.
    pub fn toggle_cursor(&mut self, selectable: impl Fn(EntryId) -> bool) -> bool {
        let Some(id) = self.cursor.filter(|&id| selectable(id)) else {
            return false;
        };
        if !self.multiple {
            self.selected.clear();
            self.selected.insert(id);
        } else if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        self.anchor = Some(id);
        self.stand_in = false;
        true
    }

    /// Ctrl+A: selects every row that can be chosen, when several can be.
    pub fn select_all(&mut self, rows: &[EntryId], selectable: impl Fn(EntryId) -> bool) {
        if self.multiple {
            self.selected = rows.iter().copied().filter(|&id| selectable(id)).collect();
        }
    }

    /// Puts the cursor back on `id`, where it was before a rescan or a trip to another folder.
    /// Not the user's doing: whether the user moved it stays as it is.
    pub fn restore_cursor(&mut self, id: EntryId) {
        self.cursor = Some(id);
        self.anchor = Some(id);
        self.stand_in = false;
    }

    /// Selects `id` again, as it was before a rescan, or as the entry the dialog came back
    /// from. When only one entry can be chosen it replaces the selection.
    pub fn restore_selected(&mut self, id: EntryId) {
        if !self.multiple {
            self.selected.clear();
        }
        self.selected.insert(id);
    }

    /// Forgets the entries `shown` says are no longer in the list, after hidden files were
    /// hidden or another filter was picked.
    pub fn retain(&mut self, shown: impl Fn(EntryId) -> bool) {
        self.selected.retain(|&id| shown(id));
        if self.cursor.is_some_and(|id| !shown(id)) {
            self.cursor = None;
            self.stand_in = false;
        }
        if self.anchor.is_some_and(|id| !shown(id)) {
            self.anchor = None;
        }
    }

    /// Carries the cursor and the selection over to the list after entries of the folder came,
    /// changed or went: `map` gives each entry's new id, `None` for one no longer in the list.
    /// An entry stays selected only if `selectable` (by its new id) still lets the user choose
    /// it: a folder of a folder dialog may have been replaced by a file of the same name.
    pub fn remap(
        &mut self,
        map: impl Fn(EntryId) -> Option<EntryId>,
        selectable: impl Fn(EntryId) -> bool,
    ) {
        self.cursor = self.cursor.and_then(&map);
        self.stand_in &= self.cursor.is_some();
        self.anchor = self.anchor.and_then(&map);
        self.selected = self
            .selected
            .iter()
            .filter_map(|&id| map(id))
            .filter(|&id| selectable(id))
            .collect();
    }

    /// Puts the cursor on `id`, which takes the place of the entry the cursor was on, gone
    /// from the list. The user did not choose `id`: until they move the cursor again, a folder
    /// dialog takes the folder on show rather than the neighbour of the one they moved to, and
    /// the cursor is a [`stand_in`](Self::stand_in), which an Enter meant for the entry that
    /// went must not open or go into.
    pub fn replace_cursor(&mut self, id: EntryId) {
        self.cursor = Some(id);
        self.anchor = self.anchor.or(Some(id));
        self.moved = false;
        self.stand_in = true;
    }
}

/// The row nearest `target` that can be chosen, looking `forward` or back from it first, then
/// the other way (a move past the last folder of a folder dialog stays on that folder).
fn nearest(
    rows: &[EntryId],
    target: usize,
    forward: bool,
    selectable: &impl Fn(EntryId) -> bool,
) -> Option<usize> {
    let ok = |row: &usize| selectable(rows[*row]);
    if forward {
        (target..rows.len())
            .find(ok)
            .or_else(|| (0..target).rev().find(ok))
    } else {
        (0..=target)
            .rev()
            .find(ok)
            .or_else(|| (target + 1..rows.len()).find(ok))
    }
}

/// The text typed to find a row by its name.
#[derive(Clone, Debug, Default)]
pub struct TypeAhead {
    /// What was typed, in lower case.
    text: String,
    last: Option<Instant>,
}

impl TypeAhead {
    /// Whether a search is under way at `now`, the last key typed less than
    /// [`TYPE_AHEAD_TIMEOUT`] ago: a space then belongs to the name searched for.
    pub fn active(&self, now: Instant) -> bool {
        !self.text.is_empty()
            && self
                .last
                .is_some_and(|last| now.saturating_duration_since(last) < TYPE_AHEAD_TIMEOUT)
    }

    /// Adds `typed` to the search, which starts over when the last key was typed
    /// [`TYPE_AHEAD_TIMEOUT`] or longer ago. Returns the text to search for, in lower case as
    /// the entries' sort keys are.
    pub fn push(&mut self, typed: &str, now: Instant) -> &str {
        if !self.active(now) {
            self.text.clear();
        }
        self.text.push_str(&typed.to_lowercase());
        self.last = Some(now);
        &self.text
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.last = None;
    }
}

/// The first row at `start` or after it, going round past the end, that can be chosen and
/// whose `key` (the entry's lower-case sort key) starts with `text`. Starting at the cursor
/// keeps it where it is while the name it is on still matches what is typed.
pub fn find_row<'a>(
    rows: &[EntryId],
    start: usize,
    text: &str,
    key: impl Fn(EntryId) -> &'a str,
    selectable: impl Fn(EntryId) -> bool,
) -> Option<usize> {
    let len = rows.len();
    (0..len).map(|offset| (start + offset) % len).find(|&row| {
        let id = rows[row];
        selectable(id) && key(id).starts_with(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows 0 to `len` - 1, each row's id its number.
    fn rows(len: u32) -> Vec<EntryId> {
        (0..len).map(EntryId).collect()
    }

    fn any(_: EntryId) -> bool {
        true
    }

    /// The selected rows' numbers, in list order.
    fn selected(selection: &Selection, rows: &[EntryId]) -> Vec<u32> {
        selection.selected(rows).iter().map(|id| id.0).collect()
    }

    fn step(selection: &mut Selection, rows: &[EntryId], step: Step, mods: Mods) -> Option<usize> {
        let extend = Extend::key(mods, selection.multiple);
        selection.step(rows, step, 3, extend, any)
    }

    #[test]
    fn one_entry_at_a_time() {
        let rows = rows(5);
        let mut selection = Selection::new(false);
        assert!(!selection.moved());
        assert_eq!(selection.cursor_row(&rows), None);
        // The first move lands on the first row.
        assert_eq!(step(&mut selection, &rows, Step::Down, Mods::NONE), Some(0));
        assert_eq!(selected(&selection, &rows), [0]);
        assert!(selection.moved());
        assert_eq!(step(&mut selection, &rows, Step::Down, Mods::NONE), Some(1));
        // Shift and Ctrl change nothing when one entry is chosen.
        assert_eq!(
            step(&mut selection, &rows, Step::Down, Mods::SHIFT),
            Some(2)
        );
        assert_eq!(selected(&selection, &rows), [2]);
        assert_eq!(step(&mut selection, &rows, Step::Up, Mods::CTRL), Some(1));
        assert_eq!(selected(&selection, &rows), [1]);
        let click = Extend::click(Mods::CTRL, false);
        selection.place(&rows, 4, click, any);
        assert_eq!(selected(&selection, &rows), [4]);
        selection.select_all(&rows, any);
        assert_eq!(selected(&selection, &rows), [4]);
        // Space selects the cursor's row, alone.
        selection.step(&rows, Step::Up, 3, Extend::Keep, any);
        assert_eq!(selected(&selection, &rows), [3]);
        assert!(selection.toggle_cursor(any));
        assert!(selection.toggle_cursor(any));
        assert_eq!(selected(&selection, &rows), [3]);
    }

    #[test]
    fn shift_selects_a_range_from_the_anchor() {
        let rows = rows(6);
        let mut selection = Selection::new(true);
        step(&mut selection, &rows, Step::Down, Mods::NONE);
        step(&mut selection, &rows, Step::Down, Mods::NONE);
        assert_eq!(
            step(&mut selection, &rows, Step::Down, Mods::SHIFT),
            Some(2)
        );
        assert_eq!(
            step(&mut selection, &rows, Step::Down, Mods::SHIFT),
            Some(3)
        );
        assert_eq!(selected(&selection, &rows), [1, 2, 3]);
        // Back over the anchor, the range turns round.
        step(&mut selection, &rows, Step::Up, Mods::SHIFT);
        step(&mut selection, &rows, Step::Up, Mods::SHIFT);
        step(&mut selection, &rows, Step::Up, Mods::SHIFT);
        assert_eq!(selected(&selection, &rows), [0, 1]);
        assert_eq!(selection.cursor(), Some(EntryId(0)));
        // A Shift-click ranges from the same anchor.
        selection.place(&rows, 4, Extend::click(Mods::SHIFT, true), any);
        assert_eq!(selected(&selection, &rows), [1, 2, 3, 4]);
        // A plain move starts over.
        step(&mut selection, &rows, Step::Down, Mods::NONE);
        assert_eq!(selected(&selection, &rows), [5]);
        // Without a cursor, a range starts where the cursor lands.
        let mut fresh = Selection::new(true);
        step(&mut fresh, &rows, Step::Down, Mods::SHIFT);
        assert_eq!(selected(&fresh, &rows), [0]);
    }

    #[test]
    fn ctrl_moves_the_cursor_and_space_toggles() {
        let rows = rows(5);
        let mut selection = Selection::new(true);
        step(&mut selection, &rows, Step::Down, Mods::NONE);
        step(&mut selection, &rows, Step::Down, Mods::CTRL);
        step(&mut selection, &rows, Step::Down, Mods::CTRL);
        assert_eq!(selected(&selection, &rows), [0]);
        assert!(selection.toggle_cursor(any));
        assert_eq!(selected(&selection, &rows), [0, 2]);
        assert!(selection.toggle_cursor(any));
        assert_eq!(selected(&selection, &rows), [0]);
        // Ctrl-clicks add and take away.
        let toggle = Extend::click(Mods::CTRL, true);
        selection.place(&rows, 4, toggle, any);
        selection.place(&rows, 3, toggle, any);
        selection.place(&rows, 0, toggle, any);
        assert_eq!(selected(&selection, &rows), [3, 4]);
        assert_eq!(selection.cursor(), Some(EntryId(0)));
        // A Shift-click after a Ctrl-click ranges from the Ctrl-clicked row.
        selection.place(&rows, 2, Extend::click(Mods::SHIFT, true), any);
        assert_eq!(selected(&selection, &rows), [0, 1, 2]);
        // Ctrl+A.
        selection.select_all(&rows, any);
        assert_eq!(selected(&selection, &rows), [0, 1, 2, 3, 4]);
        assert!(!Selection::new(true).toggle_cursor(any));
    }

    #[test]
    fn page_moves_stop_at_the_ends() {
        let rows = rows(10);
        let mut selection = Selection::new(false);
        assert_eq!(
            step(&mut selection, &rows, Step::PageDown, Mods::NONE),
            Some(0)
        );
        let downs: Vec<_> = (0..4)
            .map(|_| step(&mut selection, &rows, Step::PageDown, Mods::NONE))
            .collect();
        assert_eq!(downs, [Some(3), Some(6), Some(9), Some(9)]);
        let ups: Vec<_> = (0..4)
            .map(|_| step(&mut selection, &rows, Step::PageUp, Mods::NONE))
            .collect();
        assert_eq!(ups, [Some(6), Some(3), Some(0), Some(0)]);
        assert_eq!(step(&mut selection, &rows, Step::End, Mods::NONE), Some(9));
        assert_eq!(step(&mut selection, &rows, Step::Down, Mods::NONE), Some(9));
        assert_eq!(step(&mut selection, &rows, Step::Home, Mods::NONE), Some(0));
        assert_eq!(step(&mut selection, &rows, Step::Up, Mods::NONE), Some(0));
        assert_eq!(selected(&selection, &rows), [0]);
        // An empty list has nowhere to go.
        assert_eq!(
            step(&mut Selection::new(false), &[], Step::Down, Mods::NONE),
            None
        );
    }

    #[test]
    fn rows_that_cannot_be_chosen_are_passed_over() {
        // Folders first (0 to 2), then files, as in a folder dialog.
        let rows = rows(6);
        let folder = |id: EntryId| id.0 < 3;
        let mut selection = Selection::new(true);
        let mut go = |step: Step, mods: Mods| {
            let extend = Extend::key(mods, true);
            selection.step(&rows, step, 4, extend, folder)
        };
        assert_eq!(go(Step::End, Mods::NONE), Some(2));
        assert_eq!(go(Step::Down, Mods::NONE), Some(2));
        assert_eq!(go(Step::Home, Mods::NONE), Some(0));
        assert_eq!(go(Step::PageDown, Mods::SHIFT), Some(2));
        assert_eq!(selected(&selection, &rows), [0, 1, 2]);
        selection.select_all(&rows, folder);
        assert_eq!(selected(&selection, &rows), [0, 1, 2]);
        // A click on a file moves the cursor but selects nothing.
        selection.place(&rows, 4, Extend::Replace, folder);
        assert_eq!(selected(&selection, &rows), Vec::<u32>::new());
        assert!(!selection.toggle_cursor(folder));
        // Nothing to choose at all.
        let mut empty = Selection::new(false);
        assert_eq!(
            empty.step(&rows, Step::Down, 4, Extend::Replace, |_| false),
            None
        );
        assert_eq!(empty.cursor(), None);
    }

    #[test]
    fn restoring_is_not_a_move() {
        let rows = rows(4);
        let mut selection = Selection::new(false);
        selection.restore_cursor(EntryId(2));
        selection.restore_selected(EntryId(2));
        selection.restore_selected(EntryId(3));
        assert!(!selection.moved());
        assert_eq!(selection.cursor_row(&rows), Some(2));
        assert_eq!(selected(&selection, &rows), [3]);
        // A Shift move ranges from the restored cursor.
        let mut several = Selection::new(true);
        several.restore_cursor(EntryId(1));
        several.restore_selected(EntryId(1));
        several.restore_selected(EntryId(3));
        assert_eq!(selected(&several, &rows), [1, 3]);
        step(&mut several, &rows, Step::Down, Mods::SHIFT);
        assert_eq!(selected(&several, &rows), [1, 2]);
    }

    #[test]
    fn entries_no_longer_shown_are_forgotten() {
        let rows = rows(5);
        let mut selection = Selection::new(true);
        selection.select_all(&rows, any);
        selection.place(&rows, 3, Extend::Keep, any);
        selection.retain(|id| id.0 % 2 == 0);
        assert_eq!(selected(&selection, &rows), [0, 2, 4]);
        assert_eq!(selection.cursor(), None);
        selection.clear();
        assert!(selection.is_empty());
        assert!(!selection.moved());
        assert!(selection.multiple);
    }

    #[test]
    fn entries_that_come_and_go_are_carried_over() {
        let rows = rows(6);
        let mut selection = Selection::new(true);
        selection.place(&rows, 1, Extend::Replace, any);
        selection.place(&rows, 3, Extend::Range, any);
        selection.place(&rows, 4, Extend::Keep, any);
        assert_eq!(selected(&selection, &rows), [1, 2, 3]);
        // Entry 2 goes, the others after it move up a place, and 1 can no longer be chosen.
        let map = |id: EntryId| match id.0 {
            2 => None,
            n if n > 2 => Some(EntryId(n - 1)),
            n => Some(EntryId(n)),
        };
        selection.remap(map, |id| id.0 != 1);
        let rows = &rows[..5];
        assert_eq!(selected(&selection, rows), [2]);
        assert_eq!(selection.cursor(), Some(EntryId(3)));
        assert!(selection.moved());
        // The cursor's entry went: its successor takes its place, not as the user's choice.
        selection.remap(|id| (id.0 != 3).then_some(id), any);
        assert_eq!(selection.cursor(), None);
        selection.replace_cursor(EntryId(4));
        assert_eq!(selection.cursor(), Some(EntryId(4)));
        assert!(!selection.moved());
        assert!(selection.stand_in());
        // Its entry changing leaves it standing in; a move of the user's makes it theirs.
        selection.remap(Some, any);
        assert!(selection.stand_in());
        // A Shift move ranges from the anchor, which was kept.
        selection.step(rows, Step::Up, 3, Extend::Range, any);
        assert_eq!(selected(&selection, rows), [1, 2, 3]);
        assert!(!selection.stand_in());
        // So do Space, and the cursor put back where it was; a cursor gone stands in for none.
        for settle in [
            |s: &mut Selection| assert!(s.toggle_cursor(any)),
            |s: &mut Selection| s.restore_cursor(EntryId(2)),
            |s: &mut Selection| s.remap(|_| None, any),
            |s: &mut Selection| s.retain(|_| false),
        ] {
            selection.replace_cursor(EntryId(3));
            settle(&mut selection);
            assert!(!selection.stand_in());
        }
    }

    #[test]
    fn type_ahead_builds_a_search_and_starts_over_after_a_pause() {
        let start = Instant::now();
        let mut search = TypeAhead::default();
        assert!(!search.active(start));
        assert_eq!(search.push("R", start), "r");
        assert!(search.active(start + Duration::from_millis(999)));
        assert_eq!(search.push("e", start + Duration::from_millis(900)), "re");
        // The pause counts from the last key.
        assert_eq!(search.push("P", start + Duration::from_millis(1800)), "rep");
        assert!(!search.active(start + Duration::from_millis(2800)));
        assert_eq!(search.push("x", start + Duration::from_millis(2800)), "x");
        search.clear();
        assert!(!search.active(start + Duration::from_millis(2800)));
        assert_eq!(search.push("Ä", start), "ä");
    }

    #[test]
    fn type_ahead_finds_the_next_match_going_round() {
        let keys = ["alpha", "beta", "report 1", "notes", "report 2", "zeta"];
        let rows = rows(keys.len() as u32);
        let key = |id: EntryId| keys[id.index()];
        let find = |start, text| find_row(&rows, start, text, key, any);
        assert_eq!(find(0, "rep"), Some(2));
        // At the cursor or after it.
        assert_eq!(find(2, "rep"), Some(2));
        assert_eq!(find(3, "rep"), Some(4));
        // Round past the end.
        assert_eq!(find(5, "rep"), Some(2));
        assert_eq!(find(5, "a"), Some(0));
        assert_eq!(find(1, "report 2"), Some(4));
        assert_eq!(find(0, "q"), None);
        assert_eq!(find_row(&[], 0, "a", key, any), None);
        // Rows that cannot be chosen are never found.
        let not_two = |id: EntryId| id.0 != 2;
        assert_eq!(find_row(&rows, 0, "rep", key, not_two), Some(4));
    }
}
