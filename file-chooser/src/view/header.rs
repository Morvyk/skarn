//! The header (04 §8.1, §8.2, §9.7, §9.8): back, forward and up, the breadcrumbs of the folder
//! on show, the location entry's toggle and "New folder"; under them the location entry while
//! it is shown; and the popup of what completes that entry, or a Save dialog's name.
//!
//! ```text
//! │ [◀][▶][▲]  [⌂ Home] › [Pictures] › [2026]                                        [✎][+] │
//! │ Location  [ /home/u/Pictures/20|                                                      ] │
//! ├─────────────────────────────────────────────────────────────────────────────────────────┤
//! │           ┌ 2026/                                                                   ┐ │
//! │           │ 2025/                                       the popup: 8 names at most  │ │
//! │           └ 20th-anniversary.png                                                    ┘ │
//! ```
//!
//! The breadcrumbs start at the place the folder is known by (Home, a volume, Computer) and,
//! after the user went up, go on past the folder on show to the deepest one they came from, so
//! a click takes them back down, as in GTK. They scroll sideways, without a bar and anchored
//! at their end, so the deepest crumbs stay in view in a narrow window.
//!
//! The toolbar's buttons are icons, each with a tooltip that names it and its key. A Save
//! dialog has no location toggle: its name entry takes paths, and Ctrl+L focuses it. "New
//! folder" is not there when opening files, where a new folder is of no use.

use std::time::Duration;

use iced::advanced::widget::Id;
use iced::alignment::Vertical;
use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::{
    button, center, column, container, opaque, row, scrollable, text, text_input, tooltip, Space,
};
use iced::{Bottom, Center, Element, Fill, Padding, Top};

use super::{footer, icon, style, BUTTON_HEIGHT, LOCATION, PADDING, SPACING};
use crate::app::{App, Message};
use crate::icons::{Tool, TOOLBAR_SIZE};
use crate::model::path::Crumb;
use crate::model::{Field, Mode, ROW_HEIGHT};

/// The back button (a button has no widget id of its own: it is its container's).
pub const BACK: Id = Id::new("back");

/// The forward button.
pub const FORWARD: Id = Id::new("forward");

/// The button to the parent folder.
pub const UP: Id = Id::new("up");

/// The button that shows and hides the location entry.
pub const TOGGLE_LOCATION: Id = Id::new("toggle-location");

/// The "New folder" button.
pub const CREATE_FOLDER: Id = Id::new("create-folder");

/// The height of the toolbar (04 §8.1).
const TOOLBAR_HEIGHT: f32 = 44.0;

/// The width of the location entry's label, after which the entry and its completions start.
const LOCATION_LABEL_WIDTH: f32 = 64.0;

/// Where the location entry starts, from the window's left edge.
const LOCATION_X: f32 = PADDING + LOCATION_LABEL_WIDTH + SPACING;

/// How long the pointer rests on a toolbar button before its tooltip shows.
const TOOLTIP_DELAY: Duration = Duration::from_millis(600);

/// The header: the toolbar and, under it, the location entry.
pub fn view(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    container(column![toolbar(app), location(app)])
        .width(Fill)
        .style(move |_| style::surface(theme))
        .into()
}

/// The buttons and the breadcrumbs.
fn toolbar(app: &App) -> Element<'_, Message> {
    let model = app.model();
    let navigation = row![
        tool_button(
            app,
            Tool::Back,
            BACK,
            "Back (Alt+Left)",
            model.can_go_back().then_some(Message::Back),
            false,
        ),
        tool_button(
            app,
            Tool::Forward,
            FORWARD,
            "Forward (Alt+Right)",
            model.can_go_forward().then_some(Message::Forward),
            false,
        ),
        tool_button(
            app,
            Tool::Up,
            UP,
            "Parent folder (Alt+Up)",
            model.can_go_up().then_some(Message::Up),
            false,
        ),
    ]
    .spacing(2);
    let mut actions = row![].spacing(2);
    if *model.mode() != Mode::Save {
        actions = actions.push(tool_button(
            app,
            Tool::Location,
            TOGGLE_LOCATION,
            "Type a location (Ctrl+L)",
            Some(Message::ToggleLocation),
            model.location().is_some(),
        ));
    }
    if model.can_create_folder() {
        actions = actions.push(tool_button(
            app,
            Tool::NewFolder,
            CREATE_FOLDER,
            "New folder (Ctrl+Shift+N)",
            Some(Message::NewFolder),
            model.new_folder_name().is_some(),
        ));
    }
    row![navigation, breadcrumbs(app), actions]
        .spacing(SPACING)
        .height(TOOLBAR_HEIGHT)
        .padding([0.0, PADDING - SPACING / 2.0])
        .align_y(Center)
        .into()
}

/// A button of the toolbar: `tool`'s icon, dimmed while the button does nothing, marked while
/// what it opens is `open`, and a tooltip that says what it does.
fn tool_button<'a>(
    app: &'a App,
    tool: Tool,
    id: Id,
    tip: &'a str,
    on_press: Option<Message>,
    open: bool,
) -> Element<'a, Message> {
    let theme = app.theme();
    let colour = if on_press.is_some() {
        theme.text
    } else {
        theme.dim_text
    };
    let button = button(center(icon(app.tool_icon(tool), TOOLBAR_SIZE, colour)))
        .width(BUTTON_HEIGHT)
        .height(BUTTON_HEIGHT)
        .padding(0)
        .on_press_maybe(on_press)
        .style(move |_, status| style::item_button(theme, status, open));
    tooltip(
        container(button).id(id),
        text(tip).size(theme.text_size - 1.0),
        tooltip::Position::Bottom,
    )
    .gap(4)
    .padding(6)
    .delay(TOOLTIP_DELAY)
    .style(move |_| style::card(theme))
    .into()
}

/// The breadcrumbs of the folder on show (see [`crate::model::path::crumbs`]), the one on show
/// marked.
fn breadcrumbs(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    let mut trail = row![].spacing(2).align_y(Center);
    for (index, crumb) in app.model().crumbs().into_iter().enumerate() {
        if index > 0 {
            trail = trail.push(text("›").color(theme.dim_text));
        }
        trail = trail.push(crumb_button(app, crumb));
    }
    scrollable(trail)
        .direction(Direction::Horizontal(Scrollbar::hidden()))
        .anchor_right()
        .width(Fill)
        .into()
}

/// A breadcrumb: the folder's name, and the first one's icon (Home's, the volume's,
/// Computer's).
fn crumb_button(app: &App, crumb: Crumb) -> Element<'_, Message> {
    let theme = app.theme();
    let label = text(crumb.label).wrapping(text::Wrapping::None);
    let content: Element<'_, Message> = match crumb.icon {
        Some(name) => row![icon(app.crumb_icon(name), TOOLBAR_SIZE, theme.text), label]
            .spacing(6)
            .height(Fill)
            .align_y(Center)
            .into(),
        None => label.height(Fill).align_y(Vertical::Center).into(),
    };
    let current = crumb.current;
    button(content)
        .height(BUTTON_HEIGHT)
        .padding([0.0, SPACING])
        .on_press(Message::Navigate(crumb.path))
        .style(move |_, status| style::item_button(theme, status, current))
        .into()
}

/// The location entry, while it is shown (04 §9.7): a path, `~/…` or a `file://` address,
/// which Enter goes to or opens, and which the popup completes.
fn location(app: &App) -> Element<'_, Message> {
    let Some(location) = app.model().location() else {
        return Space::new().into();
    };
    let theme = app.theme();
    let input = text_input("A folder or file, as a path or a file:// address", location)
        .id(LOCATION)
        .on_input(Message::LocationEdited)
        .on_submit(Message::LocationSubmitted)
        .padding([6.0, SPACING])
        .style(move |_, status| style::text_input_on_surface(theme, status));
    row![text("Location").width(LOCATION_LABEL_WIDTH), input]
        .spacing(SPACING)
        .align_y(Center)
        .padding(Padding::from([0.0, PADDING]).bottom(SPACING))
        .into()
}

/// The popup of the names that complete the location entry, or a Save dialog's name, when
/// there are any: under the location entry, or above the footer's name entry, as wide as the
/// entry. The highlighted name is the one Enter takes; a click takes any.
///
/// It lies over the sidebar and the list (see [`super::view`]), which it keeps its clicks
/// from.
pub fn completion(app: &App) -> Element<'_, Message> {
    let Some(completion) = app.model().completion() else {
        return Space::new().into();
    };
    let (x, align) = match completion.field {
        Field::Location => (LOCATION_X, Top),
        Field::Name => (footer::NAME_X, Bottom),
        Field::NewFolder => return Space::new().into(),
    };
    let theme = app.theme();
    let names = completion
        .candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let highlighted = completion.highlight == Some(index);
            let name = text(&candidate.display)
                .wrapping(text::Wrapping::None)
                .height(Fill)
                .align_y(Vertical::Center);
            button(name)
                .width(Fill)
                .height(ROW_HEIGHT)
                .padding([0.0, SPACING])
                .on_press(Message::CompletionPicked(index))
                .style(move |_, status| style::item_button(theme, status, highlighted))
                .into()
        });
    let popup = container(column(names))
        .padding(4)
        .width(Fill)
        .clip(true)
        .style(move |_| style::card(theme));
    container(opaque(popup))
        .padding(Padding {
            top: 2.0,
            right: PADDING,
            bottom: 2.0,
            left: x,
        })
        .width(Fill)
        .height(Fill)
        .align_y(align)
        .into()
}
