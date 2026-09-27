//! The system tray (03 §6.5, UX §5, C18): one cell per StatusNotifierItem the helper watches, in
//! registration order, at the right of the bar before its divider.
//!
//! # Cells
//!
//! Each cell is 32 × the bar's height with a 20 px icon, drawn as every bar button (03 §1.5):
//! the helper chose the icon already (the attention icon while the item needs attention) and
//! decoded any picture (pixmaps, `IconThemePath` lookups); a theme name is looked up by Skarn. An
//! overlay icon sits 10 px square in the icon's bottom-right corner; an item without any icon
//! shows its title's first letter. Passive items are shown too (C18).
//!
//! While the helper is gone (the tray's replica is stale) the cells keep their last icons at half
//! opacity and take no input, until its next snapshot replaces them; their open menu closes. When
//! another program holds the StatusNotifierWatcher name, the tray is one inert cell saying so
//! (03 §10, C26).
//!
//! # Input
//!
//! | Input | What happens |
//! |---|---|
//! | left click | the menu of an item that is only a menu (`ItemIsMenu` with a menu), else `Activate` |
//! | middle click | `SecondaryActivate` |
//! | right click | the menu of an item that has one, else `ContextMenu` |
//! | wheel | `Scroll` by 120 a notch (up and left positive, as KDE's hosts send it) |
//! | rest 500 ms | the tooltip: its title over four lines of its body, else the item's title |
//!
//! Activations carry the pointer's position and a token Skarn mints for the click, which the
//! helper hands the program before calling it (ARC-9), so the window it raises may take the
//! focus. The menus are [`menu`]'s. The helper sends tooltips only while the panel watches them
//! (`WatchSet::TRAY_TOOLTIPS`, 01 §6.1): the tray watches them while the pointer is on a cell,
//! which is well before a tooltip is due.

pub mod menu;

use skarn_panel_proto::panel::{ActivateKind, Domain, IconRef, ItemId, Req, Service, TrayItem, TrayStatus, WatchSet};
use smithay::input::pointer::CursorIcon;

use super::{
    bar::{BarItem, Slot, SlotPlace, TRAY_WIDTH},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PopupId, World},
    core::{images, model::PanelModel, PanelEvent, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton},
    strings,
    theme::PanelText,
};
use crate::{
    decor::IconSource,
    ui::kit::{
        faded,
        measure::TextMeasure,
        rect, widget_id,
        widgets::{
            menu::MenuOutcome,
            row::{panel_button, panel_button_anim, ButtonContent, Label, PanelButton},
            Ctx,
        },
        Align, HitOpts, ImageStyle, Rect, WidgetId,
    },
};

/// An item's icon, and its overlay's.
pub const ICON: i32 = 20;
pub const OVERLAY: i32 = 10;
/// How a stale item is drawn (03 §6.5: "50 % and inert").
pub const STALE_OPACITY: f32 = 0.5;

/// The parts of a cell drawn besides [`panel_button`]'s own.
const PART_OVERLAY: u8 = 10;
const PART_STALE: u8 = 11;
const PART_DIM: u8 = 12;

/// The one cell shown while another program is the tray's watcher.
pub const ELSEWHERE: WidgetId = widget_id("bar/tray/elsewhere");
/// Its glyph: the Nerd Font's `nf-md-alert_circle_outline`.
const ELSEWHERE_GLYPH: &str = "\u{f05d6}";

/// The widget of `item`'s cell.
pub fn widget(item: ItemId) -> WidgetId {
    widget_id(&format!("bar/tray/{}", item.0))
}

/// Whether the tray takes `event` from the core's queue: the answers to its menus' requests and
/// their changes.
pub fn takes(event: &PanelEvent) -> bool {
    matches!(
        event,
        PanelEvent::Reply {
            target: ReplyTarget::Menu { .. },
            ..
        } | PanelEvent::MenuChanged { .. }
            | PanelEvent::MenuGone { .. }
    )
}

/// What the tray draws of an item, copied from the helper's replica.
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub id: ItemId,
    pub generation: u32,
    pub title: String,
    pub status: TrayStatus,
    pub icon: IconRef,
    pub overlay: IconRef,
    /// Its tooltip's title and body, while the panel watches them.
    pub tooltip: Option<(String, String)>,
    pub item_is_menu: bool,
    pub has_menu: bool,
}

impl From<&TrayItem> for Cell {
    fn from(item: &TrayItem) -> Cell {
        Cell {
            id: item.id,
            generation: item.generation,
            title: item.title.clone(),
            status: item.status,
            icon: item.icon.clone(),
            overlay: item.overlay.clone(),
            tooltip: item
                .tooltip
                .as_ref()
                .map(|tooltip| (tooltip.title.clone(), tooltip.body.clone())),
            item_is_menu: item.item_is_menu,
            has_menu: item.has_menu,
        }
    }
}

impl Cell {
    fn widget(&self) -> WidgetId {
        widget(self.id)
    }

    /// Its tooltip's text (see the module documentation).
    pub fn tooltip_text(&self) -> String {
        let tooltip = self
            .tooltip
            .as_ref()
            .map(|(title, body)| (title.as_str(), body.as_str()));
        strings::tray_tooltip(&self.title, tooltip)
    }
}

/// What a click with `button` on `cell` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Menu,
    Activate(ActivateKind),
}

/// What a click with `button` on `cell` does (see the module documentation).
pub fn click(cell: &Cell, button: MouseButton) -> Click {
    match button {
        MouseButton::Left if cell.item_is_menu && cell.has_menu => Click::Menu,
        MouseButton::Left => Click::Activate(ActivateKind::Primary),
        MouseButton::Middle => Click::Activate(ActivateKind::Secondary),
        MouseButton::Right if cell.has_menu => Click::Menu,
        MouseButton::Right => Click::Activate(ActivateKind::ContextMenu),
    }
}

/// The SNI `Scroll` of a wheel event: the delta, 120 a notch (up and left positive), and whether
/// it is horizontal; `None` for no movement.
pub fn scroll(dx: f64, dy: f64, v120: Option<i32>) -> Option<(i32, bool)> {
    let horizontal = dy == 0.0 && dx != 0.0;
    // Wayland's axes grow down and right; a continuous source moves ~15 px a notch.
    let delta = match v120 {
        Some(v120) => -v120,
        None => -((if horizontal { dx } else { dy }) * 8.0).round() as i32,
    };
    (delta != 0).then_some((delta, horizontal))
}

/// The tray (see the module documentation).
#[derive(Debug, Default)]
pub struct Tray {
    cells: Vec<Cell>,
    /// The helper is gone: the cells are drawn dimmed and take no input.
    stale: bool,
    /// The cell the pointer is on (its tooltip is watched).
    hovered: Option<ItemId>,
    menus: menu::TrayMenus,
}

impl Tray {
    fn cell(&self, widget: WidgetId) -> Option<&Cell> {
        self.cells.iter().find(|cell| cell.widget() == widget)
    }

    /// Whether the tray is the one inert cell of another program's watcher.
    fn elsewhere(&self, world: &World) -> bool {
        self.cells.is_empty() && world.handled_elsewhere(Service::TrayWatcher).is_some()
    }

    /// Draws `cell` in `r`.
    fn draw_cell(&self, cx: &Cx<'_>, cell: &Cell, r: Rect, paint: &mut BarPaint<'_>) {
        let id = cell.widget();
        let ctx = Ctx {
            theme: paint.kit,
            state: paint.state,
        };
        let source = match &cell.icon {
            IconRef::Name(name) => Some(IconSource {
                name: Some(name.clone()),
                ..IconSource::default()
            }),
            _ => None,
        };
        let letter: String = cell.title.trim().chars().take(1).flat_map(char::to_uppercase).collect();
        let content = match (&cell.icon, &source) {
            (IconRef::Image(image), _) => ButtonContent::Image {
                image: images::key(*image),
                size: ICON,
            },
            (_, Some(source)) => ButtonContent::Icon { source, size: ICON },
            _ => ButtonContent::Text(Label::new(&letter, cx.theme.font(PanelText::Strong))),
        };
        let icon = rect(
            r.loc.x + (r.size.w - ICON) / 2,
            r.loc.y + r.size.h / 2 - ICON / 2,
            ICON,
            ICON,
        );
        if self.stale {
            // Dimmed and inert: no hit, no highlight (03 §6.5's 50 %, not a disabled button's 40 %).
            let opacity = (255.0 * STALE_OPACITY).round() as u8;
            match &content {
                ButtonContent::Image { image, .. } => paint.frame.image(
                    (id, PART_STALE),
                    icon,
                    *image,
                    ImageStyle {
                        opacity,
                        fit: crate::ui::kit::Fit::Contain,
                        ..ImageStyle::default()
                    },
                ),
                ButtonContent::Icon { source, .. } => {
                    // A theme icon has no opacity of its own: the bar's colour at half over it.
                    paint.frame.icon((id, PART_STALE), icon, source);
                    paint
                        .frame
                        .fill((id, PART_DIM), icon, cx.theme.bar.with_alpha(opacity), [0.0; 4]);
                }
                _ => paint.frame.text(
                    (id, PART_STALE),
                    icon,
                    &letter,
                    cx.theme.font(PanelText::Strong),
                    faded(paint.kit.text, STALE_OPACITY),
                    Align::Centre,
                ),
            }
        } else {
            let mut button = PanelButton {
                opts: HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                },
                ..PanelButton::default()
            };
            button.level = Some(panel_button_anim(paint.anim, &ctx, id, &button, paint.now));
            panel_button(paint.frame, &ctx, id, r, &content, &button);
        }
        let overlay = rect(
            icon.loc.x + ICON - OVERLAY,
            icon.loc.y + ICON - OVERLAY,
            OVERLAY,
            OVERLAY,
        );
        match &cell.overlay {
            IconRef::None => {}
            IconRef::Name(name) => {
                let source = IconSource {
                    name: Some(name.clone()),
                    ..IconSource::default()
                };
                paint.frame.icon((id, PART_OVERLAY), overlay, &source);
            }
            IconRef::Image(image) => paint.frame.image(
                (id, PART_OVERLAY),
                overlay,
                images::key(*image),
                ImageStyle {
                    opacity: if self.stale {
                        (255.0 * STALE_OPACITY).round() as u8
                    } else {
                        255
                    },
                    fit: crate::ui::kit::Fit::Contain,
                    ..ImageStyle::default()
                },
            ),
        }
    }
}

impl Component for Tray {
    fn slot(&self) -> Slot {
        Slot::Tray
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        if !cx.config.tray.enable {
            return None;
        }
        let count = if self.elsewhere(cx.world) { 1 } else { self.cells.len() };
        // No items: neither the tray nor its divider take room (UX §5).
        (count > 0).then_some(BarItem::Cells {
            count,
            width: TRAY_WIDTH,
            gap: 0,
        })
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        if self.elsewhere(cx.world) {
            let Some(r) = place.cells.first() else {
                return;
            };
            let glyph = cx.theme.font(PanelText::Glyph);
            let line = paint
                .kit
                .line(crate::ui::kit::TextStyle::Body)
                .max(glyph.size.ceil() as i32);
            let at = rect(r.loc.x, r.loc.y + (r.size.h - line) / 2, r.size.w, line);
            paint.frame.text(
                (ELSEWHERE, 0),
                at,
                ELSEWHERE_GLYPH,
                glyph,
                cx.theme.subtext,
                Align::Centre,
            );
            // Inert, but its tooltip says why.
            paint.frame.hit_with(
                ELSEWHERE,
                *r,
                CursorIcon::Default,
                HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                },
            );
            return;
        }
        for (cell, r) in self.cells.iter().zip(&place.cells) {
            self.draw_cell(cx, cell, *r, paint);
        }
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        if self.elsewhere(cx.world) {
            let state = AnchorState {
                disabled: true,
                ..AnchorState::default()
            };
            return vec![AnchorSpec::widget("tray:elsewhere", ELSEWHERE)
                .label(strings::HANDLED_ELSEWHERE)
                .state(state)];
        }
        self.cells
            .iter()
            .map(|cell| {
                let state = AnchorState {
                    open: self.menus.is_open_for(cell.id),
                    stale: self.stale,
                    disabled: self.stale,
                    ..AnchorState::default()
                };
                AnchorSpec::widget(format!("tray:{}", cell.id.0), cell.widget())
                    .label(cell.title.clone())
                    .state(state)
            })
            .collect()
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == ELSEWHERE || self.cell(widget).is_some()
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        if self.stale {
            return Vec::new();
        }
        let Some(cell) = self.cell(widget).cloned() else {
            return Vec::new();
        };
        match how {
            PanelActivation::HoverEnter => {
                self.hovered = Some(cell.id);
                Vec::new()
            }
            PanelActivation::HoverLeave => {
                self.hovered.take_if(|hovered| *hovered == cell.id);
                Vec::new()
            }
            PanelActivation::Click { button, .. } => match click(&cell, button) {
                Click::Menu => self.menus.toggle(cell.id, cell.generation, cx.output),
                Click::Activate(kind) => {
                    // Whatever the program shows now, its menu is not it.
                    let mut intents = self.menus.close();
                    intents.push(Intent::TrayActivate {
                        item: cell.id,
                        generation: cell.generation,
                        kind,
                    });
                    intents
                }
            },
            PanelActivation::Wheel { dx, dy, v120 } => match scroll(dx, dy, v120) {
                Some((delta, horizontal)) => vec![Intent::Helper {
                    body: Req::TrayScroll {
                        item: cell.id,
                        generation: cell.generation,
                        delta,
                        horizontal,
                    },
                    target: ReplyTarget::None,
                }],
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, widget: WidgetId) -> Option<String> {
        if widget == ELSEWHERE {
            return cx.world.handled_elsewhere(Service::TrayWatcher).map(str::to_owned);
        }
        // Not while its menu is open.
        let cell = self.cell(widget).filter(|cell| !self.menus.is_open_for(cell.id))?;
        Some(cell.tooltip_text())
    }

    fn model_changed(&mut self, model: &PanelModel, _world: &World) -> bool {
        let stale = model.domain(Domain::Tray).stale;
        let cells: Vec<Cell> = model.tray_items().map(Cell::from).collect();
        self.menus.items_changed(&cells);
        if self
            .hovered
            .is_some_and(|hovered| !cells.iter().any(|cell| cell.id == hovered))
            || stale
        {
            self.hovered = None;
        }
        let changed = cells != self.cells || stale != self.stale;
        self.cells = cells;
        self.stale = stale;
        changed
    }

    fn helper_events(&mut self, events: &[PanelEvent], _world: &World) -> Vec<Intent> {
        self.menus.events(events)
    }

    fn menu_outcome(&mut self, owner: &PopupId, outcome: MenuOutcome, _cx: &Cx<'_>) -> Vec<Intent> {
        self.menus.outcome(owner, outcome)
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        match id {
            PopupId::TrayMenu { item, .. } => self.cells.iter().find(|cell| cell.id == *item).map(Cell::widget),
            _ => None,
        }
    }

    fn watch(&self) -> WatchSet {
        if self.hovered.is_some() {
            WatchSet::TRAY_TOOLTIPS
        } else {
            WatchSet::empty()
        }
    }
}

#[cfg(test)]
mod tests;
