//! The clipboard manager (03 §6.10.2, UX §9, C23, C30): `Super+V` (`panel-toggle clipboard`) shows
//! the helper's history as a list at the pointer; the entry picked becomes the clipboard again.
//!
//! ```text
//! ┌ 440 × 560 ───────────────────────────────┐   card's top-left at the pointer + (12, 12),
//! │ [ Search clipboard…             ] [ 🗑 ]  │   flipped to the pointer's other side on an
//! │ ┌──────────────────────────────────────┐ │   axis that would cross the output's edge
//! │ │ text, ≤ 4 lines                      │ │
//! │ └──────────────────────────────────────┘ │   newest first, 4 px apart, variable height:
//! │ ┌──────────────────────────────────────┐ │   text, picture, files, colour, link
//! │ │ [picture, fit to width, ≤ 160 tall]  │ │
//! │ │ 1920×1080 · PNG · 2.1 MiB            │ │
//! │ └──────────────────────────────────────┘ │
//! └──────────────────────────────────────────┘
//! ```
//!
//! The feed (what the helper records) is the core's (CORE.4, `core/clipboard.rs`); this is the
//! window on it. The helper decides each entry's kind (a colour, a link, files with their icons and
//! thumbnails) and keeps its text for searching; Skarn draws them and sends three requests:
//! `ClipboardRestore` (Enter or a click: the core copies what the helper sends back into a
//! selection Skarn serves, [`Skarn::panel_clipboard_restore`]), `ClipboardDelete` (Delete with an
//! empty query, or a right click) and `ClipboardWipe` (the trash button, on its second press
//! within 3 s).
//!
//! # A popup that places itself
//!
//! Like the wallpaper picker (L45) it is a panel popup ([`PanelPopup::place`]) rather than one of
//! S1's modal dialogs: it has the panel's anchors, keys and helper requests, and a click outside
//! it closes it as the host's popup grab does. Being in the popup band it also appears in
//! captures (03 has it an overlay, never captured; the popup band cannot be that).
//!
//! The popup keeps its selection and scroll itself (the host's widget state is not a popup's to
//! write), as the picker does, since its rows are of different heights: a text row's is measured
//! (at most four lines of the first few hundred characters), the others' follow from their
//! contents. The field is the one focus stop, so typing filters (every word of the query in the
//! entry's `search_text`, which the helper keeps lower-case), and the arrows, Page Up and Down move
//! the selection. Tab is the host's focus key and never reaches a popup with a single stop.
//!
//! While it is open the helper is told to send the thumbnails (`Watch.CLIPBOARD`): the entries
//! carry their picture ids from the start, and a picture not there yet is a placeholder.
//!
//! Its states: "Loading…" before the helper's first snapshot, "Clipboard is empty",
//! "Clipboard history is off" (`[panel.clipboard] enable = false`), and with the helper down the
//! entries it last sent are shown, dimmed by a line over the list, and cannot be picked.
//!
//! Anchors: `clipboard` (the surface), `clipboard:search` (labelled with the query),
//! `clipboard:wipe` (`open` while armed), `clipboard:status` and `clipboard:hint` when they show,
//! and `clipboard:entry:<id>` for each row laid out (labelled with what it holds, `selected` for
//! the keyboard's, `disabled` while picking is not possible).

use std::{
    cell::{Cell, Ref, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use skarn_panel_proto::{
    common::{DomainSet, WatchSet},
    panel::{ClipEntry, ClipId, ClipKind, Domain, FileItem, IconRef, Req},
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};
use tracing::warn;

use super::{
    bar::{BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{images, model::PanelModel, PanelEvent, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton, Place},
    strings,
    theme::{PanelText, PanelTheme},
};
use crate::{
    decor::{IconSource, Rgba},
    ui::{
        kit::{
            image::Fit,
            inset,
            layout::LayoutCx,
            measure::TextMeasure,
            nav::{Direction, NavKey},
            rect,
            text::{estimate_paragraph, line_height},
            text_edit::{EditKey, FieldKey, TextEdit},
            widget_id,
            widgets::{entry::entry, Ctx},
            Align, Font, Frame, ImageStyle, Rect, RichText, WidgetId,
        },
        UiKey,
    },
};

/// The card's size (03 §6.10.2); the host cuts it to the room the output leaves.
pub const CARD: (i32, i32) = (440, 560);
/// Where the card's top-left is from the pointer, before it flips at an edge (UX §9).
pub const POINTER_OFFSET: (i32, i32) = (12, 12);
/// How long the wipe button stays armed after its first press.
pub const ARMED_FOR: Duration = Duration::from_secs(3);

/// The room between the card's edge and what is in it.
const PAD: i32 = 12;
/// The search field's height (as the trash button's side), and the gap between them.
const TOP_ROW: i32 = 36;
const TOP_GAP: i32 = 8;
/// Rows are this far apart, and their content this far in.
const ROW_GAP: i32 = 4;
const ROW_PAD: i32 = 8;
/// The most lines of text a row shows.
const TEXT_LINES: u16 = 4;
/// How much of a text entry's preview is measured and drawn: four lines of it at the narrowest
/// characters, so a 4 KiB preview costs no more than a short one.
const TEXT_CHARS: usize = 480;
/// A picture is at most this tall.
const IMAGE_MAX_H: i32 = 160;
/// A file row: the icon's side, and the gap between rows.
const FILE_ICON: i32 = 32;
const FILE_GAP: i32 = 4;
/// The line under what a row holds: the application's icon, its name and when it was copied.
const META_ICON: i32 = 12;
/// A colour's swatch.
const SWATCH: (i32, i32) = (36, 24);
/// A link's icon.
const LINK_ICON: i32 = 16;
/// The room an icon and a picture leave before the text beside them.
const BESIDE: i32 = 8;
/// The line over the list's bottom (the armed wipe, the helper down).
const HINT_H: i32 = 28;
/// The scroll a wheel notch makes (as the host's scroll views).
const NOTCH: f64 = 48.0;
/// The scrollbar's width at the list's right edge.
const SCROLLBAR_W: i32 = 4;
/// The longest query kept.
const MAX_QUERY: usize = 256;
/// The rows' corner radius inside them (a swatch, a picture).
const INNER_RADIUS: f32 = 4.0;

/// The trash button's Nerd Font glyph (`nf-md-trash_can_outline`).
const WIPE_GLYPH: &str = "\u{f0a7a}";
const NONE: Rgba = Rgba::rgba(0, 0, 0, 0);

const SEARCH: WidgetId = widget_id("clipboard/search");
pub const WIPE: WidgetId = widget_id("clipboard/wipe");
const LIST: WidgetId = widget_id("clipboard/list");
const STATUS: WidgetId = widget_id("clipboard/status");
const HINT: WidgetId = widget_id("clipboard/hint");
const SCROLLBAR: WidgetId = widget_id("clipboard/scrollbar");
const CARD_ID: WidgetId = widget_id("clipboard/card");

/// The widget of the row of entry `id`.
pub fn entry_widget(id: ClipId) -> WidgetId {
    widget_id(&format!("clipboard/entry/{}", id.0))
}

// ---- what the manager shows ---------------------------------------------------------------

/// The helper's history as the manager draws it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    /// Newest first (the largest id first).
    pub entries: Vec<ClipEntry>,
    /// `[panel.clipboard] enable`.
    pub enabled: bool,
    /// The helper's snapshot of the history has arrived.
    pub synced: bool,
    /// The helper that sent it is gone (the entries are its last word).
    pub stale: bool,
    /// The applications the entries came from, by their window's app id.
    pub sources: Vec<SourceApp>,
}

/// An application that copied entries: its name and icon from its desktop entry when the apps
/// domain has one, else the app id's last word and no icon.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceApp {
    pub app_id: String,
    pub name: String,
    pub icon: IconRef,
}

impl SourceApp {
    /// `app_id` among `model`'s desktop entries (as the task bar finds a window's: the entry's id
    /// or its `StartupWMClass`, without regard to case).
    fn of(app_id: &str, model: &PanelModel) -> SourceApp {
        let found = model.apps().find(|app| {
            app.id.0.eq_ignore_ascii_case(app_id)
                || app
                    .startup_wm_class
                    .as_deref()
                    .is_some_and(|class| class.eq_ignore_ascii_case(app_id))
        });
        match found {
            Some(app) => SourceApp {
                app_id: app_id.to_owned(),
                name: app.name.clone(),
                icon: app.icon.clone(),
            },
            None => SourceApp {
                app_id: app_id.to_owned(),
                name: app_id.rsplit('.').next().unwrap_or(app_id).to_owned(),
                icon: IconRef::None,
            },
        }
    }
}

impl History {
    /// The history in `model`.
    pub fn from_model(model: &PanelModel, enabled: bool) -> History {
        let mut entries: Vec<ClipEntry> = model.clip_entries().cloned().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.id));
        let replica = model.domain(Domain::Clipboard);
        let mut sources: Vec<SourceApp> = Vec::new();
        for app_id in entries.iter().filter_map(|entry| entry.source_app.as_deref()) {
            if !sources.iter().any(|source| source.app_id == app_id) {
                sources.push(SourceApp::of(app_id, model));
            }
        }
        History {
            entries,
            enabled,
            synced: replica.synced,
            stale: replica.stale,
            sources,
        }
    }

    /// Whether a row can be picked or deleted: the helper is there and the history is on.
    pub fn usable(&self) -> bool {
        self.enabled && self.synced && !self.stale
    }
}

/// The entries whose `search_text` holds every word of `query`, ignoring case, in order (all of
/// them for a blank query). The helper keeps the text lower-case, so only the words are folded.
pub fn filter(entries: &[ClipEntry], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| words.iter().all(|word| entry.search_text.contains(word.as_str())))
        .map(|(index, _)| index)
        .collect()
}

/// `text` shortened to `max_w` by leaving out its middle (`/home/user/…/report.pdf`), `width`
/// measuring a string. The text itself when it fits.
pub fn elide_middle(text: &str, max_w: i32, width: &mut dyn FnMut(&str) -> i32) -> String {
    if width(text) <= max_w {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let joined = |keep: usize| -> String {
        let head: String = chars[..keep.div_ceil(2)].iter().collect();
        let tail: String = chars[chars.len() - keep / 2..].iter().collect();
        format!("{head}…{tail}")
    };
    // The most characters kept that fit: wider text is never narrower, so a bisection finds it.
    let (mut low, mut high) = (0, chars.len());
    while low < high {
        let mid = (low + high).div_ceil(2);
        if width(&joined(mid)) <= max_w {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    joined(low)
}

/// The first few hundred characters of a text entry's preview: all a row can show.
fn shown_text(preview: &str) -> &str {
    match preview.char_indices().nth(TEXT_CHARS) {
        Some((end, _)) => &preview[..end],
        None => preview,
    }
}

/// A picture's height in a row `inner` wide: fit to the width, at most [`IMAGE_MAX_H`].
fn image_height(width: u32, height: u32, inner: i32) -> i32 {
    if width == 0 || height == 0 {
        return (inner * 9 / 16).clamp(1, IMAGE_MAX_H);
    }
    ((i64::from(inner) * i64::from(height) / i64::from(width)) as i32).clamp(1, IMAGE_MAX_H)
}

/// What a row's text says, for its anchor.
fn label_of(entry: &ClipEntry) -> String {
    match &entry.kind {
        ClipKind::Text { preview, .. } => preview.lines().next().unwrap_or_default().chars().take(200).collect(),
        ClipKind::Image {
            width,
            height,
            mime,
            bytes,
            ..
        } => strings::clipboard_image_caption(*width, *height, mime, *bytes),
        ClipKind::Files { items, .. } => items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        ClipKind::Color { text, .. } => text.clone(),
        ClipKind::Link { url } => url.clone(),
    }
}

/// The fonts and line heights the rows are made of, from the panel's theme.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fonts {
    caption: Font,
    body: Font,
    strong: Font,
    caption_line: i32,
    body_line: i32,
}

impl Fonts {
    fn new(theme: &PanelTheme) -> Fonts {
        Fonts {
            caption: theme.font(PanelText::Caption),
            body: theme.font(PanelText::Body),
            strong: theme.font(PanelText::Strong),
            caption_line: theme.line(PanelText::Caption),
            body_line: theme.line(PanelText::Body),
        }
    }
}

/// The rows' heights and where each begins in the list (the content's coordinates).
#[derive(Clone, Debug, Default)]
struct Metrics {
    /// The row width they were made for, and the state's generation.
    width: i32,
    generation: u64,
    /// Made without the fonts (an estimate): laid out again when they are there.
    estimated: bool,
    heights: Vec<i32>,
    tops: Vec<i32>,
    content: i32,
}

/// Where everything is in a card of `size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    search: Rect,
    wipe: Rect,
    /// The list's viewport.
    list: Rect,
}

impl Geometry {
    fn new(size: Size<i32, Logical>) -> Geometry {
        let inner_w = (size.w - 2 * PAD).max(0);
        let search_w = (inner_w - TOP_GAP - TOP_ROW).max(0);
        let search = rect(PAD, PAD, search_w, TOP_ROW);
        let wipe = rect(PAD + inner_w - TOP_ROW.min(inner_w), PAD, TOP_ROW.min(inner_w), TOP_ROW);
        let top = PAD + TOP_ROW + TOP_GAP;
        let list = rect(PAD, top, inner_w, (size.h - top - PAD).max(0));
        Geometry { search, wipe, list }
    }
}

/// The popup's state (see the module documentation), shared by the popup and its component.
struct State {
    history: Arc<History>,
    query: TextEdit,
    /// The entries the query keeps, as indexes into the history.
    shown: Vec<usize>,
    /// The keyboard's selection, as an index into `shown`.
    selected: Option<usize>,
    offset: i32,
    /// The card's size as last laid out.
    size: Cell<Size<i32, Logical>>,
    fonts: Cell<Fonts>,
    metrics: RefCell<Option<Metrics>>,
    /// Moves on whenever `shown` or the entries change, so `metrics` are made again.
    generation: u64,
    /// The wipe button was pressed and asks once more until this monotonic instant.
    armed: Cell<Option<Duration>>,
    /// The entries changed since the popup was last laid out.
    changed: bool,
    closed: bool,
}

impl State {
    fn new(history: Arc<History>, theme: &PanelTheme, size: Size<i32, Logical>) -> State {
        let mut state = State {
            shown: (0..history.entries.len()).collect(),
            history,
            query: TextEdit::new(String::new(), MAX_QUERY),
            selected: None,
            offset: 0,
            size: Cell::new(size),
            fonts: Cell::new(Fonts::new(theme)),
            metrics: RefCell::new(None),
            generation: 0,
            armed: Cell::new(None),
            changed: false,
            closed: false,
        };
        state.selected = (!state.shown.is_empty()).then_some(0);
        state
    }

    fn geometry(&self) -> Geometry {
        Geometry::new(self.size.get())
    }

    /// The width of a row, and of what is inside it.
    fn row_width(&self) -> i32 {
        self.geometry().list.size.w
    }

    fn entry(&self, index: usize) -> Option<&ClipEntry> {
        self.shown.get(index).and_then(|at| self.history.entries.get(*at))
    }

    fn selected_entry(&self) -> Option<&ClipEntry> {
        self.entry(self.selected?)
    }

    /// Whether the wipe button is armed at `now`.
    fn armed_at(&self, now: Duration) -> bool {
        self.armed.get().is_some_and(|until| now < until)
    }

    /// The height of `entry`'s row, `inner` wide inside its padding. `measure` is the layout's,
    /// or none for the estimate; the second is whether it was one.
    fn row_height(&self, entry: &ClipEntry, inner: i32, measure: &mut Option<&mut TextMeasure<'_>>) -> (i32, bool) {
        let fonts = self.fonts.get();
        let body = match &entry.kind {
            ClipKind::Text { preview, .. } => {
                let text = RichText::plain(shown_text(preview));
                let (lines, estimated) = match measure {
                    Some(measure) => {
                        let paragraph = measure.paragraph(&text, fonts.caption, inner, TEXT_LINES);
                        (paragraph.lines, measure.provisional())
                    }
                    None => (estimate_paragraph(&text, fonts.caption, inner, TEXT_LINES).lines, true),
                };
                return (
                    2 * ROW_PAD + i32::from(lines.max(1)) * line_height(fonts.caption) + self.meta_height(),
                    estimated,
                );
            }
            ClipKind::Image { width, height, .. } => {
                image_height(*width, *height, inner) + ROW_GAP + fonts.caption_line
            }
            ClipKind::Files { items, more } => {
                let rows = items.len().clamp(1, 5) as i32;
                rows * FILE_ICON + (rows - 1) * FILE_GAP + if *more > 0 { ROW_GAP + fonts.caption_line } else { 0 }
            }
            ClipKind::Color { .. } => SWATCH.1.max(fonts.body_line),
            ClipKind::Link { .. } => LINK_ICON.max(fonts.body_line),
        };
        (2 * ROW_PAD + body + self.meta_height(), false)
    }

    /// What the meta line adds to a row.
    fn meta_height(&self) -> i32 {
        ROW_GAP + self.fonts.get().caption_line
    }

    /// The rows' metrics, made when they are not there for the current entries and width (or were
    /// an estimate and `measure` can do better).
    fn metrics(&self, mut measure: Option<&mut TextMeasure<'_>>) -> Ref<'_, Metrics> {
        let width = self.row_width();
        let fresh = |metrics: &Metrics| {
            metrics.generation == self.generation && metrics.width == width && (!metrics.estimated || measure.is_none())
        };
        let stale = !self.metrics.borrow().as_ref().is_some_and(fresh);
        if stale {
            let inner = (width - 2 * ROW_PAD).max(1);
            let mut metrics = Metrics {
                width,
                generation: self.generation,
                ..Metrics::default()
            };
            let mut top = 0;
            for at in &self.shown {
                let (height, estimated) = self.row_height(&self.history.entries[*at], inner, &mut measure);
                metrics.estimated |= estimated;
                metrics.heights.push(height);
                metrics.tops.push(top);
                top += height + ROW_GAP;
            }
            metrics.content = (top - ROW_GAP).max(0);
            *self.metrics.borrow_mut() = Some(metrics);
        }
        Ref::map(self.metrics.borrow(), |metrics| metrics.as_ref().expect("made above"))
    }

    fn max_offset(&self) -> i32 {
        (self.metrics(None).content - self.geometry().list.size.h).max(0)
    }

    /// Scrolls to show row `index` whole (its top, when it is taller than the viewport).
    fn show(&mut self, index: usize) {
        let viewport = self.geometry().list.size.h;
        let (top, bottom) = {
            let metrics = self.metrics(None);
            match (metrics.tops.get(index), metrics.heights.get(index)) {
                (Some(top), Some(height)) => (*top, *top + *height),
                _ => return,
            }
        };
        let max = self.max_offset();
        self.offset = self.offset.max(bottom - viewport).min(top).clamp(0, max);
    }

    /// The rows that intersect the viewport, and one above it (a row wholly below it is not
    /// drawn: it would be cut away).
    fn visible(&self, metrics: &Metrics) -> std::ops::Range<usize> {
        let viewport = self.geometry().list.size.h;
        let count = metrics.tops.len();
        let first = metrics
            .tops
            .partition_point(|top| *top <= self.offset)
            .saturating_sub(2);
        let last = metrics.tops.partition_point(|top| *top < self.offset + viewport);
        first.min(count)..last.min(count)
    }

    /// The entries are `history` now: the query is applied again, the selection kept on its entry
    /// (else the row at the same place, or the last).
    fn set_history(&mut self, history: Arc<History>) {
        if *history == *self.history {
            return;
        }
        let kept = self.selected_entry().map(|entry| entry.id);
        let place = self.selected;
        self.history = history;
        self.shown = filter(&self.history.entries, self.query.text());
        self.generation += 1;
        self.selected = kept
            .and_then(|id| self.shown.iter().position(|at| self.history.entries[*at].id == id))
            .or_else(|| {
                place
                    .filter(|_| !self.shown.is_empty())
                    .map(|at| at.min(self.shown.len() - 1))
            });
        self.offset = self.offset.clamp(0, self.max_offset());
        self.changed = true;
    }

    /// The query changed: the first match is selected, the list back at its top.
    fn refilter(&mut self) {
        self.shown = filter(&self.history.entries, self.query.text());
        self.generation += 1;
        self.offset = 0;
        self.selected = (!self.shown.is_empty()).then_some(0);
    }

    /// Moves the selection by `by` rows, or by a page, or to an end; whether it moved.
    fn walk(&mut self, key: NavKey) -> bool {
        if self.shown.is_empty() {
            return false;
        }
        let last = self.shown.len() - 1;
        let current = self.selected.unwrap_or(0).min(last);
        let viewport = self.geometry().list.size.h;
        let target = {
            let metrics = self.metrics(None);
            let top = metrics.tops[current];
            match key {
                NavKey::Arrow(Direction::Up) | NavKey::Previous => current.saturating_sub(1),
                NavKey::Arrow(Direction::Down) | NavKey::Next => (current + 1).min(last),
                NavKey::First => 0,
                NavKey::Last => last,
                // The row a viewport away, at least one row.
                NavKey::PageUp => {
                    let wanted = top - viewport;
                    metrics
                        .tops
                        .partition_point(|at| *at < wanted)
                        .min(current.saturating_sub(1))
                }
                NavKey::PageDown => {
                    let wanted = top + viewport;
                    (metrics.tops.partition_point(|at| *at <= wanted).saturating_sub(1))
                        .max((current + 1).min(last))
                        .min(last)
                }
                NavKey::Arrow(_) => current,
            }
        };
        let moved = self.selected != Some(target);
        self.selected = Some(target);
        self.show(target);
        moved
    }

    /// Scrolls by `delta` logical pixels (down positive); whether it moved.
    fn scroll_by(&mut self, delta: i32) -> bool {
        let offset = (self.offset + delta).clamp(0, self.max_offset());
        let moved = offset != self.offset;
        self.offset = offset;
        moved
    }

    /// What choosing row `index` does: the helper restores the entry (the core makes it the
    /// clipboard) and the manager closes. Nothing while picking is not possible.
    fn pick(&self, index: usize) -> Vec<Intent> {
        let Some(entry) = self.entry(index).filter(|_| self.history.usable()) else {
            return Vec::new();
        };
        let id = entry.id;
        vec![
            Intent::Helper {
                body: Req::ClipboardRestore { entry: id },
                target: ReplyTarget::ClipboardRestore { entry: id },
            },
            Intent::ClosePopup,
        ]
    }

    /// What deleting row `index` does: the helper forgets the entry, and its row goes when the
    /// helper says so.
    fn delete(&self, index: usize) -> Vec<Intent> {
        let Some(entry) = self.entry(index).filter(|_| self.history.usable()) else {
            return Vec::new();
        };
        vec![Intent::Helper {
            body: Req::ClipboardDelete { entry: entry.id },
            target: ReplyTarget::None,
        }]
    }

    /// The wipe button was pressed at `now`: the first press arms it, the second within
    /// [`ARMED_FOR`] clears the history.
    fn press_wipe(&mut self, now: Duration) -> Vec<Intent> {
        if !self.history.usable() || self.history.entries.is_empty() {
            return Vec::new();
        }
        if self.armed_at(now) {
            self.armed.set(None);
            return vec![Intent::Helper {
                body: Req::ClipboardWipe,
                target: ReplyTarget::None,
            }];
        }
        self.armed.set(Some(now + ARMED_FOR));
        Vec::new()
    }

    /// The line shown in place of the list, if any.
    fn status(&self) -> Option<&'static str> {
        if !self.history.enabled {
            return Some(strings::CLIPBOARD_OFF);
        }
        if !self.history.synced && self.history.entries.is_empty() {
            return Some(strings::CLIPBOARD_LOADING);
        }
        if !self.shown.is_empty() {
            return None;
        }
        Some(if self.history.entries.is_empty() {
            strings::CLIPBOARD_EMPTY
        } else {
            strings::CLIPBOARD_NO_MATCH
        })
    }

    /// The line over the list's bottom at `now`, if any.
    fn hint(&self, now: Duration) -> Option<&'static str> {
        if self.armed_at(now) {
            Some(strings::CLIPBOARD_WIPE_ARMED)
        } else if self.history.enabled && self.history.stale {
            Some(strings::CLIPBOARD_HELPER_DOWN)
        } else {
            None
        }
    }

    /// The index of `shown` whose row is `widget`, among the rows laid out.
    fn index_of(&self, widget: WidgetId) -> Option<usize> {
        let metrics = self.metrics(None);
        self.visible(&metrics)
            .find(|index| self.entry(*index).is_some_and(|entry| entry_widget(entry.id) == widget))
    }

    /// A key (see the module documentation): whether it used it, and what should happen.
    fn key(&mut self, key: &UiKey) -> (bool, Vec<Intent>) {
        let chord = key.mods.ctrl || key.mods.alt || key.mods.logo;
        if !chord {
            let nav = crate::ui::nav_key(key).filter(|nav| {
                matches!(
                    nav,
                    NavKey::Arrow(Direction::Up | Direction::Down) | NavKey::PageUp | NavKey::PageDown
                )
            });
            if let Some(nav) = nav {
                self.walk(nav);
                return (true, Vec::new());
            }
            match key.modified {
                // With nothing typed Delete is the entry's; with a query it edits the field.
                Keysym::Delete | Keysym::KP_Delete if self.query.text().is_empty() && !key.mods.shift => {
                    return (true, self.selected.map(|index| self.delete(index)).unwrap_or_default());
                }
                // Escape clears the query; with none, it is the panel's (the card closes).
                Keysym::Escape if !self.query.text().is_empty() => {
                    self.query.clear();
                    self.refilter();
                    return (true, Vec::new());
                }
                _ => {}
            }
        }
        match TextEdit::field_key(key) {
            Some(FieldKey::Edit(edit @ EditKey::SelectAll)) => (self.query.apply(edit), Vec::new()),
            Some(FieldKey::Edit(edit)) => {
                let before = self.query.text().to_owned();
                let changed = self.query.apply(edit);
                if changed && self.query.text() != before {
                    self.refilter();
                }
                (changed, Vec::new())
            }
            // The panel reads the clipboard and hands the text to `paste`.
            Some(FieldKey::Paste) => (true, Vec::new()),
            _ => (false, Vec::new()),
        }
    }

    /// What input did to `widget`, at `now`.
    fn activate(&mut self, widget: WidgetId, how: PanelActivation, now: Duration) -> Vec<Intent> {
        match how {
            PanelActivation::Key(_) if widget == SEARCH => {
                self.selected.map(|index| self.pick(index)).unwrap_or_default()
            }
            PanelActivation::Wheel { dy, v120, .. } => {
                let delta = match v120 {
                    Some(steps) => (f64::from(steps) / 120.0 * NOTCH).round() as i32,
                    None => dy.round() as i32,
                };
                self.scroll_by(delta);
                Vec::new()
            }
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => {
                if widget == WIPE {
                    return self.press_wipe(now);
                }
                match self.index_of(widget) {
                    Some(index) => {
                        self.selected = Some(index);
                        self.pick(index)
                    }
                    None => Vec::new(),
                }
            }
            PanelActivation::Click {
                button: MouseButton::Right,
                ..
            } => match self.index_of(widget) {
                Some(index) => {
                    self.selected = Some(index);
                    self.delete(index)
                }
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Text pasted into the field.
    fn paste(&mut self, text: &str) -> bool {
        let line = text.lines().next().unwrap_or_default();
        if !self.query.insert_str(line) {
            return false;
        }
        self.refilter();
        true
    }

    // ---- drawing ---------------------------------------------------------------------------

    /// The card's frame at `size`.
    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        self.size.set(size);
        self.fonts.set(Fonts::new(cx.theme));
        let g = self.geometry();
        let theme = cx.theme;
        let kit = lcx.theme;
        let mut frame = Frame::new(size);
        // An edge rather than a shadow: a popup that places itself has none (L45).
        let radius = kit.radius as f32;
        frame.fill((CARD_ID, 0), frame.bounds(), theme.border, [radius; 4]);
        frame.fill((CARD_ID, 1), inset(frame.bounds(), 1), theme.popup, [radius - 1.0; 4]);
        frame.hit(CARD_ID, frame.bounds(), CursorIcon::Default);

        let ctx = Ctx {
            theme: kit,
            state: lcx.state,
        };
        entry(
            &mut frame,
            &ctx,
            lcx.measure,
            SEARCH,
            g.search,
            &self.query,
            strings::CLIPBOARD_SEARCH,
            true,
        );

        // The trash button: always there, tinted while armed.
        let armed = self.armed_at(lcx.now);
        let usable = self.history.usable() && !self.history.entries.is_empty();
        let back = if armed {
            theme.negative.with_alpha(70)
        } else if usable && lcx.state.hover == Some(WIPE) {
            theme.card_hover
        } else {
            theme.card
        };
        frame.fill((WIPE, 0), g.wipe, back, [kit.control_radius as f32; 4]);
        let glyph = theme.font(PanelText::Glyph);
        let glyph_colour = match (armed, usable) {
            (true, _) => theme.negative,
            (false, true) => theme.text,
            (false, false) => theme.subtext.with_alpha(110),
        };
        let line = rect(
            g.wipe.loc.x,
            g.wipe.loc.y + (g.wipe.size.h - line_height(glyph)) / 2,
            g.wipe.size.w,
            line_height(glyph),
        );
        frame.text((WIPE, 1), line, WIPE_GLYPH, glyph, glyph_colour, Align::Centre);
        if usable {
            frame.hit(WIPE, g.wipe, CursorIcon::Pointer);
        }

        frame.hit(LIST, g.list, CursorIcon::Default);
        if let Some(status) = self.status() {
            frame.text(
                (STATUS, 0),
                g.list,
                status,
                theme.font(PanelText::Body),
                theme.subtext,
                Align::Centre,
            );
        } else {
            self.rows(&mut frame, cx, lcx, g);
        }

        // The hint is always there, clear when off: a line coming and going would reorder the
        // elements (L45).
        let hint = self.hint(lcx.now);
        let strip = rect(
            g.list.loc.x,
            g.list.loc.y + g.list.size.h - HINT_H.min(g.list.size.h),
            g.list.size.w,
            HINT_H.min(g.list.size.h),
        );
        let (under, text) = match hint {
            Some(_) => (theme.popup, if armed { theme.negative } else { theme.subtext }),
            None => (NONE, NONE),
        };
        frame.fill((HINT, 0), strip, under, [INNER_RADIUS; 4]);
        frame.text(
            (HINT, 1),
            strip,
            hint.unwrap_or(strings::CLIPBOARD_WIPE_ARMED),
            theme.font(PanelText::Caption),
            text,
            Align::Centre,
        );
        frame
    }

    /// The rows in view.
    fn rows(&self, frame: &mut Frame, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, g: Geometry) {
        let hover = lcx.state.hover;
        let radius = lcx.theme.radius as f32;
        let metrics = self.metrics(Some(&mut *lcx.measure));
        let range = self.visible(&metrics);
        let usable = self.history.usable();
        frame.clipped(LIST, g.list, |frame| {
            for index in range {
                let Some(entry) = self.entry(index) else {
                    continue;
                };
                let id = entry_widget(entry.id);
                let r = rect(
                    g.list.loc.x,
                    g.list.loc.y + metrics.tops[index] - self.offset,
                    g.list.size.w,
                    metrics.heights[index],
                );
                let back = if self.selected == Some(index) {
                    cx.theme.card_active
                } else if hover == Some(id) && usable {
                    cx.theme.card_hover
                } else {
                    cx.theme.card
                };
                frame.fill((id, 0), r, back, [radius; 4]);
                frame.hit(
                    id,
                    r,
                    if usable {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    },
                );
                self.content(frame, cx, lcx.measure, id, entry, inset(r, ROW_PAD));
            }
        });
        // A thin thumb at the right edge when the list scrolls.
        if metrics.content > g.list.size.h {
            let h = (g.list.size.h * g.list.size.h / metrics.content).max(24);
            let y = g.list.loc.y + (g.list.size.h - h) * self.offset / (metrics.content - g.list.size.h).max(1);
            let bar = rect(g.list.loc.x + g.list.size.w - SCROLLBAR_W, y, SCROLLBAR_W, h);
            frame.fill((SCROLLBAR, 0), bar, cx.theme.divider, [SCROLLBAR_W as f32 / 2.0; 4]);
        }
    }

    /// What one row holds, in `r` (the row less its padding): the entry, then the meta line.
    fn content(
        &self,
        frame: &mut Frame,
        cx: &Cx<'_>,
        measure: &mut TextMeasure<'_>,
        id: WidgetId,
        entry: &ClipEntry,
        r: Rect,
    ) {
        let meta = self.meta_height();
        let body = rect(r.loc.x, r.loc.y, r.size.w, (r.size.h - meta).max(0));
        self.body(frame, cx, measure, id, entry, body);
        self.meta(frame, cx, measure, id, entry, rect(r.loc.x, r.loc.y + body.size.h + ROW_GAP, r.size.w, meta - ROW_GAP));
    }

    /// The meta line of a row: where the entry came from and how long ago.
    fn meta(
        &self,
        frame: &mut Frame,
        cx: &Cx<'_>,
        measure: &mut TextMeasure<'_>,
        id: WidgetId,
        entry: &ClipEntry,
        r: Rect,
    ) {
        let theme = cx.theme;
        let fonts = self.fonts.get();
        let age = strings::clipboard_age(cx.now.unix_ms, entry.copied_unix_ms, cx.now.utc_offset_s);
        let source = entry
            .source_app
            .as_deref()
            .and_then(|app_id| self.history.sources.iter().find(|source| source.app_id == app_id));
        let mut x = r.loc.x;
        if let Some(source) = source {
            if let IconRef::Name(name) = &source.icon {
                let icon = rect(x, r.loc.y + (r.size.h - META_ICON) / 2, META_ICON, META_ICON);
                frame.icon(
                    (id, 40),
                    icon,
                    &IconSource {
                        name: Some(name.clone()),
                        ..IconSource::default()
                    },
                );
                x += META_ICON + ROW_GAP;
            }
        }
        let width = (r.loc.x + r.size.w - x).max(0);
        let text = match source {
            Some(source) => strings::clipboard_meta(&source.name, &age),
            None => age,
        };
        let text = elide_middle(&text, width, &mut |text| measure.width(text, fonts.caption));
        frame.text(
            (id, 41),
            rect(x, r.loc.y, width, r.size.h),
            &text,
            fonts.caption,
            theme.subtext,
            Align::Start,
        );
    }

    /// What one row holds, in `r` (the row less its padding and meta line).
    fn body(
        &self,
        frame: &mut Frame,
        cx: &Cx<'_>,
        measure: &mut TextMeasure<'_>,
        id: WidgetId,
        entry: &ClipEntry,
        r: Rect,
    ) {
        let theme = cx.theme;
        let fonts = self.fonts.get();
        match &entry.kind {
            ClipKind::Text { preview, .. } => {
                let text = Arc::new(RichText::plain(shown_text(preview)));
                frame.paragraph(
                    (id, 1),
                    r,
                    &text,
                    fonts.caption,
                    theme.text,
                    theme.accent,
                    TEXT_LINES,
                    Align::Start,
                );
            }
            ClipKind::Image {
                thumb,
                width,
                height,
                mime,
                bytes,
            } => {
                let picture = rect(r.loc.x, r.loc.y, r.size.w, image_height(*width, *height, r.size.w));
                match thumb {
                    Some(thumb) => frame.image(
                        (id, 1),
                        picture,
                        images::key(*thumb),
                        ImageStyle {
                            fit: Fit::Contain,
                            radii: [INNER_RADIUS; 4],
                            placeholder: Some(theme.card_hover),
                            ..ImageStyle::default()
                        },
                    ),
                    None => frame.fill((id, 1), picture, theme.card_hover, [INNER_RADIUS; 4]),
                }
                let caption = rect(
                    r.loc.x,
                    picture.loc.y + picture.size.h + ROW_GAP,
                    r.size.w,
                    fonts.caption_line,
                );
                frame.text(
                    (id, 2),
                    caption,
                    &strings::clipboard_image_caption(*width, *height, mime, *bytes),
                    fonts.caption,
                    theme.subtext,
                    Align::Start,
                );
            }
            ClipKind::Files { items, more } => {
                let mut y = r.loc.y;
                for (n, item) in items.iter().take(5).enumerate() {
                    self.file(
                        frame,
                        cx,
                        measure,
                        (id, n as u8 * 4 + 1),
                        item,
                        rect(r.loc.x, y, r.size.w, FILE_ICON),
                    );
                    y += FILE_ICON + FILE_GAP;
                }
                let caption = rect(r.loc.x, y, r.size.w, fonts.caption_line);
                let (text, colour) = match more {
                    0 => (strings::clipboard_more(1), NONE),
                    more => (strings::clipboard_more(*more), theme.subtext),
                };
                frame.text((id, 30), caption, &text, fonts.caption, colour, Align::Start);
            }
            ClipKind::Color { rgba, text } => {
                let swatch = rect(r.loc.x, r.loc.y + (r.size.h - SWATCH.1) / 2, SWATCH.0, SWATCH.1);
                // Under a see-through colour: grey, so its alpha shows.
                let under = if rgba[3] < 255 {
                    Rgba::rgb(0x80, 0x80, 0x80)
                } else {
                    NONE
                };
                frame.fill((id, 1), swatch, theme.border, [INNER_RADIUS; 4]);
                frame.fill((id, 2), inset(swatch, 1), under, [INNER_RADIUS - 1.0; 4]);
                frame.fill(
                    (id, 3),
                    inset(swatch, 1),
                    Rgba::rgba(rgba[0], rgba[1], rgba[2], rgba[3]),
                    [INNER_RADIUS - 1.0; 4],
                );
                let x = swatch.loc.x + swatch.size.w + BESIDE;
                let line = rect(
                    x,
                    r.loc.y + (r.size.h - fonts.body_line) / 2,
                    r.loc.x + r.size.w - x,
                    fonts.body_line,
                );
                frame.text((id, 4), line, text, fonts.strong, theme.text, Align::Start);
            }
            ClipKind::Link { url } => {
                let icon = rect(r.loc.x, r.loc.y + (r.size.h - LINK_ICON) / 2, LINK_ICON, LINK_ICON);
                frame.icon(
                    (id, 1),
                    icon,
                    &IconSource {
                        name: Some("text-html".into()),
                        ..IconSource::default()
                    },
                );
                let x = icon.loc.x + icon.size.w + BESIDE;
                let width = r.loc.x + r.size.w - x;
                let text = elide_middle(url, width, &mut |text| measure.width(text, fonts.body));
                let line = rect(x, r.loc.y + (r.size.h - fonts.body_line) / 2, width, fonts.body_line);
                frame.text((id, 2), line, &text, fonts.body, theme.accent, Align::Start);
            }
        }
    }

    /// One file of a files row: its icon or thumbnail, its name (dimmed when it is gone) and its
    /// path, middle-elided.
    fn file(
        &self,
        frame: &mut Frame,
        cx: &Cx<'_>,
        measure: &mut TextMeasure<'_>,
        (id, part): (WidgetId, u8),
        item: &FileItem,
        r: Rect,
    ) {
        let theme = cx.theme;
        let fonts = self.fonts.get();
        let icon = rect(r.loc.x, r.loc.y, FILE_ICON, FILE_ICON);
        match (&item.thumb, &item.icon) {
            (Some(thumb), _) => frame.image(
                (id, part),
                icon,
                images::key(*thumb),
                ImageStyle {
                    fit: Fit::Cover,
                    radii: [INNER_RADIUS; 4],
                    placeholder: Some(theme.card_hover),
                    ..ImageStyle::default()
                },
            ),
            (None, IconRef::Image(image)) => frame.image(
                (id, part),
                icon,
                images::key(*image),
                ImageStyle {
                    fit: Fit::Contain,
                    ..ImageStyle::default()
                },
            ),
            (None, IconRef::Name(name)) => frame.icon(
                (id, part),
                icon,
                &IconSource {
                    name: Some(name.clone()),
                    ..IconSource::default()
                },
            ),
            (None, IconRef::None) => frame.icon((id, part), icon, &IconSource::default()),
        }
        let x = icon.loc.x + icon.size.w + BESIDE;
        let width = (r.loc.x + r.size.w - x).max(0);
        let top = r.loc.y + ((FILE_ICON - fonts.body_line - fonts.caption_line) / 2).max(0);
        let name = elide_middle(&item.name, width, &mut |text| measure.width(text, fonts.body));
        let colour = if item.exists {
            theme.text
        } else {
            theme.subtext.with_alpha(150)
        };
        frame.text(
            (id, part + 1),
            rect(x, top, width, fonts.body_line),
            &name,
            fonts.body,
            colour,
            Align::Start,
        );
        let path = elide_middle(&item.path, width, &mut |text| measure.width(text, fonts.caption));
        frame.text(
            (id, part + 2),
            rect(x, top + fonts.body_line, width, fonts.caption_line),
            &path,
            fonts.caption,
            theme.subtext,
            Align::Start,
        );
    }

    /// The anchors (see the module documentation).
    fn anchors(&self, now: Duration) -> Vec<AnchorSpec> {
        let mut anchors = vec![
            // The first: a popup's kind in `panel-layout` (L31).
            AnchorSpec::surface("clipboard").label(self.query.text()),
            AnchorSpec::widget("clipboard:search", SEARCH).label(self.query.text()),
            AnchorSpec::widget("clipboard:wipe", WIPE).state(AnchorState {
                open: self.armed_at(now),
                disabled: !self.history.usable() || self.history.entries.is_empty(),
                ..AnchorState::default()
            }),
        ];
        if let Some(status) = self.status() {
            anchors.push(AnchorSpec::widget("clipboard:status", STATUS).label(status));
        }
        if let Some(hint) = self.hint(now) {
            anchors.push(AnchorSpec::widget("clipboard:hint", HINT).label(hint));
        }
        if self.status().is_some() {
            return anchors;
        }
        let metrics = self.metrics(None);
        for index in self.visible(&metrics) {
            let Some(entry) = self.entry(index) else {
                continue;
            };
            anchors.push(
                AnchorSpec::widget(format!("clipboard:entry:{}", entry.id.0), entry_widget(entry.id))
                    .label(label_of(entry))
                    .state(AnchorState {
                        selected: self.selected == Some(index),
                        disabled: !self.history.usable(),
                        stale: self.history.stale,
                        ..AnchorState::default()
                    }),
            );
        }
        anchors
    }
}

// ---- the popup and its component ----------------------------------------------------------

/// The manager as the panel's popup (see the module documentation).
pub struct ClipboardPopup {
    state: Rc<RefCell<State>>,
    /// Where the card goes: the pointer when it opened, output-local.
    pointer: smithay::utils::Point<i32, Logical>,
}

impl PanelPopup for ClipboardPopup {
    fn id(&self) -> PopupId {
        PopupId::Clipboard
    }

    fn size(&self, _cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        CARD.into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        self.state.borrow().layout(cx, size, lcx)
    }

    fn place(&self) -> Option<Place> {
        Some(Place::AtPoint {
            point: self.pointer,
            offset: POINTER_OFFSET,
        })
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        self.state.borrow_mut().activate(widget, how, cx.now.mono)
    }

    fn key(&mut self, cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        let mut state = self.state.borrow_mut();
        state.fonts.set(Fonts::new(cx.theme));
        state.key(key)
    }

    fn paste(&mut self, _cx: &Cx<'_>, text: String) -> bool {
        self.state.borrow_mut().paste(&text)
    }

    fn model_changed(&mut self, _model: &PanelModel, _world: &World) -> bool {
        // The component brought the history up to date just before.
        std::mem::take(&mut self.state.borrow_mut().changed)
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        self.state.borrow().anchors(cx.now.mono)
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.state.borrow_mut().closed = true;
        Vec::new()
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        // The armed wipe lapses by itself: the hint goes and the button clears.
        self.state.borrow().armed.get().filter(|until| *until > now)
    }
}

/// The manager's component: no item on the bar; it keeps the helper's history so the popup opens
/// with it, opens the popup for `panel-toggle clipboard` and keeps the thumbnails coming while it
/// is open.
#[derive(Default)]
pub struct ClipboardManager {
    history: Arc<History>,
    open: Option<Rc<RefCell<State>>>,
}

impl ClipboardManager {
    /// The open popup's state, if any.
    fn open(&self) -> Option<&Rc<RefCell<State>>> {
        self.open.as_ref().filter(|state| !state.borrow().closed)
    }

    /// The history is `history`: the open popup shows it.
    fn take(&mut self, history: History) {
        if history == *self.history {
            return;
        }
        self.history = Arc::new(history);
        if let Some(open) = self.open() {
            open.borrow_mut().set_history(self.history.clone());
        }
    }
}

impl Component for ClipboardManager {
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

    fn config_changed(&mut self, world: &World) {
        let enabled = world.config.clipboard.enable;
        if enabled != self.history.enabled {
            self.take(History {
                enabled,
                ..History::clone(&self.history)
            });
        }
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        let enabled = world.config.clipboard.enable;
        if world.changed.intersects(DomainSet::CLIPBOARD) || enabled != self.history.enabled {
            self.take(History::from_model(model, enabled));
        }
        false
    }

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Clipboard {
            return None;
        }
        let enabled = cx.config.clipboard.enable;
        if enabled != self.history.enabled {
            self.take(History {
                enabled,
                ..History::clone(&self.history)
            });
        }
        let state = Rc::new(RefCell::new(State::new(self.history.clone(), cx.theme, CARD.into())));
        self.open = Some(state.clone());
        Some(Box::new(ClipboardPopup {
            state,
            pointer: cx.world.pointer,
        }))
    }

    fn panel_event(&mut self, event: &PanelEvent, _world: &World) -> bool {
        // The manager has closed by the time the helper answers a pick: a refusal is only logged.
        if let PanelEvent::Reply {
            target: ReplyTarget::ClipboardRestore { entry },
            result: Err(failure),
        } = event
        {
            warn!(
                entry = entry.0,
                "the clipboard history could not restore an entry: {failure:?}"
            );
        }
        false
    }

    fn watch(&self) -> WatchSet {
        match self.open() {
            Some(_) => WatchSet::CLIPBOARD,
            None => WatchSet::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_ipc::{action::PanelPopupName, Action, OutputRef};
    use skarn_panel_proto::panel::Object;
    use smithay::input::keyboard::Keycode;

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        ipc::actions::{ActionContext, ActionStart},
        panel::{
            config::PanelConfig,
            fixtures,
            testkit::{PanelHarness, OUT},
        },
        ui::Activation,
    };

    /// The fixture's history, newest first, usable.
    fn history() -> History {
        let mut model = fixtures::model();
        fixtures::with_clipboard(&mut model);
        let history = History::from_model(&model, true);
        assert_eq!(history.entries[0].id, ClipId(6), "newest first");
        history
    }

    fn state() -> State {
        State::new(Arc::new(history()), &PanelTheme::default(), CARD.into())
    }

    fn key(sym: Keysym, text: Option<char>) -> UiKey {
        UiKey {
            keycode: Keycode::new(9),
            modified: sym,
            raw_latin: Some(sym),
            mods: Default::default(),
            text,
        }
    }

    fn typed(state: &mut State, text: &str) {
        for c in text.chars() {
            state.key(&key(Keysym::from_char(c), Some(c)));
        }
    }

    fn restore(id: u64) -> Vec<Intent> {
        vec![
            Intent::Helper {
                body: Req::ClipboardRestore { entry: ClipId(id) },
                target: ReplyTarget::ClipboardRestore { entry: ClipId(id) },
            },
            Intent::ClosePopup,
        ]
    }

    fn delete(id: u64) -> Vec<Intent> {
        vec![Intent::Helper {
            body: Req::ClipboardDelete { entry: ClipId(id) },
            target: ReplyTarget::None,
        }]
    }

    fn click(button: MouseButton) -> PanelActivation {
        PanelActivation::Click { button, double: false }
    }

    /// The ids of the rows shown, in order.
    fn ids(state: &State) -> Vec<u64> {
        (0..state.shown.len())
            .filter_map(|index| state.entry(index))
            .map(|entry| entry.id.0)
            .collect()
    }

    fn watched(h: &PanelHarness) -> WatchSet {
        h.state
            .panel
            .ui
            .components
            .iter()
            .fold(WatchSet::empty(), |all, component| all | component.watch())
    }

    #[test]
    fn filter_matches_paths() {
        let entries = history().entries;
        let all: Vec<usize> = (0..entries.len()).collect();
        assert_eq!(filter(&entries, ""), all);
        assert_eq!(filter(&entries, "   "), all);
        // The text, a file's name and its directory are all searched, in any case and order.
        let found =
            |query: &str| -> Vec<u64> { filter(&entries, query).into_iter().map(|at| entries[at].id.0).collect() };
        assert_eq!(found("ALPHA"), [6]);
        assert_eq!(found("newest"), [5]);
        assert_eq!(found("photo.jpg"), [3]);
        assert_eq!(found("design drafts"), [3]);
        assert_eq!(found("smithay docs"), [1]);
        assert_eq!(found("3a5f"), [2]);
        assert!(found("nothing of the kind").is_empty());
        // A picture has no text: only a blank query shows it.
        assert!(!found("png").contains(&4));
    }

    #[test]
    fn typing_filters_and_selects_the_first_match() {
        let mut state = state();
        assert_eq!(ids(&state), [6, 5, 4, 3, 2, 1]);
        assert_eq!(state.selected_entry().map(|entry| entry.id.0), Some(6));
        typed(&mut state, "docs");
        assert_eq!(ids(&state), [1]);
        assert_eq!(state.selected_entry().map(|entry| entry.id.0), Some(1));
        assert_eq!(state.status(), None);
        typed(&mut state, "zzz");
        assert_eq!(state.status(), Some("Nothing in the history matches"));
        // Escape clears the query (and is used); with none it is the panel's.
        assert!(state.key(&key(Keysym::Escape, None)).0);
        assert_eq!(state.query.text(), "");
        assert_eq!(ids(&state).len(), 6);
        assert!(!state.key(&key(Keysym::Escape, None)).0);
    }

    #[test]
    fn a_paste_filters_from_its_first_line() {
        let mut state = state();
        assert!(state.paste("alpha\nbeta"));
        assert_eq!(state.query.text(), "alpha");
        assert_eq!(ids(&state), [6]);
    }

    #[test]
    fn the_kinds_have_their_heights() {
        let state = state();
        let fonts = state.fonts.get();
        let metrics = state.metrics(None);
        let heights: Vec<(u64, i32)> = state
            .shown
            .iter()
            .zip(&metrics.heights)
            .map(|(at, height)| (state.history.entries[*at].id.0, *height))
            .collect();
        let cap = fonts.caption_line;
        // Every row ends with the meta line: where it came from and how long ago.
        let meta = ROW_GAP + cap;
        assert_eq!(state.meta_height(), meta);
        // Newest first: a word, four lines of code (estimated), the picture (160 tall: 400 wide
        // gives 225), three files and "+2 more", the colour, the link.
        assert_eq!(heights[0], (6, 16 + line_height(fonts.caption) + meta));
        assert_eq!(heights[1].0, 5);
        assert_eq!(heights[2], (4, 16 + IMAGE_MAX_H + ROW_GAP + cap + meta));
        assert_eq!(heights[3], (3, 16 + 3 * FILE_ICON + 2 * FILE_GAP + ROW_GAP + cap + meta));
        assert_eq!(heights[4], (2, 16 + SWATCH.1.max(fonts.body_line) + meta));
        assert_eq!(heights[5], (1, 16 + LINK_ICON.max(fonts.body_line) + meta));
        // Rows are four apart.
        for at in 1..metrics.tops.len() {
            assert_eq!(
                metrics.tops[at],
                metrics.tops[at - 1] + metrics.heights[at - 1] + ROW_GAP
            );
        }
        assert_eq!(metrics.content, metrics.tops[5] + metrics.heights[5]);
        // A picture is fit to the width: 16:9 at 400 px is 225 tall, cut to 160; a wide one
        // keeps its shape.
        assert_eq!(image_height(1920, 1080, 400), IMAGE_MAX_H);
        assert_eq!(image_height(400, 100, 400), 100);
        assert_eq!(image_height(0, 0, 400), 225.min(IMAGE_MAX_H));
    }

    #[test]
    fn the_arrows_move_the_selection_and_scroll_it_into_view() {
        let mut state = state();
        let content = state.metrics(None).content;
        let viewport = state.geometry().list.size.h;
        assert!(
            content > viewport,
            "the fixture history scrolls: {content} in {viewport}"
        );
        // Up at the top stays.
        assert!(state.key(&key(Keysym::Up, None)).0);
        assert_eq!(state.selected, Some(0));
        for _ in 0..5 {
            state.key(&key(Keysym::Down, None));
        }
        assert_eq!(state.selected, Some(5));
        assert_eq!(state.offset, content - viewport, "the last row is whole in view");
        state.key(&key(Keysym::Page_Up, None));
        assert!(state.selected.is_some_and(|at| at < 5));
        state.key(&key(Keysym::Page_Down, None));
        assert_eq!(state.selected, Some(5));
        // The wheel scrolls without moving the selection.
        state.selected = Some(0);
        state.scroll_by(-1000);
        assert_eq!(state.offset, 0);
        let wheel = PanelActivation::Wheel {
            dx: 0.0,
            dy: 0.0,
            v120: Some(120),
        };
        state.activate(LIST, wheel, Duration::ZERO);
        assert_eq!(state.offset, (NOTCH as i32).min(content - viewport));
        assert_eq!(state.selected, Some(0));
    }

    #[test]
    fn enter_and_a_click_pick_and_close() {
        let mut state = state();
        state.key(&key(Keysym::Down, None));
        let enter = state.activate(SEARCH, PanelActivation::Key(Activation::Enter), Duration::ZERO);
        assert_eq!(enter, restore(5));
        // A click on a row in view: that row.
        let row = entry_widget(ClipId(6));
        assert_eq!(
            state.activate(row, click(MouseButton::Left), Duration::ZERO),
            restore(6)
        );
        assert_eq!(state.selected, Some(0));
        // A click on the card's own widgets picks nothing.
        assert!(state
            .activate(LIST, click(MouseButton::Left), Duration::ZERO)
            .is_empty());
    }

    #[test]
    fn delete_with_an_empty_query_and_a_right_click_delete_the_entry() {
        let mut state = state();
        state.key(&key(Keysym::Down, None));
        assert_eq!(state.key(&key(Keysym::Delete, None)), (true, delete(5)));
        assert_eq!(
            state.activate(entry_widget(ClipId(6)), click(MouseButton::Right), Duration::ZERO),
            delete(6)
        );
        // With a query, Delete edits the field.
        typed(&mut state, "alpha");
        state.key(&key(Keysym::Home, None));
        let (used, intents) = state.key(&key(Keysym::Delete, None));
        assert!(used && intents.is_empty());
        assert_eq!(state.query.text(), "lpha");
    }

    #[test]
    fn wipe_needs_two_presses() {
        let mut state = state();
        let ms = Duration::from_millis;
        assert!(!state.armed_at(ms(0)));
        // The first press arms it and asks nothing.
        assert!(state.activate(WIPE, click(MouseButton::Left), ms(1000)).is_empty());
        assert!(state.armed_at(ms(1000)));
        assert_eq!(state.hint(ms(1000)), Some("Press again to clear the history"));
        assert_eq!(state.armed.get(), Some(ms(4000)));
        // The second within 3 s wipes, once.
        let wipe = state.activate(WIPE, click(MouseButton::Left), ms(3900));
        assert_eq!(
            wipe,
            [Intent::Helper {
                body: Req::ClipboardWipe,
                target: ReplyTarget::None
            }]
        );
        assert!(!state.armed_at(ms(3900)) && state.hint(ms(3900)).is_none());
        // Arm again and let it lapse: the next press arms it afresh.
        state.activate(WIPE, click(MouseButton::Left), ms(5000));
        assert!(!state.armed_at(ms(8000)));
        assert!(state.activate(WIPE, click(MouseButton::Left), ms(9000)).is_empty());
        assert_eq!(state.armed.get(), Some(ms(12000)));
        // The popup asks to be laid out again when it lapses, and not after.
        let popup = ClipboardPopup {
            state: Rc::new(RefCell::new(state)),
            pointer: Default::default(),
        };
        assert_eq!(popup.next_change(ms(9500)), Some(ms(12000)));
        assert_eq!(popup.next_change(ms(12000)), None);
    }

    #[test]
    fn nothing_is_picked_or_wiped_while_the_helper_is_down_or_the_history_off() {
        for (stale, enabled, synced) in [(true, true, true), (false, false, true), (false, true, false)] {
            let mut state = state();
            state.history = Arc::new(History {
                stale,
                enabled,
                synced,
                ..history()
            });
            assert!(state.pick(0).is_empty());
            assert!(state.delete(0).is_empty());
            assert!(state.press_wipe(Duration::ZERO).is_empty());
            assert!(!state.armed_at(Duration::ZERO));
            assert!(state.key(&key(Keysym::Delete, None)).1.is_empty());
        }
        // The entries the helper last sent stay, with a line saying why they do nothing.
        let mut down = state();
        down.history = Arc::new(History {
            stale: true,
            ..history()
        });
        assert_eq!(down.status(), None);
        assert_eq!(down.hint(Duration::ZERO), Some("The panel helper is not running"));
        let anchors = down.anchors(Duration::ZERO);
        let entry = anchors
            .iter()
            .find(|anchor| anchor.key == "clipboard:entry:6")
            .expect("shown");
        assert!(entry.state.disabled && entry.state.stale);
    }

    #[test]
    fn the_list_says_why_it_is_empty() {
        let with = |history: History| State::new(Arc::new(history), &PanelTheme::default(), CARD.into()).status();
        assert_eq!(with(History::default()), Some("Clipboard history is off"));
        let on = History {
            enabled: true,
            ..History::default()
        };
        assert_eq!(with(on.clone()), Some("Loading…"));
        assert_eq!(
            with(History {
                synced: true,
                ..on.clone()
            }),
            Some("Clipboard is empty")
        );
        assert_eq!(with(history()), None);
        // Off wins over a history that is there.
        assert_eq!(
            with(History {
                enabled: false,
                ..history()
            }),
            Some("Clipboard history is off")
        );
    }

    #[test]
    fn a_new_history_keeps_the_selection_on_its_entry() {
        let mut state = state();
        state.key(&key(Keysym::Down, None));
        state.key(&key(Keysym::Down, None));
        assert_eq!(state.selected_entry().map(|entry| entry.id.0), Some(4));
        // Something newer was copied: the picture is one row further down.
        let mut newer = history();
        let mut entry = newer.entries[0].clone();
        entry.id = ClipId(7);
        newer.entries.insert(0, entry);
        state.set_history(Arc::new(newer));
        assert_eq!(state.selected, Some(3));
        assert_eq!(state.selected_entry().map(|entry| entry.id.0), Some(4));
        assert!(std::mem::take(&mut state.changed));
        // Its own entry deleted: the row that takes its place.
        let mut gone = history();
        gone.entries.retain(|entry| entry.id.0 != 4);
        let mut state = self::state();
        state.key(&key(Keysym::Down, None));
        state.key(&key(Keysym::Down, None));
        state.set_history(Arc::new(gone));
        assert_eq!(state.selected_entry().map(|entry| entry.id.0), Some(3));
    }

    #[test]
    fn elide_middle_keeps_both_ends() {
        let mut width = |text: &str| text.chars().count() as i32;
        assert_eq!(elide_middle("short", 10, &mut width), "short");
        assert_eq!(
            elide_middle("/home/user/Documents/report.pdf", 16, &mut width),
            "/home/us…ort.pdf"
        );
        assert_eq!(elide_middle("abcdefghij", 5, &mut width), "ab…ij");
        assert_eq!(elide_middle("abcdefghij", 6, &mut width), "abc…ij");
        assert_eq!(elide_middle("abcdefghij", 1, &mut width), "…");
        assert_eq!(elide_middle("abcdefghij", 0, &mut width), "…");
        assert_eq!(elide_middle("", 3, &mut width), "");
    }

    #[test]
    fn sizes_and_captions_read_as_the_history_shows_them() {
        assert_eq!(strings::byte_size(512), "512 B");
        assert_eq!(strings::byte_size(48 * 1024), "48 KiB");
        assert_eq!(strings::byte_size(2_202_009), "2.1 MiB");
        assert_eq!(
            strings::clipboard_image_caption(1920, 1080, "image/png", 2_202_009),
            "1920×1080 · PNG · 2.1 MiB"
        );
        assert_eq!(
            strings::clipboard_image_caption(10, 10, "image/svg+xml", 1024),
            "10×10 · SVG · 1 KiB"
        );
        assert_eq!(strings::clipboard_more(3), "+3 more");
    }

    #[test]
    fn the_config_switch_turns_the_history_off() {
        let mut manager = ClipboardManager::default();
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        let model = fixtures::model();
        manager.model_changed(&model, &world);
        assert!(manager.history.enabled);
        world.config.clipboard.enable = false;
        manager.config_changed(&world);
        assert!(!manager.history.enabled);
        let cx = world.cx(fixtures::OUTPUT, None);
        assert!(manager.popup(&PopupId::Launcher, &cx).is_none());
        assert!(manager.watch().is_empty());
        assert!(manager.popup(&PopupId::Clipboard, &cx).is_some());
        assert_eq!(manager.watch(), WatchSet::CLIPBOARD);
    }

    // ---- with the whole compositor -----------------------------------------------------

    /// The manager opened with the pointer at `at`, on the fixture's history.
    fn open(h: &mut PanelHarness, at: (f64, f64)) {
        h.helper.snapshot(
            Domain::Clipboard,
            fixtures::clipboard_entries().into_iter().map(Object::ClipEntry),
        );
        h.helper.done();
        h.turn();
        h.move_to(at);
        toggle(h);
        assert!(h.state.panel.ui.popup.is_some(), "the manager is open");
    }

    /// `panel-toggle clipboard`, as a bind runs it.
    fn toggle(h: &mut PanelHarness) {
        let action = Action::PanelToggle {
            popup: PanelPopupName::Clipboard,
            output: OutputRef::Focused,
        };
        match h.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(result) => {
                result.expect("panel-toggle answers");
            }
            ActionStart::Pending(_) => panic!("panel-toggle answers at once"),
        }
        h.turn();
    }

    #[test]
    fn the_manager_opens_at_the_pointer_and_flips_at_the_edges() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clipboard manager's place");
        open(&mut h, (300.0, 60.0));
        let (_, card) = h.anchor("clipboard");
        assert_eq!((card.rect.loc.x, card.rect.loc.y), (312, 72));
        assert_eq!((card.rect.size.w, card.rect.size.h), CARD);
        // The same key again closes it.
        toggle(&mut h);
        assert!(h.state.panel.ui.popup.is_none());
        // Near the right and bottom edges it goes to the other side of the pointer on each axis.
        open(&mut h, (1200.0, 600.0));
        let (_, card) = h.anchor("clipboard");
        assert_eq!(card.rect.loc.x + card.rect.size.w, 1200 - POINTER_OFFSET.0);
        assert_eq!(card.rect.loc.y + card.rect.size.h, 600 - POINTER_OFFSET.1);
    }

    #[test]
    fn the_manager_lists_the_history_and_a_pick_restores_it() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clipboard manager");
        open(&mut h, (300.0, 100.0));
        // Newest first, the search field has the keyboard, and the helper is told to send the
        // thumbnails while it is open.
        let entries: Vec<String> = h
            .anchors()
            .into_iter()
            .map(|(_, anchor)| anchor.key)
            .filter(|key| key.starts_with("clipboard:entry:"))
            .collect();
        assert_eq!(entries[..2], ["clipboard:entry:6", "clipboard:entry:5"]);
        assert!(h.anchor("clipboard:search").1.state.focused);
        assert_eq!(h.anchor("clipboard:entry:6").1.label.as_deref(), Some("alpha"));
        assert!(h.anchor("clipboard:entry:6").1.state.selected);
        assert!(watched(&h).contains(WatchSet::CLIPBOARD));

        // Down, then Enter: the helper restores entry 5, and the manager closes.
        h.key("Down");
        assert!(h.anchor("clipboard:entry:5").1.state.selected);
        h.state.panel.ui.applied.clear();
        h.key("Return");
        assert_eq!(h.state.panel.ui.applied, restore(5));
        assert!(h.state.panel.ui.popup.is_none());
        let (_, body) = h.helper_request();
        assert_eq!(body, Req::ClipboardRestore { entry: ClipId(5) });
        assert!(
            !watched(&h).contains(WatchSet::CLIPBOARD),
            "closed: no thumbnails wanted"
        );
    }

    #[test]
    fn the_rows_are_drawn_from_their_kinds() {
        use crate::ui::kit::Prim;
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clipboard rows");
        open(&mut h, (300.0, 100.0));
        // Scroll down to the files and the picture.
        h.key("Down");
        h.key("Down");
        h.key("Down");
        let id = h.state.panel.ui.popup.as_ref().map(|open| open.id).expect("open");
        h.state.panel_ensure_layouts();
        let frame = h.state.panel.host.frame(id).expect("laid out");
        let texts: Vec<&str> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        // The picture's caption, the files' "+N more" and a file's name.
        assert!(texts.contains(&"1920×1080 · PNG · 2.1 MiB"), "{texts:?}");
        assert!(texts.contains(&"+2 more"), "{texts:?}");
        assert!(texts.contains(&"Report Q3.pdf"), "{texts:?}");
        let images: Vec<_> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Image { image, .. } => Some(*image),
                _ => None,
            })
            .collect();
        assert!(images.contains(&images::key(fixtures::CLIP_IMAGE)), "{images:?}");
        assert!(images.contains(&images::key(fixtures::CLIP_FILE_THUMB)), "{images:?}");
    }

    #[test]
    fn a_row_says_where_it_came_from_and_how_long_ago() {
        use crate::ui::kit::Prim;
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clipboard meta lines");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        open(&mut h, (300.0, 100.0));
        let id = h.state.panel.ui.popup.as_ref().map(|open| open.id).expect("open");
        h.state.panel_ensure_layouts();
        let frame = h.state.panel.host.frame(id).expect("laid out");
        let texts: Vec<&str> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        // The fixture copied entry 6 a minute before "now" in Firefox, and entry 5 two minutes
        // before in Konsole; the apps domain has neither desktop entry by that id, so the name is
        // the app id's last word.
        assert!(texts.contains(&"firefox · 1 minute ago"), "{texts:?}");
        assert!(texts.contains(&"konsole · 2 minutes ago"), "{texts:?}");
        // An entry of no known application (the picture's) has the time alone.
        assert!(texts.contains(&"3 minutes ago"), "{texts:?}");
    }

    #[test]
    fn sources_are_found_by_desktop_id_or_wm_class_and_named_else_by_their_last_word() {
        let mut model = fixtures::model();
        let mut apps: Vec<_> = model.apps().cloned().collect();
        let known = apps.pop().expect("the fixture has apps");
        let source = SourceApp::of(&known.id.0.to_uppercase(), &model);
        assert_eq!((source.name.as_str(), &source.icon), (known.name.as_str(), &known.icon), "by id, any case");
        let none = SourceApp::of("org.example.Unlisted", &model);
        assert_eq!((none.name.as_str(), &none.icon), ("Unlisted", &IconRef::None));
        let bare = SourceApp::of("firefox", &model);
        assert_eq!(bare.app_id, "firefox");
        // A `StartupWMClass` finds it too.
        let mut classed = known.clone();
        classed.id = skarn_panel_proto::panel::AppId("net.example.Classed".into());
        classed.name = "Classed".into();
        classed.startup_wm_class = Some("Weird-Class".into());
        model
            .stage(crate::panel::core::model::Staged::Upsert(skarn_panel_proto::panel::Object::App(classed)))
            .unwrap();
        model.apply_done().unwrap();
        assert_eq!(SourceApp::of("weird-class", &model).name, "Classed");
    }

    #[test]
    fn ages_are_said_as_a_person_would() {
        let now = 1_700_000_000_000i64;
        assert_eq!(strings::clipboard_age(now, now - 5_000, 0), "just now");
        assert_eq!(strings::clipboard_age(now, now - 120_000, 0), "2 minutes ago");
        assert_eq!(strings::clipboard_age(now, now - 3_600_000, 0), "1 hour ago");
        assert_eq!(strings::clipboard_age(now, now + 60_000, 0), "just now", "a clock that went back");
        assert_eq!(strings::clipboard_meta("Firefox", "2 minutes ago"), "Firefox · 2 minutes ago");
    }

    #[test]
    fn a_click_off_the_card_closes_it() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("a click off the clipboard manager");
        open(&mut h, (300.0, 100.0));
        h.click_at((900.0, 300.0), MouseButton::Left);
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());
        let _ = OUT;
    }
}
