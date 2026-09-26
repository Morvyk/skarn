//! The dialog's window, drawn from the model (04 §8).
//!
//! The view is a function of the dialog's state and nothing else: every widget it builds sends
//! a [`Message`] the model takes, and what a widget shows comes from the model's accessors, so
//! a view can be built for any state, headless in the tests as on screen.
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────┐
//! │ header: back, forward, up, breadcrumbs, location, new folder │ (header.rs)
//! │ location entry, when shown                                   │
//! ├──────────────┬───────────────────────────────────────────────┤
//! │ sidebar      │ error banner                   (overlays.rs)  │
//! │ (sidebar.rs) │ list: column header, rows          (list.rs)  │
//! ├──────────────┴───────────────────────────────────────────────┤
//! │ footer: name, choices, filter, show hidden, buttons          │ (footer.rs)
//! └──────────────────────────────────────────────────────────────┘
//! ```
//!
//! The completion popup lies over the sidebar and the list, under the entry it completes. A
//! prompt covers all of it, over a darkened dialog that takes no input meanwhile.
//!
//! What comes and goes (the location entry, the popup, the banner, a prompt) keeps its place in
//! the widget tree while it is not shown, as an empty space: iced matches the widgets of one
//! view to those of the next by their position, and a tree of another shape would start the
//! widgets after the change over, the list losing its scroll position.

pub mod footer;
pub mod header;
pub mod list;
pub mod overlays;
pub mod sidebar;
pub mod style;

#[cfg(test)]
mod tests;

use iced::advanced::widget::Id;
use iced::widget::{button, column, container, image, row, stack, svg, text, Space};
use iced::{Color, Element, Fill};

use crate::app::{App, Message};
use crate::icons::IconHandle;
use crate::model::keys::TextFocus;
use crate::model::Field;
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
    let main = column![overlays::banner(app), list::view(app)]
        .width(Fill)
        .height(Fill);
    let content = row![sidebar::view(app), vertical_separator(theme), main];
    let content = stack![content, header::completion(app)].height(Fill);
    let body = column![
        header::view(app),
        separator(theme),
        content,
        separator(theme),
        footer::view(app)
    ];
    let window = container(body)
        .width(Fill)
        .height(Fill)
        .style(move |_| style::window(theme));
    stack![window, overlays::prompt(app)].into()
}

/// A line one pixel high across the window.
pub fn separator(theme: &Theme) -> Element<'_, Message> {
    container(Space::new())
        .width(Fill)
        .height(1)
        .style(move |_| style::separator(theme))
        .into()
}

/// A line one pixel wide from top to bottom: between the sidebar and the list.
fn vertical_separator(theme: &Theme) -> Element<'_, Message> {
    container(Space::new())
        .width(1)
        .height(Fill)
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

/// An icon, `size` pixels square. A symbolic one is painted in `colour`.
pub fn icon<'a>(handle: IconHandle, size: u16, colour: Color) -> Element<'a, Message> {
    let size = f32::from(size);
    match handle {
        IconHandle::Svg { handle, symbolic } => {
            let icon = svg(handle).width(size).height(size);
            if symbolic {
                icon.style(move |_, _| svg::Style {
                    color: Some(colour),
                })
                .into()
            } else {
                icon.into()
            }
        }
        IconHandle::Raster(handle) => image(handle).width(size).height(size).into(),
    }
}
