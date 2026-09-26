//! Keyboard input as the model takes it (04 §7.1, §10).
//!
//! The key map lives in the model, so it is tested without a window; iced stays in the
//! dialog's glue, which turns each key event into a [`KeyPress`]. iced tells whether a text
//! input took a key (`captured`) but not which input has the focus, so the glue asks the widget
//! tree for the keys whose meaning depends on it (04 §10.2) and says [`TextFocus::None`] for
//! the others.

/// A key as the key map knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Backspace,
    Tab,
    Space,
    F5,
    /// A character key, as the key's Latin layout has it (iced's `Key::to_latin`) and in lower
    /// case, so Ctrl+L is Ctrl+L on every layout, as Skarn's bindings are.
    Char(char),
    Other,
}

/// The modifiers held with a key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub logo: bool,
}

impl Mods {
    /// Whether a modifier is held that makes the key a command rather than typing: Ctrl, Alt or
    /// Logo. Shift types capitals.
    pub fn command(self) -> bool {
        self.ctrl || self.alt || self.logo
    }
}

/// The text input the keyboard focus is in, if any: `None` is the file list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextFocus {
    #[default]
    None,
    /// The file name entry of a Save dialog.
    Name,
    /// The location entry.
    Location,
    /// The name of a folder being created.
    NewFolder,
}

/// One key press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyPress {
    pub key: KeyCode,
    pub mods: Mods,
    /// The text the key types, if any (with Shift and the layout applied: `~`, `A`).
    pub text: Option<String>,
    /// Whether a widget, a text input in practice, took the key already.
    pub captured: bool,
    /// Where the keyboard focus is; only reliable for the keys the glue asks about (Up, Down,
    /// PageUp, PageDown, Space and Tab), else [`TextFocus::None`].
    pub focus: TextFocus,
    /// Whether the key is held down and this is a repeat of it, which answers no question.
    pub repeat: bool,
}

impl KeyPress {
    /// The text the key types if it is text to search for or to open the location entry
    /// with: something printable, typed without Ctrl, Alt or Logo, and not taken by an input.
    pub fn printable(&self) -> Option<&str> {
        if self.captured || self.mods.command() {
            return None;
        }
        self.text
            .as_deref()
            .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
    }
}

#[cfg(test)]
impl Mods {
    pub const NONE: Mods = Mods {
        ctrl: false,
        shift: false,
        alt: false,
        logo: false,
    };
    pub const CTRL: Mods = Mods {
        ctrl: true,
        ..Mods::NONE
    };
    pub const SHIFT: Mods = Mods {
        shift: true,
        ..Mods::NONE
    };
    pub const ALT: Mods = Mods {
        alt: true,
        ..Mods::NONE
    };
}

#[cfg(test)]
impl KeyPress {
    /// `key` pressed alone in the file list.
    pub fn new(key: KeyCode) -> KeyPress {
        let text = match key {
            KeyCode::Space => Some(" ".to_owned()),
            KeyCode::Char(c) => Some(c.to_string()),
            _ => None,
        };
        KeyPress {
            key,
            mods: Mods::NONE,
            text,
            captured: false,
            focus: TextFocus::None,
            repeat: false,
        }
    }

    /// The key that types `text` (a single character) in the file list.
    pub fn typing(text: &str) -> KeyPress {
        let c = text.chars().next().expect("a character");
        KeyPress {
            text: Some(text.to_owned()),
            ..KeyPress::new(KeyCode::Char(c.to_ascii_lowercase()))
        }
    }

    /// The key held down: a repeat of it.
    pub fn repeated(mut self) -> KeyPress {
        self.repeat = true;
        self
    }

    pub fn with(mut self, mods: Mods) -> KeyPress {
        self.mods = mods;
        if mods.command() {
            self.text = None;
        }
        self
    }

    /// The key pressed while `focus` has the keyboard; a text input takes the keys it types
    /// and Enter.
    pub fn in_field(mut self, focus: TextFocus) -> KeyPress {
        self.focus = focus;
        self.captured = focus != TextFocus::None
            && (self.text.is_some() || matches!(self.key, KeyCode::Enter | KeyCode::Backspace));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_uncaptured_plain_text_is_printable() {
        assert_eq!(KeyPress::typing("a").printable(), Some("a"));
        assert_eq!(KeyPress::typing("~").printable(), Some("~"));
        assert_eq!(KeyPress::new(KeyCode::Space).printable(), Some(" "));
        let shifted = KeyPress::typing("A").with(Mods::SHIFT);
        assert_eq!(shifted.printable(), Some("A"));
        assert_eq!(KeyPress::typing("a").with(Mods::CTRL).printable(), None);
        let mut alt = KeyPress::typing("a");
        alt.mods = Mods::ALT;
        assert_eq!(alt.printable(), None);
        assert_eq!(
            KeyPress::typing("a").in_field(TextFocus::Name).printable(),
            None
        );
        let mut enter = KeyPress::new(KeyCode::Enter);
        enter.text = Some("\r".into());
        assert_eq!(enter.printable(), None);
        assert_eq!(KeyPress::new(KeyCode::Up).printable(), None);
    }
}
