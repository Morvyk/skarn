//! Menus (02 §7.5, §12.6): a [`MenuModel`] laid out as one card per level, and [`MenuStack`],
//! the open levels of one menu on the panel's host: the task menu, the tray's D-Bus menus
//! (cascading, with checks and radio items) and the launcher's context menu (CMP.5, CMP.7,
//! CMP.8), and the dropdowns' lists ([`super::dropdown`]).
//!
//! # A level
//!
//! Rows are 30 px, separators 9 px, with 4 px above the first row and below the last. A row shows
//! a check box or radio mark and an icon (16 px) when any row of its level has one, so labels line
//! up, then its label, its shortcut right-aligned in the secondary text colour, and a chevron when
//! it opens a submenu. A level is as wide as its widest row, at least the model's `min_width` and
//! at most 480 px; a level taller than the room it gets scrolls. Disabled rows are drawn at half
//! opacity, a dangerous action's label in the danger colour. The row under the pointer, the one
//! the keyboard is on and the one whose submenu is open are highlighted; each is made of the same
//! primitives whatever its state (see [`super`]), so moving along a menu damages two rows.
//!
//! # The stack
//!
//! Every level is a popup-band surface; a submenu belongs to the level it opens from (the host
//! closes it with that level), sits to its right overlapping it by 4 px (to its left where the
//! right has no room), its first row level with the row it opens from. The menu takes the
//! keyboard as it opens; while a submenu is open the keys go to it (the host's `key_target`), and
//! back to the level under it when it closes.
//!
//! The owner (the component whose [`ShellSource`](crate::panel::host::ShellSource) fills the host's
//! surfaces) asks the stack for the size, layout and revision of the ids it [`owns`](MenuStack::owns),
//! and feeds it what the host queued for them ([`MenuInput`]); what comes back ([`MenuOutcome`]) is
//! the item chosen, a submenu opened (a D-Bus menu is told, and may answer with its model:
//! [`MenuStack::set_submenu`]), or the menu closed.
//!
//! * A submenu opens after the pointer rested on its row for 200 ms (the rows' hover delay, timed
//!   by the host), on a click, or with Right, Enter or Space; hovering another row of its level for
//!   200 ms closes it, unless the pointer went into it meanwhile, as KDE's menus do.
//! * Left closes a submenu, Escape one level at a time and the whole menu from the root.
//! * Up, Down, Home and End move along the rows, skipping separators and disabled rows (they are
//!   no focus stops); typing a letter goes to the next row whose label starts with it.
//! * A submenu whose model is not there yet (a D-Bus menu's `AboutToShow` pending) shows one
//!   disabled row "…" until the owner sets it.
//! * A click or Enter on any other enabled row chooses it and closes the menu; a click outside
//!   the menu closes it (the host's light popup grab).

// The panel's components open their menus with it (CMP.5, CMP.7, CMP.8, CMP.10).
#![cfg_attr(not(test), allow(dead_code))]

use std::time::Duration;

use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};

use super::Ctx;
use crate::{
    decor::{buttons::Glyph, IconSource},
    panel::host::{
        place::SUBMENU_OVERLAP, AnchorSpec, AnchorState, CrossAlign, Edge, Place, ShellActivation, ShellHost, ShellId,
        SurfaceSpec,
    },
    ui::{
        kit::{
            faded, layout::LayoutCx, measure::TextMeasure, rect, widget_id, Align, Axis, Frame, HitOpts, ImageKey,
            ImageStyle, Paint, Rect, ScrollArea, Shape, TextStyle, Theme, WidgetId,
        },
        UiKey,
    },
};

/// A row's height.
pub const ROW_HEIGHT: i32 = 30;
/// A separator's height: a 1 px line in the middle.
pub const SEPARATOR_HEIGHT: i32 = 9;
/// Icons and marks.
pub const MENU_ICON: i32 = 16;
/// The widest a level gets.
pub const MENU_MAX_WIDTH: i32 = 480;
/// Above the first row and below the last.
pub const MENU_PADDING: i32 = 4;
/// How long the pointer rests on a row before its submenu opens, or another row's closes.
pub const SUBMENU_DELAY: Duration = Duration::from_millis(200);
/// The label of the one row of a submenu whose model is not there yet.
pub const PENDING_LABEL: &str = "…";

/// The content's distance from the card's sides.
const SIDE: i32 = 8;
/// The highlight's distance from the card's sides.
const INSET: i32 = 4;
/// Between the mark, the icon and the label.
const GAP: i32 = 8;
/// At least between a label and its shortcut.
const SHORTCUT_GAP: i32 = 24;
/// The chevron's box.
const CHEVRON: (i32, i32) = (6, 10);
/// The card's corner radius.
const RADIUS: f32 = 6.0;
/// What disabled rows are drawn at.
const DISABLED: f32 = 0.5;

/// The card and its scroll view.
const CARD: WidgetId = widget_id("menu/card");
const SCROLL: WidgetId = widget_id("menu/scroll");

/// A row's parts.
const PART_HIGHLIGHT: u8 = 0;
const PART_MARK: u8 = 1;
const PART_CHECK: u8 = 2;
const PART_ICON: u8 = 3;
const PART_LABEL: u8 = 4;
const PART_SHORTCUT: u8 = 5;
const PART_CHEVRON: u8 = 6;

/// One level of a menu: its items, and how narrow it may get (240 for the task menu, 260 for the
/// tray's, UX §5).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuModel {
    pub items: Vec<MenuItem>,
    pub min_width: i32,
}

impl MenuModel {
    pub fn new(items: Vec<MenuItem>, min_width: i32) -> MenuModel {
        MenuModel { items, min_width }
    }

    /// What a submenu shows while its model is not there yet.
    fn pending() -> MenuModel {
        MenuModel::new(
            vec![MenuItem {
                enabled: false,
                ..MenuItem::new(0, PENDING_LABEL)
            }],
            0,
        )
    }

    /// The item `id` of this level.
    pub fn item(&self, id: u32) -> Option<&MenuItem> {
        self.items.iter().find(|item| item.id == id)
    }

    /// The level `path` leads to: the submenu of item `path[0]`, then of `path[1]` in it, and so
    /// on (this level for an empty path). `None` where a step is missing or not there yet.
    pub fn at(&self, path: &[u32]) -> Option<&MenuModel> {
        let Some((first, rest)) = path.split_first() else {
            return Some(self);
        };
        match &self.item(*first)?.kind {
            MenuKind::Submenu(Some(model)) => model.at(rest),
            _ => None,
        }
    }

    /// Whether `path` leads to a submenu, there or pending.
    fn leads_to_submenu(&self, path: &[u32]) -> bool {
        let Some((last, before)) = path.split_last() else {
            return false;
        };
        self.at(before)
            .and_then(|level| level.item(*last))
            .is_some_and(|item| matches!(item.kind, MenuKind::Submenu(_)))
    }

    /// The submenu of the item `path` leads to, for setting it.
    fn submenu_mut(&mut self, path: &[u32]) -> Option<&mut Option<MenuModel>> {
        let (first, rest) = path.split_first()?;
        let item = self.items.iter_mut().find(|item| item.id == *first)?;
        let MenuKind::Submenu(submenu) = &mut item.kind else {
            return None;
        };
        if rest.is_empty() {
            return Some(submenu);
        }
        submenu.as_mut()?.submenu_mut(rest)
    }
}

/// One row of a menu.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuItem {
    /// Unique in its level: what [`MenuOutcome`]'s paths are made of.
    pub id: u32,
    /// Mnemonic underscores already stripped by the owner.
    pub label: String,
    pub icon: Option<MenuIcon>,
    pub kind: MenuKind,
    pub enabled: bool,
    /// Drawn in the danger colour (Close, Quit).
    pub danger: bool,
    /// Shown right-aligned, dimmed.
    pub shortcut: Option<String>,
}

impl MenuItem {
    /// An enabled plain row `label`.
    pub fn new(id: u32, label: impl Into<String>) -> MenuItem {
        MenuItem {
            id,
            label: label.into(),
            icon: None,
            kind: MenuKind::Normal,
            enabled: true,
            danger: false,
            shortcut: None,
        }
    }

    /// A separator.
    pub fn separator(id: u32) -> MenuItem {
        MenuItem {
            kind: MenuKind::Separator,
            ..MenuItem::new(id, "")
        }
    }

    /// A row `label` opening `submenu` (`None`: not there yet).
    pub fn submenu(id: u32, label: impl Into<String>, submenu: Option<MenuModel>) -> MenuItem {
        MenuItem {
            kind: MenuKind::Submenu(submenu),
            ..MenuItem::new(id, label)
        }
    }

    /// Whether it can be chosen: an enabled row.
    fn live(&self) -> bool {
        self.enabled && self.kind != MenuKind::Separator
    }

    fn height(&self) -> i32 {
        match self.kind {
            MenuKind::Separator => SEPARATOR_HEIGHT,
            _ => ROW_HEIGHT,
        }
    }
}

/// A row's icon: a theme icon's name, or a picture the helper sent (a tray menu's pixmap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuIcon {
    Theme(String),
    Image(ImageKey),
}

/// What a row is.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuKind {
    Normal,
    /// A check box, ticked or not.
    Check(bool),
    /// A radio item, chosen or not.
    Radio(bool),
    Separator,
    /// Opens this submenu; `None` while its model is not there yet.
    Submenu(Option<MenuModel>),
}

/// The widget of the row of item `id`.
pub fn row_id(id: u32) -> WidgetId {
    widget_id(&format!("menu/row/{id}"))
}

/// Which columns a level's rows have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Columns {
    mark: bool,
    icon: bool,
    chevron: bool,
    /// The widest label and the widest shortcut.
    label: i32,
    shortcut: i32,
}

impl Columns {
    fn of(model: &MenuModel, theme: &Theme, measure: &mut TextMeasure<'_>) -> Columns {
        let font = theme.font(TextStyle::Body);
        let mut columns = Columns::default();
        for item in &model.items {
            match item.kind {
                MenuKind::Separator => continue,
                MenuKind::Check(_) | MenuKind::Radio(_) => columns.mark = true,
                MenuKind::Submenu(_) => columns.chevron = true,
                MenuKind::Normal => {}
            }
            columns.icon |= item.icon.is_some();
            columns.label = columns.label.max(measure.width(&item.label, font));
            if let Some(shortcut) = &item.shortcut {
                columns.shortcut = columns.shortcut.max(measure.width(shortcut, font));
            }
        }
        columns
    }

    /// Where the label starts.
    fn label_x(&self) -> i32 {
        SIDE + if self.mark { MENU_ICON + GAP } else { 0 } + if self.icon { MENU_ICON + GAP } else { 0 }
    }

    /// What a row needs right of its label.
    fn trailing(&self) -> i32 {
        let shortcut = if self.shortcut > 0 {
            SHORTCUT_GAP + self.shortcut
        } else {
            0
        };
        let chevron = if self.chevron { GAP + CHEVRON.0 } else { 0 };
        shortcut + chevron + SIDE
    }
}

/// The height of `model`'s rows, without the padding.
fn content_height(model: &MenuModel) -> i32 {
    model.items.iter().map(MenuItem::height).sum()
}

/// The size of the card of `model` (the host cuts it to the room it has; then it scrolls).
pub fn menu_size(model: &MenuModel, theme: &Theme, measure: &mut TextMeasure<'_>) -> Size<i32, Logical> {
    let columns = Columns::of(model, theme, measure);
    let width = (columns.label_x() + columns.label + columns.trailing())
        .max(model.min_width)
        .min(MENU_MAX_WIDTH);
    (width, content_height(model) + 2 * MENU_PADDING).into()
}

/// Lays `model` out on the whole of `frame`: the card, and a row for each item. `open` is the
/// item whose submenu is open (highlighted with the row under the pointer, or the one the
/// keyboard is on while the pointer is on none).
pub fn menu(frame: &mut Frame, ctx: &Ctx<'_>, measure: &mut TextMeasure<'_>, model: &MenuModel, open: Option<u32>) {
    let theme = ctx.theme;
    let bounds = frame.bounds();
    frame.fill((CARD, 0), bounds, theme.card, [RADIUS; 4]);
    let columns = Columns::of(model, theme, measure);
    let total = content_height(model) + 2 * MENU_PADDING;
    let highlighted = |id: WidgetId| match ctx.state.hover {
        Some(hover) => hover == id,
        None => ctx.state.focus_visible && ctx.state.focused == Some(id),
    };
    let mut rows = |frame: &mut Frame, offset: i32| {
        let mut y = MENU_PADDING - offset;
        for item in &model.items {
            let r = rect(0, y, bounds.size.w, item.height());
            y += item.height();
            let id = row_id(item.id);
            if item.kind == MenuKind::Separator {
                let line = rect(SIDE, r.loc.y + SEPARATOR_HEIGHT / 2, (r.size.w - 2 * SIDE).max(0), 1);
                frame.fill((id, PART_HIGHLIGHT), line, theme.divider, [0.0; 4]);
                continue;
            }
            let lit = item.enabled && (highlighted(id) || open == Some(item.id));
            row(frame, theme, measure, &columns, item, r, lit);
        }
    };
    if total <= bounds.size.h {
        rows(frame, 0);
        return;
    }
    let mut area = ScrollArea {
        id: SCROLL,
        viewport: bounds,
        content_height: total,
        offset: 0,
        axis: Axis::Vertical,
        content_width: bounds.size.w,
    };
    area.offset = ctx.state.scroll_offset(SCROLL).clamp(0, area.max_offset());
    let offset = area.offset;
    frame.scrolls.push(area);
    frame.clipped(SCROLL, bounds, |frame| rows(frame, offset));
}

/// One row at `r` (the level's full width), highlighted when `lit`.
fn row(
    frame: &mut Frame,
    theme: &Theme,
    measure: &mut TextMeasure<'_>,
    columns: &Columns,
    item: &MenuItem,
    r: Rect,
    lit: bool,
) {
    let id = row_id(item.id);
    let opacity = if item.enabled { 1.0 } else { DISABLED };
    let text = faded(if item.danger { theme.danger } else { theme.text }, opacity);
    let dim = faded(theme.text_dim, opacity);
    let highlight = rect(INSET, r.loc.y, (r.size.w - 2 * INSET).max(0), r.size.h);
    let off = crate::decor::Rgba::rgba(0, 0, 0, 0);
    frame.fill(
        (id, PART_HIGHLIGHT),
        highlight,
        if lit { theme.hover } else { off },
        [theme.control_radius as f32; 4],
    );
    let middle = r.loc.y + r.size.h / 2;
    let square = |x: i32| rect(x, middle - MENU_ICON / 2, MENU_ICON, MENU_ICON);
    let mut x = SIDE;
    if columns.mark {
        let mark = square(x);
        match item.kind {
            MenuKind::Check(on) => {
                let stroke = Shape::Stroke {
                    radii: [3.0; 4],
                    width: 1.5,
                    paint: Paint::Solid(dim),
                };
                frame.shape((id, PART_MARK), mark, stroke);
                if on {
                    frame.glyph((id, PART_CHECK), mark, Glyph::Check, text);
                }
            }
            MenuKind::Radio(on) => {
                let ring = Shape::Stroke {
                    radii: [MENU_ICON as f32 / 2.0; 4],
                    width: 1.5,
                    paint: Paint::Solid(dim),
                };
                frame.shape((id, PART_MARK), mark, ring);
                if on {
                    let dot = rect(mark.loc.x + 4, mark.loc.y + 4, MENU_ICON - 8, MENU_ICON - 8);
                    frame.shape(
                        (id, PART_CHECK),
                        dot,
                        Shape::Disc {
                            paint: Paint::Solid(text),
                        },
                    );
                }
            }
            _ => {}
        }
        x += MENU_ICON + GAP;
    }
    if columns.icon {
        match &item.icon {
            Some(MenuIcon::Theme(name)) => {
                let source = IconSource {
                    name: Some(name.clone()),
                    ..IconSource::default()
                };
                frame.icon((id, PART_ICON), square(x), &source);
            }
            Some(MenuIcon::Image(key)) => frame.image(
                (id, PART_ICON),
                square(x),
                *key,
                ImageStyle {
                    opacity: (opacity * 255.0) as u8,
                    ..ImageStyle::default()
                },
            ),
            None => {}
        }
    }
    let font = theme.font(TextStyle::Body);
    let line = theme.line(TextStyle::Body);
    let text_y = middle - line / 2;
    let mut right = r.size.w - SIDE;
    if matches!(item.kind, MenuKind::Submenu(_)) {
        let chevron = rect(right - CHEVRON.0, middle - CHEVRON.1 / 2, CHEVRON.0, CHEVRON.1);
        let (w, h) = (CHEVRON.0 as f32, CHEVRON.1 as f32);
        for (part, a, b) in [
            (0, (1.0, 1.0), (w - 1.0, h / 2.0)),
            (1, (w - 1.0, h / 2.0), (1.0, h - 1.0)),
        ] {
            let line = Shape::Line {
                a,
                b,
                width: 1.5,
                paint: Paint::Solid(dim),
            };
            frame.shape((id, PART_CHEVRON + part), chevron, line);
        }
    }
    if columns.chevron {
        right -= CHEVRON.0 + GAP;
    }
    if let Some(shortcut) = &item.shortcut {
        let w = measure.width(shortcut, font);
        frame.text(
            (id, PART_SHORTCUT),
            rect(right - w, text_y, w, line),
            shortcut,
            font,
            dim,
            Align::End,
        );
        right -= w + SHORTCUT_GAP;
    }
    let label_x = columns.label_x();
    frame.text(
        (id, PART_LABEL),
        rect(label_x, text_y, (right - label_x).max(0), line),
        &item.label,
        font,
        text,
        Align::Start,
    );
    // Disabled rows take the pointer too, so resting on one closes another row's submenu, but
    // not the keyboard.
    let opts = HitOpts {
        hover_delay: SUBMENU_DELAY,
        ..HitOpts::default()
    };
    frame.hit_with(id, r, CursorIcon::Default, opts);
    if item.enabled {
        frame.stop(id, r);
    }
}

// ---- the stack ----------------------------------------------------------------------------

/// What the host queued for one of a menu's surfaces, fed to [`MenuStack::event`].
#[derive(Clone, Debug, PartialEq)]
pub enum MenuInput {
    /// From [`ShellHost::take_events`].
    Activation(ShellId, WidgetId, ShellActivation),
    /// From [`ShellHost::take_keys`].
    Key(ShellId, UiKey),
    /// From [`ShellHost::dismissed`].
    Dismissed(ShellId),
}

/// What became of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuOutcome {
    /// The item at the end of this path of ids (from the root) was chosen; the menu closed.
    Activated(Vec<u32>),
    /// The submenu of the item at the end of this path opened (a D-Bus menu's `AboutToShow`).
    Opened(Vec<u32>),
    /// The menu closed without a choice (Escape, a click outside, the lock, its output gone).
    Closed,
}

/// An open level.
#[derive(Clone, Debug, PartialEq)]
struct Level {
    id: ShellId,
    /// The ids leading to its model from the root.
    path: Vec<u32>,
    /// The item whose submenu is open.
    open: Option<u32>,
    revision: u64,
}

/// The open levels of one menu (see the module documentation).
#[derive(Debug)]
pub struct MenuStack {
    model: MenuModel,
    output: String,
    /// Root first; empty once the menu closed.
    levels: Vec<Level>,
    revisions: u64,
}

/// What a level's row is, for choosing it.
#[derive(Clone, Copy, Debug)]
struct Picked {
    id: u32,
    live: bool,
    submenu: bool,
}

impl MenuStack {
    /// Opens `model` on `output` placed as `place` (above a bar button; at the pointer), as a
    /// popup of its own or, with `parent`, of the popup it was opened from (the launcher).
    pub fn open(
        host: &mut ShellHost,
        model: MenuModel,
        place: Place,
        output: &str,
        parent: Option<ShellId>,
        now: Duration,
    ) -> MenuStack {
        let id = host.open(SurfaceSpec::menu(output, place, parent, false), now);
        MenuStack {
            model,
            output: output.to_owned(),
            levels: vec![Level {
                id,
                path: Vec::new(),
                open: None,
                revision: 0,
            }],
            revisions: 0,
        }
    }

    /// The root level's surface, while the menu is open.
    pub fn root(&self) -> Option<ShellId> {
        self.levels.first().map(|level| level.id)
    }

    /// Whether the menu is open.
    pub fn is_open(&self) -> bool {
        !self.levels.is_empty()
    }

    /// The open levels' surfaces, root first.
    pub fn levels(&self) -> impl Iterator<Item = ShellId> + '_ {
        self.levels.iter().map(|level| level.id)
    }

    /// Whether `id` is one of the menu's levels.
    pub fn owns(&self, id: ShellId) -> bool {
        self.index(id).is_some()
    }

    /// The menu's model.
    pub fn model(&self) -> &MenuModel {
        &self.model
    }

    fn index(&self, id: ShellId) -> Option<usize> {
        self.levels.iter().position(|level| level.id == id)
    }

    /// The model level `index` shows (the pending one while it is not there).
    fn with_level<R>(&self, index: usize, f: impl FnOnce(&MenuModel) -> R) -> R {
        match self.model.at(&self.levels[index].path) {
            Some(model) => f(model),
            None => f(&MenuModel::pending()),
        }
    }

    /// The size of level `id` ([`ShellSource::size`](crate::panel::host::ShellSource::size)).
    pub fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Option<Size<i32, Logical>> {
        let index = self.index(id)?;
        Some(self.with_level(index, |model| menu_size(model, cx.theme, cx.measure)))
    }

    /// The frame of level `id` at `size` ([`ShellSource::layout`](crate::panel::host::ShellSource::layout)).
    pub fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Option<Frame> {
        let index = self.index(id)?;
        let open = self.levels[index].open;
        let mut frame = Frame::new(size);
        let ctx = Ctx {
            theme: cx.theme,
            state: cx.state,
        };
        self.with_level(index, |model| menu(&mut frame, &ctx, cx.measure, model, open));
        Some(frame)
    }

    /// The revision of level `id` ([`ShellSource::revision`](crate::panel::host::ShellSource::revision)).
    pub fn revision(&self, id: ShellId) -> Option<u64> {
        self.index(id).map(|index| self.levels[index].revision)
    }

    /// What the host queued for one of the menu's surfaces (see the module documentation).
    pub fn event(&mut self, host: &mut ShellHost, input: MenuInput, now: Duration) -> Option<MenuOutcome> {
        match input {
            MenuInput::Dismissed(id) => {
                let index = self.index(id)?;
                if index == 0 {
                    self.levels.clear();
                    return Some(MenuOutcome::Closed);
                }
                self.levels.truncate(index);
                self.set_open(host, index - 1, None);
                None
            }
            MenuInput::Activation(id, widget, how) => {
                let index = self.index(id)?;
                let picked = self.picked(index, |item| row_id(item.id) == widget)?;
                match how {
                    ShellActivation::Click { .. } => self.choose(host, index, picked, false, now),
                    ShellActivation::Key(_) => self.choose(host, index, picked, true, now),
                    ShellActivation::HoverEnter => self.rested(host, index, picked, now),
                    _ => None,
                }
            }
            MenuInput::Key(id, key) => {
                let index = self.index(id)?;
                self.key(host, index, &key, now)
            }
        }
    }

    /// The item of level `index` that `which` picks.
    fn picked(&self, index: usize, which: impl Fn(&MenuItem) -> bool) -> Option<Picked> {
        self.with_level(index, |model| {
            model.items.iter().find(|item| which(item)).map(|item| Picked {
                id: item.id,
                live: item.live(),
                submenu: matches!(item.kind, MenuKind::Submenu(_)),
            })
        })
    }

    /// `picked` of level `index` was clicked, or activated with the keyboard (`by_key`).
    fn choose(
        &mut self,
        host: &mut ShellHost,
        index: usize,
        picked: Picked,
        by_key: bool,
        now: Duration,
    ) -> Option<MenuOutcome> {
        if !picked.live {
            return None;
        }
        if picked.submenu {
            if self.levels[index].open == Some(picked.id) && self.levels.len() > index + 1 {
                if by_key {
                    self.focus_first(host, index + 1, true);
                }
                return None;
            }
            return self.open_submenu(host, index, picked.id, by_key, now);
        }
        let mut path = self.levels[index].path.clone();
        path.push(picked.id);
        self.close(host);
        Some(MenuOutcome::Activated(path))
    }

    /// The pointer rested on `picked` of level `index` for [`SUBMENU_DELAY`]: its submenu opens,
    /// or the one open from another row of the level closes.
    fn rested(&mut self, host: &mut ShellHost, index: usize, picked: Picked, now: Duration) -> Option<MenuOutcome> {
        if picked.live {
            // The keyboard goes on from where the pointer is.
            let row = row_id(picked.id);
            let level = self.levels[index].id;
            if host.state(level).is_some_and(|state| state.focused != Some(row)) {
                if let Some(state) = host.state_mut(level) {
                    state.focused = Some(row);
                }
            }
        }
        if picked.submenu && picked.live {
            if self.levels[index].open == Some(picked.id) {
                self.truncate(host, index + 2);
                return None;
            }
            return self.open_submenu(host, index, picked.id, false, now);
        }
        self.truncate(host, index + 1);
        None
    }

    /// A key the host gave level `index` and its navigation did not use.
    fn key(&mut self, host: &mut ShellHost, index: usize, key: &UiKey, now: Duration) -> Option<MenuOutcome> {
        let chord = key.mods.ctrl || key.mods.alt || key.mods.logo;
        match key.modified {
            Keysym::Escape if index == 0 => {
                self.close(host);
                Some(MenuOutcome::Closed)
            }
            Keysym::Escape | Keysym::Left | Keysym::KP_Left if index > 0 => {
                self.back(host, index);
                None
            }
            Keysym::Right | Keysym::KP_Right => {
                let focused = host.state(self.levels[index].id).and_then(|state| state.focused)?;
                let picked = self.picked(index, |item| row_id(item.id) == focused)?;
                if !(picked.live && picked.submenu) {
                    return None;
                }
                self.choose(host, index, picked, true, now)
            }
            _ => {
                let letter = key.text.filter(|c| !chord && c.is_alphanumeric())?;
                self.type_ahead(host, index, letter);
                None
            }
        }
    }

    /// Closes level `index` from the keyboard: the level under it keeps the keys, on the row the
    /// closed one opened from.
    fn back(&mut self, host: &mut ShellHost, index: usize) {
        let parent = index - 1;
        let row = self.levels[parent].open.map(row_id);
        self.truncate(host, index);
        if let (Some(row), Some(state)) = (row, host.state_mut(self.levels[parent].id)) {
            state.focused = Some(row);
            state.focus_visible = true;
        }
    }

    /// Moves level `index`'s keyboard to the next row after the focused one whose label starts
    /// with `letter`, wrapping around.
    fn type_ahead(&mut self, host: &mut ShellHost, index: usize, letter: char) {
        let level = self.levels[index].id;
        let focused = host.state(level).and_then(|state| state.focused);
        let lower: String = letter.to_lowercase().collect();
        let target = self.with_level(index, |model| {
            let items = &model.items;
            let start = focused
                .and_then(|focused| items.iter().position(|item| row_id(item.id) == focused))
                .map_or(0, |at| at + 1);
            (0..items.len())
                .map(|step| &items[(start + step) % items.len()])
                .find(|item| item.live() && item.label.trim_start().to_lowercase().starts_with(lower.as_str()))
                .map(|item| row_id(item.id))
        });
        if let (Some(target), Some(state)) = (target, host.state_mut(level)) {
            state.focused = Some(target);
            state.focus_visible = true;
        }
    }

    /// Opens the submenu of item `id` of level `index` beside its row, the keyboard on its first
    /// row (with the focus ring when it was opened with the keyboard).
    fn open_submenu(
        &mut self,
        host: &mut ShellHost,
        index: usize,
        id: u32,
        by_key: bool,
        now: Duration,
    ) -> Option<MenuOutcome> {
        self.truncate(host, index + 1);
        let parent = self.levels[index].id;
        let card = host.rect(parent).unwrap_or_default();
        // The row as last laid out (scrolled with its level), else where it is unscrolled.
        let laid = host
            .frame(parent)
            .and_then(|frame| frame.stop_of(row_id(id)))
            .map(|stop| stop.rect);
        let row = laid.unwrap_or_else(|| {
            self.with_level(index, |model| {
                let before: i32 = model
                    .items
                    .iter()
                    .take_while(|item| item.id != id)
                    .map(MenuItem::height)
                    .sum();
                rect(0, MENU_PADDING + before, card.size.w, ROW_HEIGHT)
            })
        });
        // Its first row level with this one.
        let anchor = rect(
            card.loc.x,
            card.loc.y + row.loc.y - MENU_PADDING,
            card.size.w,
            row.size.h + 2 * MENU_PADDING,
        );
        let place = Place::Anchored {
            anchor,
            edge: Edge::Right,
            gap: -SUBMENU_OVERLAP,
            align: CrossAlign::Start,
        };
        let child = host.open(SurfaceSpec::menu(&self.output, place, Some(parent), true), now);
        let mut path = self.levels[index].path.clone();
        path.push(id);
        self.revisions += 1;
        self.levels.push(Level {
            id: child,
            path: path.clone(),
            open: None,
            revision: self.revisions,
        });
        self.set_open(host, index, Some(id));
        self.focus_first(host, index + 1, by_key);
        Some(MenuOutcome::Opened(path))
    }

    /// Puts level `index`'s keyboard on its first enabled row, with the focus ring if `ring`.
    fn focus_first(&mut self, host: &mut ShellHost, index: usize, ring: bool) {
        let first = self.with_level(index, |model| {
            model.items.iter().find(|item| item.live()).map(|item| item.id)
        });
        if let Some(state) = host.state_mut(self.levels[index].id) {
            state.focused = first.map(row_id);
            state.focus_visible = ring;
        }
    }

    /// Closes the levels from `keep` on (the host closes their children with them).
    fn truncate(&mut self, host: &mut ShellHost, keep: usize) {
        if keep == 0 || self.levels.len() <= keep {
            return;
        }
        host.close(self.levels[keep].id);
        self.levels.truncate(keep);
        self.set_open(host, keep - 1, None);
    }

    /// Records which submenu of level `index` is open; the level is drawn again if that changed.
    fn set_open(&mut self, host: &mut ShellHost, index: usize, open: Option<u32>) {
        let Some(level) = self.levels.get_mut(index) else {
            return;
        };
        if level.open != open {
            level.open = open;
            self.revisions += 1;
            level.revision = self.revisions;
            host.invalidate(level.id);
        }
    }

    /// Sets the model of the submenu at the end of `path` (it was pending, or it changed): an
    /// open level showing it is drawn again, what was open from it closes. False when `path`
    /// leads to no submenu.
    pub fn set_submenu(&mut self, host: &mut ShellHost, path: &[u32], model: MenuModel) -> bool {
        let Some(submenu) = self.model.submenu_mut(path) else {
            return false;
        };
        *submenu = Some(model);
        if let Some(index) = self.levels.iter().position(|level| level.path == path) {
            self.truncate(host, index + 1);
            self.revisions += 1;
            self.levels[index].revision = self.revisions;
            host.invalidate(self.levels[index].id);
        }
        true
    }

    /// Replaces the whole model (a D-Bus menu's layout changed): the submenus close, the root is
    /// drawn again.
    pub fn set_model(&mut self, host: &mut ShellHost, model: MenuModel) {
        self.model = model;
        if self.levels.is_empty() {
            return;
        }
        self.truncate(host, 1);
        self.revisions += 1;
        self.levels[0].revision = self.revisions;
        self.levels[0].open = None;
        host.invalidate(self.levels[0].id);
    }

    /// Replaces the whole model and keeps open the levels whose paths still lead to a submenu (a
    /// D-Bus menu sends its whole tree again when a submenu it was asked for arrives, and while
    /// it changes under the pointer): each kept level is drawn again; from the first level whose
    /// path went away, the levels close.
    pub fn replace_model(&mut self, host: &mut ShellHost, model: MenuModel) {
        self.model = model;
        if self.levels.is_empty() {
            return;
        }
        let keep = (1..self.levels.len())
            .find(|&index| !self.model.leads_to_submenu(&self.levels[index].path))
            .unwrap_or(self.levels.len());
        self.truncate(host, keep);
        for level in &mut self.levels {
            self.revisions += 1;
            level.revision = self.revisions;
            host.invalidate(level.id);
        }
    }

    /// The anchors of level `id` (04 §2.2): the level as `menu`, then each row but separators as
    /// `menu:item:<id>` with its label, `disabled` when it cannot be chosen, `selected` when its
    /// check or radio mark is on, and `open` when its submenu is.
    pub fn anchors(&self, id: ShellId) -> Vec<AnchorSpec> {
        let Some(index) = self.index(id) else {
            return Vec::new();
        };
        let open = self.levels[index].open;
        let mut anchors = vec![AnchorSpec::surface("menu")];
        self.with_level(index, |model| {
            for item in model.items.iter().filter(|item| item.kind != MenuKind::Separator) {
                let state = AnchorState {
                    disabled: !item.enabled,
                    selected: matches!(item.kind, MenuKind::Check(true) | MenuKind::Radio(true)),
                    open: open == Some(item.id),
                    ..AnchorState::default()
                };
                anchors.push(
                    AnchorSpec::widget(format!("menu:item:{}", item.id), row_id(item.id))
                        .label(item.label.clone())
                        .state(state),
                );
            }
        });
        anchors
    }

    /// Closes the menu (its owner did: nothing is returned).
    pub fn close(&mut self, host: &mut ShellHost) {
        if let Some(root) = self.levels.first() {
            host.close(root.id);
        }
        self.levels.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use smithay::{
        backend::input::{ButtonState, KeyState},
        utils::Point,
    };

    use super::*;
    use crate::{
        config::Config,
        decor::Decorations,
        input::{
            seat_tests::{Harness, Watchdog},
            InputSource,
        },
        panel::{
            host::{tests::TestSource, Band, OutputView, ShellSource},
            stats::PanelStats,
            theme::PanelTheme,
            StandIn,
        },
        state::KeyboardFocusTarget,
        ui::kit::{measure::MeasureCache, Prim, WidgetState},
    };

    const OUT: &str = "OUT-1";

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::panel(&PanelTheme::default(), 1)
    }

    /// Open, More ▸ (Alpha, Beta ✓, Later ▸ pending), a separator, Close (danger), a disabled row.
    fn model() -> MenuModel {
        let more = MenuModel::new(
            vec![
                MenuItem::new(21, "Alpha"),
                MenuItem {
                    kind: MenuKind::Check(true),
                    ..MenuItem::new(22, "Beta")
                },
                MenuItem::submenu(23, "Later", None),
            ],
            0,
        );
        MenuModel::new(
            vec![
                MenuItem {
                    shortcut: Some("Ctrl+O".into()),
                    ..MenuItem::new(1, "Open")
                },
                MenuItem::submenu(2, "More", Some(more)),
                MenuItem::separator(3),
                MenuItem {
                    danger: true,
                    ..MenuItem::new(4, "Close")
                },
                MenuItem {
                    enabled: false,
                    ..MenuItem::new(5, "Disabled")
                },
            ],
            240,
        )
    }

    fn layout(model: &MenuModel, state: &WidgetState, size: Size<i32, Logical>, open: Option<u32>) -> Frame {
        let theme = theme();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let mut frame = Frame::new(size);
        menu(&mut frame, &Ctx { theme: &theme, state }, &mut measure, model, open);
        frame
    }

    fn size(model: &MenuModel) -> Size<i32, Logical> {
        let mut cache = MeasureCache::new();
        menu_size(model, &theme(), &mut TextMeasure::estimating(&mut cache))
    }

    #[test]
    fn a_level_is_as_tall_as_its_rows_and_as_wide_as_its_widest_within_limits() {
        let model = model();
        // Four rows and a separator between the paddings; 240 wide at least.
        assert_eq!(
            size(&model),
            (240, 4 * ROW_HEIGHT + SEPARATOR_HEIGHT + 2 * MENU_PADDING).into()
        );
        let long = MenuModel::new(vec![MenuItem::new(1, "a much longer label ".repeat(4))], 100);
        let wide = size(&long);
        assert!(wide.w > 240 && wide.w <= MENU_MAX_WIDTH, "{wide:?}");
        let longest = MenuModel::new(vec![MenuItem::new(1, "x".repeat(400))], 100);
        assert_eq!(size(&longest).w, MENU_MAX_WIDTH);
        // A check column and a shortcut make a row wider than its label alone.
        let plain = size(&MenuModel::new(vec![MenuItem::new(1, "Label")], 0)).w;
        let checked = MenuModel::new(
            vec![MenuItem {
                kind: MenuKind::Check(false),
                shortcut: Some("Ctrl+L".into()),
                ..MenuItem::new(1, "Label")
            }],
            0,
        );
        assert!(size(&checked).w > plain + MENU_ICON + SHORTCUT_GAP);
    }

    #[test]
    fn enabled_rows_take_the_keyboard_every_row_the_pointer_after_a_delay() {
        let model = model();
        let frame = layout(&model, &WidgetState::default(), size(&model), None);
        let stops: Vec<WidgetId> = frame.stops.iter().map(|stop| stop.id).collect();
        assert_eq!(stops, [row_id(1), row_id(2), row_id(4)]);
        let hits: Vec<WidgetId> = frame.hits.iter().map(|hit| hit.id).collect();
        assert_eq!(hits, [row_id(1), row_id(2), row_id(4), row_id(5)]);
        assert!(frame.hits.iter().all(|hit| hit.opts.hover_delay == SUBMENU_DELAY));
        // The rows sit under the padding, the separator between them.
        assert_eq!(frame.stop_of(row_id(1)).unwrap().rect, rect(0, 4, 240, 30));
        assert_eq!(frame.stop_of(row_id(4)).unwrap().rect, rect(0, 4 + 60 + 9, 240, 30));
        // The danger row's label is in the danger colour, the disabled one's at half opacity.
        let label = |id: u32| {
            frame.prims.iter().find_map(|prim| match prim {
                Prim::Text { key, color, .. } if *key == (row_id(id), PART_LABEL) => Some(*color),
                _ => None,
            })
        };
        let theme = theme();
        assert_eq!(label(4), Some(theme.danger));
        assert_eq!(label(5), Some(faded(theme.text, DISABLED)));
        assert_eq!(label(1), Some(theme.text));
    }

    #[test]
    fn hovering_focusing_and_opening_only_light_rows_up() {
        let model = model();
        let size = size(&model);
        let highlight = |frame: &Frame, id: u32| {
            frame.prims.iter().find_map(|prim| match prim {
                Prim::Fill { key, color, .. } if *key == (row_id(id), PART_HIGHLIGHT) => Some(color.a > 0),
                _ => None,
            })
        };
        let idle = layout(&model, &WidgetState::default(), size, None);
        let hovered = layout(
            &model,
            &WidgetState {
                hover: Some(row_id(1)),
                ..WidgetState::default()
            },
            size,
            None,
        );
        let keys = |frame: &Frame| frame.prims.iter().map(Prim::key).collect::<Vec<_>>();
        assert_eq!(keys(&idle), keys(&hovered), "the same parts in every state");
        assert_eq!(highlight(&idle, 1), Some(false));
        assert_eq!(highlight(&hovered, 1), Some(true));
        // The keyboard's row shows once the keyboard was used, unless the pointer is on another.
        let focused = WidgetState {
            focused: Some(row_id(4)),
            focus_visible: true,
            ..WidgetState::default()
        };
        assert_eq!(highlight(&layout(&model, &focused, size, None), 4), Some(true));
        let both = WidgetState {
            hover: Some(row_id(1)),
            ..focused.clone()
        };
        assert_eq!(highlight(&layout(&model, &both, size, None), 4), Some(false));
        // The row whose submenu is open stays lit; a disabled row never lights up.
        let open = layout(&model, &WidgetState::default(), size, Some(2));
        assert_eq!(highlight(&open, 2), Some(true));
        let disabled = WidgetState {
            hover: Some(row_id(5)),
            ..WidgetState::default()
        };
        assert_eq!(highlight(&layout(&model, &disabled, size, None), 5), Some(false));
    }

    #[test]
    fn a_level_taller_than_its_room_scrolls() {
        let items = (0..40).map(|n| MenuItem::new(n, format!("Row {n}"))).collect();
        let model = MenuModel::new(items, 200);
        let frame = layout(&model, &WidgetState::default(), (200, 300).into(), None);
        let area = frame.scroll_area(SCROLL).expect("a scroll view");
        assert_eq!(area.content_height, 40 * ROW_HEIGHT + 2 * MENU_PADDING);
        assert_eq!(area.viewport, rect(0, 0, 200, 300));
        let mut state = WidgetState::default();
        state.scroll.insert(SCROLL, 90);
        let scrolled = layout(&model, &state, (200, 300).into(), None);
        assert_eq!(
            scrolled.stop_of(row_id(3)).unwrap().rect.loc.y,
            MENU_PADDING + 3 * ROW_HEIGHT - 90
        );
        // Short enough: no scroll view.
        let short = MenuModel::new(vec![MenuItem::new(1, "a")], 0);
        assert!(layout(&short, &state, (100, 38).into(), None).scrolls.is_empty());
    }

    #[test]
    fn paths_lead_to_submenus_and_set_them() {
        let mut model = model();
        assert_eq!(model.at(&[]), Some(&model.clone()));
        assert_eq!(model.at(&[2]).map(|more| more.items.len()), Some(3));
        assert_eq!(model.at(&[2, 23]), None, "pending");
        assert_eq!(model.at(&[1]), None, "not a submenu");
        *model.submenu_mut(&[2, 23]).unwrap() = Some(MenuModel::new(vec![MenuItem::new(7, "Now")], 0));
        assert_eq!(model.at(&[2, 23]).map(|later| later.items[0].id), Some(7));
        assert!(model.submenu_mut(&[4]).is_none());
    }

    /*
     * On the host alone, on a made-up clock
     */

    /// Fills the menu's surfaces from the stack.
    struct Source<'a>(&'a MenuStack);

    impl ShellSource for Source<'_> {
        fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
            self.0.size(id, cx).unwrap_or_default()
        }

        fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
            self.0.layout(id, size, cx).unwrap_or_else(|| Frame::new(size))
        }

        fn revision(&self, id: ShellId) -> u64 {
            self.0.revision(id).unwrap_or(0)
        }
    }

    struct Fixture {
        host: ShellHost,
        deco: Decorations,
        theme: PanelTheme,
        stats: PanelStats,
        stack: MenuStack,
    }

    impl Fixture {
        /// `model()` opened at `place` on a 1280 × 720 output, laid out.
        fn new(place: Place) -> Fixture {
            let mut host = ShellHost::new();
            host.set_output(OUT, (1280, 720).into(), 1.0, OutputView::default());
            let stack = MenuStack::open(&mut host, model(), place, OUT, None, Duration::ZERO);
            let mut fx = Fixture {
                host,
                deco: Decorations::new(&Default::default()),
                theme: PanelTheme::default(),
                stats: PanelStats::default(),
                stack,
            };
            fx.layout();
            fx
        }

        fn layout(&mut self) {
            let source = Source(&self.stack);
            self.host
                .ensure_layouts(&source, &mut self.deco, &self.theme, Duration::ZERO, &mut self.stats);
        }

        fn level(&self, n: usize) -> ShellId {
            self.stack.levels().nth(n).expect("the level is open")
        }

        /// The centre of item `id`'s row of level `n`, output-local.
        fn row(&self, n: usize, id: u32) -> Point<f64, Logical> {
            let level = self.level(n);
            let card = self.host.rect(level).unwrap();
            let frame = self.host.frame(level).unwrap();
            let row = frame.hits.iter().find(|hit| hit.id == row_id(id)).unwrap().rect;
            Point::from((
                f64::from(card.loc.x + row.loc.x + row.size.w / 2),
                f64::from(card.loc.y + row.loc.y + row.size.h / 2),
            ))
        }

        /// The pointer moves to `at` at `now`.
        fn point(&mut self, at: Point<f64, Logical>, now: Duration) {
            self.layout();
            let hit = self.host.hit(Band::Popup, OUT, at);
            self.host.pointer_moved(hit.as_ref(), now);
        }

        /// A left click at `at` at `now`.
        fn click(&mut self, at: Point<f64, Logical>, now: Duration) {
            let hit = self.host.hit(Band::Popup, OUT, at).expect("on the menu");
            self.host.press(&hit, BTN_LEFT, true);
            self.host.release(BTN_LEFT, at, now);
        }

        /// Feeds the stack what the host queued, and lays out what changed.
        fn feed(&mut self, now: Duration) -> Vec<MenuOutcome> {
            let mut inputs: Vec<MenuInput> = self
                .host
                .take_events()
                .into_iter()
                .map(|(id, widget, how)| MenuInput::Activation(id, widget, how))
                .collect();
            inputs.extend(
                self.host
                    .take_keys()
                    .into_iter()
                    .map(|(id, key)| MenuInput::Key(id, key)),
            );
            inputs.extend(self.host.dismissed().into_iter().map(MenuInput::Dismissed));
            let outcomes = inputs
                .into_iter()
                .filter_map(|input| self.stack.event(&mut self.host, input, now))
                .collect();
            self.layout();
            outcomes
        }
    }

    fn above(anchor: Rect) -> Place {
        Place::Anchored {
            anchor,
            edge: Edge::Above,
            gap: 5,
            align: CrossAlign::Centre,
        }
    }

    #[test]
    fn a_submenu_opens_after_200_ms_beside_its_row_and_another_row_closes_it() {
        let mut fx = Fixture::new(above(rect(400, 680, 40, 40)));
        let root = fx.level(0);
        let card = fx.host.rect(root).unwrap();
        assert_eq!(card.size, size(&model()));
        fx.point(fx.row(0, 2), ms(1000));
        assert!(fx.feed(ms(1000)).is_empty(), "not at once");
        fx.host.hover_tick(ms(1199));
        assert!(fx.feed(ms(1199)).is_empty());
        fx.host.hover_tick(ms(1200));
        assert_eq!(fx.feed(ms(1200)), [MenuOutcome::Opened(vec![2])]);
        let sub = fx.level(1);
        assert_eq!(fx.host.spec(sub).unwrap().parent, Some(root));
        // To the right, overlapping by 4, its first row level with the row it opened from.
        let placed = fx.host.rect(sub).unwrap();
        assert_eq!(placed.loc.x, card.loc.x + card.size.w - SUBMENU_OVERLAP);
        assert_eq!(placed.loc.y + MENU_PADDING + ROW_HEIGHT / 2, fx.row(0, 2).y as i32);
        // The keyboard is on its first row, without a ring (the pointer opened it).
        let state = fx.host.state(sub).unwrap();
        assert_eq!((state.focused, state.focus_visible), (Some(row_id(21)), false));

        // Through another row into the submenu within 200 ms: it stays.
        fx.point(fx.row(0, 1), ms(1300));
        fx.point(fx.row(1, 22), ms(1400));
        fx.host.hover_tick(ms(1600));
        assert!(fx.feed(ms(1600)).is_empty());
        assert_eq!(fx.stack.levels().count(), 2);
        // Resting on another row of the root for 200 ms closes it.
        fx.point(fx.row(0, 4), ms(2000));
        fx.host.hover_tick(ms(2200));
        assert!(fx.feed(ms(2200)).is_empty());
        assert_eq!(fx.stack.levels().count(), 1);
        assert!(fx.host.spec(sub).is_none());
    }

    #[test]
    fn a_submenu_flips_left_at_the_right_edge_and_a_pending_one_waits_for_its_model() {
        let place = Place::AtPoint {
            point: (1270, 100).into(),
            offset: (0, 0),
        };
        let mut fx = Fixture::new(place);
        let card = fx.host.rect(fx.level(0)).unwrap();
        fx.point(fx.row(0, 2), ms(0));
        fx.host.hover_tick(ms(200));
        assert_eq!(fx.feed(ms(200)), [MenuOutcome::Opened(vec![2])]);
        let sub = fx.host.rect(fx.level(1)).unwrap();
        assert_eq!(sub.loc.x + sub.size.w, card.loc.x + SUBMENU_OVERLAP, "{card:?} {sub:?}");

        // "Later" is not there yet: one disabled row "…".
        fx.point(fx.row(1, 23), ms(300));
        fx.host.hover_tick(ms(500));
        assert_eq!(fx.feed(ms(500)), [MenuOutcome::Opened(vec![2, 23])]);
        let later = fx.level(2);
        let frame = fx.host.frame(later).unwrap();
        assert!(frame.stops.is_empty());
        let pending = |prim: &Prim| matches!(prim, Prim::Text { text, .. } if text == PENDING_LABEL);
        assert!(frame.prims.iter().any(pending));
        let now = MenuModel::new(vec![MenuItem::new(31, "Now"), MenuItem::new(32, "Then")], 0);
        assert!(fx.stack.set_submenu(&mut fx.host, &[2, 23], now));
        fx.layout();
        assert_eq!(fx.host.frame(later).unwrap().stops.len(), 2);
        assert!(!fx.stack.set_submenu(&mut fx.host, &[1], MenuModel::default()));
        // A click on a row of it chooses it by its path; the whole menu closes.
        fx.click(fx.row(2, 32), ms(600));
        assert_eq!(fx.feed(ms(600)), [MenuOutcome::Activated(vec![2, 23, 32])]);
        assert!(!fx.stack.is_open());
        assert!(fx.host.is_empty());
    }

    #[test]
    fn a_click_on_a_submenu_row_opens_it_and_one_on_a_disabled_row_does_nothing() {
        let mut fx = Fixture::new(above(rect(400, 680, 40, 40)));
        fx.click(fx.row(0, 5), ms(10));
        assert!(fx.feed(ms(10)).is_empty());
        fx.click(fx.row(0, 2), ms(20));
        assert_eq!(fx.feed(ms(20)), [MenuOutcome::Opened(vec![2])]);
        assert_eq!(fx.stack.levels().count(), 2);
        // The host closed the chain (a click outside it): the menu is closed.
        fx.host.dismiss_chains(None);
        assert_eq!(fx.feed(ms(30)), [MenuOutcome::Closed]);
        assert!(!fx.stack.is_open());
    }

    #[test]
    fn a_replaced_model_keeps_the_submenus_still_there_open_and_levels_have_anchors() {
        let mut fx = Fixture::new(above(rect(400, 680, 40, 40)));
        fx.click(fx.row(0, 2), ms(10));
        assert_eq!(fx.feed(ms(10)), [MenuOutcome::Opened(vec![2])]);
        fx.click(fx.row(1, 23), ms(20));
        assert_eq!(fx.feed(ms(20)), [MenuOutcome::Opened(vec![2, 23])]);
        let levels: Vec<ShellId> = fx.stack.levels().collect();

        // The whole tree again, with "Later" read: every level stays, the pending one filled.
        let mut filled = model();
        *filled.submenu_mut(&[2, 23]).unwrap() = Some(MenuModel::new(vec![MenuItem::new(31, "Now")], 0));
        let before: Vec<u64> = levels.iter().map(|id| fx.stack.revision(*id).unwrap()).collect();
        fx.stack.replace_model(&mut fx.host, filled.clone());
        fx.layout();
        assert_eq!(fx.stack.levels().collect::<Vec<_>>(), levels);
        let after: Vec<u64> = levels.iter().map(|id| fx.stack.revision(*id).unwrap()).collect();
        assert!(
            before.iter().zip(&after).all(|(b, a)| a > b),
            "each level is drawn again"
        );
        assert_eq!(fx.host.frame(levels[2]).unwrap().stops.len(), 1);

        // The anchors: the level, then its rows by id with their labels and states.
        let anchors = fx.stack.anchors(levels[1]);
        let keys: Vec<&str> = anchors.iter().map(|anchor| anchor.key.as_str()).collect();
        assert_eq!(keys, ["menu", "menu:item:21", "menu:item:22", "menu:item:23"]);
        assert_eq!(anchors[2].label.as_deref(), Some("Beta"));
        assert!(anchors[2].state.selected && anchors[3].state.open);
        let root = fx.stack.anchors(levels[0]);
        let disabled = root.iter().find(|anchor| anchor.key == "menu:item:5").unwrap();
        assert!(disabled.state.disabled);
        assert!(root.iter().all(|anchor| anchor.key != "menu:item:3"), "no separator");
        assert!(fx.stack.anchors(ShellId(u64::MAX)).is_empty());

        // "More" is no longer a submenu: its level and the one above it close.
        let mut flat = filled;
        flat.items[1].kind = MenuKind::Normal;
        fx.stack.replace_model(&mut fx.host, flat);
        fx.layout();
        assert_eq!(fx.stack.levels().collect::<Vec<_>>(), [levels[0]]);
        assert!(fx.host.spec(levels[1]).is_none() && fx.host.spec(levels[2]).is_none());
        assert!(!fx.stack.anchors(levels[0]).iter().any(|anchor| anchor.state.open));
    }

    #[test]
    fn icons_line_labels_up_and_a_new_model_closes_the_submenus() {
        let icons = MenuModel::new(
            vec![
                MenuItem {
                    icon: Some(MenuIcon::Theme("firefox".into())),
                    ..MenuItem::new(1, "Firefox")
                },
                MenuItem {
                    icon: Some(MenuIcon::Image(ImageKey(7))),
                    ..MenuItem::new(2, "Tray")
                },
                MenuItem::new(3, "None"),
            ],
            0,
        );
        let frame = layout(&icons, &WidgetState::default(), size(&icons), None);
        let part = |id: u32, part: u8| frame.prims.iter().find(|prim| prim.key() == (row_id(id), part));
        assert!(matches!(part(1, PART_ICON), Some(Prim::Icon { .. })));
        assert!(matches!(part(2, PART_ICON), Some(Prim::Image { .. })));
        assert!(part(3, PART_ICON).is_none());
        let label_x: Vec<i32> = (1..=3).map(|id| part(id, PART_LABEL).unwrap().rect().loc.x).collect();
        assert_eq!(label_x, [SIDE + MENU_ICON + GAP; 3]);

        let mut fx = Fixture::new(above(rect(400, 680, 40, 40)));
        fx.click(fx.row(0, 2), ms(10));
        assert_eq!(fx.feed(ms(10)), [MenuOutcome::Opened(vec![2])]);
        let (root, sub) = (fx.level(0), fx.level(1));
        assert!(fx.stack.owns(root) && fx.stack.owns(sub));
        fx.stack
            .set_model(&mut fx.host, MenuModel::new(vec![MenuItem::new(9, "Only")], 0));
        assert!(!fx.stack.owns(sub) && fx.host.spec(sub).is_none());
        assert_eq!(fx.stack.model().items.len(), 1);
        fx.layout();
        let stops: Vec<WidgetId> = fx.host.frame(root).unwrap().stops.iter().map(|stop| stop.id).collect();
        assert_eq!(stops, [row_id(9)]);
    }

    /*
     * The whole compositor, without a GPU: the seat harness
     */

    /// The menu of a harness, and the test source for the rest (the bar).
    #[derive(Default)]
    struct Menus {
        stack: RefCell<Option<MenuStack>>,
        rest: TestSource,
    }

    struct Shared(Rc<Menus>);

    impl ShellSource for Shared {
        fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
            let stack = self.0.stack.borrow();
            match stack.as_ref().and_then(|stack| stack.size(id, cx)) {
                Some(size) => size,
                None => self.0.rest.size(id, cx),
            }
        }

        fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
            let stack = self.0.stack.borrow();
            match stack.as_ref().and_then(|stack| stack.layout(id, size, cx)) {
                Some(frame) => frame,
                None => self.0.rest.layout(id, size, cx),
            }
        }

        fn revision(&self, id: ShellId) -> u64 {
            let stack = self.0.stack.borrow();
            match stack.as_ref().and_then(|stack| stack.revision(id)) {
                Some(revision) => revision,
                None => self.0.rest.revision(id),
            }
        }
    }

    const KEY_ESCAPE: u32 = 9;
    const KEY_RETURN: u32 = 36;
    const KEY_UP: u32 = 111;
    const KEY_LEFT: u32 = 113;
    const KEY_RIGHT: u32 = 114;
    const KEY_DOWN: u32 = 116;
    const KEY_B: u32 = 56;
    const BTN_LEFT: u32 = 0x110;

    /// A harness with one 1280 × 720 output and the panel on, its menus from [`Menus`].
    fn harness() -> Option<(Harness, Rc<Menus>)> {
        let mut harness = Harness::new()?;
        harness.add_output(OUT, (1280, 720), (0, 0));
        let menus = Rc::new(Menus::default());
        harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(menus.clone()))));
        let mut on = Config::without_panel();
        on.general.panel = true;
        // Docked: the bar's buttons are where `open` anchors the menu.
        on.panel.floating = false;
        harness.state.apply_panel_config(&Config::without_panel(), &on);
        harness.dispatch();
        Some((harness, menus))
    }

    fn now(harness: &Harness) -> Duration {
        harness.state.clock.now().into()
    }

    /// Opens `model()` above the bar's third button, and lets the event loop turn.
    fn open(harness: &mut Harness, menus: &Menus) -> ShellId {
        let now = now(harness);
        let place = above(rect(92, 677, 40, 40));
        let stack = MenuStack::open(&mut harness.state.panel.host, model(), place, OUT, None, now);
        let root = stack.root().unwrap();
        *menus.stack.borrow_mut() = Some(stack);
        harness.dispatch();
        harness.state.panel_ensure_layouts();
        root
    }

    /// Feeds the menu what the host queued, as the panel's owner does after each event, and lets
    /// the event loop turn.
    fn pump(harness: &mut Harness, menus: &Menus) -> Vec<MenuOutcome> {
        harness.dispatch();
        let now = now(harness);
        let host = &mut harness.state.panel.host;
        let mut inputs: Vec<MenuInput> = host
            .take_events()
            .into_iter()
            .map(|(id, widget, how)| MenuInput::Activation(id, widget, how))
            .collect();
        inputs.extend(host.take_keys().into_iter().map(|(id, key)| MenuInput::Key(id, key)));
        inputs.extend(host.dismissed().into_iter().map(MenuInput::Dismissed));
        let mut outcomes = Vec::new();
        if let Some(stack) = menus.stack.borrow_mut().as_mut() {
            for input in inputs {
                outcomes.extend(stack.event(host, input, now));
            }
        }
        harness.dispatch();
        harness.state.panel_ensure_layouts();
        outcomes
    }

    fn tap(harness: &mut Harness, keycode: u32) {
        harness.key(keycode, KeyState::Pressed, InputSource::Physical, true);
        harness.key(keycode, KeyState::Released, InputSource::Physical, true);
    }

    fn click(harness: &mut Harness, at: Point<f64, Logical>) {
        harness.state.pointer_motion_to(at, 0, InputSource::Physical);
        let state = &mut harness.state;
        state.pointer_button(BTN_LEFT, ButtonState::Pressed, 0, InputSource::Physical);
        state.pointer_button(BTN_LEFT, ButtonState::Released, 0, InputSource::Physical);
    }

    /// The level `n` of the open menu.
    fn level(menus: &Menus, n: usize) -> Option<ShellId> {
        menus.stack.borrow().as_ref().and_then(|stack| stack.levels().nth(n))
    }

    /// The centre of item `id`'s row of level `n`, global (the output is at the origin).
    fn row_at(harness: &Harness, menus: &Menus, n: usize, id: u32) -> Point<f64, Logical> {
        let level = level(menus, n).expect("the level is open");
        let host = &harness.state.panel.host;
        let card = host.rect(level).expect("laid out");
        let row = host.frame(level).unwrap().stop_of(row_id(id)).expect("a row").rect;
        Point::from((
            f64::from(card.loc.x + row.loc.x + row.size.w / 2),
            f64::from(card.loc.y + row.loc.y + row.size.h / 2),
        ))
    }

    /// The panel surface with the keyboard, and where its keys go.
    fn keys_to(harness: &Harness) -> Option<(ShellId, ShellId)> {
        match harness.state.keyboard_focus() {
            Some(KeyboardFocusTarget::Shell(focus)) => Some((focus.id, harness.state.panel.host.key_target(focus.id))),
            _ => None,
        }
    }

    fn focused_row(harness: &Harness, level: ShellId) -> Option<WidgetId> {
        harness.state.panel.host.state(level).and_then(|state| state.focused)
    }

    #[test]
    fn a_menu_opens_with_the_keyboard_and_a_submenu_opens_after_200_ms_of_hover() {
        let Some((mut harness, menus)) = harness() else {
            return;
        };
        let _watchdog = Watchdog::new("a menu and its submenu on hover");
        let root = open(&mut harness, &menus);
        assert_eq!(keys_to(&harness), Some((root, root)));
        let host = &harness.state.panel.host;
        let bar = host.rect(host.bar(OUT).unwrap()).unwrap();
        let card = host.rect(root).unwrap();
        assert_eq!(card.loc.y + card.size.h, 677 - 5, "above the bar's button");
        assert!(card.loc.y + card.size.h < bar.loc.y);

        let more = row_at(&harness, &menus, 0, 2);
        harness.state.pointer_motion_to(more, 0, InputSource::Physical);
        assert!(pump(&mut harness, &menus).is_empty(), "not at once");
        let due = harness.state.panel.host.hover_deadline().expect("the delay is timed");
        assert!(due <= now(&harness) + SUBMENU_DELAY);
        harness.state.panel.host.hover_tick(due);
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Opened(vec![2])]);
        let sub = level(&menus, 1).expect("the submenu is open");
        // The root keeps the keyboard; its keys go to the submenu now.
        assert_eq!(keys_to(&harness), Some((root, sub)));
        tap(&mut harness, KEY_DOWN);
        assert!(pump(&mut harness, &menus).is_empty());
        assert_eq!(focused_row(&harness, sub), Some(row_id(22)));

        // Left closes it: the root has the keys again, on the row it opened from.
        tap(&mut harness, KEY_LEFT);
        assert!(pump(&mut harness, &menus).is_empty());
        assert!(harness.state.panel.host.spec(sub).is_none());
        assert_eq!(level(&menus, 1), None);
        assert_eq!(keys_to(&harness), Some((root, root)));
        assert_eq!(focused_row(&harness, root), Some(row_id(2)));
        // Left on the root does nothing.
        tap(&mut harness, KEY_LEFT);
        assert!(pump(&mut harness, &menus).is_empty());
        assert!(harness.state.panel.host.spec(root).is_some());
    }

    #[test]
    fn keys_walk_the_menu_and_escape_closes_it_a_level_at_a_time() {
        let Some((mut harness, menus)) = harness() else {
            return;
        };
        let _watchdog = Watchdog::new("a menu's keys");
        let mut app = harness.connect();
        let _toplevel = app.window(&mut harness, 300, 200);
        let window = harness.state.space.elements().last().cloned().expect("a window");
        harness.dispatch();
        let root = open(&mut harness, &menus);
        assert_eq!(keys_to(&harness), Some((root, root)));

        // Down to "More"; further down, the separator and the disabled row are skipped.
        tap(&mut harness, KEY_DOWN);
        tap(&mut harness, KEY_DOWN);
        assert!(pump(&mut harness, &menus).is_empty());
        assert_eq!(focused_row(&harness, root), Some(row_id(2)));
        tap(&mut harness, KEY_DOWN);
        tap(&mut harness, KEY_DOWN);
        pump(&mut harness, &menus);
        assert_eq!(focused_row(&harness, root), Some(row_id(4)), "the last enabled row");
        tap(&mut harness, KEY_UP);
        assert!(pump(&mut harness, &menus).is_empty());
        assert_eq!(focused_row(&harness, root), Some(row_id(2)));

        // Right opens its submenu, the keyboard on its first row.
        tap(&mut harness, KEY_RIGHT);
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Opened(vec![2])]);
        let sub = level(&menus, 1).expect("the submenu is open");
        assert_eq!(focused_row(&harness, sub), Some(row_id(21)));
        assert!(harness.state.panel.host.state(sub).unwrap().focus_visible);
        // A letter goes to the next row starting with it.
        tap(&mut harness, KEY_B);
        assert!(pump(&mut harness, &menus).is_empty());
        assert_eq!(focused_row(&harness, sub), Some(row_id(22)));

        // Escape closes the submenu, then the menu; the window gets the keyboard back.
        tap(&mut harness, KEY_ESCAPE);
        assert!(pump(&mut harness, &menus).is_empty());
        assert!(harness.state.panel.host.spec(sub).is_none());
        assert!(harness.state.panel.host.spec(root).is_some());
        assert_eq!(keys_to(&harness), Some((root, root)));
        tap(&mut harness, KEY_ESCAPE);
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Closed]);
        assert!(harness.state.panel.host.spec(root).is_none());
        let focus = harness.state.keyboard_focus();
        assert!(focus.is_some_and(|focus| focus.same_window(&window)));
    }

    #[test]
    fn enter_chooses_a_row_by_its_path() {
        let Some((mut harness, menus)) = harness() else {
            return;
        };
        let _watchdog = Watchdog::new("choosing from a menu");
        let root = open(&mut harness, &menus);
        for key in [KEY_DOWN, KEY_DOWN, KEY_RETURN] {
            tap(&mut harness, key);
        }
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Opened(vec![2])]);
        tap(&mut harness, KEY_DOWN);
        tap(&mut harness, KEY_RETURN);
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Activated(vec![2, 22])]);
        assert!(harness.state.panel.host.spec(root).is_none());
        assert_eq!(keys_to(&harness), None);
    }

    #[test]
    fn a_click_outside_the_menu_closes_it_and_reaches_no_client() {
        let Some((mut harness, menus)) = harness() else {
            return;
        };
        let _watchdog = Watchdog::new("a click outside a menu");
        let mut app = harness.connect();
        let _toplevel = app.window(&mut harness, 300, 200);
        let window = harness.state.space.elements().last().cloned().expect("a window");
        let geometry = harness.state.space.element_geometry(&window).unwrap();
        let centre = Point::from((
            f64::from(geometry.loc.x + geometry.size.w / 2),
            f64::from(geometry.loc.y + geometry.size.h / 2),
        ));
        app.sync(&mut harness);
        app.events();
        let root = open(&mut harness, &menus);
        // With a submenu open, as a person leaves a menu.
        for key in [KEY_DOWN, KEY_DOWN, KEY_RIGHT] {
            tap(&mut harness, key);
        }
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Opened(vec![2])]);
        let sub = level(&menus, 1).unwrap();
        let host = &harness.state.panel.host;
        for card in [root, sub] {
            assert!(!host.rect(card).unwrap().to_f64().contains(centre), "the window shows");
        }

        click(&mut harness, centre);
        assert_eq!(pump(&mut harness, &menus), [MenuOutcome::Closed]);
        assert!(harness.state.panel.host.spec(root).is_none());
        assert!(harness.state.panel.host.spec(sub).is_none());
        app.sync(&mut harness);
        let buttons: Vec<String> = app
            .events()
            .into_iter()
            .filter(|event| event.starts_with("pointer.button"))
            .collect();
        assert!(buttons.is_empty(), "neither the press nor the release: {buttons:?}");
        let focus = harness.state.keyboard_focus();
        assert!(focus.is_some_and(|focus| focus.same_window(&window)));
    }
}
