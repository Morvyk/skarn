//! The dialog's window, drawn from the model (04 §8).
//!
//! The view is a function of the dialog's state and nothing else: every widget it builds sends
//! a [`Message`] the model takes, and what a widget shows comes from the model's accessors, so
//! a view can be built for any state, headless in the tests as on screen.
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────┐
//! │ header: back, forward, up, breadcrumbs, new folder (M5.11)   │
//! │ location entry (M5.11)                                       │
//! ├──────────────┬───────────────────────────────────────────────┤
//! │ sidebar      │ error banner                                  │
//! │ (M5.11)      │ list: column header, rows          (list.rs)  │
//! ├──────────────┴───────────────────────────────────────────────┤
//! │ footer: name, choices, filter, show hidden, buttons          │
//! └──────────────────────────────────────────────────────────────┘
//! ```
//!
//! A prompt covers all of it, over a darkened dialog that takes no input meanwhile.

pub mod footer;
pub mod list;
pub mod style;

#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::path::Path;

use iced::advanced::widget::Id;
use iced::widget::{button, center, column, container, opaque, row, stack, text, Space};
use iced::{Center, Element, Fill, Padding};

use crate::app::{App, Message};
use crate::model::keys::TextFocus;
use crate::model::{Field, Prompt, PromptAnswer};
use crate::theme::Theme;

/// The file list's scrollable, which the model scrolls.
pub const LIST: Id = Id::new("list");

/// The file name entry of a Save dialog.
pub const NAME: Id = Id::new("name");

/// The location entry.
pub const LOCATION: Id = Id::new("location");

/// The name of a folder being made.
pub const NEW_FOLDER: Id = Id::new("new-folder");

/// The space around the window's parts and inside them, in logical pixels (04 §8.1).
pub const PADDING: f32 = 12.0;

/// The space between neighbouring widgets.
pub const SPACING: f32 = 8.0;

/// The height of the buttons.
pub const BUTTON_HEIGHT: f32 = 32.0;

/// The most names of files already there a SaveFiles prompt lists; it counts the rest.
const LISTED_CONFLICTS: usize = 5;

/// The widest a prompt's card grows; its text wraps inside.
const PROMPT_WIDTH: f32 = 480.0;

/// The widget id of `field`'s text input.
pub fn input_id(field: Field) -> Id {
    match field {
        Field::Name => NAME,
        Field::Location => LOCATION,
        Field::NewFolder => NEW_FOLDER,
    }
}

/// Which input the text input with the widget id `id` is, if it is one of the dialog's.
pub fn focus_of(id: &Id) -> Option<TextFocus> {
    [
        (NAME, TextFocus::Name),
        (LOCATION, TextFocus::Location),
        (NEW_FOLDER, TextFocus::NewFolder),
    ]
    .into_iter()
    .find_map(|(input, focus)| (*id == input).then_some(focus))
}

/// The dialog's window.
pub fn view(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    // The header and the location entry go above the list and the banner, the sidebar to the
    // left of them (M5.11).
    let main = column![banner(app), list::view(app)].height(Fill);
    let body = column![main, separator(theme), footer::view(app)];
    let window = container(body)
        .width(Fill)
        .height(Fill)
        .style(move |_| style::window(theme));
    // The prompt's layer is there, empty, while there is no prompt: a tree of another shape
    // would start the window's widgets over, and the list would lose its scroll position.
    let prompt: Element<'_, Message> = match app.model().prompt() {
        Some(prompt) => prompt_view(theme, prompt),
        None => Space::new().into(),
    };
    stack![window, prompt].into()
}

/// A line one pixel high across the window.
pub fn separator(theme: &Theme) -> Element<'_, Message> {
    container(Space::new())
        .width(Fill)
        .height(1)
        .style(move |_| style::separator(theme))
        .into()
}

/// A button of the dialog: its label centred, at the buttons' height.
pub fn button_of<'a>(
    label: &'a str,
    on_press: Option<Message>,
    look: fn(&Theme, button::Status) -> button::Style,
    theme: &'a Theme,
) -> Element<'a, Message> {
    button(text(label).center().height(Fill))
        .height(BUTTON_HEIGHT)
        .padding([0.0, 2.0 * PADDING])
        .on_press_maybe(on_press)
        .style(move |_, status| look(theme, status))
        .into()
}

/// The error banner, when there is something to report, with the button that dismisses it
/// (04 §8.2).
fn banner(app: &App) -> Element<'_, Message> {
    let Some(message) = app.model().banner() else {
        return Space::new().into();
    };
    let theme = app.theme();
    let dismiss = button(text("×").center())
        .on_press(Message::DismissBanner)
        .padding([2.0, SPACING])
        .style(move |_, status| style::text_button(theme, status));
    let banner = container(
        row![text(message).width(Fill), dismiss]
            .spacing(SPACING)
            .align_y(Center),
    )
    .padding([SPACING / 2.0, PADDING])
    .width(Fill)
    .style(move |_| style::banner(theme));
    container(banner).padding([SPACING, PADDING]).into()
}

/// A prompt over the dialog: its question, what it is about, and its buttons, the default
/// one, which Enter takes, last (see [`Prompt::default_answer`]).
fn prompt_view<'a>(theme: &'a Theme, prompt: &'a Prompt) -> Element<'a, Message> {
    let card = match prompt {
        Prompt::Overwrite { target, writable } => overwrite_card(theme, target, *writable),
        Prompt::SaveFilesConflict {
            dir,
            names,
            conflicts,
        } => conflict_card(theme, dir, names, conflicts),
    };
    let buttons = row![Space::new().width(Fill)]
        .extend(card.buttons)
        .spacing(SPACING)
        .padding(Padding::ZERO.top(SPACING));
    let card = column![text(card.title).size(theme.text_size + 3.0)]
        .extend(card.body)
        .push(buttons)
        .spacing(SPACING)
        .padding(2.0 * PADDING);
    let card = container(card)
        .max_width(PROMPT_WIDTH)
        .style(move |_| style::card(theme));
    opaque(
        center(card)
            .padding(PADDING)
            .style(move |_| style::scrim(theme)),
    )
}

/// What a prompt says and offers.
struct Card<'a> {
    title: &'static str,
    body: Vec<Element<'a, Message>>,
    buttons: Vec<Element<'a, Message>>,
}

/// Save over an existing file: Cancel, and Replace unless the file is not the user's to write.
fn overwrite_card<'a>(theme: &'a Theme, target: &Path, writable: bool) -> Card<'a> {
    let consequence = if writable {
        "Replacing it overwrites what it holds."
    } else {
        "You do not have permission to replace it."
    };
    let replace = writable.then_some(Message::Prompt(PromptAnswer::Replace));
    Card {
        title: "Replace the file?",
        body: vec![
            text(format!(
                "A file named “{}” already exists.",
                file_name(target)
            ))
            .into(),
            text(consequence).into(),
        ],
        buttons: vec![
            prompt_button(
                "Cancel",
                PromptAnswer::Cancel,
                style::secondary_button,
                theme,
            ),
            button_of("Replace", replace, style::danger_button, theme),
        ],
    }
}

/// SaveFiles into a folder that has some of the names already: the first few of them, and
/// Cancel, Replace and Keep both.
fn conflict_card<'a>(
    theme: &'a Theme,
    dir: &Path,
    names: &[OsString],
    conflicts: &[usize],
) -> Card<'a> {
    let folder = file_name(dir);
    let taken: Vec<String> = conflicts
        .iter()
        .filter_map(|&index| names.get(index))
        .map(display)
        .collect();
    let mut body: Vec<Element<'a, Message>> = Vec::new();
    if let [name] = &taken[..] {
        body.push(
            text(format!(
                "A file named “{name}” already exists in “{folder}”."
            ))
            .into(),
        );
    } else {
        let count = taken.len();
        body.push(text(format!("{count} files already exist in “{folder}”:")).into());
        let mut listed: Vec<String> = taken.into_iter().take(LISTED_CONFLICTS).collect();
        if count > LISTED_CONFLICTS {
            listed.push(format!("and {} more", count - LISTED_CONFLICTS));
        }
        let listed = column(listed.into_iter().map(|line| text(line).into()));
        body.push(container(listed).padding([0.0, 2.0 * PADDING]).into());
    }
    body.push(text("Keep both saves the new files under numbered names.").into());
    Card {
        title: "Replace the files or keep both?",
        body,
        buttons: vec![
            prompt_button(
                "Cancel",
                PromptAnswer::Cancel,
                style::secondary_button,
                theme,
            ),
            prompt_button(
                "Replace",
                PromptAnswer::Replace,
                style::danger_button,
                theme,
            ),
            prompt_button(
                "Keep both",
                PromptAnswer::KeepBoth,
                style::primary_button,
                theme,
            ),
        ],
    }
}

/// A prompt's button that answers `answer`.
fn prompt_button<'a>(
    label: &'a str,
    answer: PromptAnswer,
    look: fn(&Theme, button::Status) -> button::Style,
    theme: &'a Theme,
) -> Element<'a, Message> {
    button_of(label, Some(Message::Prompt(answer)), look, theme)
}

/// The last part of `path`, as text; the whole path for `/`.
fn file_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => display(name),
        None => path.display().to_string(),
    }
}

/// A file name as the dialog shows it (see [`crate::model::entry::display_name`]).
fn display(name: impl AsRef<OsStr>) -> String {
    crate::model::entry::display_name(name.as_ref()).into()
}
