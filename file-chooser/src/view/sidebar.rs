//! The sidebar (04 §8.2, §11.6): the places the user keeps files in, in three sections.
//!
//! ```text
//! │ PLACES       │
//! │ ⌂ Home       │  Home and the user directories
//! │ ▭ Documents  │
//! │ BOOKMARKS    │  GTK's and KDE's (contract D47)
//! │ ★ Projects   │
//! │ ★ Old disk   │  dimmed: its folder is missing
//! │ DEVICES      │  the mounted volumes, then Computer
//! │ ⛁ HDD        │
//! │ ⛁ Computer   │
//! ```
//!
//! A click opens the place; the place on show is marked. Whether a bookmark's folder still
//! exists is asked of the icon worker, as the answer can take as long as a sleeping disk or a
//! dead network mount: until it comes, the bookmark is shown as there, and a click on it
//! would show why the folder cannot be read. One found missing is dimmed and takes no clicks.

use iced::alignment::Vertical;
use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::{button, column, container, row, scrollable, text};
use iced::{Center, Element, Fill};

use super::{icon, style, SPACING};
use crate::app::{App, Message};
use crate::icons::SIDEBAR_SIZE;
use crate::places::Place;

/// The width of the sidebar (04 §8.1).
const WIDTH: f32 = 200.0;

/// The height of a place's row.
const PLACE_HEIGHT: f32 = 32.0;

/// The height of a section's label.
const LABEL_HEIGHT: f32 = 24.0;

/// How far the rows are inset from the sidebar's edges, so a marked row's rounded corners show.
const INSET: f32 = 6.0;

/// The sidebar: each section that has places, under its label.
pub fn view(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    let places = app.model().places();
    let sections = [
        ("PLACES", &places.places),
        ("BOOKMARKS", &places.bookmarks),
        ("DEVICES", &places.devices),
    ];
    let mut list = column![].padding([SPACING, INSET]);
    for (label, section) in sections {
        if section.is_empty() {
            continue;
        }
        let label = text(label)
            .size(theme.text_size - 3.0)
            .color(theme.dim_text)
            .height(LABEL_HEIGHT)
            .align_y(Vertical::Bottom);
        list = list
            .push(container(label).padding([0.0, SPACING]))
            .extend(section.iter().map(|place| place_row(app, place)));
    }
    let list = scrollable(list)
        .direction(Direction::Vertical(
            Scrollbar::new().width(6).scroller_width(6).margin(2),
        ))
        .height(Fill)
        .style(move |_, status| style::scrollable(theme, status));
    container(list)
        .width(WIDTH)
        .height(Fill)
        .style(move |_| style::surface(theme))
        .into()
}

/// A place: its icon and label, marked while it is on show, dimmed and without clicks when
/// its folder is missing.
fn place_row<'a>(app: &'a App, place: &'a Place) -> Element<'a, Message> {
    let theme = app.theme();
    let missing = app.is_missing(place);
    let colour = if missing { theme.dim_text } else { theme.text };
    let label = container(
        text(&place.label)
            .color(colour)
            .wrapping(text::Wrapping::None),
    )
    .width(Fill)
    .clip(true);
    let content = row![icon(app.place_icon(place), SIDEBAR_SIZE, colour), label]
        .spacing(SPACING)
        .height(Fill)
        .align_y(Center);
    let current = app.model().cwd() == place.path;
    button(content)
        .width(Fill)
        .height(PLACE_HEIGHT)
        .padding([0.0, SPACING])
        .on_press_maybe((!missing).then(|| Message::Navigate(place.path.clone())))
        .style(move |_, status| style::item_button(theme, status, current))
        .into()
}
