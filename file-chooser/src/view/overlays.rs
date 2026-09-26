//! What opens over the list or in it for a moment (04 §7.4, §8.2): the prompts that ask before
//! files are replaced, the row a new folder is named in, and the error banner.
//!
//! ```text
//! │ ┌──────────────────────────────────────────────────────────┐ │
//! │ │ The folder “/home/u/missing” does not exist           ×  │ │ banner, above the list
//! │ └──────────────────────────────────────────────────────────┘ │
//! │ Name ▲                                  Size      Modified   │
//! │ ▭ [ New Folder                                            ]  │ new folder, the first row
//! │ ▭ Holidays                                       Yesterday   │
//! ```
//!
//! A prompt covers the whole window, over the dialog darkened, and takes every click and key
//! until it is answered: its default button, which Enter takes, is the last and highlighted
//! (see [`Prompt::default_answer`]). Each of these has its place in the window's widget tree
//! also while it is not shown, as an empty space: a tree of another shape would start the
//! widgets after it over, and the list would lose its scroll position.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use iced::widget::{button, center, column, container, opaque, row, text, text_input, Space};
use iced::{Center, Element, Fill, Padding};

use super::{button_of, icon, input_id, style, PADDING, SPACING};
use crate::app::{App, Message};
use crate::icons::LIST_SIZE;
use crate::model::{Field, Prompt, PromptAnswer};
use crate::theme::Theme;

/// The most names of files already there a SaveFiles prompt lists; it counts the rest.
const LISTED_CONFLICTS: usize = 5;

/// The widest a prompt's card grows; its text wraps inside.
const PROMPT_WIDTH: f32 = 480.0;

/// The error banner, when there is something to report, with the button that dismisses it.
pub fn banner(app: &App) -> Element<'_, Message> {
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

/// The row of a folder being made, while there is one: its name in an input, which Enter
/// makes it by (04 §9.6).
pub fn new_folder(app: &App) -> Element<'_, Message> {
    let Some(name) = app.model().new_folder_name() else {
        return Space::new().into();
    };
    let theme = app.theme();
    let input = text_input("Folder name", name)
        .id(input_id(Field::NewFolder))
        .on_input(Message::NewFolderEdited)
        .on_submit(Message::NewFolderSubmitted)
        .padding([2.0, 6.0])
        .style(move |_, status| style::text_input(theme, status));
    let icon = icon(app.new_folder_icon(), LIST_SIZE, theme.text);
    container(row![icon, input].spacing(SPACING).align_y(Center))
        .padding([2.0, PADDING])
        .width(Fill)
        .into()
}

/// The prompt over the dialog, while there is one: its question, what it is about, and its
/// buttons, the default one last.
pub fn prompt(app: &App) -> Element<'_, Message> {
    let Some(prompt) = app.model().prompt() else {
        return Space::new().into();
    };
    let theme = app.theme();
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
