//! Text entries (02 §12.10, §12.11): a single-line field over a [`TextEdit`], and a secret field
//! over a [`SecretEdit`].
//!
//! A field is a text stop ([`Frame::text_stop`]): while it has the focus the panel's keyboard
//! gives it every key that types, and the owner turns them into edits
//! ([`TextEdit::field_key`], [`SecretEdit::key`]). Unlike the rest of the kit a field measures
//! its text while it is laid out: the caret sits after the measured prefix, and a text wider than
//! the field slides left so the caret stays in view.
//!
//! **Secrets** (contract A27). A [`SecretEdit`] keeps the typed bytes in one
//! [`SecretPage`](skarn_panel_proto::SecretPage): a locked, undumpable page that is never
//! reallocated and is zeroed when dropped or cleared. The field draws only
//! [`Prim::Dots`](crate::ui::kit::Prim::Dots) for it, so the secret never reaches a frame, a
//! cache key or a log; it has no selection, copy, cut, paste or drag, and its `Debug` prints only
//! how many chars it holds. [`SecretEdit::take`] hands the page to a
//! [`Secret`](skarn_panel_proto::Secret) for skarn-auth without copying it and leaves the field
//! empty. The owner clears the field on submit, cancel, hide and after 30 s without a key
//! ([AP] §4.6).

// The panel's fields lay out with it (the launcher, the lock screen, the polkit dialog: CMP.*).
#![allow(dead_code)]

use std::fmt;

use skarn_panel_proto::{Secret, SecretError, SecretPage};
use smithay::input::{keyboard::Keysym, pointer::CursorIcon};

use super::{hover, radii, rings, Ctx, OFF, PART_BODY, PART_OWN};
use crate::{
    decor::Rgba,
    ui::{
        kit::text_edit::TextEdit,
        kit::{inset, measure::TextMeasure, rect, text, Align, Font, Frame, Rect, TextStyle, WidgetId},
        UiKey,
    },
};

/// A field's height.
pub const ENTRY_HEIGHT: i32 = 36;
/// The room between a field's edge and its text.
const PADDING: i32 = 10;

/// Parts of a field besides the rings, its border ([`PART_BODY`]) and the hover: its inside, the
/// selection, the text (or the dots), the placeholder and the caret.
const PART_INSIDE: u8 = PART_OWN;
const PART_SELECTION: u8 = PART_OWN + 1;
const PART_TEXT: u8 = PART_OWN + 2;
const PART_PLACEHOLDER: u8 = PART_OWN + 3;
const PART_CARET: u8 = PART_OWN + 4;

/// The frame both fields share: the focus ring, a 1 px border (the accent while `focused`), the
/// inside, the hover, the text stop and an I-beam over it. Returns the text's line.
fn field(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, focused: bool) -> Rect {
    let theme = ctx.theme;
    let radius = theme.control_radius.min(r.size.h / 2) as f32;
    rings(frame, ctx, id, r, radius, None, true);
    let (border, inside) = if theme.tile.a == 255 {
        let border = if focused {
            theme.accent
        } else {
            theme.outline.with_alpha(255)
        };
        (border, theme.tile)
    } else {
        // The panel's translucent palette (CMP.7): the inside is laid over the border's fill,
        // so a see-through tile would show the border (a white or accent field). Both are taken
        // as they look over the card instead, which the inside then covers.
        let border = if focused { theme.accent } else { theme.outline };
        (over(border, theme.card), over(theme.tile, theme.card))
    };
    frame.fill((id, PART_BODY), r, border, radii(radius));
    frame.fill((id, PART_INSIDE), inset(r, 1), inside, radii(radius - 1.0));
    hover(frame, ctx, id, inset(r, 1), radii(radius - 1.0), true);
    frame.hit(id, r, CursorIcon::Text);
    frame.text_stop(id, r);
    let line = theme.line(TextStyle::Body);
    rect(
        r.loc.x + PADDING,
        r.loc.y + (r.size.h - line) / 2,
        (r.size.w - 2 * PADDING).max(0),
        line,
    )
}

/// `top` laid over `bottom`, with `bottom`'s opacity (or `top`'s, if more).
fn over(top: Rgba, bottom: Rgba) -> Rgba {
    let a = f32::from(top.a) / 255.0;
    let mix = |top: u8, bottom: u8| (f32::from(top) * a + f32::from(bottom) * (1.0 - a)).round() as u8;
    Rgba::rgba(
        mix(top.r, bottom.r),
        mix(top.g, bottom.g),
        mix(top.b, bottom.b),
        bottom.a.max(top.a),
    )
}

/// The caret: 1 px of the text colour at `x` in `line` while `focused`, else transparent.
fn caret(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, line: Rect, x: i32, focused: bool) {
    let x = x.clamp(line.loc.x, line.loc.x + line.size.w.max(1) - 1);
    let colour = if focused { ctx.theme.text } else { OFF };
    frame.fill((id, PART_CARET), rect(x, line.loc.y, 1, line.size.h), colour, [0.0; 4]);
}

/// The width of `text` in `font` up to where the caret goes after it (the measure's guard pixel
/// taken off).
fn advance(measure: &mut TextMeasure<'_>, text: &str, font: Font) -> i32 {
    if text.is_empty() {
        0
    } else {
        (measure.width(text, font) - 1).max(0)
    }
}

/// A single-line text field `edit` in `r` (36 px high by default, [`ENTRY_HEIGHT`]): its text
/// (or `placeholder` in the dimmed colour while it is empty), the selection behind it, and, while
/// `focused` (the owner's say: the surface has the keyboard and the field the focus), the caret.
/// A text wider than the field slides left to keep the caret in view.
#[allow(clippy::too_many_arguments)]
pub fn entry(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    measure: &mut TextMeasure<'_>,
    id: WidgetId,
    r: Rect,
    edit: &TextEdit,
    placeholder: &str,
    focused: bool,
) {
    let theme = ctx.theme;
    let line = field(frame, ctx, id, r, focused);
    let font = theme.font(TextStyle::Body);
    let content = edit.text();
    let caret_x = advance(measure, &content[..edit.caret()], font);
    // Slid left so that the caret stays one pixel inside the line.
    let shift = (caret_x - (line.size.w - 1)).max(0);
    let origin = line.loc.x - shift;
    let full = measure.width(content, font).max(line.size.w + shift);
    frame.clipped(id, line, |frame| {
        let (selection, colour) = match edit.selection() {
            Some(range) => {
                let start = advance(measure, &content[..range.start], font);
                let end = advance(measure, &content[..range.end], font);
                (
                    rect(origin + start, line.loc.y, end - start, line.size.h),
                    theme.accent.with_alpha(0x60),
                )
            }
            None => (rect(origin, line.loc.y, 1, line.size.h), OFF),
        };
        frame.fill((id, PART_SELECTION), selection, colour, [0.0; 4]);
        frame.text(
            (id, PART_TEXT),
            rect(origin, line.loc.y, full, line.size.h),
            content,
            font,
            theme.text,
            Align::Start,
        );
    });
    if content.is_empty() {
        frame.text(
            (id, PART_PLACEHOLDER),
            line,
            placeholder,
            font,
            theme.text_dim,
            Align::Start,
        );
    }
    caret(frame, ctx, id, line, origin + caret_x, focused);
}

/// A secret field `edit` in `r`: a dot per char typed (at most [`text::MAX_DOTS`]) and never the
/// text, `placeholder` while it is empty, the caret after the dots while `focused`.
#[allow(clippy::too_many_arguments)]
pub fn secret_entry(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    measure: &mut TextMeasure<'_>,
    id: WidgetId,
    r: Rect,
    edit: &SecretEdit,
    placeholder: &str,
    focused: bool,
) {
    let theme = ctx.theme;
    let line = field(frame, ctx, id, r, focused);
    let font = theme.font(TextStyle::Body);
    let dots = edit.chars().min(usize::from(text::MAX_DOTS));
    frame.dots((id, PART_TEXT), line, dots, font, theme.text, Align::Start);
    if dots == 0 {
        frame.text(
            (id, PART_PLACEHOLDER),
            line,
            placeholder,
            font,
            theme.text_dim,
            Align::Start,
        );
    }
    let caret_x = advance(measure, &text::DOT.repeat(dots), font);
    caret(frame, ctx, id, line, line.loc.x + caret_x, focused);
}

/// What a key does to a [`SecretEdit`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SecretKey {
    /// Types a char.
    Insert(char),
    /// Deletes the last char.
    Backspace,
    /// Empties the field: Ctrl+BackSpace, Ctrl+U.
    Clear,
    /// Return: the owner submits (the panel's host reports it as an activation first).
    Submit,
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // The char typed is a piece of the secret.
            SecretKey::Insert(_) => f.write_str("Insert(<redacted>)"),
            SecretKey::Backspace => f.write_str("Backspace"),
            SecretKey::Clear => f.write_str("Clear"),
            SecretKey::Submit => f.write_str("Submit"),
        }
    }
}

/// A secret being typed (see the module documentation): at most
/// [`MAX_SECRET`](skarn_panel_proto::MAX_SECRET) bytes in a [`SecretPage`], typed at the end only.
#[derive(Default)]
pub struct SecretEdit {
    /// Mapped at the first char typed, and handed on by [`SecretEdit::take`].
    page: Option<SecretPage>,
    /// How many chars it holds (the dots).
    chars: usize,
}

impl fmt::Debug for SecretEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretEdit({} chars)", self.chars)
    }
}

impl SecretEdit {
    /// An empty field; its page is mapped at the first char typed.
    pub fn new() -> SecretEdit {
        SecretEdit::default()
    }

    /// How many chars it holds.
    pub fn chars(&self) -> usize {
        self.chars
    }

    pub fn is_empty(&self) -> bool {
        self.chars == 0
    }

    /// What `key` does to a secret field: a char it types, BackSpace, Ctrl+BackSpace and Ctrl+U
    /// (clear), Return (submit). `None` for everything else: no motion, selection or clipboard
    /// key reaches a secret, nor chords with Alt or Super.
    pub fn key(key: &UiKey) -> Option<SecretKey> {
        let mods = key.mods;
        if mods.alt || mods.logo {
            return None;
        }
        Some(match key.modified {
            Keysym::Return | Keysym::KP_Enter => SecretKey::Submit,
            Keysym::BackSpace if mods.ctrl => SecretKey::Clear,
            Keysym::BackSpace => SecretKey::Backspace,
            _ if mods.ctrl => return (key.raw_latin == Some(Keysym::u)).then_some(SecretKey::Clear),
            _ => SecretKey::Insert(key.text.filter(|text| !text.is_control())?),
        })
    }

    /// Applies `key`; false when nothing changed (a char past the page's 1 KiB, nothing to
    /// delete, a page that could not be mapped, and Submit, which is the owner's).
    pub fn apply(&mut self, key: SecretKey) -> bool {
        match key {
            SecretKey::Insert(text) => self.insert(text),
            SecretKey::Backspace => {
                let popped = self.page.as_mut().is_some_and(SecretPage::pop_char);
                if popped {
                    self.chars -= 1;
                }
                popped
            }
            SecretKey::Clear => {
                let had = self.chars > 0;
                self.clear();
                had
            }
            SecretKey::Submit => false,
        }
    }

    fn insert(&mut self, text: char) -> bool {
        if self.page.is_none() {
            match SecretPage::new() {
                Ok(page) => self.page = Some(page),
                Err(err) => {
                    tracing::debug!("a secret field refused a char: {err}");
                    return false;
                }
            }
        }
        let pushed = self.page.as_mut().is_some_and(|page| page.push_char(text).is_ok());
        if pushed {
            self.chars += 1;
        }
        pushed
    }

    /// Empties the field, zeroing what it held (the page stays for the next attempt).
    pub fn clear(&mut self) {
        if let Some(page) = &mut self.page {
            page.clear();
        }
        self.chars = 0;
    }

    /// Hands the secret on for skarn-auth: its page moves into the [`Secret`] (no copy is made)
    /// and the field is left empty. An empty field gives an empty secret, on a page of its own.
    pub fn take(&mut self) -> Result<Secret, SecretError> {
        self.chars = 0;
        match self.page.take() {
            Some(page) => Ok(Secret::from_page(page)),
            None => Secret::from_bytes(&[]),
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::input::keyboard::{Keycode, ModifiersState};

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::{
            key_text,
            kit::{measure::MeasureCache, text_edit::EditKey, widget_id, Prim, Theme, WidgetState},
        },
    };

    fn key(keysym: Keysym, ctrl: bool) -> UiKey {
        UiKey {
            keycode: Keycode::new(38),
            modified: keysym,
            raw_latin: Some(keysym),
            mods: ModifiersState {
                ctrl,
                ..ModifiersState::default()
            },
            text: key_text(keysym),
        }
    }

    /// Types `text` into `edit` as keys.
    fn type_in(edit: &mut SecretEdit, text: &str) {
        for c in text.chars() {
            let key = SecretKey::Insert(c);
            assert!(edit.apply(key));
        }
    }

    #[test]
    fn a_secret_is_typed_deleted_cleared_and_taken_without_a_copy() {
        let mut edit = SecretEdit::new();
        type_in(&mut edit, "hunter2å");
        assert_eq!(edit.chars(), 8);
        assert!(edit.apply(SecretKey::Backspace));
        assert_eq!(edit.chars(), 7);
        let page = edit.page.as_ref().unwrap().as_ptr();
        let secret = edit.take().unwrap();
        assert_eq!(secret.expose(), b"hunter2");
        assert_eq!(secret.page().as_ptr(), page, "the page itself moved on");
        assert!(edit.is_empty());
        assert!(!edit.apply(SecretKey::Backspace), "nothing left");
        assert_eq!(edit.take().unwrap().expose(), b"");

        type_in(&mut edit, "abc");
        assert!(edit.apply(SecretKey::Clear));
        assert_eq!(edit.chars(), 0);
        assert_eq!(edit.page.as_ref().unwrap().as_bytes(), b"", "zeroed in place");
        assert!(!edit.apply(SecretKey::Submit));
    }

    #[test]
    fn a_secret_stops_at_its_page_and_never_shows_in_debug() {
        let mut edit = SecretEdit::new();
        for _ in 0..skarn_panel_proto::MAX_SECRET {
            assert!(edit.apply(SecretKey::Insert('x')));
        }
        assert!(!edit.apply(SecretKey::Insert('y')), "past 1 KiB");
        assert_eq!(edit.chars(), skarn_panel_proto::MAX_SECRET);
        let mut edit = SecretEdit::new();
        type_in(&mut edit, "sw0rdfish");
        assert_eq!(format!("{edit:?}"), "SecretEdit(9 chars)");
        assert_eq!(format!("{:?}", SecretKey::Insert('s')), "Insert(<redacted>)");
    }

    #[test]
    fn secret_keys_are_typing_deleting_clearing_and_submitting_only() {
        assert_eq!(SecretEdit::key(&key(Keysym::a, false)), Some(SecretKey::Insert('a')));
        assert_eq!(
            SecretEdit::key(&key(Keysym::BackSpace, false)),
            Some(SecretKey::Backspace)
        );
        assert_eq!(SecretEdit::key(&key(Keysym::BackSpace, true)), Some(SecretKey::Clear));
        assert_eq!(SecretEdit::key(&key(Keysym::u, true)), Some(SecretKey::Clear));
        assert_eq!(SecretEdit::key(&key(Keysym::Return, false)), Some(SecretKey::Submit));
        // No paste, copy, selection or motion.
        for (keysym, ctrl) in [
            (Keysym::v, true),
            (Keysym::c, true),
            (Keysym::a, true),
            (Keysym::Left, false),
            (Keysym::Home, false),
            (Keysym::Tab, false),
            (Keysym::Escape, false),
        ] {
            assert_eq!(SecretEdit::key(&key(keysym, ctrl)), None, "{keysym:?}");
        }
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    #[test]
    fn a_secret_field_draws_dots_and_never_the_text() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let id = widget_id("password");
        let mut edit = SecretEdit::new();
        type_in(&mut edit, "correct horse");
        let mut frame = Frame::new((300, 60).into());
        secret_entry(
            &mut frame,
            &ctx,
            &mut measure,
            id,
            rect(10, 10, 280, ENTRY_HEIGHT),
            &edit,
            "Password",
            true,
        );
        assert!(frame
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Dots { len: 13, .. })));
        assert!(!frame.prims.iter().any(|prim| matches!(prim, Prim::Text { .. })));
        let dump = format!("{frame:?}");
        assert!(!dump.contains("horse") && !dump.contains("correct"));
        assert_eq!(frame.stops.len(), 1);
        assert!(frame.stops[0].text, "a text stop");

        // Empty: the placeholder instead, the parts in the same order apart from it.
        let mut empty = Frame::new((300, 60).into());
        secret_entry(
            &mut empty,
            &ctx,
            &mut measure,
            id,
            rect(10, 10, 280, ENTRY_HEIGHT),
            &SecretEdit::new(),
            "Password",
            false,
        );
        assert!(empty
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Text { text, .. } if text == "Password")));
        assert!(!empty.prims.iter().any(|prim| matches!(prim, Prim::Dots { .. })));
    }

    #[test]
    fn an_entry_draws_its_text_selection_and_caret_and_keeps_the_caret_in_view() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let id = widget_id("search");
        let r = rect(0, 0, 200, ENTRY_HEIGHT);
        let draw = |measure: &mut TextMeasure<'_>, edit: &TextEdit, focused: bool| {
            let mut frame = Frame::new((200, 40).into());
            entry(&mut frame, &ctx, measure, id, r, edit, "Search", focused);
            frame
        };
        let part = |frame: &Frame, part: u8| frame.prims.iter().find(|prim| prim.key() == (id, part)).cloned();

        let mut edit = TextEdit::new("firefox".into(), 256);
        let frame = draw(&mut measure, &edit, true);
        let Some(Prim::Fill { rect: caret, color, .. }) = part(&frame, PART_CARET) else {
            panic!("a caret");
        };
        assert_eq!(color, theme.text);
        // After the measured text: its width less the guard pixel, from the padding.
        let width = measure.width("firefox", theme.font(TextStyle::Body));
        assert_eq!(caret.loc.x, PADDING + width - 1);
        assert!(matches!(part(&frame, PART_SELECTION), Some(Prim::Fill { color, .. }) if color == OFF));
        assert!(part(&frame, PART_PLACEHOLDER).is_none());
        // Unfocused: the caret is there, transparent.
        let idle = draw(&mut measure, &edit, false);
        assert!(matches!(part(&idle, PART_CARET), Some(Prim::Fill { color, .. }) if color == OFF));

        // Shift+Home selects the whole text: the selection spans it.
        edit.apply(EditKey::Select(crate::ui::kit::text_edit::Motion::Home));
        let frame = draw(&mut measure, &edit, true);
        let Some(Prim::Fill {
            rect: selection, color, ..
        }) = part(&frame, PART_SELECTION)
        else {
            panic!("a selection");
        };
        assert_eq!(color.a, 0x60);
        assert_eq!((selection.loc.x, selection.size.w), (PADDING, width - 1));

        // A long text slides left: the caret stays inside the field and the text starts before it.
        let long = TextEdit::new("x".repeat(100), 256);
        let frame = draw(&mut measure, &long, true);
        let Some(Prim::Fill { rect: caret, .. }) = part(&frame, PART_CARET) else {
            panic!("a caret");
        };
        assert_eq!(caret.loc.x, 200 - PADDING - 1);
        let Some(Prim::Text { rect: text, clip, .. }) = part(&frame, PART_TEXT) else {
            panic!("the text");
        };
        assert!(text.loc.x < PADDING);
        assert_eq!(clip, Some(rect(PADDING, text.loc.y, 200 - 2 * PADDING, text.size.h)));

        // Empty: the placeholder in the dimmed colour.
        let frame = draw(&mut measure, &TextEdit::new(String::new(), 256), false);
        assert!(matches!(
            part(&frame, PART_PLACEHOLDER),
            Some(Prim::Text { text, color, .. }) if text == "Search" && color == theme.text_dim
        ));
    }
}
