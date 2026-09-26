//! The widgets' looks, from the colours of Skarn's `[decorations]` (04 §8.3).
//!
//! iced's own styles derive every colour from a six-colour palette. The dialog has Skarn's
//! surface, separator, dim text and hover colours besides, so each kind of widget gets its
//! style here, from the dialog's [`Theme`] and the widget's status. The view passes these
//! functions to the widgets' `style` methods.

use iced::widget::{self, button, container, overlay::menu};
use iced::{border, Background, Border, Color, Shadow, Vector};

use crate::theme::Theme;

/// The corner radius of buttons, inputs, pick lists, the banner and the prompt's card.
const RADIUS: f32 = 6.0;

/// How much a disabled button or a dimmed colour keeps of its colour.
const DISABLED_ALPHA: f32 = 0.45;

/// The window: the list and the footer lie on the background.
pub fn window(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.background.into()),
        text_color: Some(theme.text),
        ..container::Style::default()
    }
}

/// The header, the sidebar, the list's column header: what sits on Skarn's active titlebar
/// colour.
pub fn surface(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.surface.into()),
        ..container::Style::default()
    }
}

/// A one-pixel line between parts of the window.
pub fn separator(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.separator.into()),
        ..container::Style::default()
    }
}

/// How a row of the list is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowLook {
    pub selected: bool,
    /// The keyboard's cursor is on it.
    pub cursor: bool,
    pub hovered: bool,
}

/// A row of the list: the accent when selected, framed in it under the keyboard's cursor, and
/// lit a little under the pointer.
pub fn row(theme: &Theme, look: RowLook) -> container::Style {
    let background = if look.selected {
        Some(theme.accent.into())
    } else if look.hovered {
        Some(theme.hover.into())
    } else {
        None
    };
    let border = if look.cursor && !look.selected {
        Border {
            color: theme.accent,
            width: 1.0,
            radius: 3.0.into(),
        }
    } else {
        border::rounded(3)
    };
    container::Style {
        background,
        border,
        ..container::Style::default()
    }
}

/// The default button (Open, Save, Select, Keep both): the accent, as Skarn's focused
/// window's border.
pub fn primary_button(theme: &Theme, status: button::Status) -> button::Style {
    filled_button(theme, theme.accent, status)
}

/// Replace: the colour of Skarn's close button, as it destroys what was there.
pub fn danger_button(theme: &Theme, status: button::Status) -> button::Style {
    filled_button(theme, theme.danger, status)
}

/// Cancel and the other plain buttons: the surface colour, outlined.
pub fn secondary_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = filled_button(theme, theme.surface, status);
    style.border = Border {
        color: theme.separator,
        width: 1.0,
        radius: RADIUS.into(),
    };
    style
}

/// A button that is only its text until the pointer is on it: the column headers, the
/// banner's close button.
///
/// The header's buttons and the sidebar's places are [`item_button`]s, which look the same
/// until one is marked.
pub fn text_button(theme: &Theme, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => Some(theme.hover.into()),
        button::Status::Active | button::Status::Disabled => None,
    };
    button::Style {
        background,
        text_color: theme.text,
        border: border::rounded(RADIUS),
        ..button::Style::default()
    }
}

/// A flat button that can be marked: a toolbar button, a breadcrumb, a place of the sidebar, a
/// completion. The one `selected` (the folder on show, the completion Enter takes, the button
/// whose entry or row is open) has the accent, as a selected row of the list.
pub fn item_button(theme: &Theme, status: button::Status, selected: bool) -> button::Style {
    let lit = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let background = match (selected, lit) {
        (true, false) => Some(theme.accent.into()),
        (true, true) => Some(over(theme.hover, theme.accent).into()),
        (false, true) => Some(theme.hover.into()),
        (false, false) => None,
    };
    button::Style {
        background,
        text_color: theme.text,
        border: border::rounded(RADIUS),
        ..button::Style::default()
    }
}

fn filled_button(theme: &Theme, colour: Color, status: button::Status) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Active => (colour, theme.text),
        button::Status::Hovered => (over(theme.hover, colour), theme.text),
        // Pressed: the hover light twice.
        button::Status::Pressed => (over(theme.hover, over(theme.hover, colour)), theme.text),
        button::Status::Disabled => (
            colour.scale_alpha(DISABLED_ALPHA),
            theme.text.scale_alpha(DISABLED_ALPHA),
        ),
    };
    button::Style {
        background: Some(background.into()),
        text_color,
        border: border::rounded(RADIUS),
        ..button::Style::default()
    }
}

/// The name entry and the other text inputs: on the surface colour, their frame in the accent
/// while they have the keyboard.
pub fn text_input(theme: &Theme, status: widget::text_input::Status) -> widget::text_input::Style {
    let frame = match status {
        widget::text_input::Status::Focused { .. } => theme.accent,
        widget::text_input::Status::Hovered => over(theme.hover, theme.separator),
        widget::text_input::Status::Active | widget::text_input::Status::Disabled => {
            theme.separator
        }
    };
    widget::text_input::Style {
        background: theme.surface.into(),
        border: Border {
            color: frame,
            width: 1.0,
            radius: RADIUS.into(),
        },
        icon: theme.dim_text,
        placeholder: theme.dim_text,
        value: theme.text,
        selection: theme.accent,
    }
}

/// A text input that lies on the surface colour, as the location entry in the header does: on
/// the window's background instead, so it stands out from what it lies on.
pub fn text_input_on_surface(
    theme: &Theme,
    status: widget::text_input::Status,
) -> widget::text_input::Style {
    widget::text_input::Style {
        background: theme.background.into(),
        ..text_input(theme, status)
    }
}

/// The checkboxes: the choices of the request and "Show hidden".
pub fn checkbox(theme: &Theme, status: widget::checkbox::Status) -> widget::checkbox::Style {
    let (checked, hovered) = match status {
        widget::checkbox::Status::Active { is_checked }
        | widget::checkbox::Status::Disabled { is_checked } => (is_checked, false),
        widget::checkbox::Status::Hovered { is_checked } => (is_checked, true),
    };
    let fill = if checked { theme.accent } else { theme.surface };
    // An empty box is framed in the dim text colour: the separators' colour is meant to
    // recede, and a box must be seen to be ticked.
    let frame = if checked {
        theme.accent
    } else {
        theme.dim_text
    };
    widget::checkbox::Style {
        background: if hovered {
            over(theme.hover, fill)
        } else {
            fill
        }
        .into(),
        icon_color: theme.text,
        border: Border {
            color: frame,
            width: 1.0,
            radius: 3.0.into(),
        },
        text_color: Some(theme.text),
    }
}

/// The pick lists: the filter and the request's list choices.
pub fn pick_list(theme: &Theme, status: widget::pick_list::Status) -> widget::pick_list::Style {
    let frame = match status {
        widget::pick_list::Status::Opened { .. } => theme.accent,
        widget::pick_list::Status::Hovered => over(theme.hover, theme.separator),
        widget::pick_list::Status::Active => theme.separator,
    };
    widget::pick_list::Style {
        text_color: theme.text,
        placeholder_color: theme.dim_text,
        handle_color: theme.dim_text,
        background: theme.surface.into(),
        border: Border {
            color: frame,
            width: 1.0,
            radius: RADIUS.into(),
        },
    }
}

/// The menu a pick list opens.
pub fn menu(theme: &Theme) -> menu::Style {
    menu::Style {
        background: theme.surface.into(),
        border: Border {
            color: theme.separator,
            width: 1.0,
            radius: RADIUS.into(),
        },
        text_color: theme.text,
        selected_text_color: theme.text,
        selected_background: theme.accent.into(),
        shadow: card_shadow(),
    }
}

/// The list's scroll bar: a thin handle in the dim text colour on no rail, brighter while the
/// pointer is on it.
pub fn scrollable(theme: &Theme, status: widget::scrollable::Status) -> widget::scrollable::Style {
    let active = match status {
        widget::scrollable::Status::Active { .. } => false,
        widget::scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered,
            ..
        } => is_vertical_scrollbar_hovered,
        widget::scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged,
            ..
        } => is_vertical_scrollbar_dragged,
    };
    let handle = if active {
        theme.dim_text
    } else {
        theme.dim_text.scale_alpha(0.5)
    };
    let rail = widget::scrollable::Rail {
        background: None,
        border: Border::default(),
        scroller: widget::scrollable::Scroller {
            background: handle.into(),
            border: border::rounded(3),
        },
    };
    widget::scrollable::Style {
        container: container::Style::default(),
        vertical_rail: rail,
        horizontal_rail: rail,
        gap: None,
        // The middle-click scrolling's marker.
        auto_scroll: widget::scrollable::AutoScroll {
            background: theme.surface.scale_alpha(0.9).into(),
            border: border::rounded(u32::MAX).width(1).color(theme.separator),
            shadow: card_shadow(),
            icon: theme.text,
        },
    }
}

/// The error banner: Skarn's close button colour, as the danger it reports.
pub fn banner(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.danger.into()),
        text_color: Some(theme.text),
        border: border::rounded(RADIUS),
        ..container::Style::default()
    }
}

/// What lies between the dialog and a prompt over it: the dialog, darkened.
pub fn scrim(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::BLACK.scale_alpha(0.4))),
        ..container::Style::default()
    }
}

/// A prompt's card, and what else floats over the dialog: the completion popup, tooltips.
pub fn card(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.surface.into()),
        text_color: Some(theme.text),
        border: Border {
            color: theme.separator,
            width: 1.0,
            radius: RADIUS.into(),
        },
        shadow: card_shadow(),
        ..container::Style::default()
    }
}

fn card_shadow() -> Shadow {
    Shadow {
        color: Color::BLACK.scale_alpha(0.5),
        offset: Vector::new(0.0, 4.0),
        blur_radius: 16.0,
    }
}

/// `top` blended over `below`: the colour it shows as there, as Skarn's titlebar buttons
/// blend `button_hover` (in sRGB, not linear light).
fn over(top: Color, below: Color) -> Color {
    let a = top.a;
    let mix = |top: f32, below: f32| top * a + below * (1.0 - a);
    Color {
        r: mix(top.r, below.r),
        g: mix(top.g, below.g),
        b: mix(top.b, below.b),
        a: a + below.a * (1.0 - a),
    }
}
