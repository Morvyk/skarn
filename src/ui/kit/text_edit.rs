//! Text being typed into a dialog: the screenshot tool's text boxes.
//!
//! A [`TextEdit`] is the text and a caret, nothing else: the dialog draws it (with
//! `TextRenderer::render_block`, whose caret stops say where each char boundary is) and turns
//! keys into [`EditKey`]s with [`TextEdit::key`]. The caret moves by chars, not grapheme
//! clusters, so a letter with a combining mark takes two presses to cross; it needs no new
//! dependency, and the text boxes are short. The text is never wrapped: its lines are its
//! '\n'-separated lines.

use smithay::input::keyboard::Keysym;

use crate::ui::UiKey;

/// Multi-line text being typed: the text and a caret on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    text: String,
    /// A byte offset into `text`, on a char boundary.
    caret: usize,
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
            text,
            max_bytes,
            column: None,
        }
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

    /// Applies `key`; false when nothing changed (the caret at the end already, an insert past
    /// `max_bytes`). Up and Down keep the column, counted in chars.
    pub fn apply(&mut self, key: EditKey) -> bool {
        if !matches!(key, EditKey::Up | EditKey::Down) {
            self.column = None;
        }
        match key {
            EditKey::Insert(text) => self.insert(text),
            EditKey::Newline => self.insert('\n'),
            EditKey::Backspace => self.delete_to(self.prev_boundary()),
            EditKey::Delete => self.delete_to(self.next_boundary()),
            EditKey::Left => self.move_to(self.prev_boundary()),
            EditKey::Right => self.move_to(self.next_boundary()),
            EditKey::Up => self.vertical(false),
            EditKey::Down => self.vertical(true),
            EditKey::Home => self.move_to(self.line_start(self.caret)),
            EditKey::End => self.move_to(self.line_end(self.caret)),
            EditKey::WordLeft => self.move_to(self.word_left()),
            EditKey::WordRight => self.move_to(self.word_right()),
            EditKey::DeleteWordBack => self.delete_to(self.word_left()),
        }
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
        true
    }

    /// Deletes between the caret and `to`, either side of it.
    fn delete_to(&mut self, to: usize) -> bool {
        let range = self.caret.min(to)..self.caret.max(to);
        if range.is_empty() {
            return false;
        }
        self.caret = range.start;
        self.text.replace_range(range, "");
        true
    }

    fn move_to(&mut self, to: usize) -> bool {
        let moved = to != self.caret;
        self.caret = to;
        moved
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

    /// The caret one line up or `down`, at the column it aims for or its line's end.
    fn vertical(&mut self, down: bool) -> bool {
        let start = self.line_start(self.caret);
        let column = *self
            .column
            .get_or_insert_with(|| self.text[start..self.caret].chars().count());
        let target = if down {
            let end = self.line_end(self.caret);
            if end == self.text.len() {
                return false;
            }
            end + 1
        } else {
            if start == 0 {
                return false;
            }
            self.line_start(start - 1)
        };
        let end = self.line_end(target);
        let offset = self.text[target..end]
            .char_indices()
            .nth(column)
            .map_or(end, |(offset, _)| target + offset);
        self.move_to(offset)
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
}
