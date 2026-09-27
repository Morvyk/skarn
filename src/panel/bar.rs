//! The bar (03 §6.1, U1–U3): one full-width strip along the bottom of each output, with its
//! items in the user's order.
//!
//! ```text
//! |4|[launcher 46]|8|[pills …]|8|[divider 1×20]|8|[task 40]|2|[task 40]…   …[tray 32]…|4|[div]|4|[notif]|4|[mixer]|4|[cc]|4|[clock]|4|
//! ```
//!
//! The left group runs from x = 4, 8 apart: the launcher, the workspace pills, a divider, then the
//! opened apps 2 apart. The right group ends at W − 4, 4 apart: the tray and its divider (both take
//! no room without tray items), the notifications, the mixer, the control centre and the clock
//! at the far right. The opened apps get the room between the left divider and the right group
//! less 16; when their cells do not fit, the last slot that does becomes a `…` cell whose popup
//! holds the rest. Empty space is inert.
//!
//! [`layout`] is a pure function of the items' widths, so its order, its overflow and its
//! independence from values are tested without fonts. Each item's width comes from its component
//! ([`Component::bar_item`]), measured from a template (the widest value it can show), never from
//! the value shown, so the bar does not jitter as a clock ticks or a volume moves.
//!
//! The host draws the strip under the items (the bar colour and its 1 px top line); the bar
//! draws the dividers and each component its item. The launcher button is the framework's own;
//! the workspace pills and the clock here are stand-ins until their components (CMP.4 in
//! `workspaces.rs`, CMP.3 in `clock.rs`) replace them.

// The later components fill the slots and cells this lays out (CMP.3–CMP.11).
#![cfg_attr(not(test), allow(dead_code))]

use chrono::NaiveDate;
use skarn_ipc::action::{Action, OutputRef, WorkspaceRef};
use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Size},
};

use super::{
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PopupId, World},
    host::{AnchorSpec, AnchorState, MouseButton, WallWants},
    strings,
    theme::PanelText,
};
use crate::ui::kit::{
    measure::TextMeasure,
    rect,
    time::{Resolution, WallTime},
    widget_id,
    widgets::{
        row::{panel_button, panel_button_anim, ButtonContent, Label, PanelButton},
        Ctx,
    },
    Align, HitOpts, Rect, WidgetId,
};

/// The room at the bar's ends.
pub const EDGE: i32 = 4;
/// Between the items of the left group.
pub const LEFT_GAP: i32 = 8;
/// Between the items of the right group.
pub const RIGHT_GAP: i32 = 4;
/// Between the opened apps' cells.
pub const TASK_GAP: i32 = 2;
/// Kept free between the opened apps and the right group.
pub const TASKS_MARGIN: i32 = 16;
/// A divider: 1 × 20, centred.
pub const DIVIDER: (i32, i32) = (1, 20);
/// The widths of the fixed items (03 §6.1).
pub const LAUNCHER_WIDTH: i32 = 46;
pub const TASK_WIDTH: i32 = 40;
pub const TRAY_WIDTH: i32 = 32;
pub const CONTROL_CENTRE_WIDTH: i32 = 46;
/// A text button's room either side of its text.
pub const TEXT_PADDING: i32 = 12;

/// The places of the bar's items, in their order from left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    Launcher,
    Pills,
    Tasks,
    Tray,
    Notifications,
    Mixer,
    ControlCentre,
    Clock,
}

impl Slot {
    /// Whether it is in the right group.
    pub fn right(self) -> bool {
        self >= Slot::Tray
    }
}

/// How much room an item asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarItem {
    /// This wide, the bar's height.
    Fixed(i32),
    /// `count` cells `width` wide, `gap` apart (the opened apps, the tray); only the opened apps
    /// overflow.
    Cells { count: usize, width: i32, gap: i32 },
}

impl BarItem {
    fn width(self) -> i32 {
        match self {
            BarItem::Fixed(width) => width.max(0),
            BarItem::Cells { count, width, gap } => cells_width(count, width, gap),
        }
    }
}

fn cells_width(count: usize, width: i32, gap: i32) -> i32 {
    let count = count as i32;
    if count == 0 {
        0
    } else {
        count * width + (count - 1) * gap
    }
}

/// Where an item landed (bar-local).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotPlace {
    /// The whole item, the bar's height.
    pub rect: Rect,
    /// Its cells, for [`BarItem::Cells`]: the ones that fit.
    pub cells: Vec<Rect>,
    /// The `…` cell holding the cells that did not fit (the opened apps only).
    pub overflow: Option<Rect>,
}

/// The bar laid out: where each item that asked for room is, and the dividers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarLayout {
    pub places: Vec<(Slot, SlotPlace)>,
    /// The left divider, before the opened apps.
    pub left_divider: Option<Rect>,
    /// The right divider, after the tray (only with tray items).
    pub right_divider: Option<Rect>,
}

impl BarLayout {
    /// Where `slot`'s item is, if it has one.
    pub fn place(&self, slot: Slot) -> Option<&SlotPlace> {
        self.places.iter().find(|(at, _)| *at == slot).map(|(_, place)| place)
    }
}

/// A divider at `x`, centred in a bar `height` tall.
fn divider(x: i32, height: i32) -> Rect {
    rect(x, (height - DIVIDER.1) / 2, DIVIDER.0, DIVIDER.1)
}

/// Lays the items out in a bar of `size` (see the module documentation). Items with no room
/// ([`BarItem::width`] 0, a tray without items) take none, nor do their gaps.
pub fn layout(items: &[(Slot, BarItem)], size: Size<i32, Logical>) -> BarLayout {
    let (w, h) = (size.w, size.h);
    let mut sorted: Vec<(Slot, BarItem)> = items.to_vec();
    sorted.sort_by_key(|(slot, _)| *slot);
    let mut out = BarLayout::default();

    // The left group: the launcher and the pills, then the divider.
    let mut x = EDGE;
    for (slot, item) in sorted
        .iter()
        .filter(|(slot, _)| matches!(slot, Slot::Launcher | Slot::Pills))
    {
        let width = item.width();
        if width == 0 {
            continue;
        }
        out.places.push((
            *slot,
            SlotPlace {
                rect: rect(x, 0, width, h),
                ..SlotPlace::default()
            },
        ));
        x += width + LEFT_GAP;
    }
    out.left_divider = Some(divider(x, h));
    let tasks_start = x + DIVIDER.0 + LEFT_GAP;

    // The right group, from the right edge back.
    let mut right = w - EDGE;
    let mut right_places = Vec::new();
    for (slot, item) in sorted.iter().rev().filter(|(slot, _)| slot.right()) {
        let width = item.width();
        if width == 0 {
            continue;
        }
        if *slot == Slot::Tray {
            // The tray's divider sits between it and the Skarn buttons.
            let at = right - DIVIDER.0;
            out.right_divider = Some(divider(at, h));
            right = at - RIGHT_GAP;
        }
        let at = rect(right - width, 0, width, h);
        let cells = match item {
            BarItem::Cells { count, width, gap } => (0..*count)
                .map(|n| rect(at.loc.x + n as i32 * (width + gap), 0, *width, h))
                .collect(),
            BarItem::Fixed(_) => Vec::new(),
        };
        right_places.push((
            *slot,
            SlotPlace {
                rect: at,
                cells,
                overflow: None,
            },
        ));
        right = at.loc.x - RIGHT_GAP;
    }

    // The opened apps, in what is left.
    if let Some((_, BarItem::Cells { count, width, gap })) = sorted.iter().find(|(slot, _)| *slot == Slot::Tasks) {
        let room = (right + RIGHT_GAP - TASKS_MARGIN - tasks_start).max(0);
        let (width, gap) = ((*width).max(1), (*gap).max(0));
        let fits = cells_width(*count, width, gap) <= room;
        let slots = ((room + gap) / (width + gap)).max(0) as usize;
        let (shown, overflow) = if fits {
            (*count, false)
        } else {
            (slots.saturating_sub(1), slots > 0)
        };
        let cell = |n: usize| rect(tasks_start + n as i32 * (width + gap), 0, width, h);
        let cells: Vec<Rect> = (0..shown).map(cell).collect();
        let overflow = overflow.then(|| cell(shown));
        let end = overflow
            .or(cells.last().copied())
            .map_or(tasks_start, |last| last.loc.x + last.size.w);
        out.places.push((
            Slot::Tasks,
            SlotPlace {
                rect: rect(tasks_start, 0, end - tasks_start, h),
                cells,
                overflow,
            },
        ));
    }
    right_places.reverse();
    out.places.extend(right_places);
    out
}

/// The width of a button showing text from a template, `TEXT_PADDING` either side: the widest
/// the text gets, measured once, so the value never moves the bar (03 §6.1).
pub fn text_button_width(measure: &mut TextMeasure<'_>, template: &str, font: crate::ui::kit::Font) -> i32 {
    TEXT_PADDING + measure.width(template, font) + TEXT_PADDING
}

/// The template of a text: every digit as `0`, which is as wide as any digit in the panel's
/// monospaced font and at least as wide as the proportional fallbacks' tabular digits.
pub fn digits_template(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect()
}

// ---- the bar's frame ----------------------------------------------------------------------

/// Draws the bar of output `cx.output` at `size`: the dividers, then each component's item where
/// [`layout`] put it.
pub(crate) fn draw(
    components: &[Box<dyn Component>],
    cx: &Cx<'_>,
    size: Size<i32, Logical>,
    measure: &mut TextMeasure<'_>,
    paint: &mut BarPaint<'_>,
) -> BarLayout {
    let mut items = Vec::new();
    let mut owners = Vec::new();
    for (index, component) in components.iter().enumerate() {
        if let Some(item) = component.bar_item(cx, measure) {
            items.push((component.slot(), item));
            owners.push((component.slot(), index));
        }
    }
    let laid = layout(&items, size);
    let colour = paint.kit.divider;
    for (part, divider) in [(0, laid.left_divider), (1, laid.right_divider)] {
        if let Some(divider) = divider {
            paint.frame.fill((DIVIDERS, part), divider, colour, [0.0; 4]);
        }
    }
    for (slot, index) in owners {
        if let Some(place) = laid.place(slot) {
            components[index].draw_bar(cx, place, paint);
        }
    }
    laid
}

/// The dividers' primitives.
const DIVIDERS: WidgetId = widget_id("bar/dividers");

/// A bar button of `id` in `r` showing `content`, its highlight tweened (L26).
fn button(paint: &mut BarPaint<'_>, id: WidgetId, r: Rect, content: &ButtonContent<'_>, open: bool, tooltip: bool) {
    let mut button = PanelButton {
        open,
        opts: HitOpts {
            tooltip,
            ..HitOpts::default()
        },
        ..PanelButton::default()
    };
    let ctx = Ctx {
        theme: paint.kit,
        state: paint.state,
    };
    button.level = Some(panel_button_anim(paint.anim, &ctx, id, &button, paint.now));
    panel_button(paint.frame, &ctx, id, r, content, &button);
}

// ---- the launcher button ------------------------------------------------------------------

/// The launcher button's widget.
pub const LAUNCHER: WidgetId = widget_id("bar/launcher");
/// Its glyph: the Nerd Font's Arch logo (`nf-md-arch`), as the port's; the icon theme's
/// `start-here` is a later refinement (UX §2.1).
const LAUNCHER_GLYPH: &str = "\u{f08c7}";

/// The launcher's button (UX §2.1): leftmost, 46 wide; a click toggles the launcher above it. It
/// has no tooltip.
#[derive(Debug, Default)]
pub struct LauncherButton;

impl Component for LauncherButton {
    fn slot(&self) -> Slot {
        Slot::Launcher
    }

    fn bar_item(&self, _cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        Some(BarItem::Fixed(LAUNCHER_WIDTH))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let glyph = Label::new(LAUNCHER_GLYPH, cx.theme.font(PanelText::Glyph));
        let open = cx.open == Some(LAUNCHER);
        button(paint, LAUNCHER, place.rect, &ButtonContent::Glyph(glyph), open, false);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        vec![AnchorSpec::widget("launcher", LAUNCHER).state(AnchorState {
            open: cx.open == Some(LAUNCHER),
            ..AnchorState::default()
        })]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == LAUNCHER
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Launcher,
                output: cx.output.to_owned(),
            }],
            _ => Vec::new(),
        }
    }
}

// ---- stand-ins until CMP.4 and CMP.3 ------------------------------------------------------
//
// The workspace pills (03 §6.3) and the clock (03 §6.9) without their animation, calendar and
// the rest of their packages, so the first bar shows the user's layout (U3). CMP.4 moves the
// pills into `workspaces.rs` and CMP.3 the clock into `clock.rs`, replacing these.

/// A pill's height and radius, the gap between pills, and a pill's width (the active one wider).
const PILL_HEIGHT: i32 = 22;
const PILL_GAP: i32 = 4;
const PILL_WIDTH: i32 = 24;
const PILL_ACTIVE_WIDTH: i32 = 34;

/// A pill as the bar of one output shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pill {
    /// The workspace's id (`"3"`), its anchor's key after `pill:`.
    pub id: String,
    pub number: Option<u32>,
    pub name: Option<String>,
    pub label: String,
    pub active: bool,
    pub urgent: bool,
    pub windows: u32,
}

impl Pill {
    /// The pill's widget.
    pub fn widget(&self) -> WidgetId {
        widget_id(&format!("bar/pill/{}", self.id))
    }

    fn width(&self) -> i32 {
        if self.active {
            PILL_ACTIVE_WIDTH
        } else {
            PILL_WIDTH
        }
    }
}

/// The pills of `output` (03 §6.3): its regular workspaces, numbered ones first by number, then
/// named ones in the order they were made; special workspaces never.
pub fn pills(world: &World, output: &str) -> Vec<Pill> {
    let mut pills: Vec<Pill> = world
        .desk
        .workspaces
        .iter()
        .filter(|workspace| !workspace.special && workspace.output.as_deref() == Some(output))
        .map(|workspace| Pill {
            id: workspace.id.clone(),
            number: workspace.number,
            name: workspace.name.clone(),
            label: workspace.label.clone(),
            active: workspace.active,
            urgent: workspace.urgent,
            windows: workspace.windows,
        })
        .collect();
    // Stable: named workspaces keep their order.
    pills.sort_by_key(|pill| (pill.number.is_none(), pill.number));
    pills
}

/// The workspace pills (a stand-in for CMP.4, see above).
#[derive(Debug, Default)]
pub struct Pills {
    /// What every output's pills showed at the last look, to tell whether the desk's change
    /// changed the bar.
    shown: Vec<(String, Vec<Pill>)>,
}

impl Pills {
    fn all(world: &World) -> Vec<(String, Vec<Pill>)> {
        world
            .desk
            .outputs
            .iter()
            .map(|output| (output.name.clone(), pills(world, &output.name)))
            .collect()
    }
}

impl Component for Pills {
    fn slot(&self) -> Slot {
        Slot::Pills
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        if !cx.config.workspace_pills {
            return None;
        }
        let pills = pills(cx.world, cx.output);
        if pills.is_empty() {
            return None;
        }
        let width: i32 = pills.iter().map(Pill::width).sum::<i32>() + PILL_GAP * (pills.len() as i32 - 1);
        Some(BarItem::Fixed(width))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let kit = paint.kit;
        let mut x = place.rect.loc.x;
        let y = place.rect.loc.y + (place.rect.size.h - PILL_HEIGHT) / 2;
        for pill in pills(cx.world, cx.output) {
            let id = pill.widget();
            let r = rect(x, y, pill.width(), PILL_HEIGHT);
            let (fill, text) = if pill.active {
                (kit.accent, kit.on_accent)
            } else if pill.urgent {
                (kit.danger, kit.text)
            } else if paint.state.hover == Some(id) {
                (kit.hover, kit.text)
            } else {
                (kit.tile, kit.text)
            };
            paint.frame.fill((id, 0), r, fill, [4.0; 4]);
            let mut font = cx.theme.font(PanelText::Caption);
            font.bold = pill.active;
            paint.frame.text((id, 1), r, &pill.label, font, text, Align::Centre);
            // The whole bar's height is the target, the screen edge included (03 §1.5).
            let hit = rect(x, place.rect.loc.y, pill.width(), place.rect.size.h);
            paint.frame.hit_with(
                id,
                hit,
                CursorIcon::Pointer,
                HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                },
            );
            x += pill.width() + PILL_GAP;
        }
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        pills(cx.world, cx.output)
            .into_iter()
            .map(|pill| {
                AnchorSpec::widget(format!("pill:{}", pill.id), pill.widget())
                    .label(pill.label.clone())
                    .state(AnchorState {
                        selected: pill.active,
                        ..AnchorState::default()
                    })
            })
            .collect()
    }

    fn owns(&self, widget: WidgetId) -> bool {
        self.shown
            .iter()
            .flat_map(|(_, pills)| pills)
            .any(|pill| pill.widget() == widget)
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let pills = pills(cx.world, cx.output);
        let Some(index) = pills.iter().position(|pill| pill.widget() == widget) else {
            return Vec::new();
        };
        let target = match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => Some(index),
            // Up is the previous one, down the next, without wrapping; sideways does nothing.
            PanelActivation::Wheel { dy, .. } if dy > 0.0 => {
                let active = pills.iter().position(|pill| pill.active).unwrap_or(index);
                (active + 1 < pills.len()).then_some(active + 1)
            }
            PanelActivation::Wheel { dy, .. } if dy < 0.0 => {
                let active = pills.iter().position(|pill| pill.active).unwrap_or(index);
                active.checked_sub(1)
            }
            _ => None,
        };
        let Some(pill) = target.and_then(|target| pills.get(target)) else {
            return Vec::new();
        };
        let workspace = match (pill.number, &pill.name) {
            (Some(number), _) => WorkspaceRef::Number(number),
            (None, Some(name)) => WorkspaceRef::Name(name.clone()),
            (None, None) => return Vec::new(),
        };
        vec![Intent::Action(Action::FocusWorkspace {
            workspace,
            output: Some(OutputRef::Name(cx.output.to_owned())),
        })]
    }

    fn tooltip(&self, cx: &Cx<'_>, widget: WidgetId) -> Option<String> {
        let pill = pills(cx.world, cx.output)
            .into_iter()
            .find(|pill| pill.widget() == widget)?;
        Some(strings::pill_tooltip(pill.number, pill.name.as_deref(), pill.windows))
    }

    fn desk_changed(&mut self, world: &World) -> bool {
        let now = Pills::all(world);
        let changed = now != self.shown;
        self.shown = now;
        changed
    }

    fn config_changed(&mut self, world: &World) {
        self.shown = Pills::all(world);
    }
}

/// The clock's widget.
pub const CLOCK: WidgetId = widget_id("bar/clock");

/// An instant whose formatted digits are as wide as any (the template is its digits as `0`).
fn reference_time() -> chrono::NaiveDateTime {
    NaiveDate::from_ymd_opt(2000, 12, 28)
        .and_then(|day| day.and_hms_opt(23, 59, 59))
        .unwrap_or_default()
}

/// `time` in `format` (checked when the config was read); nothing while the local offset is not
/// known yet (02 §10.4: nothing rather than a wrong time).
fn format_time(time: &WallTime, format: &super::config::ClockFormat) -> String {
    if time.provisional {
        return String::new();
    }
    time.local().format_with_items(format.items()).to_string()
}

/// The clock (a stand-in for CMP.3, see above): `clock_format` in bold body text at the far
/// right, its width that of the format's widest output; its tooltip `clock_tooltip_format`; a
/// click asks for the calendar.
#[derive(Debug, Default)]
pub struct Clock {
    /// What it showed at the last tick, and what its tooltip did.
    shown: (String, String),
}

impl Clock {
    fn texts(world: &World) -> (String, String) {
        (
            format_time(&world.wall, &world.config.clock_format),
            format_time(&world.wall, &world.config.clock_tooltip_format),
        )
    }
}

impl Component for Clock {
    fn slot(&self) -> Slot {
        Slot::Clock
    }

    fn bar_item(&self, cx: &Cx<'_>, measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        let sample = reference_time()
            .format_with_items(cx.config.clock_format.items())
            .to_string();
        let font = cx.theme.font(PanelText::Strong);
        Some(BarItem::Fixed(text_button_width(
            measure,
            &digits_template(&sample),
            font,
        )))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let text = format_time(&cx.now, &cx.config.clock_format);
        let label = Label::new(&text, cx.theme.font(PanelText::Strong));
        let open = cx.open == Some(CLOCK);
        button(paint, CLOCK, place.rect, &ButtonContent::Text(label), open, true);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let text = format_time(&cx.now, &cx.config.clock_format);
        let anchor = AnchorSpec::widget("clock", CLOCK).state(AnchorState {
            open: cx.open == Some(CLOCK),
            ..AnchorState::default()
        });
        // Nothing is drawn before the local offset is known: no label either.
        vec![if text.is_empty() { anchor } else { anchor.label(text) }]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == CLOCK
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Calendar,
                output: cx.output.to_owned(),
            }],
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        Some(format_time(&cx.now, &cx.config.clock_tooltip_format)).filter(|text| !text.is_empty())
    }

    fn tooltip_wants(&self, cx: &Cx<'_>, _widget: WidgetId) -> WallWants {
        WallWants {
            seconds: cx.config.clock_tooltip_format.resolution() == Resolution::Second,
            at_unix_ms: None,
        }
    }

    fn wall_wants(&self, cx: &Cx<'_>) -> WallWants {
        WallWants {
            seconds: cx.config.clock_format.resolution() == Resolution::Second,
            at_unix_ms: None,
        }
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        let now = Clock::texts(world);
        let changed = now.0 != self.shown.0;
        self.shown = now;
        changed
    }

    fn config_changed(&mut self, world: &World) {
        self.shown = Clock::texts(world);
    }
}

/// The framework's bar items, in the bar's order.
pub(crate) fn components() -> Vec<Box<dyn Component>> {
    vec![
        Box::new(LauncherButton),
        Box::new(Pills::default()),
        Box::new(super::notifications::Notifications::default()),
        Box::new(super::tray::Tray::default()),
        Box::new(Clock::default()),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        panel::{fixtures, theme::PanelTheme},
        ui::kit::{measure::MeasureCache, time::WallTime},
    };

    const BAR: (i32, i32) = (1280, 46);

    fn all(tasks: usize, tray: usize, pills: bool) -> Vec<(Slot, BarItem)> {
        let mut items = vec![(Slot::Launcher, BarItem::Fixed(LAUNCHER_WIDTH))];
        if pills {
            items.push((Slot::Pills, BarItem::Fixed(24 * 3 + 34 + 12)));
        }
        items.extend([
            (
                Slot::Tasks,
                BarItem::Cells {
                    count: tasks,
                    width: TASK_WIDTH,
                    gap: TASK_GAP,
                },
            ),
            (
                Slot::Tray,
                BarItem::Cells {
                    count: tray,
                    width: TRAY_WIDTH,
                    gap: 0,
                },
            ),
            (Slot::Notifications, BarItem::Fixed(60)),
            (Slot::Mixer, BarItem::Fixed(80)),
            (Slot::ControlCentre, BarItem::Fixed(CONTROL_CENTRE_WIDTH)),
            (Slot::Clock, BarItem::Fixed(64)),
        ]);
        // The order they are given in does not matter.
        items.reverse();
        items
    }

    fn x_of(layout: &BarLayout, slot: Slot) -> i32 {
        layout
            .place(slot)
            .unwrap_or_else(|| panic!("{slot:?} placed"))
            .rect
            .loc
            .x
    }

    #[test]
    fn bar_order_matches_decision() {
        // U3: launcher, pills, divider, opened apps | tray, divider, notifications, mixer,
        // control centre, clock.
        let laid = layout(&all(3, 2, true), BAR.into());
        let left = laid.left_divider.unwrap().loc.x;
        let right = laid.right_divider.unwrap().loc.x;
        let order = [
            x_of(&laid, Slot::Launcher),
            x_of(&laid, Slot::Pills),
            left,
            x_of(&laid, Slot::Tasks),
            x_of(&laid, Slot::Tray),
            right,
            x_of(&laid, Slot::Notifications),
            x_of(&laid, Slot::Mixer),
            x_of(&laid, Slot::ControlCentre),
            x_of(&laid, Slot::Clock),
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
        assert_eq!(x_of(&laid, Slot::Launcher), EDGE);
        assert_eq!(x_of(&laid, Slot::Pills), EDGE + LAUNCHER_WIDTH + LEFT_GAP);
        let clock = laid.place(Slot::Clock).unwrap().rect;
        assert_eq!(
            clock.loc.x + clock.size.w,
            BAR.0 - EDGE,
            "the clock is at the far right"
        );
        let divider = laid.left_divider.unwrap();
        assert_eq!((divider.size.w, divider.size.h, divider.loc.y), (1, 20, 13));
        assert_eq!(x_of(&laid, Slot::Tasks), divider.loc.x + 1 + LEFT_GAP);
        let tasks = &laid.place(Slot::Tasks).unwrap().cells;
        assert_eq!(tasks[1].loc.x - tasks[0].loc.x, TASK_WIDTH + TASK_GAP);
        // Every item is the bar's height (the screen edge counts).
        assert!(laid.places.iter().all(|(_, place)| place.rect.size.h == BAR.1));

        // No tray: neither it nor its divider take room.
        let bare = layout(&all(3, 0, true), BAR.into());
        assert!(bare.right_divider.is_none());
        assert!(bare.place(Slot::Tray).is_none());
        let notifications = bare.place(Slot::Notifications).unwrap().rect;
        assert_eq!(
            notifications.loc.x + notifications.size.w + RIGHT_GAP,
            x_of(&bare, Slot::Mixer)
        );

        // Pills off: the divider follows the launcher.
        let plain = layout(&all(3, 2, false), BAR.into());
        assert!(plain.place(Slot::Pills).is_none());
        assert_eq!(plain.left_divider.unwrap().loc.x, EDGE + LAUNCHER_WIDTH + LEFT_GAP);
    }

    #[test]
    fn bar_overflow_moves_tail_into_ellipsis() {
        // Sixty apps at 1280: the cells that fit, the last slot a `…`.
        let laid = layout(&all(60, 3, true), BAR.into());
        let tasks = laid.place(Slot::Tasks).unwrap();
        let overflow = tasks.overflow.expect("an overflow cell");
        assert!(tasks.cells.len() < 60 && !tasks.cells.is_empty());
        let last = tasks.cells.last().unwrap();
        assert_eq!(overflow.loc.x, last.loc.x + TASK_WIDTH + TASK_GAP);
        assert_eq!(overflow.size.w, TASK_WIDTH);
        // It keeps 16 px from the right group, and nothing overlaps.
        let tray = laid.place(Slot::Tray).unwrap().rect;
        assert!(overflow.loc.x + overflow.size.w + TASKS_MARGIN <= tray.loc.x);
        let one_more = overflow.loc.x + 2 * (TASK_WIDTH + TASK_GAP) - TASK_GAP;
        assert!(one_more + TASKS_MARGIN > tray.loc.x, "no further slot fits");

        // Few enough: no overflow cell.
        let fits = layout(&all(5, 3, true), BAR.into());
        let tasks = fits.place(Slot::Tasks).unwrap();
        assert_eq!((tasks.cells.len(), tasks.overflow), (5, None));

        // No room at all: nothing, and no cell over the right group.
        let tiny = layout(&all(10, 3, true), (400, 46).into());
        let tasks = tiny.place(Slot::Tasks).unwrap();
        assert!(tasks.cells.is_empty() && tasks.overflow.is_none());
    }

    #[test]
    fn bar_widths_do_not_depend_on_values() {
        let theme = PanelTheme::default();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let mut world = World::new(theme, Default::default());
        world.desk = fixtures::desk();
        let clock = Clock::default();
        let width_at = |world: &mut World, measure: &mut TextMeasure<'_>, hh: i64, mm: i64| {
            world.wall = WallTime {
                unix_ms: (hh * 3600 + mm * 60) * 1000,
                ..fixtures::wall(Duration::ZERO)
            };
            let cx = world.cx(fixtures::OUTPUT, None);
            clock.bar_item(&cx, measure)
        };
        let early = width_at(&mut world, &mut measure, 0, 0);
        let late = width_at(&mut world, &mut measure, 23, 59);
        assert_eq!(early, late, "00:00 and 23:59 give the clock one width");
        // The template is the widest text, whatever is shown.
        assert_eq!(digits_template("23:59"), "00:00");
        let caption = world.theme.font(PanelText::Caption);
        assert!(text_button_width(&mut measure, "5%", caption) <= text_button_width(&mut measure, "100%", caption));
    }

    #[test]
    fn pills_for_the_fixture_output_skip_the_special_workspace() {
        let mut world = World::new(PanelTheme::default(), Default::default());
        world.desk = fixtures::desk();
        let shown = pills(&world, fixtures::OUTPUT);
        let ids: Vec<&str> = shown.iter().map(|pill| pill.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3", "4"]);
        assert!(shown[1].active && shown[2].urgent);
        assert!(pills(&world, "ELSEWHERE").is_empty());
    }

    #[test]
    fn a_pill_click_and_the_wheel_focus_workspaces_on_their_output() {
        let mut world = World::new(PanelTheme::default(), Default::default());
        world.desk = fixtures::desk();
        let mut pills_item = Pills::default();
        pills_item.desk_changed(&world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let third = pills(&world, fixtures::OUTPUT)[2].widget();
        let click = PanelActivation::Click {
            button: MouseButton::Left,
            double: false,
        };
        let focus = |n| {
            vec![Intent::Action(Action::FocusWorkspace {
                workspace: WorkspaceRef::Number(n),
                output: Some(OutputRef::Name(fixtures::OUTPUT.into())),
            })]
        };
        assert_eq!(pills_item.activate(&cx, third, click), focus(3));
        let wheel = |dy| PanelActivation::Wheel {
            dx: 0.0,
            dy,
            v120: None,
        };
        // From the active 2: down is 3, up is 1; sideways nothing.
        assert_eq!(pills_item.activate(&cx, third, wheel(10.0)), focus(3));
        assert_eq!(pills_item.activate(&cx, third, wheel(-10.0)), focus(1));
        assert!(pills_item.activate(&cx, third, wheel(0.0)).is_empty());
    }
}
