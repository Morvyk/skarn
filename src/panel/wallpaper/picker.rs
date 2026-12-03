//! The wallpaper picker (03 §6.13.2, UX §12): `Super+W` (`panel-toggle wallpaper`) shows every
//! picture of `[panel.wallpaper] folder` as a grid of thumbnails over the whole output, and the
//! one chosen becomes the wallpaper of every output.
//!
//! ```text
//! ┌ output ─────────────────────────────────────────────────────────────┐
//! │ 35 % scrim                                                          │
//! │   ┌ min(1180, W − 80) × min(760, H − 120) ───────────────────────┐  │
//! │   │ [ Search wallpapers                    ]         386 images  │  │
//! │   │ ┌──────┐┌──────┐┌──────┐┌──────┐                             │  │
//! │   │ │ 16:9 ││      ││      ││      │  ⌊width / 270⌋ columns       │  │
//! │   │ └──────┘└──────┘└──────┘└──────┘  4 px inset, radius 6        │  │
//! │   └──────────────────────────────────────────────────────────────┘  │
//! └─────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! It is a popup of the panel's popup band placed over the whole output (the card centred in its
//! scrim), not one of S1's modal dialogs as 03 §6.13.2 has it: the dialogs' layout has no text
//! measure for the kit's search field, and a panel popup has the panel's anchors, keys and helper
//! requests. A click on the scrim closes it, as Escape does.
//!
//! The grid is virtual: only the rows in view, and one either side, are laid out, and only their
//! cells' thumbnails are asked of the helper (`WallpaperThumbs`, at most 256 at a time); they
//! arrive as the helper makes them. The picker keeps the selection and the scroll itself rather
//! than in the host's widget state, which a popup cannot write: it opens selecting and showing
//! the current wallpaper (as soon as the helper's scan lists it), the arrows, Page Up and Down,
//! Home and End move the selection, the wheel scrolls, typing filters by relative path (every
//! word, ignoring case), and Enter or a click chooses (`WallpaperSet`, persisted by the helper,
//! drawn by the band on every output). The current wallpaper has a 2 px accent border; the
//! selected or hovered cell a 2 px text border and its file name on a strip at its bottom.
//!
//! While the picker is open the helper keeps the folder's listing fresh (`Watch.WALLPAPERS`,
//! which also starts the first scan). Its states: "Scanning…" while the first scan runs, "No
//! images in <folder>", "<folder> does not exist".
//!
//! Anchors: `wallpaper-picker` (the surface), `wallpaper-picker:search` (labelled with the query),
//! `wallpaper-picker:count`, `wallpaper-picker:status` (when a state line shows) and
//! `wallpaper:<relative path>` for each cell laid out (`selected` for the current wallpaper,
//! `focused` for the keyboard's selection).

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ops::Range,
    rc::Rc,
    sync::Arc,
};

use skarn_panel_proto::{
    common::{bounds, DomainSet, WatchSet},
    panel::{FolderState, ImageId, Req, WallpaperFolder, WallpaperId},
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};

use crate::{
    decor::Rgba,
    panel::{
        bar::{BarItem, Slot, SlotPlace},
        component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
        core::{images, model::PanelModel, ReplyTarget},
        host::{AnchorSpec, AnchorState, MouseButton, Place},
        strings,
        theme::PanelText,
    },
    ui::{
        kit::{
            image::Fit,
            inset,
            layout::LayoutCx,
            measure::TextMeasure,
            nav::NavKey,
            rect,
            text_edit::{EditKey, FieldKey, TextEdit},
            widget_id,
            widgets::{entry::entry, grid::VirtualArea, Ctx},
            Align, Frame, ImageStyle, Rect, WidgetId,
        },
        UiKey,
    },
};

/// The card's largest size, and the room it leaves around it on a smaller output (Q
/// `modules/WallpaperPicker.qml:12-13`).
pub const CARD_MAX: (i32, i32) = (1180, 760);
pub const CARD_MARGIN: (i32, i32) = (80, 120);
/// A cell is at least this wide: the columns are ⌊width / 270⌋.
pub const MIN_CELL: i32 = 270;
/// The room inside the card's edge.
const PAD: i32 = 16;
/// The search row's height, and the gap under it.
const TOP_ROW: i32 = 36;
const TOP_GAP: i32 = 12;
/// The count's width at the search row's right end.
const COUNT_W: i32 = 180;
/// A cell's picture is this far inside it, rounded this much.
const INSET: i32 = 4;
const RADIUS: f32 = 6.0;
/// The border of the current and the selected cell.
const BORDER: i32 = 2;
/// The file-name strip at a selected cell's bottom.
const STRIP: i32 = 22;
/// The scroll a wheel notch makes (as the host's scroll views).
const NOTCH: f64 = 48.0;
/// The scrollbar's width at the grid's right edge.
const SCROLLBAR_W: i32 = 4;
/// The longest query kept.
const MAX_QUERY: usize = 256;

/// Black at 35 %: the scrim over the output.
const SCRIM_COLOUR: Rgba = Rgba::rgba(0, 0, 0, 89);
/// Black at 60 %: under a cell's file name.
const STRIP_COLOUR: Rgba = Rgba::rgba(0, 0, 0, 153);
const NONE: Rgba = Rgba::rgba(0, 0, 0, 0);

const SCRIM: WidgetId = widget_id("wallpaper-picker/scrim");
const CARD: WidgetId = widget_id("wallpaper-picker/card");
const SEARCH: WidgetId = widget_id("wallpaper-picker/search");
const COUNT: WidgetId = widget_id("wallpaper-picker/count");
const GRID: WidgetId = widget_id("wallpaper-picker/grid");
const STATUS: WidgetId = widget_id("wallpaper-picker/status");
const SCROLLBAR: WidgetId = widget_id("wallpaper-picker/scrollbar");

/// The widget of the cell of wallpaper `id`.
pub fn cell_widget(id: WallpaperId) -> WidgetId {
    widget_id(&format!("wallpaper-picker/cell/{}", id.0))
}

/// `top` drawn over `below`, opaque.
fn over(top: Rgba, below: Rgba) -> Rgba {
    let a = f32::from(top.a) / 255.0;
    let mix = |t: u8, b: u8| (f32::from(t) * a + f32::from(b) * (1.0 - a)).round() as u8;
    Rgba::rgb(mix(top.r, below.r), mix(top.g, below.g), mix(top.b, below.b))
}

/// The columns of a grid `width` wide: ⌊width / 270⌋, at least one.
pub fn picker_columns(width: i32) -> i32 {
    (width / MIN_CELL).max(1)
}

/// Where everything of the picker is on an output of logical size `host`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub card: Rect,
    pub search: Rect,
    pub count: Rect,
    /// The grid's viewport.
    pub grid: Rect,
    pub columns: i32,
    /// A cell's size (16:9); the cells touch, their pictures are inset.
    pub cell: Size<i32, Logical>,
}

impl Geometry {
    pub fn new(host: Size<i32, Logical>) -> Geometry {
        let w = CARD_MAX.0.min(host.w - CARD_MARGIN.0).max(PAD * 2 + 1);
        let h = CARD_MAX
            .1
            .min(host.h - CARD_MARGIN.1)
            .max(PAD * 2 + TOP_ROW + TOP_GAP + 1);
        let card = rect((host.w - w) / 2, (host.h - h) / 2, w, h);
        let inner_w = w - 2 * PAD;
        let (x, y) = (card.loc.x + PAD, card.loc.y + PAD);
        let count_w = COUNT_W.min(inner_w / 3);
        let search = rect(x, y, inner_w - count_w - TOP_GAP, TOP_ROW);
        let count = rect(x + inner_w - count_w, y, count_w, TOP_ROW);
        let grid_y = y + TOP_ROW + TOP_GAP;
        let grid = rect(x, grid_y, inner_w, card.loc.y + h - PAD - grid_y);
        let columns = picker_columns(inner_w);
        let cell_w = (inner_w / columns).max(1);
        Geometry {
            card,
            search,
            count,
            grid,
            columns,
            cell: (cell_w, (cell_w * 9 / 16).max(1)).into(),
        }
    }

    /// The grid's content height for `count` cells.
    pub fn content_height(&self, count: usize) -> i32 {
        count.div_ceil(self.columns as usize) as i32 * self.cell.h
    }

    /// The largest scroll offset for `count` cells.
    pub fn max_offset(&self, count: usize) -> i32 {
        (self.content_height(count) - self.grid.size.h).max(0)
    }

    /// Where cell `index` is, the grid scrolled to `offset`.
    pub fn cell_rect(&self, index: usize, offset: i32) -> Rect {
        let (row, column) = (index as i32 / self.columns, index as i32 % self.columns);
        rect(
            self.grid.loc.x + column * self.cell.w,
            self.grid.loc.y + row * self.cell.h - offset,
            self.cell.w,
            self.cell.h,
        )
    }

    /// The cells of the rows that intersect the grid scrolled to `offset`, and one row either
    /// side of them, of `count`.
    pub fn visible(&self, count: usize, offset: i32) -> Range<usize> {
        if count == 0 || self.grid.size.h <= 0 {
            return 0..0;
        }
        let pitch = self.cell.h.max(1);
        let first = (offset / pitch - 1).max(0) as usize;
        let last = ((offset + self.grid.size.h - 1).max(0) / pitch + 1) as usize;
        let columns = self.columns as usize;
        (first * columns).min(count)..((last + 1) * columns).min(count)
    }

    /// The keyboard's record of the grid: `count` cells scrolled to `offset`.
    fn area(&self, count: usize, offset: i32) -> VirtualArea {
        VirtualArea {
            id: GRID,
            count,
            columns: self.columns,
            row: self.cell.h,
            gap: 0,
            viewport_h: self.grid.size.h,
            offset,
        }
    }
}

// ---- what the picker shows ----------------------------------------------------------------

/// A picture of the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: WallpaperId,
    pub path: String,
    pub rel_path: String,
    /// The file's name: the strip under a selected cell.
    pub name: String,
    pub thumb: Option<ImageId>,
}

/// The helper's listing of the folder, as the picker draws it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    pub folder: Option<WallpaperFolder>,
    /// By relative path, ignoring case.
    pub entries: Vec<Entry>,
    /// The chosen wallpaper's absolute path (`Prefs.wallpaper`).
    pub current: Option<String>,
}

impl Catalogue {
    /// The listing in `model`.
    pub fn from_model(model: &PanelModel) -> Catalogue {
        let mut entries: Vec<Entry> = model
            .wallpapers()
            .map(|item| Entry {
                id: item.id,
                path: item.path.clone(),
                rel_path: item.rel_path.clone(),
                name: item.rel_path.rsplit('/').next().unwrap_or(&item.rel_path).to_owned(),
                thumb: item.thumb,
            })
            .collect();
        entries.sort_by_cached_key(|entry| (entry.rel_path.to_lowercase(), entry.rel_path.clone()));
        Catalogue {
            folder: model.wallpaper_folder().cloned(),
            entries,
            current: model.prefs().and_then(|prefs| prefs.wallpaper.clone()),
        }
    }

    /// The current wallpaper's place in `entries`.
    fn current_index(&self) -> Option<usize> {
        let current = self.current.as_deref()?;
        self.entries.iter().position(|entry| entry.path == current)
    }
}

/// The entries whose relative path holds every word of `query`, ignoring case, in order (all of
/// them for a blank query).
pub fn filter(entries: &[Entry], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            let path = entry.rel_path.to_lowercase();
            words.iter().all(|word| path.contains(word.as_str()))
        })
        .map(|(index, _)| index)
        .collect()
}

/// The picker's state (see the module documentation), shared by its popup and its component,
/// which asks the helper for thumbnails as the listing changes.
#[derive(Debug)]
pub struct Picker {
    catalogue: Arc<Catalogue>,
    search: TextEdit,
    /// The entries the query keeps, as indexes into the catalogue.
    shown: Vec<usize>,
    /// The keyboard's selection, as an index into `shown`.
    selected: Option<usize>,
    offset: i32,
    /// The output's logical size, as last laid out.
    host: Cell<Size<i32, Logical>>,
    /// The thumbnails asked for.
    requested: HashSet<WallpaperId>,
    /// Until the user moves: the current wallpaper is selected and shown once listed.
    follow_current: bool,
    /// The listing changed since the popup was last laid out.
    changed: bool,
    closed: bool,
}

impl Picker {
    /// The picker over `catalogue` on an output of `host`, on the current wallpaper.
    pub fn new(catalogue: Arc<Catalogue>, host: Size<i32, Logical>) -> Picker {
        let mut picker = Picker {
            shown: (0..catalogue.entries.len()).collect(),
            catalogue,
            search: TextEdit::new(String::new(), MAX_QUERY),
            selected: None,
            offset: 0,
            host: Cell::new(host),
            requested: HashSet::new(),
            follow_current: true,
            changed: false,
            closed: false,
        };
        picker.select_current();
        picker
    }

    fn geometry(&self) -> Geometry {
        Geometry::new(self.host.get())
    }

    /// The entry at `index` of what is shown.
    fn entry(&self, index: usize) -> Option<&Entry> {
        self.shown.get(index).and_then(|at| self.catalogue.entries.get(*at))
    }

    /// The selected entry.
    pub fn selected(&self) -> Option<&Entry> {
        self.entry(self.selected?)
    }

    /// The scroll offset.
    #[cfg(test)]
    pub fn offset(&self) -> i32 {
        self.offset
    }

    /// The query.
    #[cfg(test)]
    pub fn query(&self) -> &str {
        self.search.text()
    }

    /// Selects and shows the current wallpaper, if it is shown.
    fn select_current(&mut self) {
        let Some(current) = self.catalogue.current_index() else {
            return;
        };
        if let Some(index) = self.shown.iter().position(|at| *at == current) {
            self.select(index);
        }
    }

    /// Selects `index` of what is shown and scrolls to it.
    fn select(&mut self, index: usize) {
        let geometry = self.geometry();
        self.selected = Some(index);
        self.offset = geometry
            .area(self.shown.len(), self.offset)
            .offset_showing(index, self.offset);
    }

    /// The listing is `catalogue` now: the query is applied again, the selection kept on its
    /// picture (else the current wallpaper's while following it).
    pub fn set_catalogue(&mut self, catalogue: Arc<Catalogue>) {
        if *catalogue == *self.catalogue {
            return;
        }
        let kept = self.selected().map(|entry| entry.id);
        self.catalogue = catalogue;
        self.shown = filter(&self.catalogue.entries, self.search.text());
        self.selected = kept.and_then(|id| self.shown.iter().position(|at| self.catalogue.entries[*at].id == id));
        if self.follow_current {
            self.select_current();
        }
        self.offset = self.offset.clamp(0, self.geometry().max_offset(self.shown.len()));
        self.changed = true;
    }

    /// The query changed: the first match is selected, the grid back at its top.
    fn refilter(&mut self) {
        self.follow_current = false;
        self.shown = filter(&self.catalogue.entries, self.search.text());
        self.offset = 0;
        self.selected = (!self.shown.is_empty()).then_some(0);
    }

    /// Moves the selection as `key` says; whether it moved or scrolled.
    pub fn navigate(&mut self, key: NavKey) -> bool {
        let area = self.geometry().area(self.shown.len(), self.offset);
        let Some((index, offset)) = area.navigate(self.selected, key) else {
            return false;
        };
        self.follow_current = false;
        let moved = self.selected != Some(index) || self.offset != offset;
        self.selected = Some(index);
        self.offset = offset;
        moved
    }

    /// Scrolls by `delta` logical pixels (down positive); whether it moved. The picker stops
    /// following the current wallpaper: the thumbnails that arrive for the rows scrolled into
    /// view change the listing, which would otherwise scroll the current one back into view.
    pub fn scroll_by(&mut self, delta: i32) -> bool {
        let max = self.geometry().max_offset(self.shown.len());
        let offset = (self.offset + delta).clamp(0, max);
        let moved = offset != self.offset;
        self.offset = offset;
        if moved {
            self.follow_current = false;
        }
        moved
    }

    /// The requests for the thumbnails of the cells in view (and a row either side) that have
    /// none and were not asked for yet.
    pub fn thumbs_wanted(&mut self) -> Vec<Intent> {
        let range = self.geometry().visible(self.shown.len(), self.offset);
        let wanted: Vec<WallpaperId> = self.shown[range]
            .iter()
            .map(|at| &self.catalogue.entries[*at])
            .filter(|entry| entry.thumb.is_none())
            .map(|entry| entry.id)
            .filter(|id| !self.requested.contains(id))
            .collect();
        self.requested.extend(wanted.iter().copied());
        wanted
            .chunks(bounds::WALLPAPER_THUMBS)
            .map(|ids| Intent::Helper {
                body: Req::WallpaperThumbs { ids: ids.to_vec() },
                target: ReplyTarget::WallpaperThumbs,
            })
            .collect()
    }

    /// What choosing entry `index` of what is shown does: the helper sets it (and keeps it), and
    /// the picker closes.
    fn choose(&self, index: usize) -> Vec<Intent> {
        let Some(entry) = self.entry(index) else {
            return Vec::new();
        };
        vec![
            Intent::Helper {
                body: Req::WallpaperSet { id: entry.id },
                target: ReplyTarget::None,
            },
            Intent::ClosePopup,
        ]
    }

    /// The line shown in place of the grid, if any.
    fn status(&self) -> Option<String> {
        if !self.shown.is_empty() {
            return None;
        }
        if !self.catalogue.entries.is_empty() {
            return Some(strings::WALLPAPER_NO_MATCH.to_owned());
        }
        let folder = self.catalogue.folder.as_ref();
        let path = folder.map(|folder| folder.path.as_str()).unwrap_or_default();
        Some(match folder.map(|folder| folder.state) {
            None | Some(FolderState::Scanning) => strings::WALLPAPER_SCANNING.to_owned(),
            Some(FolderState::Missing) => strings::wallpaper_folder_missing(path),
            Some(FolderState::Empty | FolderState::Ready) => strings::wallpaper_folder_empty(path),
        })
    }

    /// The count at the search row's end.
    fn count(&self) -> String {
        let all = self.catalogue.entries.len();
        if self.search.text().trim().is_empty() {
            strings::wallpaper_count(all)
        } else {
            strings::wallpaper_matches(self.shown.len(), all)
        }
    }

    /// The whole output's frame at `size`.
    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        self.host.set(size);
        let g = self.geometry();
        let theme = lcx.theme;
        let mut frame = Frame::new(size);
        frame.fill((SCRIM, 0), frame.bounds(), SCRIM_COLOUR, [0.0; 4]);
        frame.hit(SCRIM, frame.bounds(), CursorIcon::Default);
        let radius = theme.radius as f32;
        // An edge rather than a shadow: over the whole output, a shadow under so large a card
        // would be drawn again with every change of the card.
        crate::ui::kit::widgets::rimmed_card(
            &mut frame,
            CARD,
            g.card,
            cx.theme.popup,
            cx.theme.border,
            radius,
            lcx.scale,
        );
        frame.hit(CARD, g.card, CursorIcon::Default);

        // The field's inside is the panel's translucent card colour, which would let the field's
        // accent edge show through: it gets the card colour over the popup's, opaque.
        let field_theme = crate::ui::kit::Theme {
            tile: over(cx.theme.card, cx.theme.popup),
            ..theme.clone()
        };
        let field_ctx = Ctx {
            theme: &field_theme,
            state: lcx.state,
        };
        entry(
            &mut frame,
            &field_ctx,
            lcx.measure,
            SEARCH,
            g.search,
            &self.search,
            strings::WALLPAPER_SEARCH,
            true,
        );
        // Every key is the picker's, typing included: the field is no focus stop, so the host's
        // navigation leaves the arrows to the grid rather than moving to the field first.
        frame.stops.retain(|stop| stop.id != SEARCH);
        frame.text(
            (COUNT, 0),
            g.count,
            &self.count(),
            cx.theme.font(PanelText::Body),
            cx.theme.subtext,
            Align::End,
        );

        frame.hit(GRID, g.grid, CursorIcon::Default);
        if let Some(status) = self.status() {
            frame.text(
                (STATUS, 0),
                g.grid,
                &status,
                cx.theme.font(PanelText::Body),
                cx.theme.subtext,
                Align::Centre,
            );
            return frame;
        }
        let current = self.catalogue.current.as_deref();
        let hover = lcx.state.hover;
        let name_font = cx.theme.font(PanelText::Caption);
        let range = g.visible(self.shown.len(), self.offset);
        frame.clipped(GRID, g.grid, |frame| {
            for index in range {
                let Some(entry) = self.entry(index) else { continue };
                let id = cell_widget(entry.id);
                let cell = g.cell_rect(index, self.offset);
                let outer = inset(cell, INSET);
                let picture = inset(outer, BORDER);
                let marked = self.selected == Some(index) || hover == Some(id);
                let border = if marked {
                    cx.theme.text
                } else if current == Some(entry.path.as_str()) {
                    cx.theme.accent
                } else {
                    NONE
                };
                frame.fill((id, 0), outer, border, [RADIUS; 4]);
                let inner = [RADIUS - BORDER as f32; 4];
                match entry.thumb {
                    Some(thumb) => frame.image(
                        (id, 2),
                        picture,
                        images::key(thumb),
                        ImageStyle {
                            fit: Fit::Cover,
                            radii: inner,
                            placeholder: Some(cx.theme.card),
                            ..ImageStyle::default()
                        },
                    ),
                    None => frame.fill((id, 1), picture, cx.theme.card, inner),
                }
                // The name's strip is always there, transparent unless marked: a cell is made of
                // the same elements in every state, so marking one damages only that cell.
                let strip = rect(
                    picture.loc.x,
                    picture.loc.y + picture.size.h - STRIP.min(picture.size.h),
                    picture.size.w,
                    STRIP.min(picture.size.h),
                );
                let (under, name) = match marked {
                    true => (STRIP_COLOUR, cx.theme.text),
                    false => (NONE, NONE),
                };
                frame.fill((id, 3), strip, under, [0.0, 0.0, inner[2], inner[3]]);
                frame.text((id, 4), inset(strip, 6), &entry.name, name_font, name, Align::Start);
                frame.hit(id, cell, CursorIcon::Pointer);
            }
        });
        // A thin thumb at the right edge when the grid scrolls.
        let content = g.content_height(self.shown.len());
        if content > g.grid.size.h {
            let h = (g.grid.size.h * g.grid.size.h / content).max(24);
            let y = g.grid.loc.y + (g.grid.size.h - h) * self.offset / g.max_offset(self.shown.len()).max(1);
            let bar = rect(g.grid.loc.x + g.grid.size.w - SCROLLBAR_W, y, SCROLLBAR_W, h);
            frame.fill((SCROLLBAR, 0), bar, cx.theme.divider, [SCROLLBAR_W as f32 / 2.0; 4]);
        }
        frame
    }

    /// The anchors (see the module documentation).
    fn anchors(&self) -> Vec<AnchorSpec> {
        let mut anchors = vec![
            AnchorSpec::surface("wallpaper-picker"),
            AnchorSpec::widget("wallpaper-picker:search", SEARCH).label(self.search.text()),
            AnchorSpec::widget("wallpaper-picker:count", COUNT).label(self.count()),
        ];
        if let Some(status) = self.status() {
            anchors.push(AnchorSpec::widget("wallpaper-picker:status", STATUS).label(status));
        }
        let current = self.catalogue.current.as_deref();
        for index in self.geometry().visible(self.shown.len(), self.offset) {
            let Some(entry) = self.entry(index) else { continue };
            anchors.push(
                AnchorSpec::widget(format!("wallpaper:{}", entry.rel_path), cell_widget(entry.id))
                    .label(entry.rel_path.clone())
                    .state(AnchorState {
                        selected: current == Some(entry.path.as_str()),
                        focused: self.selected == Some(index),
                        ..AnchorState::default()
                    }),
            );
        }
        anchors
    }

    /// The index of what is shown whose cell is `widget`, among the cells laid out.
    fn index_of(&self, widget: WidgetId) -> Option<usize> {
        let range = self.geometry().visible(self.shown.len(), self.offset);
        range
            .into_iter()
            .find(|index| self.entry(*index).is_some_and(|entry| cell_widget(entry.id) == widget))
    }

    /// A key (see the module documentation): whether it used it, and what should happen.
    fn key(&mut self, key: &UiKey) -> (bool, Vec<Intent>) {
        let chord = key.mods.ctrl || key.mods.alt || key.mods.logo;
        if !chord {
            if let Some(nav) = crate::ui::nav_key(key).filter(|nav| !matches!(nav, NavKey::Next | NavKey::Previous)) {
                self.navigate(nav);
                return (true, self.thumbs_wanted());
            }
            if matches!(key.modified, Keysym::Return | Keysym::KP_Enter) {
                return match self.selected {
                    Some(index) => (true, self.choose(index)),
                    None => (true, Vec::new()),
                };
            }
        }
        match TextEdit::field_key(key) {
            // The grid has Left, Right, Home and End; the field keeps typing and deleting.
            Some(FieldKey::Edit(
                edit @ (EditKey::Insert(_) | EditKey::Backspace | EditKey::Delete | EditKey::DeleteWordBack),
            )) => {
                if self.search.apply(edit) {
                    self.refilter();
                }
                (true, self.thumbs_wanted())
            }
            Some(FieldKey::Edit(EditKey::SelectAll)) => (true, Vec::new()),
            _ => (false, Vec::new()),
        }
    }

    /// What input did to `widget`.
    fn activate(&mut self, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Wheel { dy, v120, .. } => {
                let delta = match v120 {
                    Some(v120) => (f64::from(v120) / 120.0 * NOTCH).round() as i32,
                    None => dy.round() as i32,
                };
                self.scroll_by(delta);
                self.thumbs_wanted()
            }
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => {
                if widget == SCRIM {
                    return vec![Intent::ClosePopup];
                }
                match self.index_of(widget) {
                    Some(index) => self.choose(index),
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }
}

// ---- the popup and its component ----------------------------------------------------------

/// The picker as the panel's popup (see the module documentation).
pub struct PickerPopup(Rc<RefCell<Picker>>);

impl PanelPopup for PickerPopup {
    fn id(&self) -> PopupId {
        PopupId::WallpaperPicker
    }

    fn size(&self, _cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        lcx.host
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        self.0.borrow().layout(cx, size, lcx)
    }

    fn place(&self) -> Option<Place> {
        Some(Place::Cover)
    }

    fn opened(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.0.borrow_mut().thumbs_wanted()
    }

    fn activate(&mut self, _cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        self.0.borrow_mut().activate(widget, how)
    }

    fn key(&mut self, _cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        self.0.borrow_mut().key(key)
    }

    fn model_changed(&mut self, _model: &PanelModel, _world: &World) -> bool {
        // The component brought the listing up to date just before.
        std::mem::take(&mut self.0.borrow_mut().changed)
    }

    fn anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        self.0.borrow().anchors()
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.0.borrow_mut().closed = true;
        Vec::new()
    }
}

/// The picker's component: no item on the bar; it keeps the helper's listing so the picker opens
/// with it, opens the picker for `panel-toggle wallpaper`, keeps the listing watched while it is
/// open and asks for the thumbnails that come into view as the listing changes.
#[derive(Debug, Default)]
pub struct WallpaperPicker {
    catalogue: Arc<Catalogue>,
    open: Option<Rc<RefCell<Picker>>>,
}

impl WallpaperPicker {
    /// The open picker, if any.
    fn open(&self) -> Option<&Rc<RefCell<Picker>>> {
        self.open.as_ref().filter(|picker| !picker.borrow().closed)
    }
}

impl Component for WallpaperPicker {
    fn slot(&self) -> Slot {
        // It has no item, so no place on the bar; a slot it must name all the same.
        Slot::ControlCentre
    }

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
        if !world.changed.intersects(DomainSet::WALLPAPERS | DomainSet::PREFS) {
            return false;
        }
        let catalogue = Catalogue::from_model(model);
        if catalogue != *self.catalogue {
            self.catalogue = Arc::new(catalogue);
            if let Some(picker) = self.open() {
                picker.borrow_mut().set_catalogue(self.catalogue.clone());
            }
        }
        false
    }

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::WallpaperPicker {
            return None;
        }
        let host = cx
            .desk
            .output(cx.output)
            .map(|output| output.logical.size)
            .unwrap_or_else(|| Size::from(crate::panel::fixtures::OUTPUT_SIZE));
        let picker = Rc::new(RefCell::new(Picker::new(self.catalogue.clone(), host)));
        self.open = Some(picker.clone());
        Some(Box::new(PickerPopup(picker)))
    }

    fn helper_events(&mut self, _events: &[crate::panel::core::PanelEvent], _world: &World) -> Vec<Intent> {
        match self.open() {
            Some(picker) => picker.borrow_mut().thumbs_wanted(),
            None => {
                self.open = None;
                Vec::new()
            }
        }
    }

    fn watch(&self) -> WatchSet {
        match self.open() {
            Some(_) => WatchSet::WALLPAPERS,
            None => WatchSet::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{Domain, Object, Prefs, WallpaperItem};

    use super::*;
    use crate::panel::core::model::Staged;

    fn entry(n: u64, rel_path: &str) -> Entry {
        Entry {
            id: WallpaperId(n),
            path: format!("/w/{rel_path}"),
            rel_path: rel_path.into(),
            name: rel_path.rsplit('/').next().unwrap().into(),
            thumb: None,
        }
    }

    fn catalogue(count: u64, current: Option<u64>) -> Arc<Catalogue> {
        Arc::new(Catalogue {
            folder: Some(WallpaperFolder {
                path: "/w".into(),
                state: FolderState::Ready,
                count: count as u32,
            }),
            entries: (0..count).map(|n| entry(n, &format!("dir/{n:03}.png"))).collect(),
            current: current.map(|n| format!("/w/dir/{n:03}.png")),
        })
    }

    const HOST: (i32, i32) = (1280, 720);

    #[test]
    fn picker_columns() {
        assert_eq!(super::picker_columns(1148), 4);
        assert_eq!(super::picker_columns(1080), 4);
        assert_eq!(super::picker_columns(1079), 3);
        assert_eq!(super::picker_columns(269), 1);
        assert_eq!(super::picker_columns(0), 1);
        // The card on a 1280 × 720 output: 1180 × 600, centred, four 287 px columns.
        let g = Geometry::new(HOST.into());
        assert_eq!(g.card, rect(50, 60, 1180, 600));
        assert_eq!((g.columns, g.cell.w, g.cell.h), (4, 287, 161));
        // A small output: the card leaves 80 × 120 around it.
        let g = Geometry::new((800, 600).into());
        assert_eq!(g.card, rect(40, 60, 720, 480));
        assert_eq!(g.columns, 2);
        // A 4K one: the largest card.
        let g = Geometry::new((3840, 2160).into());
        assert_eq!(g.card.size, (1180, 760).into());
    }

    #[test]
    fn filter_by_relative_path() {
        let entries = vec![
            entry(1, "Nature/Forest Morning.jpg"),
            entry(2, "nature/lake.png"),
            entry(3, "city/night.webp"),
            entry(4, "Space/nebula-forest.png"),
        ];
        assert_eq!(filter(&entries, ""), [0, 1, 2, 3]);
        assert_eq!(filter(&entries, "   "), [0, 1, 2, 3]);
        assert_eq!(filter(&entries, "nature"), [0, 1]);
        assert_eq!(filter(&entries, "FOREST"), [0, 3]);
        assert_eq!(filter(&entries, "forest space"), [3]);
        assert_eq!(filter(&entries, "city/"), [2]);
        assert!(filter(&entries, "desert").is_empty());
    }

    #[test]
    fn opens_on_current() {
        // 60 pictures, four to a row: the current one (the 45th) is selected and its row shown.
        let picker = Picker::new(catalogue(60, Some(45)), HOST.into());
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(45)));
        let g = Geometry::new(HOST.into());
        let cell = g.cell_rect(45, picker.offset());
        assert!(cell.loc.y >= g.grid.loc.y && cell.loc.y + cell.size.h <= g.grid.loc.y + g.grid.size.h);
        assert!(picker.offset() > 0);
        // Without a current one, nothing is selected and the grid is at its top.
        let picker = Picker::new(catalogue(60, None), HOST.into());
        assert_eq!((picker.selected(), picker.offset()), (None, 0));
    }

    #[test]
    fn the_current_one_is_selected_once_the_scan_lists_it() {
        let mut empty = Catalogue::clone(&catalogue(0, Some(30)));
        empty.folder.as_mut().unwrap().state = FolderState::Scanning;
        let mut picker = Picker::new(Arc::new(empty), HOST.into());
        assert_eq!(picker.status().as_deref(), Some("Scanning…"));
        picker.set_catalogue(catalogue(40, Some(30)));
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(30)));
        assert!(std::mem::take(&mut picker.changed));
        // Once the user moved, a new listing keeps their selection.
        picker.navigate(NavKey::First);
        picker.set_catalogue(catalogue(41, Some(30)));
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(0)));
    }

    #[test]
    fn thumbnails_arriving_do_not_scroll_the_wheel_back() {
        // Open on the 5th, scroll down with the wheel: the thumbnails of the rows that came into
        // view change the listing, and the grid stays where the wheel put it.
        let mut picker = Picker::new(catalogue(200, Some(5)), HOST.into());
        assert_eq!(picker.offset(), 0);
        assert!(picker.scroll_by(1000));
        let mut thumbed = Catalogue::clone(&catalogue(200, Some(5)));
        for entry in &mut thumbed.entries[20..40] {
            entry.thumb = Some(ImageId([entry.id.0 as u8; 16]));
        }
        picker.set_catalogue(Arc::new(thumbed));
        assert_eq!(picker.offset(), 1000);
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(5)));
    }

    #[test]
    fn the_states_say_what_the_folder_is() {
        let with = |state| {
            Arc::new(Catalogue {
                folder: Some(WallpaperFolder {
                    path: "/pics".into(),
                    state,
                    count: 0,
                }),
                ..Catalogue::default()
            })
        };
        let status = |state| Picker::new(with(state), HOST.into()).status();
        assert_eq!(status(FolderState::Missing).as_deref(), Some("/pics does not exist"));
        assert_eq!(status(FolderState::Empty).as_deref(), Some("No images in /pics"));
        assert_eq!(status(FolderState::Scanning).as_deref(), Some("Scanning…"));
        assert_eq!(Picker::new(catalogue(3, None), HOST.into()).status(), None);
    }

    #[test]
    fn the_keys_move_filter_and_choose() {
        let mut picker = Picker::new(catalogue(60, Some(5)), HOST.into());
        let key = |sym: Keysym, text: Option<char>| UiKey {
            keycode: smithay::input::keyboard::Keycode::new(9),
            modified: sym,
            raw_latin: Some(sym),
            mods: Default::default(),
            text,
        };
        // Down a row, Right one: 5 → 9 → 10.
        assert!(picker.key(&key(Keysym::Down, None)).0);
        assert!(picker.key(&key(Keysym::Right, None)).0);
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(10)));
        // Typing filters and selects the first match.
        picker.key(&key(Keysym::_4, Some('4')));
        picker.key(&key(Keysym::_2, Some('2')));
        assert_eq!(picker.query(), "42");
        assert_eq!(picker.selected().map(|entry| entry.id), Some(WallpaperId(42)));
        // BackSpace widens it again.
        picker.key(&key(Keysym::BackSpace, None));
        assert_eq!(picker.query(), "4");
        // Enter chooses and closes.
        let (used, intents) = picker.key(&key(Keysym::Return, None));
        assert!(used);
        assert_eq!(
            intents,
            [
                Intent::Helper {
                    body: Req::WallpaperSet { id: WallpaperId(4) },
                    target: ReplyTarget::None,
                },
                Intent::ClosePopup,
            ]
        );
        // Escape is not its own: the panel closes the popup.
        assert!(!picker.key(&key(Keysym::Escape, None)).0);
    }

    #[test]
    fn thumbnails_are_asked_for_the_rows_in_view_once() {
        let mut picker = Picker::new(catalogue(200, None), HOST.into());
        let ids = |intents: Vec<Intent>| -> Vec<u64> {
            intents
                .into_iter()
                .flat_map(|intent| match intent {
                    Intent::Helper {
                        body: Req::WallpaperThumbs { ids },
                        target: ReplyTarget::WallpaperThumbs,
                    } => ids.into_iter().map(|id| id.0).collect::<Vec<u64>>(),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        // 600 − 32 − 48 = 520 px of grid, 161 px rows: rows 0..=3 show, and one more.
        let first = ids(picker.thumbs_wanted());
        assert_eq!(first, (0..20).collect::<Vec<u64>>());
        assert!(picker.thumbs_wanted().is_empty(), "asked once");
        // Scrolled down by four wheel notches (192 px): only the row that came into reach.
        let wheel = PanelActivation::Wheel {
            dx: 0.0,
            dy: 10.0,
            v120: Some(120 * 4),
        };
        let next = ids(picker.activate(GRID, wheel));
        assert_eq!(next, (20..24).collect::<Vec<u64>>());
        assert!(picker.thumbs_wanted().is_empty());
    }

    #[test]
    fn the_catalogue_comes_from_the_model_sorted_with_the_current_path() {
        let mut model = PanelModel::default();
        let mut stage = |op| model.stage(op).unwrap();
        stage(Staged::Snapshot(Domain::Wallpapers));
        for (n, rel) in [(1, "b.png"), (2, "A/c.png"), (3, "a.png")] {
            stage(Staged::Upsert(Object::Wallpaper(WallpaperItem {
                id: WallpaperId(n),
                path: format!("/w/{rel}"),
                rel_path: rel.into(),
                mtime_unix_s: 0,
                thumb: None,
            })));
        }
        stage(Staged::Snapshot(Domain::Prefs));
        stage(Staged::Upsert(Object::Prefs(Prefs {
            wallpaper: Some("/w/b.png".into()),
            ..Prefs::default()
        })));
        model.apply_done().unwrap();
        let catalogue = Catalogue::from_model(&model);
        let paths: Vec<&str> = catalogue.entries.iter().map(|entry| entry.rel_path.as_str()).collect();
        assert_eq!(paths, ["a.png", "A/c.png", "b.png"]);
        assert_eq!(catalogue.entries[1].name, "c.png");
        assert_eq!(catalogue.current_index(), Some(2));
    }

    /// The fixture's listing, as the helper sends it.
    fn send_listing(h: &mut crate::panel::testkit::PanelHarness) {
        use crate::panel::fixtures;
        let mut objects = vec![Object::WallpaperFolder(WallpaperFolder {
            path: fixtures::WALLPAPER_FOLDER.into(),
            state: FolderState::Ready,
            count: fixtures::WALLPAPERS.len() as u32,
        })];
        objects.extend(fixtures::wallpapers().into_iter().map(Object::Wallpaper));
        h.helper.snapshot(Domain::Wallpapers, objects);
        let current = format!("{}/Nature/Forest.png", fixtures::WALLPAPER_FOLDER);
        h.helper.snapshot(
            Domain::Prefs,
            [Object::Prefs(Prefs {
                wallpaper: Some(current),
                ..Prefs::default()
            })],
        );
        h.helper.done();
        h.turn_until("the listing", |state| state.panel.core.model.wallpapers().count() == 6);
    }

    /// The next request that is not a wallpaper decode (the prefs' choice brings those).
    fn next_choice(h: &mut crate::panel::testkit::PanelHarness) -> Req {
        loop {
            match h.helper_request() {
                (_, Req::WallpaperDecode { .. }) => continue,
                (_, body) => return body,
            }
        }
    }

    #[test]
    fn super_w_opens_the_picker_watched_and_a_click_chooses() {
        use crate::{input::seat_tests::Watchdog, panel::testkit::PanelHarness};
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the wallpaper picker");
        send_listing(&mut h);
        h.key("Super+W");
        let (_, surface) = h.anchor("wallpaper-picker");
        assert_eq!(
            (surface.rect.size.w, surface.rect.size.h),
            (1280, 720),
            "over the whole output"
        );
        assert_eq!(h.anchor("wallpaper-picker:count").1.label.as_deref(), Some("6 images"));
        // The helper keeps the listing fresh while it is open.
        let watched = loop {
            if let skarn_panel_proto::panel::ToHelper::Watch(watch) = h.helper_next() {
                break watch;
            }
        };
        assert!(watched.contains(WatchSet::WALLPAPERS));

        // Typing filters by relative path; a click on a cell chooses it and closes.
        h.key("n");
        h.key("i");
        h.key("g");
        assert_eq!(h.anchor("wallpaper-picker:search").1.label.as_deref(), Some("nig"));
        assert_eq!(
            h.anchor("wallpaper-picker:count").1.label.as_deref(),
            Some("1 of 6 images")
        );
        h.click("wallpaper:City/Night.png");
        let body = next_choice(&mut h);
        let night = crate::panel::fixtures::wallpapers()
            .into_iter()
            .find(|item| item.rel_path == "City/Night.png")
            .unwrap();
        assert_eq!(body, Req::WallpaperSet { id: night.id });
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());
        assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "wallpaper-picker"));
        // Closed, the listing is not watched any more.
        let unwatched = loop {
            if let skarn_panel_proto::panel::ToHelper::Watch(watch) = h.helper_next() {
                break watch;
            }
        };
        assert!(!unwatched.contains(WatchSet::WALLPAPERS));
    }

    #[test]
    fn the_arrows_walk_the_grid_and_enter_chooses() {
        use crate::{input::seat_tests::Watchdog, panel::testkit::PanelHarness};
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the wallpaper picker's keys");
        send_listing(&mut h);
        h.key("Super+W");
        let focused = |h: &mut PanelHarness| -> Vec<String> {
            h.anchors()
                .into_iter()
                .filter(|(_, anchor)| anchor.key.starts_with("wallpaper:") && anchor.state.focused)
                .map(|(_, anchor)| anchor.key)
                .collect()
        };
        // It opens on the current one; the first arrow already moves (the field takes no focus).
        assert_eq!(focused(&mut h), ["wallpaper:Nature/Forest.png"]);
        h.key("Left");
        assert_eq!(focused(&mut h), ["wallpaper:Nature/Fjord at dawn.jpg"]);
        // Down from the first row's end: the short last row's last picture.
        h.key("Down");
        assert_eq!(focused(&mut h), ["wallpaper:Space/Nebula.png"]);
        h.key("Home");
        assert_eq!(focused(&mut h), ["wallpaper:Abstract.png"]);
        h.key("Right");
        h.key("Return");
        let body = next_choice(&mut h);
        let night = crate::panel::fixtures::wallpapers()
            .into_iter()
            .find(|item| item.rel_path == "City/Night.png")
            .unwrap();
        assert_eq!(body, Req::WallpaperSet { id: night.id });
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());
    }

    #[test]
    fn the_picker_asks_for_the_thumbnails_it_shows_and_escape_closes_it() {
        use crate::{
            input::seat_tests::Watchdog,
            ipc::actions::{ActionContext, ActionStart},
            panel::testkit::PanelHarness,
        };
        use skarn_ipc::action::{Action, OutputRef, PanelPopupName};
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the wallpaper picker's thumbnails");
        // Opened before the helper listed anything: the scan's state shows.
        let toggle = Action::PanelToggle {
            popup: PanelPopupName::Wallpaper,
            output: OutputRef::Focused,
        };
        let ActionStart::Done(Ok(_)) = h.state.run_action(&toggle, &ActionContext::bind()) else {
            panic!("panel-toggle wallpaper opens the picker");
        };
        h.turn();
        assert_eq!(
            h.anchor("wallpaper-picker:status").1.label.as_deref(),
            Some("Scanning…")
        );
        // The listing arrives without thumbnails: those in view are asked for.
        let mut objects = vec![Object::WallpaperFolder(WallpaperFolder {
            path: "/w".into(),
            state: FolderState::Ready,
            count: 3,
        })];
        for n in 0..3u64 {
            objects.push(Object::Wallpaper(WallpaperItem {
                id: WallpaperId(n),
                path: format!("/w/{n}.png"),
                rel_path: format!("{n}.png"),
                mtime_unix_s: 0,
                thumb: None,
            }));
        }
        h.helper.snapshot(Domain::Wallpapers, objects);
        h.helper.done();
        let (_, body) = h.helper_request();
        assert_eq!(
            body,
            Req::WallpaperThumbs {
                ids: vec![WallpaperId(0), WallpaperId(1), WallpaperId(2)]
            }
        );
        assert!(h.anchors().iter().any(|(_, anchor)| anchor.key == "wallpaper:1.png"));
        // Escape closes it.
        h.key("Escape");
        assert!(h.state.panel.ui.popup.is_none());
    }
}
