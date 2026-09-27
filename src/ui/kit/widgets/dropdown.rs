//! The dropdown (02 §12.5, Q9): a button showing the current choice and a chevron, whose
//! activation opens the choices as a menu of radio rows ([`super::menu`]) below it (above it
//! where there is no room), as KDE's combo boxes pop up a list. The port's lists expanded in
//! place; a menu keeps the popup's layout still (§0.3, the mixer's devices).
//!
//! The owner draws the button with [`dropdown`], and on its activation opens a
//! [`MenuStack`](super::menu::MenuStack) of [`dropdown_menu`] at [`dropdown_place`], as a child
//! of the popup the button is in; the choice comes back as [`dropdown_choice`] of the outcome.

// The panel's components use it (CMP.10).
#![cfg_attr(not(test), allow(dead_code))]

use smithay::input::pointer::CursorIcon;

use super::{
    menu::{MenuItem, MenuKind, MenuModel, MenuOutcome},
    Ctx,
};
use crate::{
    panel::host::{CrossAlign, Edge, Place},
    ui::kit::{faded, rect, Align, Frame, Paint, Rect, Shape, TextStyle, WidgetId},
};

/// A dropdown's height.
pub const DROPDOWN_HEIGHT: i32 = 32;
/// Between the button and its menu.
const MENU_GAP: i32 = 4;
/// The label's distance from the button's left edge, and the chevron's from its right one.
const SIDE: i32 = 10;
/// The chevron's box.
const CHEVRON: (i32, i32) = (10, 6);
/// A disabled dropdown's opacity.
const DISABLED: f32 = 0.4;

/// The button's parts.
const PART_FOCUS: u8 = 0;
const PART_BODY: u8 = 1;
const PART_HOVER: u8 = 2;
const PART_LABEL: u8 = 3;
const PART_CHEVRON: u8 = 4;

/// The dropdown `id` at `r` showing `current`; `open` while its menu is (drawn as pressed).
pub fn dropdown(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, current: &str, open: bool, enabled: bool) {
    let theme = ctx.theme;
    let opacity = if enabled { 1.0 } else { DISABLED };
    let radius = [theme.control_radius as f32; 4];
    let off = crate::decor::Rgba::rgba(0, 0, 0, 0);
    let ring = enabled && ctx.focus_ring(id);
    frame.fill(
        (id, PART_FOCUS),
        super::grow(r, 2),
        if ring { theme.accent } else { off },
        [theme.control_radius as f32 + 2.0; 4],
    );
    frame.fill((id, PART_BODY), r, faded(theme.tile, opacity), radius);
    let hover = if !enabled {
        off
    } else if open {
        theme.active
    } else if ctx.hovered(id) {
        theme.hover_overlay(ctx.pressed(id))
    } else {
        off
    };
    frame.fill((id, PART_HOVER), r, hover, radius);
    let line = theme.line(TextStyle::Body);
    let middle = r.loc.y + r.size.h / 2;
    let label_w = (r.size.w - 2 * SIDE - CHEVRON.0 - 8).max(0);
    frame.text(
        (id, PART_LABEL),
        rect(r.loc.x + SIDE, middle - line / 2, label_w, line),
        current,
        theme.font(TextStyle::Body),
        faded(theme.text, opacity),
        Align::Start,
    );
    let chevron = rect(
        r.loc.x + r.size.w - SIDE - CHEVRON.0,
        middle - CHEVRON.1 / 2,
        CHEVRON.0,
        CHEVRON.1,
    );
    let (w, h) = (CHEVRON.0 as f32, CHEVRON.1 as f32);
    let colour = faded(theme.text_dim, opacity);
    for (part, a, b) in [
        (0, (1.0, 1.0), (w / 2.0, h - 1.0)),
        (1, (w / 2.0, h - 1.0), (w - 1.0, 1.0)),
    ] {
        let stroke = Shape::Line {
            a,
            b,
            width: 1.5,
            paint: Paint::Solid(colour),
        };
        frame.shape((id, PART_CHEVRON + part), chevron, stroke);
    }
    if enabled {
        frame.hit(id, r, CursorIcon::Pointer);
        frame.stop(id, r);
    }
}

/// The menu of `choices`, `current` the chosen one: a radio row each, their ids the choices'
/// indexes, at least as wide as the button (`width`).
pub fn dropdown_menu<S: AsRef<str>>(choices: &[S], current: Option<usize>, width: i32) -> MenuModel {
    let items = choices
        .iter()
        .enumerate()
        .map(|(index, choice)| MenuItem {
            kind: MenuKind::Radio(current == Some(index)),
            ..MenuItem::new(index as u32, choice.as_ref())
        })
        .collect();
    MenuModel::new(items, width)
}

/// Where the menu of the dropdown at `anchor` (output-local) opens: below it, its left edge on
/// the button's, above it where there is no room below.
pub fn dropdown_place(anchor: Rect) -> Place {
    Place::Anchored {
        anchor,
        edge: Edge::Below,
        gap: MENU_GAP,
        align: CrossAlign::Start,
    }
}

/// The index chosen, when `outcome` is a choice of a [`dropdown_menu`].
pub fn dropdown_choice(outcome: &MenuOutcome) -> Option<usize> {
    match outcome {
        MenuOutcome::Activated(path) if path.len() == 1 => Some(path[0] as usize),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        panel::{host::place, theme::PanelTheme},
        ui::kit::{Prim, Theme, WidgetState},
    };

    #[test]
    fn a_dropdown_is_the_same_parts_in_every_state() {
        let theme = Theme::panel(&PanelTheme::default(), 1);
        let id = crate::ui::kit::widget_id("dropdown");
        let r = rect(10, 10, 200, DROPDOWN_HEIGHT);
        let draw = |state: &WidgetState, open: bool| {
            let mut frame = Frame::new((240, 60).into());
            dropdown(&mut frame, &Ctx { theme: &theme, state }, id, r, "Speakers", open, true);
            frame
        };
        let idle = draw(&WidgetState::default(), false);
        let hovered = draw(
            &WidgetState {
                hover: Some(id),
                ..WidgetState::default()
            },
            false,
        );
        let open = draw(&WidgetState::default(), true);
        let keys = |frame: &Frame| frame.prims.iter().map(Prim::key).collect::<Vec<_>>();
        assert_eq!(keys(&idle), keys(&hovered));
        assert_eq!(keys(&idle), keys(&open));
        assert_ne!(idle.prims, hovered.prims);
        assert_eq!(idle.hits.len(), 1);
        assert_eq!(idle.stops.len(), 1);
        // Disabled: neither clickable nor focusable.
        let mut frame = Frame::new((240, 60).into());
        let state = WidgetState::default();
        dropdown(
            &mut frame,
            &Ctx {
                theme: &theme,
                state: &state,
            },
            id,
            r,
            "Speakers",
            false,
            false,
        );
        assert!(frame.hits.is_empty() && frame.stops.is_empty());
    }

    #[test]
    fn the_choices_are_radio_rows_under_the_button() {
        let model = dropdown_menu(&["Speakers", "Headphones", "HDMI"], Some(1), 200);
        assert_eq!(model.min_width, 200);
        let kinds: Vec<_> = model.items.iter().map(|item| (item.id, item.kind.clone())).collect();
        assert_eq!(
            kinds,
            [
                (0, MenuKind::Radio(false)),
                (1, MenuKind::Radio(true)),
                (2, MenuKind::Radio(false))
            ]
        );
        assert_eq!(dropdown_choice(&MenuOutcome::Activated(vec![2])), Some(2));
        assert_eq!(dropdown_choice(&MenuOutcome::Closed), None);
        // Below the button, its left edge on the button's; above it at the output's bottom.
        let bounds = rect(0, 0, 1280, 720);
        let button = rect(100, 100, 200, DROPDOWN_HEIGHT);
        let below = place::place(&dropdown_place(button), (200, 98).into(), bounds, None);
        assert_eq!(below, rect(100, 136, 200, 98));
        let low = rect(100, 650, 200, DROPDOWN_HEIGHT);
        let above = place::place(&dropdown_place(low), (200, 98).into(), bounds, None);
        assert_eq!(above, rect(100, 548, 200, 98));
    }
}
