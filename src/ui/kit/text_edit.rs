//! Text being typed into a dialog or a panel field: the screenshot tool's text boxes, the
//! panel's entries (02 §12.10).
//!
//! A [`TextEdit`] is the text, a caret and a selection, nothing else: the dialog draws it (with
//! `TextRenderer::render_block`, whose caret stops say where each char boundary is; the panel's
//! [`entry`](super::widgets::entry::entry)) and turns keys into [`EditKey`]s with
//! [`TextEdit::key`] (the screenshot tool's boxes, which draw no selection) or
//! [`TextEdit::field_key`] (the panel's fields: Shift selects, Ctrl+A, and the clipboard keys).
//! The caret moves by chars, not grapheme clusters, so a letter with a combining mark takes two
//! presses to cross; it needs no new dependency, and the fields are short. The text is never
//! wrapped: its lines are its '\n'-separated lines.
//!
//! A selection is the text between an anchor and the caret. Typing, deleting and pasting replace
//! it; moving without Shift drops it (Left and Right to its start and end).

use std::ops::Range;

use smithay::input::keyboard::Keysym;

use crate::ui::UiKey;

/// Multi-line text being typed: the text and a caret on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    text: String,
    /// A byte offset into `text`, on a char boundary.
    caret: usize,
    /// The selection's other end (a byte offset on a char boundary), while there is one.
    anchor: Option<usize>,
    /// The most bytes the text may have: inserts past it are ignored.
    max_bytes: usize,
    /// The column (in chars) Up and Down aim for: the caret's when the first of them was
    /// pressed, so that crossing a shorter line does not lose it. Any other edit forgets it.
    column: Option<usize>,
}

/// An edit a key asks for.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's text boxes (SHOT.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKey {
    /// Types a char at the caret.
    Insert(char),
    /// Breaks the line at the caret.
    Newline,
    /// Deletes the char before the caret.
    Backspace,
    /// Deletes the char after the caret.
    Delete,
    Left,
    Right,
    Up,
    Down,
    /// To the start of the caret's line.
    Home,
    /// To the end of the caret's line.
    End,
    /// To the start of the word before the caret.
    WordLeft,
    /// To the end of the word after the caret.
    WordRight,
    /// Deletes back to the start of the word before the caret.
    DeleteWordBack,
    /// Moves the caret as the motion does, extending the selection (with Shift).
    Select(Motion),
    /// Selects the whole text (Ctrl+A).
    SelectAll,
}

/// A caret motion, which Shift turns into a selection ([`EditKey::Select`]).
#[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
}

impl Motion {
    /// The edit that moves the caret this way without selecting.
    fn edit(self) -> EditKey {
        match self {
            Motion::Left => EditKey::Left,
            Motion::Right => EditKey::Right,
            Motion::Up => EditKey::Up,
            Motion::Down => EditKey::Down,
            Motion::Home => EditKey::Home,
            Motion::End => EditKey::End,
            Motion::WordLeft => EditKey::WordLeft,
            Motion::WordRight => EditKey::WordRight,
        }
    }
}

/// What a key does to a panel field ([`TextEdit::field_key`]): an edit, or one of the clipboard's
/// keys, which the field's owner carries out (a paste reads the clipboard without blocking,
/// [`Skarn::read_selection_text`](crate::state::Skarn::read_selection_text), and inserts what
/// arrives with [`TextEdit::insert_str`]).
#[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKey {
    Edit(EditKey),
    /// Ctrl+V, Shift+Insert.
    Paste,
    /// Ctrl+C: the selection to the clipboard.
    Copy,
    /// Ctrl+X: the selection to the clipboard, and out of the text.
    Cut,
}

/// The first line of `text` (up to a '\n', without a '\r' before it): what a single-line field
/// keeps of a paste.
#[cfg_attr(not(test), allow(dead_code))] // The panel's fields (CMP.*).
pub fn first_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line)
}

#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's text boxes (SHOT.7).
impl TextEdit {
    /// `text`, cut to `max_bytes` on a char boundary, with the caret at its end.
    pub fn new(mut text: String, max_bytes: usize) -> TextEdit {
        let mut end = text.len().min(max_bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        TextEdit {
            caret: text.len(),
            anchor: None,
            text,
            max_bytes,
            column: None,
        }
    }

    /// Empties the text (a field submitted or cancelled).
    pub fn clear(&mut self) {
        self.text.clear();
        (self.caret, self.anchor, self.column) = (0, None, None);
    }

    /// The selected bytes, when something is selected.
    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor.filter(|anchor| *anchor != self.caret)?;
        Some(anchor.min(self.caret)..anchor.max(self.caret))
    }

    /// The selected text, when something is selected.
    pub fn selected_text(&self) -> Option<&str> {
        self.selection().map(|range| &self.text[range])
    }

    /// Takes the selected text out (Ctrl+X), when something is selected.
    pub fn cut(&mut self) -> Option<String> {
        let range = self.selection()?;
        let cut = self.text[range.clone()].to_owned();
        self.replace(range, "");
        Some(cut)
    }

    /// Inserts `text` at the caret in place of the selection (a paste): control characters other
    /// than '\n' left out, and cut on a char boundary to what `max_bytes` leaves. Returns whether
    /// the text changed. Single-line fields pass [`first_line`] of what they paste.
    pub fn insert_str(&mut self, text: &str) -> bool {
        let clean: String = text.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
        let selected = self.selection().unwrap_or(self.caret..self.caret);
        let room = self.max_bytes.saturating_sub(self.text.len() - selected.len());
        let mut end = clean.len().min(room);
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 && selected.is_empty() {
            return false;
        }
        self.column = None;
        self.replace(selected, &clean[..end]);
        true
    }

    /// Replaces `range` with `with`, the caret after it and the selection gone.
    fn replace(&mut self, range: Range<usize>, with: &str) {
        self.text.replace_range(range.clone(), with);
        self.caret = range.start + with.len();
        self.anchor = None;
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The caret's byte offset in the text.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The edit `key` asks for: a char it types → [`EditKey::Insert`], Return (the keypad's too)
    /// → a new line, BackSpace, Delete, the arrows, Home, End; with Ctrl, Left and Right move by
    /// words and BackSpace deletes a word. `None` for anything else, Ctrl+Return (which commits
    /// the text box) and chords with Ctrl, Alt or Super: those are the dialog's.
    pub fn key(key: &UiKey) -> Option<EditKey> {
        let mods = key.mods;
        if mods.alt || mods.logo {
            return None;
        }
        let edit = match key.modified {
            Keysym::Return | Keysym::KP_Enter if !mods.ctrl => EditKey::Newline,
            Keysym::BackSpace if mods.ctrl => EditKey::DeleteWordBack,
            Keysym::BackSpace => EditKey::Backspace,
            Keysym::Delete | Keysym::KP_Delete if !mods.ctrl => EditKey::Delete,
            Keysym::Left | Keysym::KP_Left if mods.ctrl => EditKey::WordLeft,
            Keysym::Right | Keysym::KP_Right if mods.ctrl => EditKey::WordRight,
            _ if mods.ctrl => return None,
            Keysym::Left | Keysym::KP_Left => EditKey::Left,
            Keysym::Right | Keysym::KP_Right => EditKey::Right,
            Keysym::Up | Keysym::KP_Up => EditKey::Up,
            Keysym::Down | Keysym::KP_Down => EditKey::Down,
            Keysym::Home | Keysym::KP_Home => EditKey::Home,
            Keysym::End | Keysym::KP_End => EditKey::End,
            _ => EditKey::Insert(key.text?),
        };
        Some(edit)
    }

    /// What `key` does to a single-line panel field: a char it types, BackSpace and Delete, Left,
    /// Right, Home and End (with Ctrl, Left and Right by words and BackSpace a word; with Shift
    /// they select), Ctrl+A, and the clipboard's Ctrl+V (or Shift+Insert), Ctrl+C and Ctrl+X.
    /// `None` for anything else: Return, Tab, Up and Down (the host's activation and navigation),
    /// Esc, chords with Alt or Super, and the field owner's own Ctrl chords.
    pub fn field_key(key: &UiKey) -> Option<FieldKey> {
        let mods = key.mods;
        if mods.alt || mods.logo {
            return None;
        }
        let motion = match key.modified {
            Keysym::Left | Keysym::KP_Left if mods.ctrl => Some(Motion::WordLeft),
            Keysym::Right | Keysym::KP_Right if mods.ctrl => Some(Motion::WordRight),
            Keysym::Left | Keysym::KP_Left => Some(Motion::Left),
            Keysym::Right | Keysym::KP_Right => Some(Motion::Right),
            Keysym::Home | Keysym::KP_Home => Some(Motion::Home),
            Keysym::End | Keysym::KP_End => Some(Motion::End),
            _ => None,
        };
        if let Some(motion) = motion {
            let edit = if mods.shift {
                EditKey::Select(motion)
            } else {
                motion.edit()
            };
            return Some(FieldKey::Edit(edit));
        }
        if mods.ctrl {
            return match (key.modified, key.raw_latin) {
                (Keysym::BackSpace, _) => Some(FieldKey::Edit(EditKey::DeleteWordBack)),
                (_, Some(Keysym::a)) => Some(FieldKey::Edit(EditKey::SelectAll)),
                (_, Some(Keysym::v)) => Some(FieldKey::Paste),
                (_, Some(Keysym::c)) => Some(FieldKey::Copy),
                (_, Some(Keysym::x)) => Some(FieldKey::Cut),
                _ => None,
            };
        }
        let edit = match key.modified {
            Keysym::Insert | Keysym::KP_Insert if mods.shift => return Some(FieldKey::Paste),
            Keysym::BackSpace => EditKey::Backspace,
            Keysym::Delete | Keysym::KP_Delete => EditKey::Delete,
            _ => EditKey::Insert(key.text.filter(|text| !text.is_control())?),
        };
        Some(FieldKey::Edit(edit))
    }

    /// Applies `key`; false when nothing changed (the caret at the end already, an insert past
    /// `max_bytes`). Up and Down keep the column, counted in chars.
    ///
    /// With a selection, typing and deleting replace it, Left and Right go to its start and end,
    /// and any other motion without Shift drops it.
    pub fn apply(&mut self, key: EditKey) -> bool {
        if !matches!(
            key,
            EditKey::Up | EditKey::Down | EditKey::Select(Motion::Up | Motion::Down)
        ) {
            self.column = None;
        }
        if let Some(selected) = self.selection() {
            let typed = match key {
                EditKey::Insert(text) => Some(text),
                EditKey::Newline => Some('\n'),
                _ => None,
            };
            match key {
                EditKey::Insert(_) | EditKey::Newline => {
                    let text = typed.unwrap_or('\n');
                    // A char that does not fit even in the selection's place changes nothing.
                    if self.text.len() - selected.len() + text.len_utf8() > self.max_bytes {
                        return false;
                    }
                    self.replace(selected, text.encode_utf8(&mut [0; 4]));
                    return true;
                }
                EditKey::Backspace | EditKey::Delete | EditKey::DeleteWordBack => {
                    self.replace(selected, "");
                    return true;
                }
                EditKey::Left | EditKey::Right => {
                    self.anchor = None;
                    self.caret = if key == EditKey::Left {
                        selected.start
                    } else {
                        selected.end
                    };
                    return true;
                }
                _ => {}
            }
        }
        match key {
            EditKey::Insert(text) => self.insert(text),
            EditKey::Newline => self.insert('\n'),
            EditKey::Backspace => self.delete_to(self.prev_boundary()),
            EditKey::Delete => self.delete_to(self.next_boundary()),
            EditKey::Left => self.motion(Motion::Left, false),
            EditKey::Right => self.motion(Motion::Right, false),
            EditKey::Up => self.motion(Motion::Up, false),
            EditKey::Down => self.motion(Motion::Down, false),
            EditKey::Home => self.motion(Motion::Home, false),
            EditKey::End => self.motion(Motion::End, false),
            EditKey::WordLeft => self.motion(Motion::WordLeft, false),
            EditKey::WordRight => self.motion(Motion::WordRight, false),
            EditKey::DeleteWordBack => self.delete_to(self.word_left()),
            EditKey::Select(motion) => self.motion(motion, true),
            EditKey::SelectAll => {
                let before = self.selection();
                (self.anchor, self.caret) = (Some(0), self.text.len());
                self.selection() != before
            }
        }
    }

    /// Moves the caret as `motion` says, extending the selection when `select`, else dropping
    /// it. Returns whether the caret or the selection changed.
    fn motion(&mut self, motion: Motion, select: bool) -> bool {
        let before = (self.caret, self.selection());
        let to = match motion {
            Motion::Left => Some(self.prev_boundary()),
            Motion::Right => Some(self.next_boundary()),
            Motion::Up => self.vertical(false),
            Motion::Down => self.vertical(true),
            Motion::Home => Some(self.line_start(self.caret)),
            Motion::End => Some(self.line_end(self.caret)),
            Motion::WordLeft => Some(self.word_left()),
            Motion::WordRight => Some(self.word_right()),
        };
        self.anchor = if select {
            Some(self.anchor.unwrap_or(self.caret))
        } else {
            None
        };
        if let Some(to) = to {
            self.caret = to;
        }
        (self.caret, self.selection()) != before
    }

    /// The caret's line (counted from 0) and its byte offset within that line.
    pub fn caret_line(&self) -> (usize, usize) {
        let before = &self.text[..self.caret];
        let line = before.matches('\n').count();
        (line, self.caret - self.line_start(self.caret))
    }

    fn insert(&mut self, text: char) -> bool {
        if self.text.len() + text.len_utf8() > self.max_bytes {
            return false;
        }
        self.text.insert(self.caret, text);
        self.caret += text.len_utf8();
        self.anchor = None;
        true
    }

    /// Deletes between the caret and `to`, either side of it.
    fn delete_to(&mut self, to: usize) -> bool {
        let range = self.caret.min(to)..self.caret.max(to);
        if range.is_empty() {
            return false;
        }
        self.replace(range, "");
        true
    }

    fn prev_boundary(&self) -> usize {
        self.text[..self.caret]
            .char_indices()
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.caret..]
            .chars()
            .next()
            .map_or(self.caret, |next| self.caret + next.len_utf8())
    }

    /// The start of the line holding byte `at`.
    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |newline| newline + 1)
    }

    /// The end of the line holding byte `at`, before its '\n'.
    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |newline| at + newline)
    }

    /// Where the caret goes one line up or `down`: the column it aims for or its line's end;
    /// `None` past the first or last line.
    fn vertical(&mut self, down: bool) -> Option<usize> {
        let start = self.line_start(self.caret);
        let column = *self
            .column
            .get_or_insert_with(|| self.text[start..self.caret].chars().count());
        let target = if down {
            let end = self.line_end(self.caret);
            if end == self.text.len() {
                return None;
            }
            end + 1
        } else {
            if start == 0 {
                return None;
            }
            self.line_start(start - 1)
        };
        let end = self.line_end(target);
        let offset = self.text[target..end]
            .char_indices()
            .nth(column)
            .map_or(end, |(offset, _)| target + offset);
        Some(offset)
    }

    /// The start of the word before the caret: back over whitespace, then over the rest.
    fn word_left(&self) -> usize {
        let before = &self.text[..self.caret];
        let trimmed = before.trim_end();
        trimmed
            .char_indices()
            .rev()
            .find(|(_, text)| text.is_whitespace())
            .map_or(0, |(at, text)| at + text.len_utf8())
    }

    /// The end of the word after the caret: over whitespace, then over the rest.
    fn word_right(&self) -> usize {
        let after = &self.text[self.caret..];
        let skipped = after.len() - after.trim_start().len();
        let rest = &after[skipped..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.caret + skipped + word
    }
}

#[cfg(test)]
mod tests {
    use smithay::input::keyboard::{Keycode, ModifiersState};

    use super::*;
    use crate::ui::key_text;

    /// `text` with the caret at byte `caret`.
    fn at(text: &str, caret: usize) -> TextEdit {
        let mut edit = TextEdit::new(text.to_owned(), 4000);
        edit.caret = caret;
        edit
    }

    fn applied(mut edit: TextEdit, keys: &[EditKey]) -> TextEdit {
        for key in keys {
            edit.apply(*key);
        }
        edit
    }

    #[test]
    fn typing_and_deleting_cross_multi_byte_chars() {
        let mut edit = TextEdit::new(String::new(), 4000);
        for text in ['h', 'å', '🙂', 'x'] {
            assert!(edit.apply(EditKey::Insert(text)));
        }
        assert_eq!((edit.text(), edit.caret()), ("hå🙂x", 1 + 2 + 4 + 1));
        assert!(edit.apply(EditKey::Left));
        assert_eq!(edit.caret(), 7);
        assert!(edit.apply(EditKey::Left));
        assert_eq!(edit.caret(), 3);
        // Backspace takes the whole two-byte char, Delete the whole four-byte one.
        assert!(edit.apply(EditKey::Backspace));
        assert_eq!((edit.text(), edit.caret()), ("h🙂x", 1));
        assert!(edit.apply(EditKey::Delete));
        assert_eq!((edit.text(), edit.caret()), ("hx", 1));
        assert!(edit.apply(EditKey::Insert('ö')));
        assert_eq!((edit.text(), edit.caret()), ("höx", 3));
        // Nothing to delete or move over at the ends.
        let mut start = at("ab", 0);
        assert!(!start.apply(EditKey::Backspace) && !start.apply(EditKey::Left));
        let mut end = at("ab", 2);
        assert!(!end.apply(EditKey::Delete) && !end.apply(EditKey::Right));
        assert_eq!((end.text(), end.caret()), ("ab", 2));
    }

    #[test]
    fn newlines_split_lines_and_backspace_joins_them() {
        let mut edit = at("onetwo", 3);
        assert!(edit.apply(EditKey::Newline));
        assert_eq!((edit.text(), edit.caret()), ("one\ntwo", 4));
        assert_eq!(edit.caret_line(), (1, 0));
        edit.apply(EditKey::Right);
        assert_eq!(edit.caret_line(), (1, 1));
        edit.apply(EditKey::Left);
        assert!(edit.apply(EditKey::Backspace));
        assert_eq!((edit.text(), edit.caret()), ("onetwo", 3));
        assert_eq!(edit.caret_line(), (0, 3));
        // The caret's byte offset within its line, not its column in chars.
        assert_eq!(at("x\nåå", 6).caret_line(), (1, 4));
    }

    #[test]
    fn up_and_down_keep_the_column() {
        let text = "abcdef\nab\nåbcdefgh";
        // From column 5 of the first line: the short line's end, then column 5 again.
        let edit = applied(at(text, 5), &[EditKey::Down]);
        assert_eq!(edit.caret(), 9);
        let edit = applied(edit, &[EditKey::Down]);
        // Column 5 of "åbcdefgh" is after "åbcde", 6 bytes into the line.
        assert_eq!(edit.caret(), 10 + 6);
        let edit = applied(edit, &[EditKey::Up, EditKey::Up]);
        assert_eq!(edit.caret(), 5);
        // Nowhere to go past the first and last lines.
        let mut first = at(text, 2);
        assert!(!first.apply(EditKey::Up));
        let mut last = at(text, text.len());
        assert!(!last.apply(EditKey::Down));
        // Any other key forgets the column: from column 1 now.
        let edit = applied(at(text, 5), &[EditKey::Down, EditKey::Left, EditKey::Up]);
        assert_eq!(edit.caret(), 1);
    }

    #[test]
    fn home_and_end_stay_on_the_line() {
        let text = "first\nsecond line\nthird";
        let edit = applied(at(text, 9), &[EditKey::Home]);
        assert_eq!(edit.caret(), 6);
        let edit = applied(edit, &[EditKey::End]);
        assert_eq!(edit.caret(), 17);
        assert_eq!(applied(at(text, 2), &[EditKey::Home]).caret(), 0);
        assert_eq!(applied(at(text, 20), &[EditKey::End]).caret(), text.len());
        // An empty line starts and ends where it is.
        assert_eq!(applied(at("a\n\nb", 2), &[EditKey::End]).caret(), 2);
    }

    #[test]
    fn words_are_runs_between_whitespace() {
        let text = "one  twå\nthree";
        assert_eq!(applied(at(text, text.len()), &[EditKey::WordLeft]).caret(), 10);
        // Over the newline and the word before it.
        assert_eq!(applied(at(text, 10), &[EditKey::WordLeft]).caret(), 5);
        assert_eq!(applied(at(text, 5), &[EditKey::WordLeft]).caret(), 0);
        assert_eq!(applied(at(text, 0), &[EditKey::WordRight]).caret(), 3);
        assert_eq!(applied(at(text, 3), &[EditKey::WordRight]).caret(), 9);
        assert_eq!(applied(at(text, 9), &[EditKey::WordRight]).caret(), text.len());
        let mut edit = at(text, 9);
        assert!(edit.apply(EditKey::DeleteWordBack));
        assert_eq!((edit.text(), edit.caret()), ("one  \nthree", 5));
        let mut edit = at("   ", 3);
        assert!(edit.apply(EditKey::DeleteWordBack));
        assert_eq!(edit.text(), "");
    }

    #[test]
    fn max_bytes_caps_the_text() {
        let mut edit = TextEdit::new("abcå".to_owned(), 7);
        assert!(edit.apply(EditKey::Insert('x')));
        // One byte left: a two-byte char does not fit, nor does a new line after the next.
        assert!(!edit.apply(EditKey::Insert('å')));
        assert!(edit.apply(EditKey::Newline));
        assert!(!edit.apply(EditKey::Insert('y')));
        assert_eq!(edit.text(), "abcåx\n");
        // Text that comes in too long is cut on a char boundary.
        let cut = TextEdit::new("abå".to_owned(), 3);
        assert_eq!((cut.text(), cut.caret()), ("ab", 2));
    }

    #[test]
    fn keys_map_to_edits() {
        let key = |keysym: Keysym, ctrl: bool, alt: bool| UiKey {
            keycode: Keycode::new(38),
            modified: keysym,
            raw_latin: Some(keysym),
            mods: ModifiersState {
                ctrl,
                alt,
                ..ModifiersState::default()
            },
            text: key_text(keysym),
        };
        let edit = |keysym: Keysym, ctrl: bool| TextEdit::key(&key(keysym, ctrl, false));
        assert_eq!(edit(Keysym::a, false), Some(EditKey::Insert('a')));
        assert_eq!(edit(Keysym::aring, false), Some(EditKey::Insert('å')));
        assert_eq!(edit(Keysym::space, false), Some(EditKey::Insert(' ')));
        assert_eq!(edit(Keysym::Return, false), Some(EditKey::Newline));
        assert_eq!(edit(Keysym::KP_Enter, false), Some(EditKey::Newline));
        assert_eq!(edit(Keysym::BackSpace, false), Some(EditKey::Backspace));
        assert_eq!(edit(Keysym::Delete, false), Some(EditKey::Delete));
        assert_eq!(edit(Keysym::Up, false), Some(EditKey::Up));
        assert_eq!(edit(Keysym::KP_End, false), Some(EditKey::End));
        assert_eq!(edit(Keysym::Left, true), Some(EditKey::WordLeft));
        assert_eq!(edit(Keysym::Right, true), Some(EditKey::WordRight));
        assert_eq!(edit(Keysym::BackSpace, true), Some(EditKey::DeleteWordBack));
        // The dialog's: Ctrl+Return commits, Ctrl+C copies, Esc and Tab are not text.
        assert_eq!(edit(Keysym::Return, true), None);
        assert_eq!(edit(Keysym::c, true), None);
        assert_eq!(edit(Keysym::Escape, false), None);
        assert_eq!(edit(Keysym::Tab, false), None);
        assert_eq!(TextEdit::key(&key(Keysym::a, false, true)), None);
    }

    #[test]
    fn shift_selects_and_typing_or_deleting_replaces_the_selection() {
        use Motion::{End, Home, Left, WordLeft};
        let mut edit = at("hello wörld", 12);
        assert!(edit.apply(EditKey::Select(WordLeft)));
        assert_eq!(edit.selected_text(), Some("wörld"));
        // More Shift+movement extends it from the same anchor.
        assert!(edit.apply(EditKey::Select(Left)));
        assert_eq!(edit.selected_text(), Some(" wörld"));
        assert!(edit.apply(EditKey::Insert('!')));
        assert_eq!((edit.text(), edit.caret(), edit.selection()), ("hello!", 6, None));
        // Left and Right go to the selection's ends and drop it.
        let mut edit = at("abcdef", 1);
        edit.apply(EditKey::Select(End));
        assert!(edit.apply(EditKey::Left));
        assert_eq!((edit.caret(), edit.selection()), (1, None));
        edit.apply(EditKey::Select(End));
        edit.apply(EditKey::Right);
        assert_eq!((edit.caret(), edit.selection()), (6, None));
        // Any other key without Shift drops it too.
        edit.apply(EditKey::Select(Home));
        assert!(edit.apply(EditKey::End));
        assert_eq!(edit.selection(), None);
        // Backspace, Delete and Ctrl+Backspace take the selection only.
        for delete in [EditKey::Backspace, EditKey::Delete, EditKey::DeleteWordBack] {
            let mut edit = at("one two three", 4);
            edit.apply(EditKey::Select(Motion::WordRight));
            assert!(edit.apply(delete));
            assert_eq!((edit.text(), edit.caret()), ("one  three", 4), "{delete:?}");
        }
        // A selection moved back to its anchor is none.
        let mut edit = at("ab", 1);
        edit.apply(EditKey::Select(Left));
        edit.apply(EditKey::Select(Motion::Right));
        assert_eq!(edit.selection(), None);
    }

    #[test]
    fn select_all_cut_and_paste() {
        let mut edit = at("firefox", 3);
        assert!(edit.apply(EditKey::SelectAll));
        assert_eq!(edit.selected_text(), Some("firefox"));
        assert!(!edit.apply(EditKey::SelectAll), "already all");
        assert_eq!(edit.cut().as_deref(), Some("firefox"));
        assert_eq!(edit.cut(), None);
        assert_eq!(edit.text(), "");
        // A paste goes in at the caret, in place of a selection, without control chars.
        assert!(edit.insert_str("fire\u{7}fox"));
        assert_eq!((edit.text(), edit.caret()), ("firefox", 7));
        edit.apply(EditKey::Select(Motion::WordLeft));
        assert!(edit.insert_str("ball"));
        assert_eq!(edit.text(), "ball");
        assert!(!edit.insert_str(""), "nothing to paste");
        // Cut on a char boundary to what the limit leaves.
        let mut edit = TextEdit::new("ab".into(), 5);
        assert!(edit.insert_str("åäö"));
        assert_eq!(edit.text(), "abå");
        assert!(edit.insert_str("xy"));
        assert_eq!(edit.text(), "abåx");
        assert!(!edit.insert_str("z"), "full");
        // With a selection, what it frees counts.
        edit.apply(EditKey::SelectAll);
        assert!(edit.insert_str("xyzåö"));
        assert_eq!(edit.text(), "xyzå");
        edit.clear();
        assert_eq!((edit.text(), edit.caret(), edit.selection()), ("", 0, None));
        // What a single-line field keeps.
        assert_eq!(first_line("one\r\ntwo"), "one");
        assert_eq!(first_line("just one"), "just one");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn field_keys_select_and_ask_for_the_clipboard() {
        let key = |keysym: Keysym, ctrl: bool, shift: bool| {
            TextEdit::field_key(&UiKey {
                keycode: Keycode::new(38),
                modified: keysym,
                raw_latin: Some(keysym),
                mods: ModifiersState {
                    ctrl,
                    shift,
                    ..ModifiersState::default()
                },
                text: key_text(keysym),
            })
        };
        let edit = |edit| Some(FieldKey::Edit(edit));
        assert_eq!(key(Keysym::a, false, false), edit(EditKey::Insert('a')));
        assert_eq!(key(Keysym::A, false, true), edit(EditKey::Insert('A')));
        assert_eq!(key(Keysym::Left, false, false), edit(EditKey::Left));
        assert_eq!(key(Keysym::Left, false, true), edit(EditKey::Select(Motion::Left)));
        assert_eq!(key(Keysym::Right, true, true), edit(EditKey::Select(Motion::WordRight)));
        assert_eq!(key(Keysym::End, false, true), edit(EditKey::Select(Motion::End)));
        assert_eq!(key(Keysym::Home, false, false), edit(EditKey::Home));
        assert_eq!(key(Keysym::BackSpace, true, false), edit(EditKey::DeleteWordBack));
        assert_eq!(key(Keysym::a, true, false), edit(EditKey::SelectAll));
        assert_eq!(key(Keysym::v, true, false), Some(FieldKey::Paste));
        assert_eq!(key(Keysym::Insert, false, true), Some(FieldKey::Paste));
        assert_eq!(key(Keysym::c, true, false), Some(FieldKey::Copy));
        assert_eq!(key(Keysym::x, true, false), Some(FieldKey::Cut));
        // The host's and the owner's: activation, navigation, Esc, other chords.
        for (keysym, ctrl) in [
            (Keysym::Return, false),
            (Keysym::Tab, false),
            (Keysym::Up, false),
            (Keysym::Down, false),
            (Keysym::Escape, false),
            (Keysym::q, true),
        ] {
            assert_eq!(key(keysym, ctrl, false), None, "{keysym:?}");
        }
    }
}
