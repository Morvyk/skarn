//! The opened apps (03 §6.4.1, §6.4.2; UX §3): one cell on the bar per application, holding all
//! of its windows, with the indicator of how many there are and whether one is focused; a click
//! focuses or cycles, a middle click closes, a right click opens the task menu ([`menu`]).
//!
//! # Groups
//!
//! Every window the IPC lists is a task, except those on a special workspace and those no larger
//! than 1 × 1 (a client's hidden helper toplevel); minimised ones count. Windows are grouped by
//! their lower-cased app id, else by `pid-<pid>`, else each alone as `id-<window id>` (the port's
//! keys, Q `services/Windows.qml:77-85`). A group keeps its place while it exists and a new one
//! comes last, so the bar never reshuffles under the pointer; inside a group the windows go by
//! workspace number, then left to right, then top to bottom, which is the order a click cycles
//! through them.
//!
//! # Cells
//!
//! A cell is 40 × 46 with the first window's icon at 24 px (the titlebar's icon, its own pixels
//! included: [`DeskView::icons`]). Along its bottom edge, 2 px above the screen's, the indicator:
//! a 14 × 2 accent bar for the focused app, else a 4 × 2 dot in the secondary text colour, then a
//! 2 × 2 dot for each further window up to three; all in the danger colour while one of the
//! windows wants attention. The bar's width moves over 150 ms. An app whose windows are all
//! minimised shows its icon at 60 %: the kit draws icons opaque, so a veil of the bar's colour at
//! 40 % lies over it, lifted while the cell is highlighted.
//!
//! # Pinned apps
//!
//! The pinned apps' cells come first ([`with_pinned`]). A left press on one starts a drag: moved
//! more than [`PIN_DRAG_THRESHOLD`] along the bar it follows the pointer through the other pinned
//! cells (the bar reorders as it goes) and the order is kept when the button comes up
//! (`Req::SetPinned`); a press that did not move is the cell's click.
//!
//! # Overflow
//!
//! The bar gives the cells the room it has (03 §6.1); when they do not all fit, the last slot is
//! a `…` cell whose popup ([`PopupId::TaskOverflow`]) holds the rest, three to a row, with the
//! same clicks. Only drawn cells have anchors (`task:<key>`, `task-overflow`, and the popup's
//! `task-overflow-popup`), so a test clicks what a user could.
//!
//! The component copies the helper's app catalogue (for the menu's desktop actions and **New
//! window**) when the model changes, and remembers where it drew its cells on each bar: the
//! popup and the menu open above them, and the popup holds what did not fit there.
//!
//! # The hover preview (CMP.6)
//!
//! Resting on a cell for 300 ms opens the app's preview above it ([`preview`]): its windows'
//! live pictures, the streams it plays and its players, matched to it by [`matching`]. The
//! cells' hits carry the timing ([`preview::cell_opts`]); the cells and the preview share where
//! the pointer is, so either closes the preview when the pointer has left both.

pub mod matching;
pub mod menu;
pub mod preview;

use std::{cell::RefCell, collections::BTreeMap, time::Duration};

use skarn_ipc::action::Action;
use smithay::utils::{Logical, Size};

use self::{
    menu::TaskApp,
    preview::{Media, SharedHover, TaskPreview},
};
use super::{
    bar::{BarItem, Slot, SlotPlace, TASK_GAP, TASK_WIDTH},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    config::PanelPosition,
    core::model::PanelModel,
    desk::{DeskView, TaskWindow},
    host::{AnchorSpec, AnchorState, MouseButton},
    theme::{PanelText, PanelTheme},
};
use crate::{
    decor::{icons::ProtocolIcon, IconSource, Rgba},
    ui::kit::{
        faded,
        layout::LayoutCx,
        measure::TextMeasure,
        rect,
        time::{AnimState, Motion},
        widget_id,
        widgets::{
            menu::MenuOutcome,
            row::{panel_button, panel_button_anim, ButtonContent, Label, PanelButton},
            Ctx,
        },
        Frame, HitOpts, Rect, WidgetId,
    },
};

/// A task's icon.
pub const TASK_ICON: i32 = 24;
/// How far (logical pixels) a pinned cell is dragged before it moves rather than clicks.
pub const PIN_DRAG_THRESHOLD: f64 = 6.0;

/// A pinned app's cell dragged along the bar: its app, where the drag started and where its cell
/// was then (bar-local, along the bar: x in a row, y in a column), and whether it went past the
/// threshold.
#[derive(Clone, Debug)]
struct PinDrag {
    app: skarn_panel_proto::panel::AppId,
    origin: f64,
    cell_x: i32,
    moved: bool,
}
/// The indicator: its height, its distance from the screen's edge, the focused app's bar, the
/// others' dot, a further window's dot and the gap between them; at most this many further
/// windows are shown.
const INDICATOR_HEIGHT: i32 = 2;
const INDICATOR_LIFT: i32 = 2;
const FOCUSED_WIDTH: f32 = 14.0;
const UNFOCUSED_WIDTH: f32 = 4.0;
const EXTRA_DOT: i32 = 2;
const EXTRA_GAP: i32 = 2;
const MAX_EXTRA_DOTS: usize = 3;
/// What an app whose windows are all minimised is drawn at.
const MINIMISED_OPACITY: f32 = 0.6;
/// The overflow popup: columns, its padding, and its corner radius.
const OVERFLOW_COLUMNS: usize = 3;
const OVERFLOW_PADDING: i32 = 4;
const OVERFLOW_RADIUS: f32 = 6.0;

/// A cell's parts beyond the button's own.
const PART_INDICATOR: u8 = 16;
const PART_EXTRA: u8 = 17;
const PART_VEIL: u8 = 24;

/// The `…` cell and the overflow popup's card.
pub const OVERFLOW: WidgetId = widget_id("bar/task-overflow");
const OVERFLOW_CARD: WidgetId = widget_id("tasks/overflow/card");
/// The `…` cell's label.
const ELLIPSIS: &str = "…";

/// The group key of `window` (03 §6.4.1): its app id in lower case, else its pid, else itself.
pub fn app_key(window: &TaskWindow) -> String {
    let app_id = window.app_id.trim();
    if !app_id.is_empty() {
        app_id.to_lowercase()
    } else if let Some(pid) = window.pid {
        format!("pid-{pid}")
    } else {
        format!("id-{}", window.id)
    }
}

/// Whether `window` is a task: not on a special workspace, larger than 1 × 1 (Q
/// `services/Windows.qml:71-75`).
pub fn listed(window: &TaskWindow, desk: &DeskView) -> bool {
    let special = window.workspace.as_deref().is_some_and(|id| {
        desk.workspaces
            .iter()
            .any(|workspace| workspace.id == id && workspace.special)
    });
    !special && window.geometry.width > 1 && window.geometry.height > 1
}

/// The icon of `window` as the opened apps show it: the one its titlebar draws
/// ([`DeskView::icons`]), and for a window nothing gives an icon the mark of the protocol it
/// speaks, Wayland's or X11's ([`ProtocolIcon`]): a cell is told by its icon alone, and an empty
/// one says nothing.
pub fn window_icon(window: &TaskWindow, desk: &DeskView) -> IconSource {
    let source = desk.icons.get(&window.id).cloned().unwrap_or_else(|| IconSource {
        name: window.icon.name.clone(),
        app_id: window.app_id.clone(),
        sandbox_app_id: window.sandbox.as_ref().and_then(|sandbox| sandbox.app_id.clone()),
        ..IconSource::default()
    });
    IconSource {
        fallback: Some(ProtocolIcon::of_window(window.xwayland)),
        ..source
    }
}

/// The widget of the cell of the group `key`.
pub fn task_widget(key: &str) -> WidgetId {
    widget_id(&format!("bar/task/{key}"))
}

/// One application's windows, as its cell shows them.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskGroup {
    pub key: String,
    /// By workspace number, then x, then y: the order a click cycles through. Empty for a pinned
    /// app that is not running.
    pub windows: Vec<TaskWindow>,
    /// The pinned app this group is ([`with_pinned`]), running or not.
    pub pinned: Option<TaskApp>,
}

impl TaskGroup {
    /// Its cell's widget.
    pub fn widget(&self) -> WidgetId {
        task_widget(&self.key)
    }

    /// Its window that is the active one, if any: the app is focused.
    pub fn active<'a>(&'a self, desk: &DeskView) -> Option<&'a TaskWindow> {
        let active = desk.active_window.as_deref()?;
        self.windows.iter().find(|window| window.id == active)
    }

    /// The window focused last (the highest focus stamp; the newest of those never focused).
    pub fn latest(&self) -> Option<&TaskWindow> {
        self.windows
            .iter()
            .max_by_key(|window| (window.focus_seq, window.created_seq))
    }

    /// The window an action on the app that takes one window is about (the menu's
    /// **Fullscreen**): the active one, else the one focused last.
    pub fn current(&self) -> Option<&TaskWindow> {
        self.windows.iter().find(|window| window.focused).or_else(|| self.latest())
    }

    /// Whether one of its windows wants attention.
    pub fn urgent(&self) -> bool {
        self.windows.iter().any(|window| window.urgent)
    }

    /// Whether every window of it is minimised.
    pub fn minimised(&self) -> bool {
        !self.windows.is_empty() && self.windows.iter().all(|window| window.minimized)
    }

    /// The pid Force kill needs: the first window's that has one.
    pub fn pid(&self) -> Option<u32> {
        self.windows.iter().find_map(|window| window.pid)
    }

    /// The icon its cell shows: its first window's, as that window's titlebar draws it; a pinned
    /// app that is not running, its desktop entry's.
    pub fn icon(&self, desk: &DeskView) -> IconSource {
        let Some(first) = self.windows.first() else {
            return self.pinned.as_ref().map_or_else(IconSource::default, |app| IconSource {
                name: match &app.icon {
                    skarn_panel_proto::panel::IconRef::Name(name) => Some(name.clone()),
                    _ => None,
                },
                app_id: app.id.0.clone(),
                ..IconSource::default()
            });
        };
        window_icon(first, desk)
    }

    /// What a click with `button` on its cell asks for (03 §6.4.2, C14): the left button focuses
    /// the window focused last, or the next one when the app is focused (a focused window that
    /// is minimised is restored by `focus-window`); the middle one closes the active window, else
    /// the one focused last; the right one is the menu's ([`Tasks`]).
    pub fn click(&self, desk: &DeskView, button: MouseButton) -> Vec<Intent> {
        // A pinned app that is not running: the left and middle buttons start it.
        if self.windows.is_empty() {
            return match (&self.pinned, button) {
                (Some(app), MouseButton::Left | MouseButton::Middle) => vec![Intent::Launch {
                    app: app.id.clone(),
                    action: None,
                }],
                _ => Vec::new(),
            };
        }
        let target = match button {
            MouseButton::Left => match self.active(desk) {
                Some(active) => {
                    let at = self
                        .windows
                        .iter()
                        .position(|window| window.id == active.id)
                        .unwrap_or(0);
                    self.windows.get((at + 1) % self.windows.len())
                }
                None => self.latest(),
            },
            MouseButton::Middle => self.active(desk).or_else(|| self.latest()),
            MouseButton::Right => None,
        };
        let Some(target) = target else {
            return Vec::new();
        };
        let id = Some(target.id.clone());
        vec![Intent::Action(match button {
            MouseButton::Middle => Action::CloseWindow { id },
            _ => Action::FocusWindow {
                id,
                app_id: None,
                title: None,
                raise: true,
                warp_pointer: false,
            },
        })]
    }
}

/// The groups of `desk` in the bar's order: those `order` names in its order, then any it does
/// not name in the order their first windows were listed.
pub fn groups(desk: &DeskView, order: &[String]) -> Vec<TaskGroup> {
    let number = |window: &TaskWindow| {
        window
            .workspace
            .as_deref()
            .and_then(|id| desk.workspaces.iter().find(|workspace| workspace.id == id))
            .and_then(|workspace| workspace.number)
            .unwrap_or(u32::MAX)
    };
    let mut groups: Vec<TaskGroup> = Vec::new();
    for window in desk.windows.iter().filter(|window| listed(window, desk)) {
        let key = app_key(window);
        match groups.iter_mut().find(|group| group.key == key) {
            Some(group) => group.windows.push(window.clone()),
            None => groups.push(TaskGroup {
                key,
                windows: vec![window.clone()],
                pinned: None,
            }),
        }
    }
    for group in &mut groups {
        group
            .windows
            .sort_by_key(|window| (number(window), window.geometry.x, window.geometry.y));
    }
    // Stable: the groups `order` does not know keep their listing order, after the rest.
    groups.sort_by_key(|group| order.iter().position(|key| *key == group.key).unwrap_or(usize::MAX));
    groups
}

/// `groups` with the `pinned` apps first, in their order: a running group whose desktop entry is a
/// pinned app ([`menu::entry`]) takes its pinned place, a pinned app that is not running gets an
/// empty group (`pin:<desktop id>`) that starts it; the other groups follow as they were.
pub fn with_pinned(groups: Vec<TaskGroup>, pinned: &[TaskApp]) -> Vec<TaskGroup> {
    if pinned.is_empty() {
        return groups;
    }
    let mut rest = groups;
    let mut first = Vec::with_capacity(pinned.len());
    for app in pinned {
        let running = rest
            .iter()
            .position(|group| menu::entry(group, std::slice::from_ref(app)).is_some());
        let mut group = match running {
            Some(at) => rest.remove(at),
            None => TaskGroup {
                key: format!("pin:{}", app.id.0),
                windows: Vec::new(),
                pinned: None,
            },
        };
        group.pinned = Some(app.clone());
        first.push(group);
    }
    first.extend(rest);
    first
}

/// `order` brought up to `desk`: the groups gone leave, the ones still there keep their places,
/// new ones come last (Q `services/Windows.qml:86-90`).
pub fn next_order(order: &[String], desk: &DeskView) -> Vec<String> {
    groups(desk, order).into_iter().map(|group| group.key).collect()
}

/// What a cell shows, to tell whether a change of the desk changed the bar.
#[derive(Clone, Debug, PartialEq)]
struct CellView {
    key: String,
    windows: Vec<String>,
    focused: bool,
    urgent: bool,
    minimised: bool,
    icon: IconSource,
}

impl CellView {
    fn of(group: &TaskGroup, desk: &DeskView) -> CellView {
        CellView {
            key: group.key.clone(),
            windows: group.windows.iter().map(|window| window.id.clone()).collect(),
            focused: group.active(desk).is_some(),
            urgent: group.urgent(),
            minimised: group.minimised(),
            icon: group.icon(desk),
        }
    }
}

/// Where the cells of one bar were drawn (bar-local), and what did not fit.
#[derive(Clone, Debug, Default, PartialEq)]
struct Placed {
    /// Where the bar's card is on the output, to put its rectangles there.
    bar: Rect,
    cells: Vec<(String, Rect)>,
    overflow: Option<Rect>,
    hidden: Vec<String>,
}

/// The bar's card on `cx.output`: the strip along the bar's edge (what the host placed) less
/// the floating bar's margins.
fn bar_card(cx: &Cx<'_>) -> Rect {
    // A flat bar (under a maximized window) has no margin; the card is the whole strip.
    let flat = cx.desk.output(cx.output).is_some_and(|output| output.bar_flat);
    let shape = cx.theme.bar_shape().flattened(if flat { 1.0 } else { 0.0 });
    let (w, h) = cx.desk.output(cx.output).map_or((0, 0), |output| {
        (output.logical.size.w, output.logical.size.h)
    });
    shape.card(shape.strip(rect(0, 0, w, h)))
}

/// `r` on the bar of `cx.output` (bar-local) in the output's coordinates, `bar` being the bar's
/// card ([`bar_card`]).
fn on_output(r: Rect, bar: Rect) -> Rect {
    rect(r.loc.x + bar.loc.x, r.loc.y + bar.loc.y, r.size.w, r.size.h)
}

/// Draws the cell of `group` in `r`: its button with the icon, the veil of a minimised app, and
/// the indicator (see the module documentation). `anim` tweens the highlight and the indicator's
/// width (the bar's); without it they jump (the overflow popup's). `edge` is the side of the
/// cell the indicator is on: the output's edge the bar is along, the bottom in the overflow
/// popup.
#[allow(clippy::too_many_arguments)]
fn draw_cell(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    anim: Option<&mut AnimState>,
    now: Duration,
    theme: &PanelTheme,
    back: Rgba,
    desk: &DeskView,
    group: &TaskGroup,
    r: Rect,
    open: bool,
    opts: HitOpts,
    edge: PanelPosition,
) {
    let id = group.widget();
    let mut button = PanelButton {
        open,
        opts,
        vertical: edge.vertical(),
        ..PanelButton::default()
    };
    let focused = group.active(desk).is_some();
    let target = if focused { FOCUSED_WIDTH } else { UNFOCUSED_WIDTH };
    let width = match anim {
        Some(anim) => {
            button.level = Some(panel_button_anim(anim, ctx, id, &button, now));
            anim.value((id, PART_INDICATOR), target, Motion::INDICATOR, now)
        }
        None => target,
    };
    let icon = group.icon(desk);
    panel_button(
        frame,
        ctx,
        id,
        r,
        &ButtonContent::Icon {
            source: &icon,
            size: TASK_ICON,
        },
        &button,
    );
    let highlighted = open || ctx.state.hover == Some(id) || ctx.state.pressed == Some(id);
    if group.minimised() && !highlighted {
        let middle_y = r.loc.y + r.size.h / 2;
        let at = rect(
            r.loc.x + (r.size.w - TASK_ICON) / 2,
            middle_y - TASK_ICON / 2,
            TASK_ICON,
            TASK_ICON,
        );
        frame.fill(
            (id, PART_VEIL),
            at,
            faded(back.with_alpha(255), 1.0 - MINIMISED_OPACITY),
            [0.0; 4],
        );
    }

    let colour = if group.urgent() {
        theme.negative
    } else if focused {
        theme.accent
    } else {
        theme.subtext
    };
    let width = width.round().max(1.0) as i32;
    let extra = group.windows.len().saturating_sub(1).min(MAX_EXTRA_DOTS);
    let total = width + extra as i32 * (EXTRA_GAP + EXTRA_DOT);
    let round = [INDICATOR_HEIGHT as f32 / 2.0; 4];
    // The indicator runs along the bar, `INDICATOR_LIFT` from the output's edge: a piece `len`
    // long that starts `at` along the cell.
    let (along, across) = if edge.vertical() {
        (r.loc.y + (r.size.h - total) / 2, r.loc.x)
    } else {
        (r.loc.x + (r.size.w - total) / 2, r.loc.y)
    };
    let thick = if edge.vertical() { r.size.w } else { r.size.h };
    let lifted = match edge {
        PanelPosition::Bottom | PanelPosition::Right => across + thick - INDICATOR_LIFT - INDICATOR_HEIGHT,
        PanelPosition::Top | PanelPosition::Left => across + INDICATOR_LIFT,
    };
    let piece = |at: i32, len: i32| {
        if edge.vertical() {
            rect(lifted, at, INDICATOR_HEIGHT, len)
        } else {
            rect(at, lifted, len, INDICATOR_HEIGHT)
        }
    };
    let mut at = along;
    frame.fill((id, PART_INDICATOR), piece(at, width), colour, round);
    at += width;
    for n in 0..extra {
        at += EXTRA_GAP;
        frame.fill((id, PART_EXTRA + n as u8), piece(at, EXTRA_DOT), colour, round);
        at += EXTRA_DOT;
    }
}

/// The opened apps' component (see the module documentation).
#[derive(Debug, Default)]
pub struct Tasks {
    /// The groups' keys in the bar's order.
    order: Vec<String>,
    /// What the cells showed at the last look.
    shown: Vec<CellView>,
    /// The helper's app catalogue, as far as the menu needs it.
    apps: Vec<TaskApp>,
    /// Where the cells were drawn on each output's bar at its last layout.
    placed: RefCell<BTreeMap<String, Placed>>,
    /// Where the pointer is, shared with the open preview (CMP.6).
    hover: SharedHover,
    /// The helper's streams and players, for the previews (CMP.6).
    media: Media,
    /// The group whose task menu is open: no preview opens meanwhile (CMP.6).
    menu_open: Option<String>,
    /// The apps pinned to the bar, in their order (the helper's `Prefs`).
    pinned: Vec<skarn_panel_proto::panel::AppId>,
    /// A pinned cell being dragged to another place.
    pin_drag: Option<PinDrag>,
}

impl Tasks {
    /// The groups in the bar's order: the pinned apps first ([`with_pinned`]).
    pub fn groups(&self, desk: &DeskView) -> Vec<TaskGroup> {
        with_pinned(groups(desk, &self.order), &self.pinned_apps())
    }

    /// The pinned apps the catalogue has, in their order.
    fn pinned_apps(&self) -> Vec<TaskApp> {
        self.pinned
            .iter()
            .filter_map(|id| self.apps.iter().find(|app| app.id == *id).cloned())
            .collect()
    }

    /// Brings the order and the cells' views up to `world`'s desk: whether the bar shows
    /// something else.
    fn refresh(&mut self, world: &World) -> bool {
        self.order = next_order(&self.order, &world.desk);
        let shown: Vec<CellView> = self
            .groups(&world.desk)
            .iter()
            .map(|group| CellView::of(group, &world.desk))
            .collect();
        let changed = shown != self.shown;
        self.shown = shown;
        changed
    }

    /// The task menu of group `key` above `anchor` (output-local), the open popup (a preview,
    /// the overflow) closed first.
    fn menu_intents(&self, cx: &Cx<'_>, group: &TaskGroup, anchor: Rect) -> Vec<Intent> {
        let entry = group.pinned.as_ref().or_else(|| menu::entry(group, &self.apps));
        vec![
            Intent::ClosePopup,
            Intent::Menu {
                owner: PopupId::TaskMenu(group.key.clone()),
                model: menu::model(group, entry),
                output: cx.output.to_owned(),
                anchor,
            },
        ]
    }
}

impl Tasks {
    /// Whether the open popup on `cx.output`'s bar is a cell's preview.
    fn preview_shown(&self, cx: &Cx<'_>) -> bool {
        cx.open
            .is_some_and(|open| open != OVERFLOW && self.order.iter().any(|key| task_widget(key) == open))
    }

    /// The pointer came onto cell `widget` (after [`preview::PREVIEW_DELAY`], or at once while a
    /// preview shows) or left it ([`preview::PREVIEW_GRACE`] ago): its preview opens, replacing
    /// another cell's, unless another popup or the task menu is open; it closes once the pointer
    /// is on neither the cell nor the card (see the module documentation).
    fn cell_hovered(&mut self, cx: &Cx<'_>, widget: WidgetId, how: &PanelActivation) -> Vec<Intent> {
        // A pinned app that is not running has nothing to preview.
        let Some(key) = self.order.iter().find(|key| task_widget(key) == widget).cloned() else {
            return Vec::new();
        };
        let mut hover = self.hover.borrow_mut();
        match how {
            PanelActivation::HoverEnter => {
                hover.cell = Some(key.clone());
                let free = cx.open.is_none() || self.preview_shown(cx);
                if !free || self.menu_open.is_some() || cx.open == Some(widget) {
                    return Vec::new();
                }
                vec![Intent::TogglePopup {
                    id: PopupId::TaskPreview(key),
                    output: cx.output.to_owned(),
                }]
            }
            PanelActivation::HoverLeave => {
                if hover.cell.as_deref() == Some(key.as_str()) {
                    hover.cell = None;
                }
                let shown = cx.open == Some(widget);
                if shown && hover.card.is_empty() && hover.cell.is_none() {
                    vec![Intent::ClosePopup]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }
}

impl Tasks {
    /// A drag of pinned cell `widget` (see the module documentation).
    fn pin_dragged(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let groups = self.groups(cx.desk);
        let placed = self.placed.borrow().get(cx.output).cloned().unwrap_or_default();
        let cell_of = |key: &str| placed.cells.iter().find(|(placed, _)| placed == key).map(|(_, r)| *r);
        // Along the bar: a cell's start and length, and the pointer's place in the cell.
        let vertical = cx.theme.bar_vertical();
        let span = |r: &Rect| if vertical { (r.loc.y, r.size.h) } else { (r.loc.x, r.size.w) };
        let how = match how {
            PanelActivation::DragStart { x, y } if vertical => PanelActivation::DragStart { x: y, y: x },
            PanelActivation::DragMove { x, y } if vertical => PanelActivation::DragMove { x: y, y: x },
            how => how,
        };
        match how {
            PanelActivation::DragStart { x, .. } => {
                let Some(group) = groups.iter().find(|group| group.widget() == widget) else {
                    return Vec::new();
                };
                let (Some(app), Some(cell)) = (group.pinned.as_ref(), cell_of(&group.key)) else {
                    return Vec::new();
                };
                let start = span(&cell).0;
                self.pin_drag = Some(PinDrag {
                    app: app.id.clone(),
                    origin: f64::from(start) + x,
                    cell_x: start,
                    moved: false,
                });
                Vec::new()
            }
            PanelActivation::DragMove { x, .. } => {
                let Some(drag) = self.pin_drag.as_mut() else {
                    return Vec::new();
                };
                let at = f64::from(drag.cell_x) + x;
                if !drag.moved && (at - drag.origin).abs() < PIN_DRAG_THRESHOLD {
                    return Vec::new();
                }
                drag.moved = true;
                let app = drag.app.clone();
                // The pinned cell under the pointer (or the nearest one) takes the dragged app.
                let slots: Vec<(usize, Rect)> = groups
                    .iter()
                    .filter(|group| group.pinned.is_some())
                    .enumerate()
                    .filter_map(|(n, group)| Some((n, cell_of(&group.key)?)))
                    .collect();
                let target = slots
                    .iter()
                    .min_by(|(_, a), (_, b)| {
                        let distance = |r: &Rect| {
                            let (start, len) = span(r);
                            (f64::from(start) + f64::from(len) / 2.0 - at).abs()
                        };
                        distance(a).total_cmp(&distance(b))
                    })
                    .map(|(n, _)| *n);
                let pinned_now: Vec<_> = groups.iter().filter_map(|group| group.pinned.as_ref()).map(|app| app.id.clone()).collect();
                let (Some(target), Some(from)) = (target, pinned_now.iter().position(|id| *id == app)) else {
                    return Vec::new();
                };
                if target != from {
                    let mut order = pinned_now;
                    let moving = order.remove(from);
                    order.insert(target, moving);
                    // The pinned apps the catalogue does not have keep their places at the end.
                    let rest: Vec<_> = self.pinned.iter().filter(|id| !order.contains(id)).cloned().collect();
                    order.extend(rest);
                    self.pinned = order;
                }
                Vec::new()
            }
            PanelActivation::DragEnd => {
                let Some(drag) = self.pin_drag.take() else {
                    return Vec::new();
                };
                if drag.moved {
                    return vec![Intent::Helper {
                        body: skarn_panel_proto::panel::Req::SetPinned {
                            apps: self.pinned.clone(),
                        },
                        target: super::core::ReplyTarget::None,
                    }];
                }
                // Pressed and let go without moving: the cell's click.
                match groups.into_iter().find(|group| group.widget() == widget) {
                    Some(group) => group.click(cx.desk, MouseButton::Left),
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }
}

impl Component for Tasks {
    fn slot(&self) -> Slot {
        Slot::Tasks
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        Some(BarItem::Cells {
            count: self.groups(cx.desk).len(),
            width: TASK_WIDTH,
            gap: TASK_GAP,
        })
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let groups = self.groups(cx.desk);
        // While a preview shows on this bar, another cell's opens at once (CMP.6).
        let opts = preview::cell_opts(self.preview_shown(cx));
        let ctx = Ctx {
            theme: paint.kit,
            state: paint.state,
        };
        let mut placed = Placed {
            bar: bar_card(cx),
            ..Placed::default()
        };
        for (group, r) in groups.iter().zip(&place.cells) {
            let open = cx.open == Some(group.widget());
            draw_cell(
                paint.frame,
                &ctx,
                Some(&mut *paint.anim),
                paint.now,
                cx.theme,
                cx.theme.bar,
                cx.desk,
                group,
                *r,
                open,
                opts,
                cx.theme.bar_edge,
            );
            if group.pinned.is_some() {
                // A pinned cell is dragged to another place among them.
                paint.frame.drag_only(group.widget(), *r);
            }
            placed.cells.push((group.key.clone(), *r));
        }
        if let Some(r) = place.overflow {
            let mut button = PanelButton {
                open: cx.open == Some(OVERFLOW),
                vertical: paint.vertical,
                ..PanelButton::default()
            };
            button.level = Some(panel_button_anim(paint.anim, &ctx, OVERFLOW, &button, paint.now));
            let label = Label::new(ELLIPSIS, cx.theme.font(PanelText::Strong));
            panel_button(paint.frame, &ctx, OVERFLOW, r, &ButtonContent::Text(label), &button);
            placed.overflow = Some(r);
            placed.hidden = groups
                .iter()
                .skip(place.cells.len())
                .map(|group| group.key.clone())
                .collect();
        }
        self.placed.borrow_mut().insert(cx.output.to_owned(), placed);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        // The host leaves out the cells its frame does not draw: those in the overflow.
        let mut anchors: Vec<AnchorSpec> = self
            .groups(cx.desk)
            .iter()
            .map(|group| {
                AnchorSpec::widget(format!("task:{}", group.key), group.widget()).state(AnchorState {
                    open: cx.open == Some(group.widget()),
                    selected: group.active(cx.desk).is_some(),
                    ..AnchorState::default()
                })
            })
            .collect();
        anchors.push(AnchorSpec::widget("task-overflow", OVERFLOW).state(AnchorState {
            open: cx.open == Some(OVERFLOW),
            ..AnchorState::default()
        }));
        anchors
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == OVERFLOW
            || self.order.iter().any(|key| task_widget(key) == widget)
            || self
                .pinned
                .iter()
                .any(|app| task_widget(&format!("pin:{}", app.0)) == widget)
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        if matches!(how, PanelActivation::HoverEnter | PanelActivation::HoverLeave) {
            return self.cell_hovered(cx, widget, &how);
        }
        if matches!(
            how,
            PanelActivation::DragStart { .. } | PanelActivation::DragMove { .. } | PanelActivation::DragEnd
        ) {
            return self.pin_dragged(cx, widget, how);
        }
        let PanelActivation::Click { button, .. } = how else {
            return Vec::new();
        };
        if widget == OVERFLOW {
            return match button {
                MouseButton::Left => vec![Intent::TogglePopup {
                    id: PopupId::TaskOverflow,
                    output: cx.output.to_owned(),
                }],
                _ => Vec::new(),
            };
        }
        let Some(group) = self.groups(cx.desk).into_iter().find(|group| group.widget() == widget) else {
            return Vec::new();
        };
        match button {
            MouseButton::Right => {
                let placed = self.placed.borrow().get(cx.output).cloned().unwrap_or_default();
                let Some((_, r)) = placed.cells.iter().find(|(key, _)| *key == group.key) else {
                    return Vec::new();
                };
                self.menu_open = Some(group.key.clone());
                self.menu_intents(cx, &group, on_output(*r, placed.bar))
            }
            _ => group.click(cx.desk, button),
        }
    }

    fn desk_changed(&mut self, world: &World) -> bool {
        self.refresh(world)
    }

    fn config_changed(&mut self, world: &World) {
        self.refresh(world);
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        // The bar draws nothing of the catalogue: only the menu reads it, and the previews read
        // the streams and players.
        self.apps = model.apps().map(TaskApp::of).collect();
        if Media::concerned(world) {
            self.media = Media::of(model);
        }
        // The pinned apps are cells of the bar.
        let pinned = model.prefs().map(|prefs| prefs.pinned.clone()).unwrap_or_default();
        let changed = pinned != self.pinned;
        self.pinned = pinned;
        changed
    }

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if let PopupId::TaskPreview(key) = id {
            self.groups(cx.desk).iter().find(|group| group.key == *key)?;
            let preview = TaskPreview::new(
                key.clone(),
                self.order.clone(),
                self.apps.clone(),
                self.media.clone(),
                self.hover.clone(),
            );
            return Some(Box::new(preview));
        }
        if *id != PopupId::TaskOverflow {
            return None;
        }
        let placed = self.placed.borrow().get(cx.output).cloned()?;
        let anchor = on_output(placed.overflow?, placed.bar);
        (!placed.hidden.is_empty()).then(|| {
            Box::new(OverflowPopup {
                keys: placed.hidden,
                apps: self.apps.clone(),
                pinned: self.pinned_apps(),
                anchor,
            }) as Box<dyn PanelPopup>
        })
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        match id {
            PopupId::TaskOverflow => Some(OVERFLOW),
            PopupId::TaskMenu(key) | PopupId::TaskPreview(key) => Some(task_widget(key)),
            _ => None,
        }
    }

    fn menu_outcome(&mut self, owner: &PopupId, outcome: MenuOutcome, cx: &Cx<'_>) -> Vec<Intent> {
        let PopupId::TaskMenu(key) = owner else {
            return Vec::new();
        };
        if !matches!(outcome, MenuOutcome::Opened(_)) {
            self.menu_open = None;
        }
        let MenuOutcome::Activated(path) = outcome else {
            return Vec::new();
        };
        let Some(group) = self.groups(cx.desk).into_iter().find(|group| group.key == *key) else {
            return Vec::new();
        };
        let Some(item) = path.first() else {
            return Vec::new();
        };
        let entry = group.pinned.clone().or_else(|| menu::entry(&group, &self.apps).cloned());
        if *item == menu::PIN {
            let Some(entry) = entry else {
                return Vec::new();
            };
            let mut pinned = self.pinned.clone();
            match pinned.iter().position(|id| *id == entry.id) {
                Some(at) => {
                    pinned.remove(at);
                }
                None => pinned.push(entry.id.clone()),
            }
            // Shown at once; the helper's `Prefs` confirms it.
            self.pinned = pinned.clone();
            return vec![Intent::Helper {
                body: skarn_panel_proto::panel::Req::SetPinned { apps: pinned },
                target: super::core::ReplyTarget::None,
            }];
        }
        menu::intents(&group, entry.as_ref(), *item)
    }
}

/// The popup of the `…` cell: the groups that did not fit on the bar when it opened, three to a
/// row, with the cells' clicks. A left click on one closes it; a right click replaces it with the
/// task menu, above the `…` cell.
struct OverflowPopup {
    keys: Vec<String>,
    apps: Vec<TaskApp>,
    /// The pinned apps, so a pinned one that did not fit is there too.
    pinned: Vec<TaskApp>,
    /// The `…` cell, output-local.
    anchor: Rect,
}

impl OverflowPopup {
    /// Its groups still there, in the order they had.
    fn groups(&self, desk: &DeskView) -> Vec<TaskGroup> {
        let mut all = with_pinned(groups(desk, &self.keys), &self.pinned);
        all.retain(|group| self.keys.contains(&group.key));
        all
    }

    /// The cell of the `n`th group.
    fn cell(n: usize, bar_height: i32) -> Rect {
        let (column, row) = ((n % OVERFLOW_COLUMNS) as i32, (n / OVERFLOW_COLUMNS) as i32);
        rect(
            OVERFLOW_PADDING + column * (TASK_WIDTH + TASK_GAP),
            OVERFLOW_PADDING + row * (bar_height + TASK_GAP),
            TASK_WIDTH,
            bar_height,
        )
    }
}

/// The size of the overflow popup for `count` groups with cells `bar_height` tall.
fn overflow_size(count: usize, bar_height: i32) -> Size<i32, Logical> {
    let columns = count.clamp(1, OVERFLOW_COLUMNS) as i32;
    let rows = count.div_ceil(OVERFLOW_COLUMNS).max(1) as i32;
    (
        2 * OVERFLOW_PADDING + columns * TASK_WIDTH + (columns - 1) * TASK_GAP,
        2 * OVERFLOW_PADDING + rows * bar_height + (rows - 1) * TASK_GAP,
    )
        .into()
}

impl PanelPopup for OverflowPopup {
    fn id(&self) -> PopupId {
        PopupId::TaskOverflow
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        overflow_size(self.groups(cx.desk).len(), cx.theme.bar_height)
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let bounds = frame.bounds();
        frame.fill((OVERFLOW_CARD, 0), bounds, lcx.theme.card, [OVERFLOW_RADIUS; 4]);
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        for (n, group) in self.groups(cx.desk).iter().enumerate() {
            let r = OverflowPopup::cell(n, cx.theme.bar_height);
            draw_cell(
                &mut frame,
                &ctx,
                None,
                lcx.now,
                cx.theme,
                cx.theme.popup,
                cx.desk,
                group,
                r,
                false,
                HitOpts::default(),
                PanelPosition::Bottom,
            );
        }
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let PanelActivation::Click { button, .. } = how else {
            return Vec::new();
        };
        let Some(group) = self.groups(cx.desk).into_iter().find(|group| group.widget() == widget) else {
            return Vec::new();
        };
        match button {
            MouseButton::Right => {
                let entry = group.pinned.as_ref().or_else(|| menu::entry(&group, &self.apps));
                vec![
                    Intent::ClosePopup,
                    Intent::Menu {
                        owner: PopupId::TaskMenu(group.key.clone()),
                        model: menu::model(&group, entry),
                        output: cx.output.to_owned(),
                        anchor: self.anchor,
                    },
                ]
            }
            MouseButton::Left => {
                let mut intents = group.click(cx.desk, button);
                intents.push(Intent::ClosePopup);
                intents
            }
            MouseButton::Middle => group.click(cx.desk, button),
        }
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("task-overflow-popup")];
        anchors.extend(self.groups(cx.desk).iter().map(|group| {
            AnchorSpec::widget(format!("task:{}", group.key), group.widget()).state(AnchorState {
                selected: group.active(cx.desk).is_some(),
                ..AnchorState::default()
            })
        }));
        anchors
    }
}

#[cfg(test)]
mod tests;
