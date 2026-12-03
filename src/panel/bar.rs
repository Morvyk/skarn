//! The bar (03 §6.1, U1–U3): one strip along an edge of each output (`[panel] position`), from
//! end to end, with its items in the user's order.
//!
//! ```text
//! |4|[launcher 46]|8|[pills …]|8|[divider 1×20]|8|[task 40]|2|[task 40]…   …[tray 32]…|4|[div]|4|[notif]|4|[net]|4|[bt]|4|[mixer]|4|[cc]|4|[clock]|4|
//! ```
//!
//! The left group runs from x = 4, 8 apart: the launcher, the workspace pills, a divider, then the
//! opened apps 2 apart. The right group ends at W − 4, 4 apart: the tray and its divider (both take
//! no room without tray items), the notifications, the network and Bluetooth buttons (each
//! absent when hidden, 05 §2.8.1), the mixer, the control centre and the clock at the far right. The opened apps get the room between the left divider and the right group
//! less 16; when their cells do not fit, the last slot that does becomes a `…` cell whose popup
//! holds the rest. Empty space is inert.
//!
//! [`layout`] is a pure function of the items' widths, so its order, its overflow and its
//! independence from values are tested without fonts. Each item's width comes from its component
//! ([`Component::bar_item`]), measured from a template (the widest value it can show), never from
//! the value shown, so the bar does not jitter as a clock ticks or a volume moves.
//!
//! # A bar that is a column
//!
//! Along the left or the right edge of the output the bar is a column, and the same layout runs
//! down it: what is written here as left and right is then top and bottom, an item's "width" is
//! how much of the column's length it takes, and every item is as wide as the bar is thick
//! ([`layout`] lays the row out and transposes it). The launcher is at the top, the clock at the
//! bottom, the dividers lie across. The items draw themselves to fit ([`BarPaint::vertical`]):
//! a button's highlight is inset from the bar's sides instead of its top and bottom, a glyph's
//! caption (the volume, the unread count) goes under the glyph, the clock's text is stacked
//! ([`stacked`]), and a task's indicator is on the output's edge side of its cell.
//!
//! The host draws the strip under the items (the bar colour and its 1 px line on the side that
//! faces the windows); the bar draws the dividers and each component its item. The launcher
//! button is the framework's own; the workspace pills are [`super::workspaces`]'s and the clock
//! [`super::clock`]'s.

// The later components fill the slots and cells this lays out (CMP.3–CMP.11).
#![cfg_attr(not(test), allow(dead_code))]

use smithay::utils::{Logical, Size};

use super::{
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PopupId},
    host::{AnchorSpec, AnchorState, MouseButton},
    theme::PanelText,
    workspaces::Pills,
};
use crate::ui::kit::{
    measure::TextMeasure,
    rect, widget_id,
    widgets::{
        row::{panel_button, panel_button_anim, ButtonContent, Label, PanelButton},
        Ctx,
    },
    HitOpts, Rect, WidgetId,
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
/// The Network and Bluetooth buttons: a glyph, no caption (05 §2.8.1).
pub const NETWORK_WIDTH: i32 = 46;
pub const BLUETOOTH_WIDTH: i32 = 46;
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
    Network,
    Bluetooth,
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

/// How much room an item asks for, along the bar: its width in a row, its height in a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarItem {
    /// This long, across the whole bar.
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

impl BarLayout {
    /// The layout mirrored about the diagonal: a row's becomes a column's (x and y, widths and
    /// heights swapped).
    fn transposed(mut self) -> BarLayout {
        fn turn(r: &mut Rect) {
            *r = rect(r.loc.y, r.loc.x, r.size.h, r.size.w);
        }
        for (_, place) in &mut self.places {
            turn(&mut place.rect);
            place.cells.iter_mut().for_each(turn);
            place.overflow.iter_mut().for_each(turn);
        }
        self.left_divider.iter_mut().for_each(turn);
        self.right_divider.iter_mut().for_each(turn);
        self
    }
}

/// Lays the items out in a bar of `size` (see the module documentation): a row, or with
/// `vertical` a column, the same layout run down the bar's length. Items with no room
/// ([`BarItem::width`] 0, a tray without items) take none, nor do their gaps.
pub fn layout(items: &[(Slot, BarItem)], size: Size<i32, Logical>, vertical: bool) -> BarLayout {
    if vertical {
        row(items, (size.h, size.w).into()).transposed()
    } else {
        row(items, size)
    }
}

/// [`layout`] of a row `size.w` long and `size.h` thick.
fn row(items: &[(Slot, BarItem)], size: Size<i32, Logical>) -> BarLayout {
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

/// The room above and below the lines of a button whose content is stacked in a column.
pub const STACK_PADDING: i32 = 6;
/// The room a column's button keeps either side of its text, from the bar's sides.
pub const STACK_SIDE: i32 = 4;

/// How long a column's button is whose lines (of `fonts`) are stacked: the lines and
/// [`STACK_PADDING`] at both ends.
pub fn stacked_length(fonts: impl IntoIterator<Item = crate::ui::kit::Font>) -> i32 {
    STACK_PADDING + crate::ui::kit::widgets::row::stack_height(fonts) + STACK_PADDING
}

/// How wide the items' text may be in the column of a bar `thickness` thick.
pub fn column_room(thickness: i32) -> i32 {
    (thickness - 2 * STACK_SIDE).max(1)
}

/// `text` as the lines a column `room` logical pixels wide shows it in: its words one under the
/// other, and a word wider than the room cut at its `:` (a clock's `12:56` is `12` over `56`), `.`
/// `/` or `-`. Whether a word fits is told from its length alone (a monospace advance, 0.6 of
/// the size, per character: what the kit estimates while the fonts load), never from the fonts,
/// so the item that asks for room and the one that draws agree, and the lines of a clock are the
/// same at every minute. A piece that is still too wide stays whole: the text primitive ends it
/// with an ellipsis.
pub fn stacked(text: &str, font: crate::ui::kit::Font, room: i32) -> Vec<String> {
    // The estimate and the pixel of the measure's guard.
    let fits = |word: &str| ((word.chars().count() as f32 * font.size * 0.6).ceil() as i32) < room;
    let mut lines = Vec::new();
    for word in text.split_whitespace() {
        if fits(word) {
            lines.push(word.to_owned());
        } else {
            lines.extend(
                word.split([':', '.', '/', '-'])
                    .filter(|piece| !piece.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    lines.truncate(crate::ui::kit::widgets::row::STACK_LINES);
    lines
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
    let laid = layout(&items, size, paint.vertical);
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
pub(super) fn button(
    paint: &mut BarPaint<'_>,
    id: WidgetId,
    r: Rect,
    content: &ButtonContent<'_>,
    open: bool,
    tooltip: bool,
) {
    let mut button = PanelButton {
        open,
        opts: HitOpts {
            tooltip,
            ..HitOpts::default()
        },
        vertical: paint.vertical,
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
/// Its glyph: the Nerd Font's grid of applications (`nf-md-apps`), which says "applications" on
/// any distribution (the port's was the Arch logo); the icon theme's `start-here` is a later
/// refinement (UX §2.1).
const LAUNCHER_GLYPH: &str = "\u{f003b}";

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

// The clock is CMP.3's (`clock.rs`), with its calendar; its name here keeps the bar's list.
pub use super::clock::{Clock, CLOCK};

/// The framework's bar items, in the bar's order.
pub(crate) fn components() -> Vec<Box<dyn Component>> {
    vec![
        Box::new(LauncherButton),
        // The launcher's popup and its state (CMP.7); the button above is the bar's.
        Box::new(super::launcher::Launcher::default()),
        Box::new(Pills::default()),
        Box::new(super::notifications::Notifications::default()),
        Box::new(super::tray::Tray::default()),
        Box::new(super::tasks::Tasks::default()),
        // The Network and Bluetooth buttons, left of the volume button (05 §2.8.1).
        Box::new(super::network::Network::default()),
        Box::new(super::bluetooth::Bluetooth::default()),
        Box::new(super::mixer::Mixer::default()),
        // The control centre and, with it, the power grid (CMP.11).
        Box::new(super::control_centre::ControlCentre::default()),
        Box::new(Clock::default()),
        // No item on the bar: the wallpaper picker (CMP.13).
        Box::new(super::wallpaper::picker::WallpaperPicker::default()),
        // No item on the bar either: the clipboard manager (CMP.12).
        Box::new(super::clipboard::ClipboardManager::default()),
        // Nor the window menu of a titlebar's right click.
        Box::new(super::window_menu::WindowMenu),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        panel::{component::World, fixtures, theme::PanelTheme},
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
            (Slot::Network, BarItem::Fixed(NETWORK_WIDTH)),
            (Slot::Bluetooth, BarItem::Fixed(BLUETOOTH_WIDTH)),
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
        // U3: launcher, pills, divider, opened apps | tray, divider, notifications, network,
        // bluetooth, mixer, control centre, clock.
        let laid = layout(&all(3, 2, true), BAR.into(), false);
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
            x_of(&laid, Slot::Network),
            x_of(&laid, Slot::Bluetooth),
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
        let bare = layout(&all(3, 0, true), BAR.into(), false);
        assert!(bare.right_divider.is_none());
        assert!(bare.place(Slot::Tray).is_none());
        let notifications = bare.place(Slot::Notifications).unwrap().rect;
        assert_eq!(
            notifications.loc.x + notifications.size.w + RIGHT_GAP,
            x_of(&bare, Slot::Network)
        );

        // Pills off: the divider follows the launcher.
        let plain = layout(&all(3, 2, false), BAR.into(), false);
        assert!(plain.place(Slot::Pills).is_none());
        assert_eq!(plain.left_divider.unwrap().loc.x, EDGE + LAUNCHER_WIDTH + LEFT_GAP);
    }

    /// A hidden button takes no room and no gap (05 §2.8.1).
    #[test]
    fn hidden_network_buttons_take_no_room() {
        let mut items = all(3, 2, true);
        items.retain(|(slot, _)| !matches!(slot, Slot::Network | Slot::Bluetooth));
        let bare = layout(&items, BAR.into(), false);
        let full = layout(&all(3, 2, true), BAR.into(), false);
        assert!(bare.place(Slot::Network).is_none() && bare.place(Slot::Bluetooth).is_none());
        assert_eq!(
            x_of(&bare, Slot::Mixer) - x_of(&full, Slot::Mixer),
            0,
            "the buttons are left of the mixer: it does not move"
        );
        assert_eq!(
            x_of(&bare, Slot::Notifications) - x_of(&full, Slot::Notifications),
            NETWORK_WIDTH + BLUETOOTH_WIDTH + 2 * RIGHT_GAP
        );
    }

    /// Both buttons sit between the bell and the volume button, inside the bar, one after the
    /// other without overlap and clickable, at every scale, on the docked bar and the floating one.
    #[test]
    fn the_network_and_bluetooth_buttons_fit_every_scale_and_both_bar_shapes() {
        use crate::{
            config::parse,
            input::seat_tests::Watchdog,
            panel::testkit::{Options, PanelHarness, TestOutput, OUT},
        };
        use skarn_panel_proto::panel::Service;

        for floating in [false, true] {
            for scale in [1.0, 1.5, 2.0] {
                let mut services = Options::default().services;
                services.extend([Service::Network, Service::Bluetooth]);
                let config = parse(&format!(
                    "[panel]\nfloating = {floating}\n[panel.network]\nshow_in_bar = \"always\"\n[panel.bluetooth]\nshow_in_bar = \"always\"\n"
                ))
                .unwrap();
                let Some(mut h) = PanelHarness::with(Options {
                    outputs: vec![TestOutput::new(OUT, (1280, 720), scale)],
                    config,
                    services,
                    ..Options::default()
                }) else {
                    return;
                };
                let _watchdog = Watchdog::new("the bar's new buttons");
                let what = format!("floating={floating} scale={scale}");
                let rects: Vec<_> = ["notifications", "network", "bluetooth", "mixer"]
                    .iter()
                    .map(|key| h.anchor(key).1.rect)
                    .collect();
                for pair in rects.windows(2) {
                    assert!(pair[0].loc.x + pair[0].size.w <= pair[1].loc.x, "{what}: {rects:?}");
                }
                assert_eq!(rects[1].size.w, NETWORK_WIDTH, "{what}");
                assert_eq!(rects[2].size.w, BLUETOOTH_WIDTH, "{what}");
                let bar = h.anchor("launcher").1.rect;
                for r in &rects {
                    assert_eq!((r.loc.y, r.size.h), (bar.loc.y, bar.size.h), "{what}: the bar's height");
                    assert!(r.loc.x >= 0 && r.loc.x + r.size.w <= 1280, "{what}: inside the output");
                }
                h.click("network");
                assert!(h.anchors().iter().any(|(_, a)| a.key == "network:popup"), "{what}");
                h.click("bluetooth");
                assert!(h.anchors().iter().any(|(_, a)| a.key == "bluetooth:popup"), "{what}");
            }
        }
    }

    #[test]
    fn bar_overflow_moves_tail_into_ellipsis() {
        // Sixty apps at 1280: the cells that fit, the last slot a `…`.
        let laid = layout(&all(60, 3, true), BAR.into(), false);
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
        let fits = layout(&all(5, 3, true), BAR.into(), false);
        let tasks = fits.place(Slot::Tasks).unwrap();
        assert_eq!((tasks.cells.len(), tasks.overflow), (5, None));

        // No room at all: nothing, and no cell over the right group.
        let tiny = layout(&all(10, 3, true), (400, 46).into(), false);
        let tasks = tiny.place(Slot::Tasks).unwrap();
        assert!(tasks.cells.is_empty() && tasks.overflow.is_none());
    }

    /// A row turned about its diagonal.
    fn turned(r: Rect) -> Rect {
        rect(r.loc.y, r.loc.x, r.size.h, r.size.w)
    }

    #[test]
    fn a_column_is_the_row_run_down_the_bar() {
        // A bar 46 wide along the left or the right of a 1280 px high output.
        let column: Size<i32, Logical> = (46, 1280).into();
        let row = layout(&all(3, 2, true), BAR.into(), false);
        let laid = layout(&all(3, 2, true), column, true);
        assert_eq!(laid.places.len(), row.places.len());
        for ((slot, across), (in_row, along)) in laid.places.iter().zip(&row.places) {
            assert_eq!(slot, in_row);
            assert_eq!(across.rect, turned(along.rect), "{slot:?}");
            assert_eq!(across.cells, along.cells.iter().copied().map(turned).collect::<Vec<_>>());
            assert_eq!(across.overflow, along.overflow.map(turned));
            // Every item is as wide as the bar, the screen's edge included.
            assert_eq!((across.rect.loc.x, across.rect.size.w), (0, 46), "{slot:?}");
        }
        // The launcher at the top, the clock at the bottom, in the row's order between.
        let y_of = |slot: Slot| laid.place(slot).unwrap().rect.loc.y;
        assert_eq!(y_of(Slot::Launcher), EDGE);
        assert_eq!(laid.place(Slot::Launcher).unwrap().rect.size.h, LAUNCHER_WIDTH);
        let clock = laid.place(Slot::Clock).unwrap().rect;
        assert_eq!(clock.loc.y + clock.size.h, 1280 - EDGE);
        let order = [
            y_of(Slot::Launcher),
            y_of(Slot::Pills),
            laid.left_divider.unwrap().loc.y,
            y_of(Slot::Tasks),
            y_of(Slot::Tray),
            laid.right_divider.unwrap().loc.y,
            y_of(Slot::Notifications),
            y_of(Slot::Network),
            y_of(Slot::Bluetooth),
            y_of(Slot::Mixer),
            y_of(Slot::ControlCentre),
            y_of(Slot::Clock),
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
        // The dividers lie across the bar: 20 wide, 1 high, centred.
        let divider = laid.left_divider.unwrap();
        assert_eq!((divider.loc.x, divider.size.w, divider.size.h), (13, 20, 1));
        // The opened apps' cells are stacked, 2 apart, and overflow into a `…` cell down the bar.
        let tasks = &laid.place(Slot::Tasks).unwrap().cells;
        assert_eq!(tasks[1].loc.y - tasks[0].loc.y, TASK_WIDTH + TASK_GAP);
        assert_eq!((tasks[0].size.w, tasks[0].size.h), (46, TASK_WIDTH));
        let full = layout(&all(60, 3, true), (46, 1280).into(), true);
        let tasks = full.place(Slot::Tasks).unwrap();
        let overflow = tasks.overflow.expect("an overflow cell");
        assert_eq!(overflow.loc.y, tasks.cells.last().unwrap().loc.y + TASK_WIDTH + TASK_GAP);
        let tray = full.place(Slot::Tray).unwrap().rect;
        assert!(overflow.loc.y + overflow.size.h + TASKS_MARGIN <= tray.loc.y);
    }

    #[test]
    fn text_is_stacked_to_fit_a_column() {
        let font = PanelTheme::default().font(PanelText::Strong);
        let lines = |text: &str, thickness: i32| stacked(text, font, column_room(thickness));
        // The default bar is too narrow for the time: hours over minutes.
        assert_eq!(lines("12:56", 46), ["12", "56"]);
        assert_eq!(lines("12:56:07", 46), ["12", "56", "07"]);
        // A thicker one shows it whole.
        assert_eq!(lines("12:56", 60), ["12:56"]);
        // Words go one under the other; only those too wide are cut, at their separators.
        assert_eq!(lines("Thu 03 12:56", 46), ["Thu", "03", "12", "56"]);
        assert_eq!(lines("03/12/2026", 46), ["03", "12", "2026"]);
        assert_eq!(lines("  ", 46), Vec::<String>::new());
        // Never more lines than a button stacks.
        assert_eq!(lines("a b c d e f g h", 46).len(), 6);
        // The lines of a format's widest output and of any other are as many: the clock keeps
        // its length as it ticks.
        assert_eq!(lines(&digits_template("23:59"), 46).len(), lines("01:07", 46).len());
        // As long as its lines and the room at both ends.
        assert_eq!(stacked_length([font, font]), 2 * 17 + 2 * STACK_PADDING);
    }

    /// The fixture's bar drawn along `position` of a 1280 × 720 output: the frame and where the
    /// items went.
    fn drawn(position: crate::panel::config::PanelPosition) -> (crate::ui::kit::Frame, BarLayout) {
        use crate::{
            decor::DecorationsConfig,
            panel::{component::PanelUi, config::PanelConfig},
            ui::kit::{time::AnimState, Frame, WidgetState},
        };
        let config = PanelConfig {
            position,
            ..PanelConfig::default()
        };
        let theme = PanelTheme::from_config(&DecorationsConfig::default(), &config, 0);
        let mut world = World::new(theme, config);
        world.desk = fixtures::desk();
        world.wall = fixtures::wall(Duration::ZERO);
        let mut ui = PanelUi::default();
        for component in &mut ui.components {
            component.config_changed(&world);
        }
        let kit = world.theme.kit();
        let state = WidgetState::default();
        let mut anim = AnimState::default();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let size: Size<i32, Logical> = if position.vertical() { (46, 720) } else { (1280, 46) }.into();
        let mut frame = Frame::new(size);
        let cx = world.cx(fixtures::OUTPUT, None);
        let mut paint = BarPaint {
            frame: &mut frame,
            kit: &kit,
            state: &state,
            anim: &mut anim,
            now: Duration::ZERO,
            vertical: position.vertical(),
        };
        let laid = draw(&ui.components, &cx, size, &mut measure, &mut paint);
        (frame, laid)
    }

    #[test]
    fn every_item_draws_inside_the_bar_on_every_edge() {
        use crate::{panel::config::PanelPosition, ui::kit::Prim};
        for position in PanelPosition::ALL {
            let (frame, laid) = drawn(position);
            let bounds = frame.bounds();
            assert!(!frame.hits.is_empty() && !frame.prims.is_empty(), "{position:?}");
            for hit in &frame.hits {
                assert!(bounds.contains_rect(hit.rect), "{position:?}: the hit {:?}", hit.rect);
            }
            for prim in &frame.prims {
                assert!(bounds.contains_rect(prim.rect()), "{position:?}: {prim:?}");
            }
            // Nothing of one item is drawn in another's place: the items' places are apart.
            let mut places: Vec<Rect> = laid.places.iter().map(|(_, place)| place.rect).collect();
            places.retain(|place| !place.size.is_empty());
            for (n, a) in places.iter().enumerate() {
                for b in &places[n + 1..] {
                    assert!(a.intersection(*b).is_none_or(|common| common.size.is_empty()), "{position:?}");
                }
            }
            // The clock: one line in a row, hours over minutes in a column, inside its place.
            let clock = laid.place(Slot::Clock).expect("the clock").rect;
            let lines: Vec<(Rect, &str)> = frame
                .prims
                .iter()
                .filter_map(|prim| match prim {
                    Prim::Text { key, rect, text, .. } if key.0 == CLOCK => Some((*rect, text.as_str())),
                    _ => None,
                })
                .collect();
            let texts: Vec<&str> = lines.iter().map(|(_, text)| *text).collect();
            if position.vertical() {
                assert_eq!(texts, ["14", "05"], "{position:?}");
                assert_eq!(lines[1].0.loc.y, lines[0].0.loc.y + lines[0].0.size.h);
                assert_eq!(clock.loc.y + clock.size.h, 720 - EDGE, "at the bottom of the column");
            } else {
                assert_eq!(texts, ["14:05"], "{position:?}");
                assert_eq!(clock.loc.x + clock.size.w, 1280 - EDGE, "at the far right of the row");
            }
            assert!(lines.iter().all(|(at, _)| clock.contains_rect(*at)), "{position:?}: {lines:?}");
            // An open application's indicator (2 px thick, part 16 of its cell) is on the
            // output's edge side of its cell, 2 px from the edge.
            let cell = laid.place(Slot::Tasks).expect("the opened apps").cells[0];
            let indicator = frame
                .prims
                .iter()
                .find_map(|prim| match prim {
                    Prim::Fill { key, rect, .. } if key.1 == 16 && cell.contains_rect(*rect) => Some(*rect),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{position:?}: an indicator in {cell:?}"));
            match position {
                PanelPosition::Bottom => assert_eq!((indicator.loc.y, indicator.size.h), (42, 2)),
                PanelPosition::Top => assert_eq!((indicator.loc.y, indicator.size.h), (2, 2)),
                PanelPosition::Left => assert_eq!((indicator.loc.x, indicator.size.w), (2, 2)),
                PanelPosition::Right => assert_eq!((indicator.loc.x, indicator.size.w), (42, 2)),
            }
            // The workspace pills run along the bar, each inside the pills' place.
            let pills = laid.place(Slot::Pills).expect("the pills").rect;
            if position.vertical() {
                assert!(pills.size.h > pills.size.w, "{position:?}: {pills:?}");
            } else {
                assert!(pills.size.w > pills.size.h, "{position:?}: {pills:?}");
            }
        }
    }

    /// The whole compositor: on every edge, docked and floating, at 1 and at 1.5, the bar's card
    /// is where its shape says, the windows keep off its strip, its buttons are inside it in the
    /// order of the row, and a popup, the launcher and a tooltip open beside it, away from the
    /// output's edge, inside the output and off the strip.
    #[test]
    fn the_bar_and_what_it_opens_are_right_on_every_edge() {
        use crate::{
            config::parse,
            input::seat_tests::Watchdog,
            panel::{
                component::PopupId,
                config::PanelPosition,
                host::place::beside_bar,
                testkit::{Options, PanelHarness, TestOutput, OUT},
            },
            ui::kit::TOOLTIP_DELAY,
        };

        let apart = |a: Rect, b: Rect| a.intersection(b).is_none_or(|common| common.size.is_empty());
        for position in PanelPosition::ALL {
            for (floating, scale) in [(false, 1.0), (true, 1.0), (true, 1.5)] {
                let config = parse(&format!(
                    "[panel]\nposition = \"{}\"\nfloating = {floating}\n",
                    position.as_str()
                ))
                .unwrap();
                let Some(mut h) = PanelHarness::with(Options {
                    outputs: vec![TestOutput::new(OUT, (1280, 720), scale)],
                    config,
                    ..Options::default()
                }) else {
                    return;
                };
                let _watchdog = Watchdog::new("the bar on every edge");
                let what = format!("{position:?} floating={floating} scale={scale}");
                h.set_wall_clock(fixtures::UNIX_MS, 0);

                // The card and the strip are the shape's, and the windows get the rest.
                let bounds = rect(0, 0, 1280, 720);
                let shape = h.state.panel.theme.bar_shape();
                assert_eq!(shape.edge, position, "{what}");
                let strip = shape.strip(bounds);
                let bar = h.state.panel.host.bar(OUT).expect("a bar");
                let _ = h.anchors();
                let card = h.state.panel.host.rect(bar).expect("the bar is placed");
                assert_eq!(card, shape.card(strip), "{what}");
                assert_eq!(
                    if position.vertical() { card.size.w } else { card.size.h },
                    46,
                    "{what}: the bar's thickness"
                );
                let output = h.state.space.outputs().next().cloned().expect("the output");
                assert_eq!(h.state.work_area(&output), Some(beside_bar(bounds, Some(strip))), "{what}");

                // The buttons: inside the card, across all of it, in the row's order along it.
                let keys = ["launcher", "notifications", "mixer", "clock"];
                let rects: Vec<Rect> = keys.iter().map(|key| h.anchor(key).1.rect).collect();
                for (key, r) in keys.iter().zip(&rects) {
                    assert!(card.contains_rect(*r), "{what}: {key} at {r:?} in {card:?}");
                    if position.vertical() {
                        assert_eq!((r.loc.x, r.size.w), (card.loc.x, card.size.w), "{what}: {key}");
                    } else {
                        assert_eq!((r.loc.y, r.size.h), (card.loc.y, card.size.h), "{what}: {key}");
                    }
                }
                for pair in rects.windows(2) {
                    if position.vertical() {
                        assert!(pair[0].loc.y + pair[0].size.h <= pair[1].loc.y, "{what}: {rects:?}");
                    } else {
                        assert!(pair[0].loc.x + pair[0].size.w <= pair[1].loc.x, "{what}: {rects:?}");
                    }
                }
                let clock = rects[3];
                assert_eq!(
                    h.anchor("clock").1.label.as_deref(),
                    Some("14:05"),
                    "{what}: the clock's label is its whole text, stacked or not"
                );

                // The calendar: 5 px from the card, on the side away from the output's edge.
                h.click("clock");
                let open = h.state.panel.ui.popup.as_ref().map(|open| (open.popup.id(), open.id));
                let Some((PopupId::Calendar, calendar)) = open else {
                    panic!("{what}: the calendar is open, not {open:?}");
                };
                let _ = h.anchors();
                let popup = h.state.panel.host.rect(calendar).expect("the calendar is placed");
                assert!(bounds.contains_rect(popup), "{what}: {popup:?}");
                assert!(apart(popup, strip), "{what}: {popup:?} off {strip:?}");
                match position {
                    PanelPosition::Bottom => assert_eq!(popup.loc.y + popup.size.h, card.loc.y - 5, "{what}"),
                    PanelPosition::Top => assert_eq!(popup.loc.y, card.loc.y + card.size.h + 5, "{what}"),
                    PanelPosition::Left => assert_eq!(popup.loc.x, card.loc.x + card.size.w + 5, "{what}"),
                    PanelPosition::Right => assert_eq!(popup.loc.x + popup.size.w, card.loc.x - 5, "{what}"),
                }
                // Along the bar it is centred on the clock where there is room, else slid in.
                if position.vertical() {
                    assert!(popup.loc.y + popup.size.h <= 720 - 8 && popup.loc.y >= 8, "{what}");
                    assert!(popup.loc.y <= clock.loc.y + clock.size.h, "{what}: beside the clock");
                } else {
                    assert!(popup.loc.x + popup.size.w <= 1280 - 8 && popup.loc.x >= 8, "{what}");
                }

                // The launcher: its corner at its button, beside the bar.
                h.click("launcher");
                let open = h.state.panel.ui.popup.as_ref().map(|open| (open.popup.id(), open.id));
                let Some((PopupId::Launcher, launcher)) = open else {
                    panic!("{what}: the launcher is open, not {open:?}");
                };
                let _ = h.anchors();
                let popup = h.state.panel.host.rect(launcher).expect("the launcher is placed");
                assert!(bounds.contains_rect(popup) && apart(popup, strip), "{what}: {popup:?}");
                match position {
                    PanelPosition::Bottom => assert_eq!(popup.loc.y + popup.size.h, card.loc.y - 5, "{what}"),
                    PanelPosition::Top => assert_eq!(popup.loc.y, card.loc.y + card.size.h + 5, "{what}"),
                    PanelPosition::Left => assert_eq!(popup.loc.x, card.loc.x + card.size.w + 5, "{what}"),
                    PanelPosition::Right => assert_eq!(popup.loc.x + popup.size.w, card.loc.x - 5, "{what}"),
                }
                h.click("launcher");
                assert!(h.state.panel.ui.popup.is_none(), "{what}: closed again");

                // A tooltip: beside the bar too.
                h.hover("clock", TOOLTIP_DELAY + Duration::from_millis(50));
                let tooltip = h.anchor("tooltip").1.rect;
                assert!(bounds.contains_rect(tooltip) && apart(tooltip, strip), "{what}: {tooltip:?}");
                match position {
                    PanelPosition::Bottom => assert_eq!(tooltip.loc.y + tooltip.size.h, card.loc.y - 5, "{what}"),
                    PanelPosition::Top => assert_eq!(tooltip.loc.y, card.loc.y + card.size.h + 5, "{what}"),
                    PanelPosition::Left => assert_eq!(tooltip.loc.x, card.loc.x + card.size.w + 5, "{what}"),
                    PanelPosition::Right => assert_eq!(tooltip.loc.x + tooltip.size.w, card.loc.x - 5, "{what}"),
                }
            }
        }
    }

    /// A reload moves the bar: an open popup closes, the items are laid out again along the new
    /// edge (a column's are stacked), the windows' area follows, and back again.
    #[test]
    fn a_reload_moves_the_bar_to_another_edge() {
        use crate::{
            config::parse,
            input::seat_tests::Watchdog,
            panel::testkit::{Options, PanelHarness, OUT},
        };

        let config = |position: &str| {
            let mut config = parse(&format!("[panel]\nposition = \"{position}\"\nfloating = false\n")).unwrap();
            config.general.panel = true;
            config
        };
        let bottom = config("bottom");
        let Some(mut h) = PanelHarness::with(Options {
            config: bottom.clone(),
            ..Options::default()
        }) else {
            return;
        };
        let _watchdog = Watchdog::new("the bar moved by a reload");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        let output = h.state.space.outputs().next().cloned().expect("the output");
        let bar = h.state.panel.host.bar(OUT).expect("a bar");
        let (launcher, clock) = (h.anchor("launcher").1.rect, h.anchor("clock").1.rect);
        assert!(launcher.loc.x < clock.loc.x && launcher.loc.y == clock.loc.y);
        assert_eq!(h.state.panel.host.rect(bar), Some(rect(0, 674, 1280, 46)));
        h.click("clock");
        assert!(h.state.panel.ui.popup.is_some());

        let right = config("right");
        h.state.apply_panel_config(&bottom, &right);
        h.turn();
        assert!(h.state.panel.ui.popup.is_none(), "what was open beside the old bar closed");
        let (launcher, clock) = (h.anchor("launcher").1.rect, h.anchor("clock").1.rect);
        assert_eq!(h.state.panel.host.bar(OUT), Some(bar), "the same bar, moved");
        assert_eq!(h.state.panel.host.rect(bar), Some(rect(1234, 0, 46, 720)));
        assert!(launcher.loc.y < clock.loc.y, "the launcher over the clock: {launcher:?} {clock:?}");
        assert_eq!((launcher.loc.x, launcher.size.w), (1234, 46));
        assert_eq!((clock.loc.x, clock.size.w), (1234, 46));
        assert_eq!(clock.loc.y + clock.size.h, 720 - EDGE);
        assert_eq!(h.state.work_area(&output), Some(rect(0, 0, 1234, 720)));
        // The calendar now opens to the bar's left.
        h.click("clock");
        let calendar = h.state.panel.ui.popup.as_ref().map(|open| open.id).expect("the calendar");
        let _ = h.anchors();
        let card = h.state.panel.host.rect(calendar).expect("placed");
        assert_eq!(card.loc.x + card.size.w, 1234 - 5);

        h.state.apply_panel_config(&right, &bottom);
        h.turn();
        let (launcher, clock) = (h.anchor("launcher").1.rect, h.anchor("clock").1.rect);
        assert!(launcher.loc.x < clock.loc.x && launcher.loc.y == clock.loc.y);
        assert_eq!(h.state.panel.host.rect(bar), Some(rect(0, 674, 1280, 46)));
        assert_eq!(h.state.work_area(&output), Some(rect(0, 0, 1280, 674)));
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
}
