//! The file list: a header of sortable columns over the folder's rows (04 §8.2).
//!
//! A folder can hold 100k entries, and iced lays out every widget of a view on every change,
//! so the list is virtualised (04 D11): only the rows in view, and a few above and below, are
//! widgets, between two spaces as high as the rows left out. The rows are keyed by their
//! entry, so a row's widget state (its hover, its shaped text) follows its file as the list
//! scrolls rather than staying with the position. How many rows are built comes from the
//! window's height: the list's scrollable reports its own height only once its content is
//! taller than it (04 §2.1).
//!
//! A row answers the pointer as the model decides: a press is [`Message::RowPressed`], and the
//! model tells a double-click from two clicks itself, since a recycled row's own click state
//! would belong to the wrong file (04 D12).

use std::ops::Range;
use std::time::SystemTime;

use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::{
    button, center, column, container, image, keyed_column, mouse_area, row, scrollable, stack,
    svg, text, text_input, Space,
};
use iced::{Center, Color, Element, Fill, Length, Right};

use super::{input_id, separator, style, PADDING, SPACING};
use crate::app::{App, Message};
use crate::icons::{IconHandle, LIST_SIZE};
use crate::model::entry::EntryId;
use crate::model::sort::{SortColumn, SortOrder};
use crate::model::{format, Field, Model, ScanState, ROW_HEIGHT};
use crate::theme::Theme;
use style::RowLook;

/// The width of the size column, whose sizes are right-aligned.
const SIZE_WIDTH: f32 = 96.0;

/// The width of the modification time column.
const MODIFIED_WIDTH: f32 = 150.0;

/// How many rows are built above and below those in view, so a scroll by a few rows shows
/// rows at once, before the list is built again for the new position.
const OVERSCAN: usize = 4;

/// The list: its column header, the new folder's row while one is being named, and the rows.
pub fn view(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    let model = app.model();
    // The new folder's row has its place, empty, while there is none, so the rows below keep
    // their widgets (and the list its scroll position) when it comes and goes.
    let new_folder: Element<'_, Message> = match model.new_folder_name() {
        Some(name) => new_folder_row(app, name),
        None => Space::new().into(),
    };
    column![
        header(theme, model.sort()),
        separator(theme),
        new_folder,
        body(app)
    ]
    .height(Fill)
    .into()
}

/// The rows the list builds: those in a window-high view at the list's scroll position, and
/// [`OVERSCAN`] more on either side.
pub fn built_rows(model: &Model) -> Range<usize> {
    let total = model.rows().len();
    let first = (model.scroll_y().max(0.0) / ROW_HEIGHT).floor() as usize;
    let in_view = (model.window_size().height as f32 / ROW_HEIGHT).ceil() as usize;
    let start = first.saturating_sub(OVERSCAN).min(total);
    let end = (first + in_view + OVERSCAN).min(total);
    start..end.max(start)
}

/// The column header: a button per column, the sorted one marked with its direction. Each
/// label starts (the size's ends) where its column's text does in the rows.
fn header(theme: &Theme, sort: SortOrder) -> Element<'_, Message> {
    // A cell reaches half the rows' spacing past its column on either side, so the pointer
    // finds a cell anywhere on the header, and its text lies inside by as much.
    let margin = SPACING / 2.0;
    let cell = |label: &'static str, column: SortColumn, width: Length| {
        let label = match (sort.column == column, sort.descending) {
            (false, _) => label.to_owned(),
            (true, false) => format!("{label} ▲"),
            (true, true) => format!("{label} ▼"),
        };
        let align = if column == SortColumn::Size {
            Right
        } else {
            iced::Left
        };
        button(text(label).align_x(align).width(Fill))
            .width(width)
            .padding([2.0, margin])
            .on_press(Message::HeaderClicked(column))
            .style(move |_, status| style::text_button(theme, status))
    };
    let cells = row![
        cell("Name", SortColumn::Name, Fill),
        cell(
            "Size",
            SortColumn::Size,
            Length::Fixed(SIZE_WIDTH + 2.0 * margin)
        ),
        cell(
            "Modified",
            SortColumn::Modified,
            Length::Fixed(MODIFIED_WIDTH + 2.0 * margin)
        ),
    ]
    .align_y(Center);
    container(cells)
        .height(ROW_HEIGHT)
        .padding([0.0, PADDING - margin])
        .align_y(Center)
        .width(Fill)
        .style(move |_| style::surface(theme))
        .into()
}

/// The list's rows, or what it says instead: why the folder shows nothing, and whether it is
/// still being read.
fn body(app: &App) -> Element<'_, Message> {
    let theme = app.theme();
    let model = app.model();
    let rows = model.rows();
    let built = built_rows(model);
    let keyed = keyed_column(
        rows[built.clone()]
            .iter()
            .map(|&id| (id, row_view(app, id))),
    );
    let above = built.start as f32 * ROW_HEIGHT;
    let below = (rows.len() - built.end) as f32 * ROW_HEIGHT;
    let content = column![
        Space::new().height(above),
        keyed,
        Space::new().height(below),
    ]
    .width(Fill);
    // The scrollable stays in the tree whatever the list shows, so its scroll position is
    // the model's to set and never starts over behind its back.
    let rows_view = scrollable(content)
        .id(super::LIST)
        .direction(Direction::Vertical(
            Scrollbar::new().width(6).scroller_width(6).margin(2),
        ))
        .on_scroll(Message::ListScrolled)
        .width(Fill)
        .height(Fill)
        .style(move |_, status| style::scrollable(theme, status));

    // What the list says in its middle when it shows nothing, or under the rows while the
    // folder is still being read. Both have their places when empty: the scrollable keeps its
    // widget, and so its scroll position, whatever they show.
    // A folder that failed part way shows what it listed, and why the rest is missing.
    let loading = matches!(model.scan_state(), ScanState::Loading) && app.slow_scan();
    let note = model
        .list_message()
        .or_else(|| loading.then(|| "Loading…".to_owned()));
    let (middle, under) = if rows.is_empty() {
        (note, None)
    } else {
        (None, note)
    };
    let middle: Element<'_, Message> = match middle {
        Some(note) => center(text(note).color(theme.dim_text))
            .padding(PADDING)
            .into(),
        None => Space::new().into(),
    };
    let under: Element<'_, Message> = match under {
        Some(note) => container(text(note).color(theme.dim_text))
            .height(ROW_HEIGHT)
            .padding([0.0, PADDING])
            .align_y(Center)
            .into(),
        None => Space::new().into(),
    };
    column![stack![rows_view, middle].height(Fill), under].into()
}

/// One row: the entry's icon, name, size and modification time.
fn row_view(app: &App, id: EntryId) -> Element<'_, Message> {
    let theme = app.theme();
    let model = app.model();
    let entry = model.entry(id);
    let dimmed = model.is_dimmed(id);
    let colour = if dimmed { theme.dim_text } else { theme.text };
    let size = entry.shown_size().map(format::size).unwrap_or_default();
    let modified = entry
        .mtime
        .map(|time| modified_text(time, app.now()))
        .unwrap_or_default();
    let cells = row![
        icon(app.entry_icon(id), LIST_SIZE, colour),
        container(
            text(&*entry.display)
                .color(colour)
                .wrapping(text::Wrapping::None)
        )
        .width(Fill)
        .clip(true),
        text(size)
            .color(theme.dim_text)
            .wrapping(text::Wrapping::None)
            .width(SIZE_WIDTH)
            .align_x(Right),
        text(modified)
            .color(theme.dim_text)
            .wrapping(text::Wrapping::None)
            .width(MODIFIED_WIDTH),
    ]
    .spacing(SPACING)
    .align_y(Center);
    let look = RowLook {
        selected: model.is_selected(id),
        cursor: model.cursor() == Some(id),
        hovered: model.hovered() == Some(id),
    };
    let row = container(cells)
        .height(ROW_HEIGHT)
        .width(Fill)
        .padding([0.0, PADDING])
        .align_y(Center)
        .style(move |_| style::row(theme, look));
    mouse_area(row)
        .on_press(Message::RowPressed(id))
        .on_enter(Message::RowEntered(id))
        .on_exit(Message::RowLeft(id))
        .into()
}

/// The row of a folder being made: its name in an input, which Enter makes it by (04 §9.6).
fn new_folder_row<'a>(app: &'a App, name: &'a str) -> Element<'a, Message> {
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

/// When a file was modified, as the list shows it, in the local time zone.
fn modified_text(time: SystemTime, now: SystemTime) -> String {
    format::date(time, now, &chrono::Local)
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
