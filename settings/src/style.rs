//! The look shared by every page: settings in rounded groups of rows (a title and a one-line
//! description on the left, the control on the right), section headings and the "Advanced"
//! disclosure, after the desktop settings apps people know.
use crate::app::Message;
use iced::{
    border::Radius,
    widget::{button, column, container, row, rule, text, Column},
    Alignment, Border, Color, Element, Fill, Theme,
};

/// The width kept at the end of a row for its Reset button.
const RESET_SLOT: f32 = 52.0;
/// Padding inside a group, around each row.
const ROW_PADDING: [u16; 2] = [10, 16];

/// A muted variant of the theme's text colour, for descriptions and states.
pub fn muted(theme: &Theme) -> Color {
    let mut color = theme.palette().text;
    color.a = 0.62;
    color
}

/// A secondary line of text (a description, a state).
pub fn subtle<'a>(content: impl text::IntoFragment<'a>) -> iced::widget::Text<'a> {
    text(content).size(12).style(|theme: &Theme| text::Style {
        color: Some(muted(theme)),
    })
}

/// A heading above a group.
pub fn heading<'a>(title: impl text::IntoFragment<'a>) -> Element<'a, Message> {
    container(text(title).size(15).style(|theme: &Theme| text::Style {
        color: Some(muted(theme)),
    }))
    .padding([0, 4])
    .into()
}

/// Rows in one rounded box, separated by hairlines.
pub fn group<'a>(rows: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let count = rows.len();
    let mut body = Column::new();
    for (index, row) in rows.into_iter().enumerate() {
        body = body.push(container(row).padding(ROW_PADDING).width(Fill));
        if index + 1 < count {
            body = body.push(rule::horizontal(1).style(|theme: &Theme| rule::Style {
                color: theme.extended_palette().background.strong.color,
                radius: Radius::default(),
                fill_mode: rule::FillMode::Full,
                snap: true,
            }));
        }
    }
    container(body)
        .width(Fill)
        .style(|theme: &Theme| {
            let palette = theme.extended_palette();
            container::Style::default()
                .background(palette.background.weak.color)
                .border(Border {
                    color: palette.background.strong.color,
                    width: 1.0,
                    radius: 10.0.into(),
                })
        })
        .into()
}

/// A heading and its group, or nothing when there are no rows.
pub fn section<'a>(
    title: Option<&'a str>,
    rows: Vec<Element<'a, Message>>,
) -> Option<Element<'a, Message>> {
    if rows.is_empty() {
        return None;
    }
    let mut part = column![].spacing(8);
    if let Some(title) = title {
        part = part.push(heading(title));
    }
    Some(part.push(group(rows)).into())
}

/// One setting: `title` and `description` on the left, `control` on the right, `trailing` (a
/// reset button) after it.
pub fn setting<'a>(
    title: Element<'a, Message>,
    description: Option<Element<'a, Message>>,
    control: Element<'a, Message>,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let mut label = column![title].spacing(2).width(Fill);
    if let Some(description) = description {
        label = label.push(description);
    }
    // The reset slot keeps its width when empty, so the controls of a group line up.
    let slot = container(trailing.unwrap_or_else(|| iced::widget::space().into()))
        .width(RESET_SLOT)
        .align_x(Alignment::End);
    row![label, control, slot]
        .spacing(12)
        .align_y(Alignment::Center)
        .into()
}

/// A setting whose control needs the whole width (a colour, a list): title above it.
pub fn wide_setting<'a>(
    title: Element<'a, Message>,
    description: Option<Element<'a, Message>>,
    control: Element<'a, Message>,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let mut head = row![title].spacing(16).align_y(Alignment::Center);
    head = head.push(iced::widget::space().width(Fill));
    if let Some(trailing) = trailing {
        head = head.push(trailing);
    }
    let mut part = column![head].spacing(6);
    if let Some(description) = description {
        part = part.push(description);
    }
    part.push(control).into()
}

/// The "Advanced" disclosure of a page: a quiet full-width button that shows or hides the rest.
pub fn disclosure<'a>(label: String, open: bool, on_press: Message) -> Element<'a, Message> {
    button(
        row![
            text(if open { "▾" } else { "▸" }).size(14),
            text(label).size(14)
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .style(|theme: &Theme, status| {
        let mut style = button::text(theme, status);
        style.text_color = muted(theme);
        if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            style.text_color = theme.palette().text;
        }
        style
    })
    .padding([6, 4])
    .on_press(on_press)
    .into()
}

/// A small quiet button (Reset, More).
pub fn quiet<'a>(label: &'a str, on_press: Message) -> Element<'a, Message> {
    button(text(label).size(12))
        .style(|theme: &Theme, status| {
            let mut style = button::text(theme, status);
            style.text_color = theme.palette().primary;
            style
        })
        .padding([2, 6])
        .on_press(on_press)
        .into()
}

/// A config value shown by a readable name in a choice list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
}

impl Choice {
    /// `value` under its readable name ([`pretty`]).
    pub fn of(value: &str) -> Choice {
        Choice {
            value: value.to_owned(),
            label: pretty(value),
        }
    }
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// A config spelling as words: `"on-demand"` reads "On demand", `"auto"` "Automatic".
pub fn pretty(value: &str) -> String {
    match value {
        "auto" => return "Automatic".into(),
        "true" => return "On".into(),
        "false" => return "Off".into(),
        _ => {}
    }
    let words = value.replace(['-', '_'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
