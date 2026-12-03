//! The launcher (03 §6.2, UX §2): an 880 × 620 card anchored above its bar button, KDE Kickoff
//! style (U4), with a search field, a left pane of Favourites, All Apps and the categories, a
//! result strip while searching (the calculator's answer, the web search) and a grid of apps.
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────────────┐
//! │ [  Search apps, calculate, convert, or search the web…             ] │ 36
//! ├───────────────────┬──────────────────────────────────────────────────┤
//! │ ★ Favourites      │ = 11                                Enter copies │ strip rows 36
//! │ ▦ All Apps        │  Search the web for "1 + 10"                    │ (only while searching)
//! │ ───────────────── │ ┌──────┐┌──────┐┌──────┐┌──────┐┌──────┐          │
//! │ ♫ Audio & Video   │ │ icon ││      ││      ││      ││      │          │ cells 128×120, icon 56
//! └───────────────────┴──────────────────────────────────────────────────┘
//! ```
//!
//! **The keyboard stays in the field.** The field is the card's only focus stop, so everything
//! typed edits it whatever is selected, and the keys the kit's navigation cannot use on a lone
//! stop come to [`LauncherPopup::key`]: ↑ and ↓ walk the strip's rows and the grid's rows, ← and →
//! the grid while a cell is selected (the caret otherwise), Page Up and Down and Home and End the
//! grid's pages and ends, Ctrl+Tab the panes, the Menu key the selected app's menu, Escape the
//! query then the card. Enter picks the selection. The selection is the launcher's own, drawn by
//! it, and so is the grid's scroll: the grid is virtualised (only the rows in view and one either
//! side are laid out, [`VirtualGrid::visible`]) and moved by the wheel and the keys.
//!
//! **Search** is [`search::rank`] over the whole catalogue, whatever pane is shown. **The
//! calculator**: every edit of a non-empty query asks the helper (`Req::Calc`, A6), at most one
//! question at a time; an edit made while one is out is asked when its answer (or its failure)
//! comes, and answers for an older query are dropped. The first selection of a query is the
//! answer once known, else the first app, else the web row. Enter before the answer came, on
//! that first selection, waits for it: the answer is taken when it comes, the first app or the
//! web row when there is none (the calculator's 3 s deadline included).
//!
//! **Effects** (A7, CORE.6): an app is launched by Skarn ([`Intent::Launch`]), a result copied
//! ([`Intent::CopyText`]), the web searched ([`Intent::WebSearch`]); each closes the card. A right
//! click on an app (or the Menu key) opens its menu: the entry's desktop actions, then "Add to
//! Favourites" or "Remove from Favourites" (`Req::SetFavourite`, shown at once and confirmed by
//! the helper's next `Favourites`). A click in the card while its menu is open closes the menu
//! and does nothing else, as Kickoff's does.
//!
//! The component ([`Launcher`]) and its popup share one state: the popup lays out through
//! `&self`, and the answers to the calculator and the menu's outcome reach the component, which
//! outlives the popup. The component has no bar item of its own: the button is the bar's
//! ([`bar::LAUNCHER`]).

pub mod search;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{Answer, AppId, CalcResult, Domain, IconRef, MainCategories, Req, Service, ServiceState},
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};

use self::search::{Category, Entry};
use super::{
    bar::{self, BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    config::{Calculator, PanelPosition},
    core::{images, model::PanelModel, PanelEvent, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton},
    strings,
    theme::{PanelText, PanelTheme},
};
use crate::{
    decor::{IconSource, Rgba},
    ui::{
        kit::{
            layout::LayoutCx,
            measure::TextMeasure,
            nav::{Direction, NavKey},
            rect,
            text_edit::{first_line, FieldKey, TextEdit},
            widget_id,
            widgets::{
                entry::{entry, ENTRY_HEIGHT},
                grid::{VirtualArea, VirtualGrid},
                menu::{MenuIcon, MenuItem, MenuModel, MenuOutcome},
                Ctx,
            },
            Align, Fit, Frame, ImageStyle, Rect, RichText, WidgetId,
        },
        UiKey,
    },
};

/// The card (03 §6.2), before the host cuts it to the room above the bar.
pub const CARD: (i32, i32) = (880, 620);
/// The smallest card everything fits in: the pane with every category, and three columns of
/// apps beside it.
pub const MIN_CARD: (i32, i32) = (
    PADDING + PANE_WIDTH + PANE_GAP + 3 * CELL.0 + SCROLLBAR + PADDING,
    PADDING + ENTRY_HEIGHT + PADDING + (2 + search::Category::ALL.len() as i32) * PANE_ROW + PANE_DIVIDER + PADDING,
);
/// How far the card stays from its output's sides and top.
const OUTPUT_MARGIN: i32 = 16;
/// The gap between the card and the bar's card under it.
const BAR_GAP: i32 = 5;
/// The resize handles' thickness along the card's edges away from its button.
const HANDLE: i32 = 6;
/// The room around the card's content.
const PADDING: i32 = 12;
/// The left pane's width and its rows' height.
const PANE_WIDTH: i32 = 200;
const PANE_ROW: i32 = 30;
/// The room the pane's divider takes between All Apps and the categories.
const PANE_DIVIDER: i32 = 9;
/// Between the pane and the grid (the vertical divider in its middle).
const PANE_GAP: i32 = 16;
/// A result strip row.
const STRIP_ROW: i32 = 36;
/// Between the strip and the grid.
const STRIP_GAP: i32 = 4;
/// A grid cell, its icon, and the room around its name.
pub const CELL: (i32, i32) = (128, 120);
const ICON: i32 = 56;
const ICON_TOP: i32 = 12;
const NAME_TOP: i32 = 74;
const NAME_SIDE: i32 = 6;
/// The grid's scrollbar.
const SCROLLBAR: i32 = 4;
/// A wheel notch without v120 steps, and one with them (the host's notch).
const NOTCH: f64 = 48.0;
/// A state that is off: a clear fill.
const OFF: Rgba = Rgba::rgba(0, 0, 0, 0);
/// The context menu's least width.
const MENU_WIDTH: i32 = 220;
/// Past the calculator query's bound, a query is not asked (01 §5.7's string bound).
const MAX_QUERY: usize = 1024;

/// The widgets.
pub const FIELD: WidgetId = widget_id("launcher/field");
const CARD_ID: WidgetId = widget_id("launcher/card");
const GRID: WidgetId = widget_id("launcher/grid");
const CALC_ROW: WidgetId = widget_id("launcher/calc");
const WEB_ROW: WidgetId = widget_id("launcher/web");
const EMPTY: WidgetId = widget_id("launcher/empty");
const DIVIDERS: WidgetId = widget_id("launcher/dividers");
const SCROLL_THUMB: WidgetId = widget_id("launcher/scrollbar");
const RESIZE_TOP: WidgetId = widget_id("launcher/resize/top");
const RESIZE_RIGHT: WidgetId = widget_id("launcher/resize/right");
const RESIZE_CORNER: WidgetId = widget_id("launcher/resize/corner");

/// The menu's rows: the favourite toggle, a separator, then the desktop actions from
/// [`MENU_ACTIONS`] on.
const MENU_FAVOURITE: u32 = 1;
const MENU_SEPARATOR: u32 = 2;
const MENU_ACTIONS: u32 = 100;

/// The Nerd Font's glyphs of the pane and the strip (`nf-md-*`).
const GLYPH_FAVOURITES: &str = "\u{f04ce}";
const GLYPH_ALL: &str = "\u{f003b}";
const GLYPH_CALC: &str = "\u{f00ec}";
const GLYPH_WEB: &str = "\u{f0349}";

/// The glyph of a category's row.
fn category_glyph(category: Category) -> &'static str {
    match category {
        Category::AudioVideo => "\u{f075a}",
        Category::Development => "\u{f0169}",
        Category::Education => "\u{f0474}",
        Category::Games => "\u{f0297}",
        Category::Graphics => "\u{f03d8}",
        Category::Internet => "\u{f059f}",
        Category::Office => "\u{f0219}",
        Category::Science => "\u{f0093}",
        Category::Settings => "\u{f0493}",
        Category::System => "\u{f0379}",
        Category::Utilities => "\u{f1064}",
        Category::Other => "\u{f01d8}",
    }
}

/// A row of the left pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Favourites,
    All,
    Category(Category),
}

impl Pane {
    /// Its row's widget.
    fn widget(self) -> WidgetId {
        widget_id(&format!("launcher/pane/{}", self.key()))
    }

    /// Its anchor's key part.
    fn key(self) -> &'static str {
        match self {
            Pane::Favourites => "favourites",
            Pane::All => "all",
            Pane::Category(category) => category.key(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Pane::Favourites => strings::LAUNCHER_FAVOURITES,
            Pane::All => strings::LAUNCHER_ALL_APPS,
            Pane::Category(category) => strings::launcher_category(category),
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Pane::Favourites => GLYPH_FAVOURITES,
            Pane::All => GLYPH_ALL,
            Pane::Category(category) => category_glyph(category),
        }
    }
}

/// What Enter picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sel {
    /// The calculator's answer.
    Calc,
    /// The web search.
    Web,
    /// The grid's cell at this index of the results.
    Cell(usize),
}

/// The calculator, for the current query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Calc {
    /// Nothing asked: no query, or no calculator.
    Idle,
    /// Asked (or about to be) as `generation`.
    Waiting { generation: u64 },
    /// Its answer: what the row shows and what Enter copies.
    Answer { display: String, copy: String },
    /// Not a calculation, or no answer in time.
    Nothing,
}

/// An app of the catalogue as the launcher shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct AppView {
    pub id: AppId,
    pub name: String,
    /// Its cell's caption, shared by every layout.
    label: Arc<RichText>,
    pub icon: IconRef,
    pub categories: MainCategories,
    /// Its desktop actions: id, name, icon.
    pub actions: Vec<(String, String, IconRef)>,
    widget: WidgetId,
}

impl AppView {
    fn of(app: &skarn_panel_proto::panel::App) -> AppView {
        AppView {
            id: app.id.clone(),
            name: app.name.clone(),
            label: Arc::new(RichText::plain(app.name.clone())),
            icon: app.icon.clone(),
            categories: app.categories,
            actions: app
                .actions
                .iter()
                .map(|action| (action.id.clone(), action.name.clone(), action.icon.clone()))
                .collect(),
            widget: app_widget(&app.id),
        }
    }
}

/// The widget of `app`'s cell.
pub fn app_widget(app: &AppId) -> WidgetId {
    widget_id(&format!("launcher/app/{}", app.0))
}

/// The launcher's state, shared by the component and its popup (see the module documentation).
#[derive(Debug)]
pub struct State {
    /// The catalogue in its order (folded name, then id), and what each is searched by.
    apps: Vec<AppView>,
    entries: Vec<Entry>,
    /// The favourites, in the order they were added (ids of uninstalled apps kept).
    favourites: Vec<AppId>,
    /// The catalogue arrived at least once, and the helper that sent it is gone.
    synced: bool,
    stale: bool,
    /// The catalogue or the favourites changed since the popup last looked.
    changed: bool,

    query: TextEdit,
    pane: Pane,
    /// The apps the grid shows, as indexes into `apps`.
    results: Vec<usize>,
    sel: Option<Sel>,
    /// The user moved the selection since the query last changed.
    moved: bool,
    /// The grid's scroll offset.
    scroll: i32,

    calc: Calc,
    /// The last calculator question's number, and the one out (at most one).
    generation: u64,
    in_flight: Option<u64>,
    /// Enter came before the answer: the answer (or the first app, or the web row) is taken
    /// when it comes.
    accept: bool,

    /// The app whose menu is open.
    menu: Option<AppId>,
    /// What the popup wants done that came of no click or key (a paste's question, an answer
    /// taken, a question asked after an answer): [`PanelPopup::take_intents`].
    outbox: Vec<Intent>,

    /// The card's size as the user last resized it (the helper keeps it in `Prefs`), before the
    /// output's room cuts it.
    size: Size<i32, Logical>,
    /// The resize handle being dragged.
    resize: Option<ResizeDrag>,
}

impl Default for State {
    fn default() -> Self {
        State {
            apps: Vec::new(),
            entries: Vec::new(),
            favourites: Vec::new(),
            synced: false,
            stale: false,
            changed: false,
            query: TextEdit::new(String::new(), MAX_QUERY),
            pane: Pane::Favourites,
            results: Vec::new(),
            sel: None,
            moved: false,
            scroll: 0,
            calc: Calc::Idle,
            generation: 0,
            in_flight: None,
            accept: false,
            menu: None,
            outbox: Vec::new(),
            size: CARD.into(),
            resize: None,
        }
    }
}

impl State {
    /// The catalogue and the favourites as `model` holds them.
    fn catalogue(&mut self, model: &PanelModel) {
        let mut apps: Vec<AppView> = model.apps().map(AppView::of).collect();
        apps.sort_by(|a, b| search::catalogue_order((&a.name, &a.id.0), (&b.name, &b.id.0)));
        // One entry per app, in the catalogue's order.
        self.entries = apps
            .iter()
            .filter_map(|view| model.app(&view.id))
            .map(|app| Entry::new(&app.name, &app.generic_name, &app.keywords, &app.comment, &app.id.0))
            .collect();
        self.apps = apps;
        self.favourites = model
            .favourites()
            .map(|favourites| favourites.ids.clone())
            .unwrap_or_default();
        let replica = model.domain(Domain::Apps);
        (self.synced, self.stale) = (replica.synced, replica.stale);
        self.changed = true;
        self.refresh();
    }

    /// Whether a query is typed.
    pub fn searching(&self) -> bool {
        !self.query.text().trim().is_empty()
    }

    /// The query as asked and searched: trimmed.
    fn trimmed(&self) -> &str {
        self.query.text().trim()
    }

    /// The index of `app` in the catalogue.
    fn index_of(&self, app: &AppId) -> Option<usize> {
        self.apps.iter().position(|view| view.id == *app)
    }

    /// The pane's rows: Favourites, All Apps, then the categories that hold an app.
    pub fn panes(&self) -> Vec<Pane> {
        let mut panes = vec![Pane::Favourites, Pane::All];
        panes.extend(
            Category::ALL
                .into_iter()
                .filter(|category| self.apps.iter().any(|app| category.holds(app.categories)))
                .map(Pane::Category),
        );
        panes
    }

    /// The grid's apps again, for the query or the pane; a selection past them is cut.
    fn refresh(&mut self) {
        self.results = if self.searching() {
            search::rank(&self.entries, self.query.text())
        } else {
            match self.pane {
                Pane::Favourites => self
                    .favourites
                    .iter()
                    .filter_map(|favourite| self.index_of(favourite))
                    .collect(),
                Pane::All => (0..self.apps.len()).collect(),
                Pane::Category(category) => (0..self.apps.len())
                    .filter(|index| category.holds(self.apps[*index].categories))
                    .collect(),
            }
        };
        if !self.panes().contains(&self.pane) {
            self.pane = Pane::All;
        }
        self.sel = match self.sel {
            Some(Sel::Cell(_)) if self.results.is_empty() => self.initial(),
            Some(Sel::Cell(index)) => Some(Sel::Cell(index.min(self.results.len() - 1))),
            Some(Sel::Calc) if self.answer().is_none() => self.initial(),
            Some(Sel::Web | Sel::Calc) if !self.searching() => None,
            sel => sel,
        };
    }

    /// The calculator's answer for the current query, when there is one.
    fn answer(&self) -> Option<(&str, &str)> {
        match &self.calc {
            Calc::Answer { display, copy } if self.searching() => Some((display, copy)),
            _ => None,
        }
    }

    /// The strip's rows while searching: the answer when there is one, then the web row.
    pub fn strip(&self) -> Vec<Sel> {
        if !self.searching() {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if self.answer().is_some() {
            rows.push(Sel::Calc);
        }
        rows.push(Sel::Web);
        rows
    }

    /// A query's first selection: the answer, else the first app, else the web row; nothing
    /// without a query.
    fn initial(&self) -> Option<Sel> {
        if !self.searching() {
            None
        } else if self.answer().is_some() {
            Some(Sel::Calc)
        } else if !self.results.is_empty() {
            Some(Sel::Cell(0))
        } else {
            Some(Sel::Web)
        }
    }

    /// Back to how the card opens: no query, Favourites, nothing selected, nothing asked.
    fn reset(&mut self) {
        self.query.clear();
        self.pane = Pane::Favourites;
        self.sel = None;
        self.moved = false;
        self.scroll = 0;
        self.calc = Calc::Idle;
        self.accept = false;
        self.menu = None;
        self.outbox.clear();
        self.refresh();
    }

    /// The query was edited: the results, the selection and the calculator follow. `calc`: a
    /// calculator is there to ask. Returns the question to send now, if any.
    fn edited(&mut self, calc: bool) -> Vec<Intent> {
        self.scroll = 0;
        self.moved = false;
        self.accept = false;
        self.calc = Calc::Idle;
        let mut intents = Vec::new();
        if self.searching() && calc {
            self.generation += 1;
            self.calc = Calc::Waiting {
                generation: self.generation,
            };
            if self.in_flight.is_none() {
                intents.push(self.ask());
            }
        }
        self.refresh();
        self.sel = self.initial();
        intents
    }

    /// The question for the current query, now out.
    fn ask(&mut self) -> Intent {
        let generation = self.generation;
        self.in_flight = Some(generation);
        Intent::Helper {
            body: Req::Calc {
                generation,
                query: self.trimmed().to_owned(),
            },
            target: ReplyTarget::Calc { generation },
        }
    }

    /// The calculator answered question `generation` (`None`: no answer, or it failed): the
    /// answer shows if it is the current query's, an Enter that waited for it is served, and a
    /// question for a newer query goes out. Whether the card shows something else.
    fn answered(&mut self, generation: u64, result: Option<CalcResult>) -> bool {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
        }
        let mut changed = false;
        if self.calc == (Calc::Waiting { generation }) {
            self.calc = match result {
                Some(result) => Calc::Answer {
                    display: result.display,
                    copy: result.copy,
                },
                None => Calc::Nothing,
            };
            if !self.moved {
                self.sel = self.initial();
            }
            if std::mem::take(&mut self.accept) {
                let picked = self.pick();
                self.outbox.extend(picked);
            }
            changed = true;
        }
        if matches!(self.calc, Calc::Waiting { .. }) && self.in_flight.is_none() {
            let ask = self.ask();
            self.outbox.push(ask);
        }
        changed
    }

    /// What Enter does now (see the module documentation).
    fn pick(&mut self) -> Vec<Intent> {
        let waiting = matches!(self.calc, Calc::Waiting { .. });
        match self.sel {
            Some(Sel::Calc) => match self.answer() {
                Some((_, copy)) => vec![Intent::CopyText(copy.to_owned()), Intent::ClosePopup],
                None => Vec::new(),
            },
            // The first selection while the answer may still come: wait for it.
            _ if waiting && !self.moved => {
                self.accept = true;
                Vec::new()
            }
            Some(Sel::Web) => vec![Intent::WebSearch(self.trimmed().to_owned()), Intent::ClosePopup],
            Some(Sel::Cell(index)) => match self.results.get(index) {
                Some(app) => vec![
                    Intent::Launch {
                        app: self.apps[*app].id.clone(),
                        action: None,
                    },
                    Intent::ClosePopup,
                ],
                None => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    /// The selection moves as `key` says over the strip's rows and the grid (`area`, which the
    /// grid's scroll follows).
    fn walk(&mut self, key: NavKey, area: &VirtualArea) -> bool {
        let strip = self.strip();
        let count = self.results.len();
        let up = key == NavKey::Arrow(Direction::Up);
        let down = key == NavKey::Arrow(Direction::Down);
        let next = match self.sel {
            None if down => strip.first().copied().or((count > 0).then_some(Sel::Cell(0))),
            None if matches!(key, NavKey::PageDown | NavKey::First) && count > 0 => Some(Sel::Cell(0)),
            None if key == NavKey::Last && count > 0 => Some(Sel::Cell(count - 1)),
            None => None,
            Some(row @ (Sel::Calc | Sel::Web)) => {
                let at = strip.iter().position(|candidate| *candidate == row).unwrap_or(0);
                if up {
                    at.checked_sub(1).map(|at| strip[at])
                } else if down {
                    strip.get(at + 1).copied().or((count > 0).then_some(Sel::Cell(0)))
                } else if matches!(key, NavKey::PageDown | NavKey::First) && count > 0 {
                    Some(Sel::Cell(0))
                } else if key == NavKey::Last && count > 0 {
                    Some(Sel::Cell(count - 1))
                } else {
                    None
                }
            }
            Some(Sel::Cell(index)) => {
                let columns = area.columns.max(1) as usize;
                if up && index < columns {
                    strip.last().copied()
                } else {
                    area.navigate(Some(index), key).map(|(index, _)| Sel::Cell(index))
                }
            }
        };
        let Some(next) = next.filter(|next| Some(*next) != self.sel) else {
            return false;
        };
        self.sel = Some(next);
        self.moved = true;
        self.scroll = match next {
            Sel::Cell(index) => area.offset_showing(index, self.scroll),
            _ => 0,
        };
        true
    }

    /// Shows `pane`: the query goes (a pane is not searched), nothing is selected.
    fn show(&mut self, pane: Pane) {
        self.query.clear();
        self.pane = pane;
        self.sel = None;
        self.moved = false;
        self.scroll = 0;
        self.calc = Calc::Idle;
        self.accept = false;
        self.refresh();
    }

    /// The next pane (the previous when `back`), from the shown one, round.
    fn cycle(&mut self, back: bool) {
        let panes = self.panes();
        let at = panes.iter().position(|pane| *pane == self.pane).unwrap_or(0);
        let next = if back {
            (at + panes.len() - 1) % panes.len()
        } else {
            (at + 1) % panes.len()
        };
        self.show(panes[next]);
    }

    /// Whether `app` is a favourite.
    fn favourite(&self, app: &AppId) -> bool {
        self.favourites.contains(app)
    }

    /// The menu of the app at `index` of the catalogue: its desktop actions, then the favourite
    /// toggle.
    fn menu_model(&self, index: usize) -> MenuModel {
        let app = &self.apps[index];
        let icon = |icon: &IconRef| match icon {
            IconRef::None => None,
            IconRef::Name(name) => Some(MenuIcon::Theme(name.clone())),
            IconRef::Image(image) => Some(MenuIcon::Image(images::key(*image))),
        };
        let mut items: Vec<MenuItem> = app
            .actions
            .iter()
            .enumerate()
            .map(|(n, (_, name, action_icon))| MenuItem {
                icon: icon(action_icon).or_else(|| icon(&app.icon)),
                ..MenuItem::new(MENU_ACTIONS + n as u32, name.clone())
            })
            .collect();
        if !items.is_empty() {
            items.push(MenuItem::separator(MENU_SEPARATOR));
        }
        let label = if self.favourite(&app.id) {
            strings::LAUNCHER_REMOVE_FAVOURITE
        } else {
            strings::LAUNCHER_ADD_FAVOURITE
        };
        items.push(MenuItem::new(MENU_FAVOURITE, label));
        MenuModel::new(items, MENU_WIDTH)
    }

    /// The menu of `app` chose item `item`.
    fn menu_chose(&mut self, app: &AppId, item: u32) -> Vec<Intent> {
        if item == MENU_FAVOURITE {
            let favourite = !self.favourite(app);
            // Shown at once; the helper's `Favourites` confirms it.
            if favourite {
                self.favourites.push(app.clone());
            } else {
                self.favourites.retain(|id| id != app);
            }
            self.refresh();
            return vec![Intent::Helper {
                body: Req::SetFavourite {
                    app: app.clone(),
                    favourite,
                },
                target: ReplyTarget::None,
            }];
        }
        let action = item.checked_sub(MENU_ACTIONS).and_then(|n| {
            self.index_of(app)
                .and_then(|index| self.apps[index].actions.get(n as usize))
        });
        match action {
            Some((action, ..)) => vec![
                Intent::Launch {
                    app: app.clone(),
                    action: Some(action.clone()),
                },
                Intent::ClosePopup,
            ],
            None => Vec::new(),
        }
    }

    /// The grid's empty state, if it is empty.
    fn empty_text(&self) -> Option<&'static str> {
        if !self.results.is_empty() {
            return None;
        }
        Some(if self.apps.is_empty() && !self.synced {
            if self.stale {
                strings::LAUNCHER_UNAVAILABLE
            } else {
                strings::LAUNCHER_LOADING
            }
        } else if self.searching() {
            strings::LAUNCHER_NO_MATCH
        } else if self.pane == Pane::Favourites {
            strings::LAUNCHER_FAVOURITES_EMPTY
        } else {
            strings::LAUNCHER_NO_MATCH
        })
    }
}

/// Whether the calculator can be asked: the config has one and the helper's is ready.
fn calculator(cx: &Cx<'_>) -> bool {
    cx.config.launcher.calculator != Calculator::Off
        && cx.world.services.get(&Service::Calc) == Some(&ServiceState::Ready)
}

// ---- the geometry --------------------------------------------------------------------------

/// Where the card's parts are, card-local.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Geometry {
    field: Rect,
    pane: Rect,
    divider: Rect,
    /// The strip's rows, top down.
    strip: Vec<Rect>,
    /// The grid's viewport.
    grid: Rect,
}

impl Geometry {
    /// The parts of a card of `size` with `strip` rows in its strip.
    fn of(size: Size<i32, Logical>, strip: usize) -> Geometry {
        let field = rect(PADDING, PADDING, size.w - 2 * PADDING, ENTRY_HEIGHT);
        let top = PADDING + ENTRY_HEIGHT + PADDING;
        let bottom = size.h - PADDING;
        let pane = rect(PADDING, top, PANE_WIDTH, (bottom - top).max(0));
        let divider = rect(PADDING + PANE_WIDTH + PANE_GAP / 2, top, 1, (bottom - top).max(0));
        let x = PADDING + PANE_WIDTH + PANE_GAP;
        let w = (size.w - PADDING - x).max(0);
        let strip: Vec<Rect> = (0..strip)
            .map(|row| rect(x, top + row as i32 * STRIP_ROW, w, STRIP_ROW))
            .collect();
        let grid_top = if strip.is_empty() {
            top
        } else {
            top + strip.len() as i32 * STRIP_ROW + STRIP_GAP
        };
        Geometry {
            field,
            pane,
            divider,
            strip,
            grid: rect(x, grid_top, w, (bottom - grid_top).max(0)),
        }
    }

    /// Where row `n` of the pane is.
    fn pane_row(&self, n: usize) -> Rect {
        let divider = if n >= 2 { PANE_DIVIDER } else { 0 };
        rect(
            self.pane.loc.x,
            self.pane.loc.y + n as i32 * PANE_ROW + divider,
            self.pane.size.w,
            PANE_ROW,
        )
    }

    /// The pane's line between All Apps and the categories.
    fn pane_divider(&self) -> Rect {
        rect(
            self.pane.loc.x + 8,
            self.pane.loc.y + 2 * PANE_ROW + PANE_DIVIDER / 2,
            self.pane.size.w - 16,
            1,
        )
    }
}

/// The grid of `count` cells.
fn grid(count: usize) -> VirtualGrid {
    VirtualGrid {
        id: GRID,
        count,
        cell: CELL.into(),
        gap: 0,
    }
}

/// The navigation record of `count` cells in `viewport` at `offset`.
fn area(count: usize, viewport: Rect, offset: i32) -> VirtualArea {
    VirtualArea {
        id: GRID,
        count,
        columns: grid(count).columns(viewport.size.w),
        row: CELL.1,
        gap: 0,
        viewport_h: viewport.size.h,
        offset,
    }
}

// ---- the component -------------------------------------------------------------------------

/// The launcher's component (see the module documentation).
#[derive(Debug, Default)]
pub struct Launcher {
    state: Rc<RefCell<State>>,
}

impl Launcher {
    /// The shared state, for the tests.
    #[cfg(test)]
    pub(crate) fn state(&self) -> std::cell::Ref<'_, State> {
        self.state.borrow()
    }
}

impl Component for Launcher {
    fn slot(&self) -> Slot {
        Slot::Launcher
    }

    // The button is the bar's own (`bar::LauncherButton`).
    fn bar_item(&self, _cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        None
    }

    fn draw_bar(&self, _cx: &Cx<'_>, _place: &SlotPlace, _paint: &mut BarPaint<'_>) {}

    fn bar_anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        Vec::new()
    }

    fn owns(&self, _widget: WidgetId) -> bool {
        false
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if world.changed.intersects(DomainSet::APPS | DomainSet::FAVOURITES) {
            self.state.borrow_mut().catalogue(model);
        }
        if world.changed.intersects(DomainSet::PREFS) {
            let mut state = self.state.borrow_mut();
            // A drag under way is the newer word; the helper's echo of it comes after.
            if state.resize.is_none() {
                state.size = model
                    .prefs()
                    .and_then(|prefs| prefs.launcher_size)
                    .map_or(CARD.into(), |(w, h)| (w as i32, h as i32).into());
            }
        }
        false
    }

    fn panel_event(&mut self, event: &PanelEvent, _world: &World) -> bool {
        if let PanelEvent::Reply {
            target: ReplyTarget::Calc { generation },
            result,
        } = event
        {
            let answer = match result {
                Ok(Answer::Calc(answer)) => answer.clone(),
                _ => None,
            };
            self.state.borrow_mut().answered(*generation, answer);
        }
        false
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Launcher {
            return None;
        }
        self.state.borrow_mut().reset();
        Some(Box::new(LauncherPopup {
            state: Rc::clone(&self.state),
            size: Cell::new(CARD.into()),
            shown: Cell::new(0..0),
        }))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Launcher).then_some(bar::LAUNCHER)
    }

    fn menu_outcome(&mut self, owner: &PopupId, outcome: MenuOutcome, _cx: &Cx<'_>) -> Vec<Intent> {
        if *owner != PopupId::Launcher {
            return Vec::new();
        }
        let mut state = self.state.borrow_mut();
        match outcome {
            MenuOutcome::Activated(path) => {
                let Some(app) = state.menu.take() else {
                    return Vec::new();
                };
                match path.first() {
                    Some(item) => state.menu_chose(&app, *item),
                    None => Vec::new(),
                }
            }
            MenuOutcome::Closed => {
                state.menu = None;
                Vec::new()
            }
            MenuOutcome::Opened(_) => Vec::new(),
        }
    }
}

// ---- the popup -----------------------------------------------------------------------------

/// The launcher's card (see the module documentation).
struct LauncherPopup {
    state: Rc<RefCell<State>>,
    /// The size it was last laid out at, for the keys' geometry.
    size: Cell<Size<i32, Logical>>,
    /// The results whose cells the last layout drew (their anchors).
    shown: Cell<std::ops::Range<usize>>,
}

/// The room for the card on `cx`'s output: the output less its margins and the bar beside the
/// card (the floating bar's gap included; under the card for a bar along the bottom, at its side
/// for one along the left or the right), `None` for an output the panel does not know.
fn room(cx: &Cx<'_>) -> Option<Size<i32, Logical>> {
    let output = cx.desk.output(cx.output)?.logical.size;
    let config = cx.config;
    let bar = config.height as i32 + if config.floating { 2 * config.margin as i32 } else { 0 };
    let (beside, between) = (bar + BAR_GAP + OUTPUT_MARGIN, 2 * OUTPUT_MARGIN);
    Some(if config.position.vertical() {
        (output.w - beside, output.h - between).into()
    } else {
        (output.w - between, output.h - beside).into()
    })
}

/// A drag of a resize handle: the handle, where on it the drag took it (handle-local) and the
/// card's size then.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ResizeDrag {
    handle: WidgetId,
    grab: (f64, f64),
    start: Size<i32, Logical>,
}

/// Which way the card grows from the corner at its button, for a bar along `edge`: to the right
/// (else to the left) and down (else up). Above a bar along the bottom it grows up and right;
/// under one along the top, or beside one along the left, down and right; beside one along the
/// right, down and left. Its resize handles are on those sides.
fn grows(edge: PanelPosition) -> (bool, bool) {
    (edge != PanelPosition::Right, edge != PanelPosition::Bottom)
}

/// The card for a wanted `size` in `room`: no smaller than [`MIN_CARD`], no larger than the room
/// (unless that is smaller than the minimum).
fn card_size(size: Size<i32, Logical>, room: Option<Size<i32, Logical>>) -> Size<i32, Logical> {
    let max = room.map_or((i32::MAX, i32::MAX), |room| (room.w, room.h));
    (
        size.w.clamp(MIN_CARD.0, max.0.max(MIN_CARD.0)),
        size.h.clamp(MIN_CARD.1, max.1.max(MIN_CARD.1)),
    )
        .into()
}

impl LauncherPopup {
    /// A drag of resize handle `handle`. The card keeps the corner at its button (it is placed
    /// by its button's edge: its bottom-left corner above a bar along the bottom, [`grows`]). The
    /// host gives a drag's points relative to the surface as it is now, less where the handle was
    /// when the drag started. On a side where the surface's origin stays put (its left edge while
    /// it grows to the right, its top while it grows down) the new length is the length at the
    /// start plus how far the point moved; on a side where the origin moves with the length (its
    /// top while it grows up, its left while it grows to the left) it is the length now less how
    /// far the point is from where the drag took the handle. (Adding the whole distance to the
    /// length now, where the origin stays put, counted the drag again at every move, and the card
    /// ran away.)
    fn resize(&self, cx: &Cx<'_>, handle: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let mut state = self.state.borrow_mut();
        match how {
            PanelActivation::DragStart { x, y } => {
                let now = self.size.get();
                state.resize = Some(ResizeDrag {
                    handle,
                    grab: (x, y),
                    start: now,
                });
                state.size = now;
                Vec::new()
            }
            PanelActivation::DragMove { x, y } => {
                let Some(ResizeDrag {
                    handle,
                    grab: (grab_x, grab_y),
                    start,
                }) = state.resize
                else {
                    return Vec::new();
                };
                let (right, down) = grows(cx.theme.bar_edge);
                let (dx, dy) = ((x - grab_x).round() as i32, (y - grab_y).round() as i32);
                let now = self.size.get();
                let mut size = now;
                if matches!(handle, RESIZE_RIGHT | RESIZE_CORNER) {
                    size.w = if right { start.w + dx } else { now.w - dx };
                }
                if matches!(handle, RESIZE_TOP | RESIZE_CORNER) {
                    size.h = if down { start.h + dy } else { now.h - dy };
                }
                state.size = card_size(size, room(cx));
                Vec::new()
            }
            PanelActivation::DragEnd => {
                if state.resize.take().is_none() {
                    return Vec::new();
                }
                let size = card_size(state.size, room(cx));
                state.size = size;
                vec![Intent::Helper {
                    body: Req::SetLauncherSize {
                        width: size.w as u32,
                        height: size.h as u32,
                    },
                    target: ReplyTarget::None,
                }]
            }
            _ => Vec::new(),
        }
    }

    /// The geometry of its last layout.
    fn geometry(&self, state: &State) -> Geometry {
        Geometry::of(self.size.get(), state.strip().len())
    }

    /// The menu of the app at `index` of the results, above `anchor` (card-local: the panel
    /// places a popup's own menus from its card, CMP.7).
    fn menu(&self, cx: &Cx<'_>, state: &mut State, index: usize, anchor: Rect) -> Vec<Intent> {
        let Some(app) = state.results.get(index).copied() else {
            return Vec::new();
        };
        state.menu = Some(state.apps[app].id.clone());
        vec![Intent::Menu {
            owner: PopupId::Launcher,
            model: state.menu_model(app),
            output: cx.output.to_owned(),
            anchor,
        }]
    }

    /// Where cell `index` of the results is (card-local), as the grid scrolled.
    fn cell_rect(&self, state: &State, index: usize) -> Rect {
        let geometry = self.geometry(state);
        let columns = grid(state.results.len()).columns(geometry.grid.size.w).max(1) as usize;
        let (row, column) = ((index / columns) as i32, (index % columns) as i32);
        rect(
            geometry.grid.loc.x + column * CELL.0,
            geometry.grid.loc.y + row * CELL.1 - state.scroll,
            CELL.0,
            CELL.1,
        )
    }

    /// Draws cell `index` of the results in `r`.
    fn draw_cell(
        &self,
        frame: &mut Frame,
        lcx: &LayoutCx<'_, '_>,
        theme: &PanelTheme,
        state: &State,
        index: usize,
        r: Rect,
    ) {
        let app = &state.apps[state.results[index]];
        let id = app.widget;
        let selected = state.sel == Some(Sel::Cell(index));
        let back = if selected {
            Some(theme.card_active)
        } else if lcx.state.hover == Some(id) {
            Some(theme.card_hover)
        } else {
            None
        };
        // Always there, clear when off: a fill coming and going would reorder the elements.
        frame.fill((id, 0), r, back.unwrap_or(OFF), [lcx.theme.radius as f32; 4]);
        frame.hit(id, r, CursorIcon::Default);
        let icon = rect(r.loc.x + (r.size.w - ICON) / 2, r.loc.y + ICON_TOP, ICON, ICON);
        match &app.icon {
            IconRef::Image(image) => frame.image(
                (id, 1),
                icon,
                images::key(*image),
                ImageStyle {
                    fit: Fit::Contain,
                    ..ImageStyle::default()
                },
            ),
            IconRef::Name(name) => frame.icon(
                (id, 1),
                icon,
                &IconSource {
                    name: Some(name.clone()),
                    app_id: app.id.0.clone(),
                    ..IconSource::default()
                },
            ),
            IconRef::None => frame.icon(
                (id, 1),
                icon,
                &IconSource {
                    app_id: app.id.0.clone(),
                    ..IconSource::default()
                },
            ),
        }
        let caption = theme.font(PanelText::Caption);
        let name = rect(
            r.loc.x + NAME_SIDE,
            r.loc.y + NAME_TOP,
            r.size.w - 2 * NAME_SIDE,
            2 * theme.line(PanelText::Caption),
        );
        frame.paragraph(
            (id, 2),
            name,
            &app.label,
            caption,
            theme.text,
            theme.accent,
            2,
            Align::Centre,
        );
    }

    /// Draws a strip row `row` in `r`.
    fn draw_strip(
        &self,
        frame: &mut Frame,
        lcx: &LayoutCx<'_, '_>,
        theme: &PanelTheme,
        state: &State,
        row: Sel,
        r: Rect,
    ) {
        let id = match row {
            Sel::Calc => CALC_ROW,
            _ => WEB_ROW,
        };
        let back = if state.sel == Some(row) {
            Some(theme.card_active)
        } else if lcx.state.hover == Some(id) {
            Some(theme.card_hover)
        } else {
            None
        };
        // Always there, clear when off: a fill coming and going would reorder the elements.
        frame.fill((id, 0), r, back.unwrap_or(OFF), [lcx.theme.radius as f32; 4]);
        frame.hit(id, r, CursorIcon::Default);
        let glyph = rect(r.loc.x + 10, r.loc.y, 20, r.size.h);
        let text = rect(r.loc.x + 38, r.loc.y, r.size.w - 38 - 12, r.size.h);
        match row {
            Sel::Calc => {
                let (display, _) = state.answer().unwrap_or_default();
                frame.text(
                    (id, 1),
                    glyph,
                    GLYPH_CALC,
                    theme.font(PanelText::GlyphSmall),
                    theme.subtext,
                    Align::Centre,
                );
                frame.text(
                    (id, 2),
                    text,
                    display,
                    theme.font(PanelText::Title),
                    theme.text,
                    Align::Start,
                );
                frame.text(
                    (id, 3),
                    text,
                    strings::LAUNCHER_ENTER_COPIES,
                    theme.font(PanelText::Caption),
                    theme.subtext,
                    Align::End,
                );
            }
            _ => {
                frame.text(
                    (id, 1),
                    glyph,
                    GLYPH_WEB,
                    theme.font(PanelText::GlyphSmall),
                    theme.subtext,
                    Align::Centre,
                );
                frame.text(
                    (id, 2),
                    text,
                    &strings::launcher_web_search(state.trimmed()),
                    theme.font(PanelText::Body),
                    theme.text,
                    Align::Start,
                );
            }
        }
    }

    /// Draws the pane's row of `pane` in `r`.
    fn draw_pane(
        &self,
        frame: &mut Frame,
        lcx: &LayoutCx<'_, '_>,
        theme: &PanelTheme,
        state: &State,
        pane: Pane,
        r: Rect,
    ) {
        let id = pane.widget();
        let current = !state.searching() && state.pane == pane;
        let back = if current {
            Some(theme.card_active)
        } else if lcx.state.hover == Some(id) {
            Some(theme.card_hover)
        } else {
            None
        };
        // Always there, clear when off: a fill coming and going would reorder the elements.
        frame.fill((id, 0), r, back.unwrap_or(OFF), [lcx.theme.control_radius as f32; 4]);
        frame.hit(id, r, CursorIcon::Default);
        frame.text(
            (id, 1),
            rect(r.loc.x + 8, r.loc.y, 16, r.size.h),
            pane.glyph(),
            theme.font(PanelText::GlyphSmall),
            theme.text,
            Align::Centre,
        );
        frame.text(
            (id, 2),
            rect(r.loc.x + 32, r.loc.y, r.size.w - 40, r.size.h),
            pane.label(),
            theme.font(PanelText::Body),
            theme.text,
            Align::Start,
        );
    }
}

impl PanelPopup for LauncherPopup {
    fn id(&self) -> PopupId {
        PopupId::Launcher
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        card_size(self.state.borrow().size, room(cx))
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        self.size.set(size);
        let state = self.state.borrow();
        let theme = cx.theme;
        let geometry = Geometry::of(size, state.strip().len());
        let mut frame = Frame::new(size);
        let bounds = frame.bounds();
        // The card and its hairline rim.
        crate::ui::kit::widgets::rimmed_card(
            &mut frame,
            CARD_ID,
            bounds,
            lcx.theme.card,
            theme.border,
            lcx.theme.radius as f32,
            lcx.scale,
        );

        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        let focused = lcx.state.focused == Some(FIELD);
        entry(
            &mut frame,
            &ctx,
            lcx.measure,
            FIELD,
            geometry.field,
            &state.query,
            strings::LAUNCHER_PLACEHOLDER,
            focused,
        );

        for (n, pane) in state.panes().into_iter().enumerate() {
            let r = geometry.pane_row(n);
            if r.loc.y + r.size.h > geometry.pane.loc.y + geometry.pane.size.h {
                break;
            }
            self.draw_pane(&mut frame, lcx, theme, &state, pane, r);
        }
        frame.fill((DIVIDERS, 0), geometry.pane_divider(), theme.divider, [0.0; 4]);
        frame.fill((DIVIDERS, 1), geometry.divider, theme.divider, [0.0; 4]);

        for (row, r) in state.strip().into_iter().zip(&geometry.strip) {
            self.draw_strip(&mut frame, lcx, theme, &state, row, *r);
        }

        // The grid: its background takes the wheel between cells, the rows in view are drawn.
        let viewport = geometry.grid;
        let grid = grid(state.results.len());
        let content = grid.content_height(viewport.size.w);
        let offset = state.scroll.clamp(0, (content - viewport.size.h).max(0));
        frame.hit(GRID, viewport, CursorIcon::Default);
        let visible = grid.visible(viewport, offset);
        self.shown.set(visible.clone());
        frame.clipped(GRID, viewport, |frame| {
            for index in visible {
                let r = self.cell_rect(&state, index);
                self.draw_cell(frame, lcx, theme, &state, index, r);
            }
        });
        if content > viewport.size.h && viewport.size.h > 0 {
            let h = viewport.size.h;
            let thumb = (h * h / content.max(1)).clamp(24.min(h), h);
            let max = (content - h).max(1);
            let y = viewport.loc.y + ((h - thumb) as i64 * offset as i64 / max as i64) as i32;
            frame.fill(
                (SCROLL_THUMB, 0),
                rect(viewport.loc.x + viewport.size.w - SCROLLBAR, y, SCROLLBAR, thumb),
                theme.subtext.with_alpha(0x80),
                [SCROLLBAR as f32 / 2.0; 4],
            );
        }
        if let Some(text) = state.empty_text() {
            let line = theme.line(PanelText::Body);
            let at = rect(viewport.loc.x, viewport.loc.y + 3 * line, viewport.size.w, line);
            frame.text(
                (EMPTY, 0),
                at,
                text,
                theme.font(PanelText::Body),
                theme.subtext,
                Align::Centre,
            );
        }
        // The resize handles, on the edges away from the button (above a bar along the bottom
        // the card grows up and right: `grows`), over everything else. `RESIZE_TOP` is the
        // handle of the card's height and `RESIZE_RIGHT` that of its width, whichever edges
        // they are on.
        let (right, down) = grows(cx.theme.bar_edge);
        let x = if right { size.w - HANDLE } else { 0 };
        let y = if down { size.h - HANDLE } else { 0 };
        let corner_x = if right { size.w - 2 * HANDLE } else { 0 };
        let corner_y = if down { size.h - 2 * HANDLE } else { 0 };
        let (across, along, corner) = match (right, down) {
            (true, false) => (CursorIcon::NResize, CursorIcon::EResize, CursorIcon::NeResize),
            (true, true) => (CursorIcon::SResize, CursorIcon::EResize, CursorIcon::SeResize),
            (false, true) => (CursorIcon::SResize, CursorIcon::WResize, CursorIcon::SwResize),
            (false, false) => (CursorIcon::NResize, CursorIcon::WResize, CursorIcon::NwResize),
        };
        frame.drag_free(RESIZE_TOP, rect(0, y, size.w, HANDLE), across);
        frame.drag_free(RESIZE_RIGHT, rect(x, 0, HANDLE, size.h), along);
        frame.drag_free(
            RESIZE_CORNER,
            rect(corner_x, corner_y, 2 * HANDLE, 2 * HANDLE),
            corner,
        );
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        if matches!(widget, RESIZE_TOP | RESIZE_RIGHT | RESIZE_CORNER) {
            return self.resize(cx, widget, how);
        }
        let mut state = self.state.borrow_mut();
        // A click in the card while its menu is open only closes the menu (Kickoff).
        if state.menu.is_some() && matches!(how, PanelActivation::Click { .. }) {
            state.menu = None;
            return vec![Intent::CloseMenu {
                owner: PopupId::Launcher,
            }];
        }
        let cell = state.results.iter().position(|app| state.apps[*app].widget == widget);
        match how {
            PanelActivation::Key(_) if widget == FIELD => state.pick(),
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => {
                if let Some(index) = cell {
                    state.sel = Some(Sel::Cell(index));
                    state.moved = true;
                    return state.pick();
                }
                let row = match widget {
                    CALC_ROW => Some(Sel::Calc),
                    WEB_ROW => Some(Sel::Web),
                    _ => None,
                };
                if let Some(row) = row.filter(|row| state.strip().contains(row)) {
                    state.sel = Some(row);
                    state.moved = true;
                    return state.pick();
                }
                if let Some(pane) = state.panes().into_iter().find(|pane| pane.widget() == widget) {
                    state.show(pane);
                }
                Vec::new()
            }
            PanelActivation::Click {
                button: MouseButton::Right,
                ..
            } => match cell {
                Some(index) => {
                    state.sel = Some(Sel::Cell(index));
                    state.moved = true;
                    let anchor = self.cell_rect(&state, index);
                    self.menu(cx, &mut state, index, anchor)
                }
                None => Vec::new(),
            },
            PanelActivation::Wheel { dy, v120, .. } if cell.is_some() || widget == GRID => {
                let delta = match v120 {
                    Some(steps) => f64::from(steps) / 120.0 * NOTCH,
                    None => dy,
                };
                let geometry = self.geometry(&state);
                let content = grid(state.results.len()).content_height(geometry.grid.size.w);
                let max = (content - geometry.grid.size.h).max(0);
                state.scroll = (state.scroll + delta.round() as i32).clamp(0, max);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn key(&mut self, cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        let mut state = self.state.borrow_mut();
        let mods = key.mods;
        let plain = !(mods.ctrl || mods.alt || mods.logo || mods.shift);
        let geometry = self.geometry(&state);
        let area = area(state.results.len(), geometry.grid, state.scroll);
        let nav = match key.modified {
            Keysym::Up | Keysym::KP_Up => Some(NavKey::Arrow(Direction::Up)),
            Keysym::Down | Keysym::KP_Down => Some(NavKey::Arrow(Direction::Down)),
            Keysym::Page_Up | Keysym::KP_Page_Up => Some(NavKey::PageUp),
            Keysym::Page_Down | Keysym::KP_Page_Down => Some(NavKey::PageDown),
            // Home and End are the grid's while it has cells, the caret's otherwise.
            Keysym::Home | Keysym::KP_Home if !state.results.is_empty() => Some(NavKey::First),
            Keysym::End | Keysym::KP_End if !state.results.is_empty() => Some(NavKey::Last),
            // Left and Right walk the grid while a cell is selected.
            Keysym::Left | Keysym::KP_Left if matches!(state.sel, Some(Sel::Cell(_))) => {
                Some(NavKey::Arrow(Direction::Left))
            }
            Keysym::Right | Keysym::KP_Right if matches!(state.sel, Some(Sel::Cell(_))) => {
                Some(NavKey::Arrow(Direction::Right))
            }
            _ => None,
        };
        if let Some(nav) = nav.filter(|_| plain) {
            state.walk(nav, &area);
            return (true, Vec::new());
        }
        match key.modified {
            Keysym::Return | Keysym::KP_Enter if plain => return (true, state.pick()),
            // Ctrl+Tab and Ctrl+Shift+Tab: the next and previous pane.
            Keysym::Tab | Keysym::ISO_Left_Tab if mods.ctrl && !mods.alt && !mods.logo => {
                let back = mods.shift || key.modified == Keysym::ISO_Left_Tab;
                state.cycle(back);
                return (true, Vec::new());
            }
            // Escape clears the query; with none, it is the panel's (the card closes).
            Keysym::Escape if plain && !state.query.text().is_empty() => {
                state.query.clear();
                state.edited(false);
                return (true, Vec::new());
            }
            // The Menu key (or Shift+F10): the selected app's menu, above its cell.
            Keysym::Menu | Keysym::F10 if key.modified == Keysym::Menu || (mods.shift && !mods.ctrl) => {
                return match state.sel {
                    Some(Sel::Cell(index)) => {
                        let anchor = self.cell_rect(&state, index);
                        (true, self.menu(cx, &mut state, index, anchor))
                    }
                    _ => (true, Vec::new()),
                };
            }
            _ => {}
        }
        match TextEdit::field_key(key) {
            Some(FieldKey::Edit(edit)) => {
                let before = state.query.text().to_owned();
                let changed = state.query.apply(edit);
                if changed && state.query.text() != before {
                    let intents = state.edited(calculator(cx));
                    return (true, intents);
                }
                (changed, Vec::new())
            }
            // The panel reads the clipboard and hands the text to `paste`.
            Some(FieldKey::Paste) => (true, Vec::new()),
            _ => (false, Vec::new()),
        }
    }

    fn paste(&mut self, cx: &Cx<'_>, text: String) -> bool {
        let mut state = self.state.borrow_mut();
        if !state.query.insert_str(first_line(&text)) {
            return false;
        }
        let intents = state.edited(calculator(cx));
        state.outbox.extend(intents);
        true
    }

    fn model_changed(&mut self, _model: &PanelModel, _world: &World) -> bool {
        std::mem::take(&mut self.state.borrow_mut().changed)
    }

    fn panel_event(&mut self, event: &PanelEvent, _world: &World) -> bool {
        // The component took the answer into the shared state first.
        matches!(
            event,
            PanelEvent::Reply {
                target: ReplyTarget::Calc { .. },
                ..
            }
        )
    }

    fn take_intents(&mut self) -> Vec<Intent> {
        std::mem::take(&mut self.state.borrow_mut().outbox)
    }

    fn anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let state = self.state.borrow();
        let query = state.query.text().to_owned();
        let selected = |sel: Sel| AnchorState {
            selected: state.sel == Some(sel),
            ..AnchorState::default()
        };
        let mut anchors = vec![
            // The first: a popup's kind in `panel-layout` (L31).
            AnchorSpec::surface("launcher").label(query.clone()),
            AnchorSpec::widget("launcher:search", FIELD).label(query),
        ];
        anchors.extend(state.panes().into_iter().map(|pane| {
            AnchorSpec::widget(format!("launcher:pane:{}", pane.key()), pane.widget())
                .label(pane.label())
                .state(AnchorState {
                    selected: !state.searching() && state.pane == pane,
                    ..AnchorState::default()
                })
        }));
        for row in state.strip() {
            anchors.push(match row {
                Sel::Calc => AnchorSpec::widget("launcher:result", CALC_ROW)
                    .label(state.answer().map(|(_, copy)| copy.to_owned()).unwrap_or_default())
                    .state(selected(Sel::Calc)),
                _ => AnchorSpec::widget("launcher:web", WEB_ROW)
                    .label(strings::launcher_web_search(state.trimmed()))
                    .state(selected(Sel::Web)),
            });
        }
        let shown = self.shown.take();
        self.shown.set(shown.clone());
        anchors.extend(shown.filter_map(|index| {
            let app = &state.apps[*state.results.get(index)?];
            Some(
                AnchorSpec::widget(format!("launcher:app:{}.desktop", app.id.0), app.widget)
                    .label(app.name.clone())
                    .state(selected(Sel::Cell(index))),
            )
        }));
        if let Some(text) = state.empty_text() {
            anchors.push(AnchorSpec::widget("launcher:empty", EMPTY).label(text));
        }
        anchors
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        // A question still out stays counted: its answer is dropped when it comes.
        self.state.borrow_mut().reset();
        Vec::new()
    }
}

#[cfg(test)]
mod tests;
