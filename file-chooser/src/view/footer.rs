//! The footer (04 §8.1, §8.2): a Save dialog's file name, the request's choices, the filter,
//! "Show hidden", and Cancel and the default button.
//!
//! ```text
//! │ Name  [ Untitled Document.md                                                            ] │
//! │ Line endings [Unix (LF) ▾]  ☑ Keep a backup  [Markdown ▾]  ☐ Show hidden  [Cancel] [Save] │
//! ```
//!
//! The choices, the filter and "Show hidden" wrap onto more lines when the window is too
//! narrow for them; the buttons stay at the right.

use std::fmt;

use iced::advanced::widget::Id;
use iced::widget::{checkbox, column, container, pick_list, row, text, text_input};
use iced::{Center, Element, Fill};

use super::{button_of, input_id, style, PADDING, SPACING};
use crate::app::{App, Menu, Message};
use crate::model::filter::{ChoiceState, ChoiceValue};
use crate::model::{Field, Mode};
use crate::theme::Theme;

/// The width of the file name's label, which the name entry starts after.
const NAME_LABEL_WIDTH: f32 = 48.0;

/// Where the name entry starts, from the window's left edge: its completions line up with it.
pub const NAME_X: f32 = PADDING + NAME_LABEL_WIDTH + SPACING;

/// The filter's pick list (its container: a pick list has no id of its own).
pub const FILTER: Id = Id::new("filter");

/// The footer.
pub fn view(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    let model = app.model();
    let mut footer = column![].spacing(SPACING).padding(PADDING);
    if *model.mode() == Mode::Save {
        footer = footer.push(name_row(theme, model.name()));
    }

    let mut options = row![].spacing(2.0 * SPACING).align_y(Center).extend(
        model
            .choices()
            .items()
            .iter()
            .enumerate()
            .map(|(index, choice)| choice_view(theme, index, choice)),
    );
    if let Some(filter) = filter_view(app) {
        options = options.push(filter);
    }
    let options = options
        .push(
            checkbox(model.show_hidden())
                .label("Show hidden")
                .on_toggle(Message::HiddenToggled)
                .style(move |_, status| style::checkbox(theme, status)),
        )
        .wrap()
        .vertical_spacing(SPACING);

    let accept = model.can_accept().then_some(Message::Accept);
    let buttons = row![
        button_of(
            "Cancel",
            Some(Message::Cancel),
            style::secondary_button,
            theme
        ),
        button_of(model.accept_label(), accept, style::primary_button, theme),
    ]
    .spacing(SPACING);
    footer
        .push(
            row![container(options).width(Fill), buttons]
                .spacing(2.0 * SPACING)
                .align_y(Center),
        )
        .into()
}

/// A Save dialog's file name.
fn name_row<'a>(theme: &'a Theme, name: &'a str) -> Element<'a, Message> {
    let input = text_input("File name", name)
        .id(input_id(Field::Name))
        .on_input(Message::NameEdited)
        .on_submit(Message::NameSubmitted)
        .padding([6.0, SPACING])
        .style(move |_, status| style::text_input(theme, status));
    row![text("Name").width(NAME_LABEL_WIDTH), input]
        .spacing(SPACING)
        .align_y(Center)
        .into()
}

/// A choice of the request (04 §9.3): a checkbox when it has no options, else its label and a
/// pick list of them.
fn choice_view<'a>(
    theme: &'a Theme,
    index: usize,
    choice: &'a ChoiceState,
) -> Element<'a, Message> {
    match &choice.value {
        ChoiceValue::Toggle(on) => checkbox(*on)
            .label(&choice.label)
            .on_toggle(move |on| Message::ChoiceToggled(index, on))
            .style(move |_, status| style::checkbox(theme, status))
            .into(),
        ChoiceValue::Pick { options, selected } => {
            let items: Vec<Item> = options
                .iter()
                .enumerate()
                .map(|(option, (_, label))| Item {
                    index: option,
                    label: label.clone(),
                })
                .collect();
            let current = items.get(*selected).cloned();
            let list = pick_list(items, current, move |item: Item| {
                Message::ChoicePicked(index, item.index)
            })
            .on_open(Message::MenuOpened(Menu::Choice(index)))
            .on_close(Message::MenuClosed(Menu::Choice(index)))
            .padding([4.0, SPACING])
            .style(move |_, status| style::pick_list(theme, status))
            .menu_style(move |_| style::menu(theme));
            row![text(&choice.label), list]
                .spacing(SPACING)
                .align_y(Center)
                .into()
        }
    }
}

/// The filter pick list, when the request has filters (04 §9.2).
fn filter_view(app: &App) -> Option<Element<'_, Message>> {
    let theme = app.theme();
    let filters = app.model().filters();
    let items: Vec<Item> = filters
        .offered()
        .iter()
        .enumerate()
        .map(|(index, filter)| Item {
            index,
            label: filter.name().to_owned(),
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    let current = filters
        .current_index()
        .and_then(|index| items.get(index))
        .cloned();
    let list = pick_list(items, current, |item: Item| {
        Message::FilterPicked(item.index)
    })
    .on_open(Message::MenuOpened(Menu::Filter))
    .on_close(Message::MenuClosed(Menu::Filter))
    .padding([4.0, SPACING])
    .style(move |_, status| style::pick_list(theme, status))
    .menu_style(move |_| style::menu(theme));
    Some(container(list).id(FILTER).into())
}

/// An entry of a pick list: the filter or the option at `index`, shown by its label.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    index: usize,
    label: String,
}

impl fmt::Display for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}
