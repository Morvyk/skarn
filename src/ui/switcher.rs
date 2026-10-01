//! The window switcher's dialog: the card Alt+Tab shows ([`crate::switcher`] has the rest).
//!
//! A grid of tiles, one for each window the compositor offered, each a live picture of the window
//! ([`thumbs`]) over its icon and title; the selected one is ringed in the accent colour. It is a
//! dialog of the modal manager like the others, as modal as they are: it holds the seat from the
//! moment it is opened, so the keys that move the selection and the release of the modifier that
//! confirms all come here.
//!
//! # Time
//!
//! A switcher opened by keys that are still held *pends* for [`Spec::delay`]: it holds the seat
//! and moves its selection, but draws nothing (an empty layout, no scrim), so that a quick tap
//! switches windows without anything flashing on the screen. When the delay is over ([`Dialog::tick`])
//! it appears, and the outputs are drawn again. Opened without a modifier to wait for (the IPC's
//! `switch-window`), or with no delay, it appears at once and stays until Enter, a click or Esc.
//!
//! # What it does with input
//!
//! * The configured chords ([`crate::switcher`]) reach it as [`Dialog::cycle`], not as keys: they
//!   pass the dialogs ([`crate::input`]), whatever keys they are.
//! * Tab and Shift+Tab move the selection, so do the arrows (by the grid: left and right walk the
//!   tiles in reading order, up and down keep the column), Home and End; all wrap around and repeat
//!   at the keyboard's rate ([`Dialog::repeats`]).
//! * The pointer moving onto a tile selects it ([`Dialog::hover_changed`]: only when it moves, so
//!   a pointer resting under the card does not take the selection from the keyboard); a click
//!   selects and confirms.
//! * Enter confirms. Esc cancels (the manager's own). Releasing every modifier the switcher was
//!   opened with confirms, shown or not ([`Dialog::modifiers_released`]).
//!
//! # The windows
//!
//! They are fixed when the switcher opens, in the order [`crate::switcher::order`] gives. One that
//! closes leaves the grid and the selection goes to the tile that took its place; one that opens
//! meanwhile is not added (it would move the tiles under the user's eyes). The tick brings titles
//! up to date ([`Dialog::refresh`]).
//!
//! # The grid
//!
//! [`fit`] sizes it: the biggest tiles, at most [`MAX_TILE`] wide and at least [`MIN_TILE`], that
//! let every window show on the host output at once, in as square a grid as the output allows; a
//! picture slot has the shape of a window ([`ASPECT`]) and the picture is fitted into it by the
//! painter, keeping its own shape. With so many windows that even the smallest tiles do not fit,
//! the grid scrolls, and only the tiles near the selection (at most [`MAX_THUMBS`]) get a live
//! picture.

use std::{cell::Cell, time::Duration};

use smithay::{
    input::keyboard::{Keysym, ModifiersState},
    utils::{Logical, Size},
};

use super::{
    kit::{
        grid, rect, widget_id,
        widgets::{card, scroll_view, switch_tile, switch_tile_height, Ctx, TileContent, TILE_PADDING},
        Frame, Theme, ThumbKey, WidgetId, WidgetState,
    },
    picker::has_icon,
    strings,
    thumbs::{self, ThumbSet},
    Activation, Cancel, DamagedOutputs, Dialog, Outcome, Reaction, SwitcherOutcome, UiKey,
};
use crate::{
    capture::{CaptureSource, CaptureState},
    decor::{buttons::Glyph, IconSource},
    state::Skarn,
    ui::kit::paint::ThumbImage,
};

/// How many times a second a tile's picture is drawn at most.
pub const FPS: u32 = 20;

/// The most tiles that have a live picture at once: the nearest to the selection.
pub const MAX_THUMBS: usize = 40;

/// Padding inside the card.
const PAD: i32 = 20;
/// Space between tiles.
const GAP: i32 = 12;
/// Room inside the scroll view around the tiles, where their rings go.
const MARGIN: i32 = 8;
/// The card keeps this far from the edges of its output.
const SCREEN_MARGIN: i32 = 48;
/// The widest and the narrowest tile.
pub const MAX_TILE: i32 = 360;
pub const MIN_TILE: i32 = 140;
/// The shape of a picture slot (width over height): a window's.
pub const ASPECT: f64 = 16.0 / 10.0;

/// The scroll view of the tiles.
const LIST: WidgetId = widget_id("switcher/list");

/// How early the delay may end: the timer that ends it and the monotonic clock the dialog reads
/// are two clocks.
const SLACK: Duration = Duration::from_millis(2);

/// A window the switcher offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its identifier in the toplevel list, which the answer names it by.
    pub identifier: String,
    /// Its title.
    pub title: String,
    /// Its icon.
    pub icon: IconSource,
    /// It is minimized: it is restored when chosen.
    pub minimized: bool,
}

impl Entry {
    /// The id of its tile, which is also the key of its picture.
    fn id(&self) -> WidgetId {
        tile_id(&self.identifier)
    }

    /// What its tile is named: its title, else a name for a window without one.
    fn name(&self) -> &str {
        Some(self.title.trim())
            .filter(|title| !title.is_empty())
            .unwrap_or(strings::UNTITLED)
    }
}

/// The id of the tile of the window `identifier`.
pub fn tile_id(identifier: &str) -> WidgetId {
    widget_id(&format!("switcher/tile/{identifier}"))
}

/// The modifiers whose release confirms: the ones held when the switcher opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hold {
    pub ctrl: bool,
    pub alt: bool,
    pub logo: bool,
    pub shift: bool,
}

impl Hold {
    /// What `mods` holds that a chord waits for: Ctrl, Alt and Super, and Shift only when nothing
    /// else is held (`Alt+Shift+Tab` opens it backwards and still waits for Alt alone).
    pub fn of(mods: &ModifiersState) -> Hold {
        let hold = Hold {
            ctrl: mods.ctrl,
            alt: mods.alt,
            logo: mods.logo,
            shift: false,
        };
        Hold {
            shift: mods.shift && hold.is_empty(),
            ..hold
        }
    }

    /// Nothing is waited for: the switcher stays until Enter, a click or Esc.
    pub fn is_empty(&self) -> bool {
        *self == Hold::default()
    }

    /// Whether `mods` has let go of everything held.
    pub fn released(&self, mods: &ModifiersState) -> bool {
        !self.is_empty()
            && !(self.ctrl && mods.ctrl || self.alt && mods.alt || self.logo && mods.logo || self.shift && mods.shift)
    }
}

/// How a switcher is asked for.
#[derive(Clone, Debug)]
pub struct Spec {
    /// How long it pends before it is drawn.
    pub delay: Duration,
    /// What its confirmation waits for.
    pub hold: Hold,
    /// The most tiles in a row.
    pub columns_max: Option<u32>,
    /// Show titles and icons under the pictures.
    pub show_titles: bool,
    /// The output it goes on, by name (the focused output).
    pub host: Option<String>,
}

/// Where the selection starts: `current_first` says the first window is the one that has the
/// keyboard focus, which a step moves away from. Forward goes to the next window, backward to
/// the last; with `len` windows, 0 when there is only one.
pub fn first_selection(len: usize, current_first: bool, backward: bool) -> usize {
    match (backward, current_first) {
        (true, _) => len.saturating_sub(1),
        (false, true) => 1.min(len.saturating_sub(1)),
        (false, false) => 0,
    }
}

/// How the grid of `count` tiles is sized (see [`fit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metrics {
    pub columns: i32,
    pub rows: i32,
    /// A tile.
    pub tile: Size<i32, Logical>,
    /// The height of the picture slot in a tile.
    pub slot: i32,
    /// The grid: every tile and the gaps between them.
    pub content: Size<i32, Logical>,
    /// How much of it shows: all of it, or what the output has room for.
    pub viewport: i32,
}

/// The slot height of a tile `width` wide.
fn slot_height(width: i32) -> i32 {
    (f64::from(width - 2 * TILE_PADDING) / ASPECT).round() as i32
}

/// Sizes the grid of `count` tiles for a host output of logical size `host`, each tile `chrome`
/// high besides its picture slot ([`switch_tile_height`] with no slot), with at most
/// `columns_max` tiles to a row: of the arrangements in which everything shows, the one with the
/// widest tiles (at most [`MAX_TILE`]); among those the one that leaves the fewest empty cells,
/// then the squarest. When not even [`MIN_TILE`]-wide tiles fit, the tiles are that wide and the
/// grid scrolls.
pub fn fit(count: usize, host: Size<i32, Logical>, columns_max: Option<u32>, chrome: i32) -> Metrics {
    let count = count.max(1) as i32;
    let avail_w = (host.w - 2 * SCREEN_MARGIN - 2 * PAD).max(MIN_TILE);
    let avail_h = (host.h - 2 * SCREEN_MARGIN - 2 * PAD).max(chrome + slot_height(MIN_TILE));
    let most = columns_max.map_or(count, |max| (max as i32).min(count)).max(1);
    let size = |columns: i32, tile: i32| {
        let rows = (count + columns - 1) / columns;
        let slot = slot_height(tile);
        let content: Size<i32, Logical> = (
            columns * tile + (columns - 1) * GAP,
            rows * (chrome + slot) + (rows - 1) * GAP,
        )
            .into();
        (rows, slot, content)
    };
    let mut best: Option<((i32, i32, i32), i32, i32)> = None;
    for columns in 1..=most {
        let rows = (count + columns - 1) / columns;
        let by_width = (avail_w - (columns - 1) * GAP) / columns;
        let slot = (avail_h - (rows - 1) * GAP) / rows - chrome;
        let by_height = (f64::from(slot) * ASPECT).floor() as i32 + 2 * TILE_PADDING;
        let tile = by_width.min(by_height).min(MAX_TILE);
        if tile < MIN_TILE {
            continue;
        }
        let (_, _, content) = size(columns, tile);
        let score = (tile, -(rows * columns - count), -(content.w - content.h).abs());
        if best.map_or(true, |(best, ..)| score > best) {
            best = Some((score, columns, tile));
        }
    }
    let (columns, tile) = match best {
        Some((_, columns, tile)) => (columns, tile),
        None => (((avail_w + GAP) / (MIN_TILE + GAP)).clamp(1, most), MIN_TILE),
    };
    let (rows, slot, content) = size(columns, tile);
    Metrics {
        columns,
        rows,
        tile: (tile, chrome + slot).into(),
        slot,
        content,
        viewport: content.h.min(avail_h),
    }
}

/// Where an arrow key (`dx`, `dy`: one step) takes the selection from tile `selected` of `count`
/// in rows of `columns`: left and right walk the tiles in reading order, up and down keep the
/// column (the last tile of a short last row when there is none under it); all wrap around.
pub fn arrow(selected: usize, count: usize, columns: usize, dx: i32, dy: i32) -> usize {
    if count == 0 {
        return 0;
    }
    let columns = columns.clamp(1, count);
    if dx != 0 {
        return (selected + count).wrapping_add_signed(dx as isize) % count;
    }
    let rows = count.div_ceil(columns);
    let (row, column) = (selected / columns, selected % columns);
    let row = (row + rows).wrapping_add_signed(dy as isize) % rows;
    (row * columns + column).min(count - 1)
}

/// The window switcher (see the module documentation).
pub struct Switcher {
    spec: Spec,
    entries: Vec<Entry>,
    selected: usize,
    /// It is drawn: the delay is over, or there was none.
    visible: bool,
    /// When it is drawn.
    reveal_at: Duration,
    /// It appeared since the manager last asked what to draw again.
    appeared: bool,
    /// How many tiles a row had when last laid out, for the arrows.
    columns: Cell<usize>,
    thumbs: ThumbSet,
}

impl Switcher {
    /// A switcher of `entries` (not empty) with tile `selected` selected.
    pub fn new(spec: Spec, entries: Vec<Entry>, selected: usize) -> Switcher {
        let columns = (entries.len() as f64).sqrt().ceil() as usize;
        Switcher {
            selected: selected.min(entries.len().saturating_sub(1)),
            entries,
            spec,
            visible: false,
            reveal_at: Duration::ZERO,
            appeared: false,
            columns: Cell::new(columns.max(1)),
            thumbs: ThumbSet::with_fps(FPS),
        }
    }

    /// Whether the card is drawn.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// The offered windows, in order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The selected window.
    pub fn selected(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    /// Moves the selection one tile on, or back, wrapping around.
    pub fn step(&mut self, backward: bool) -> bool {
        let to = arrow(
            self.selected,
            self.entries.len(),
            self.entries.len(),
            if backward { -1 } else { 1 },
            0,
        );
        std::mem::replace(&mut self.selected, to) != to
    }

    /// The selected window, as the answer that confirms it.
    fn confirm(&self) -> Reaction {
        match self.selected() {
            Some(entry) => Reaction::Answer(Outcome::Switcher(SwitcherOutcome::Activate(entry.identifier.clone()))),
            None => Reaction::Answer(Outcome::Switcher(SwitcherOutcome::Cancel(Cancel::Dismissed))),
        }
    }

    /// Brings the windows up to date with `fresh`, the windows now on offer: those that are not
    /// any more leave, the others take the titles they have now. The selection stays on its
    /// window, or on the one that took its place. Returns whether anything changed.
    pub fn update(&mut self, fresh: &[Entry]) -> bool {
        let selected = self.selected().map(|entry| entry.identifier.clone());
        let entries: Vec<Entry> = self
            .entries
            .iter()
            .filter_map(|entry| fresh.iter().find(|new| new.identifier == entry.identifier).cloned())
            .collect();
        let at = selected
            .and_then(|selected| entries.iter().position(|entry| entry.identifier == selected))
            .unwrap_or_else(|| self.selected.min(entries.len().saturating_sub(1)));
        let changed = entries != self.entries || at != self.selected;
        self.entries = entries;
        self.selected = at;
        changed
    }

    /// The tile `id` names.
    fn index_of(&self, id: WidgetId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id() == id)
    }
}

impl Dialog for Switcher {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        if !self.visible || self.entries.is_empty() {
            return Frame::new(Size::default());
        }
        let ctx = Ctx { theme, state };
        let chrome = switch_tile_height(theme, 0, self.spec.show_titles);
        let grid_size = fit(self.entries.len(), host, self.spec.columns_max, chrome);
        self.columns.set(grid_size.columns as usize);
        let mut frame = Frame::new((grid_size.content.w + 2 * PAD, grid_size.viewport + 2 * PAD).into());
        let bounds = frame.bounds();
        card(&mut frame, &ctx, bounds);
        let viewport = rect(
            PAD - MARGIN,
            PAD - MARGIN,
            grid_size.content.w + 2 * MARGIN,
            grid_size.viewport + 2 * MARGIN,
        );
        let content = MARGIN + grid_size.content.h + MARGIN;
        scroll_view(&mut frame, &ctx, LIST, viewport, content, |frame, top| {
            let cells = grid(
                (PAD, top + MARGIN).into(),
                grid_size.tile,
                GAP,
                grid_size.columns,
                self.entries.len(),
            );
            for (index, (entry, cell)) in self.entries.iter().zip(cells).enumerate() {
                let content = TileContent {
                    thumb: ThumbKey(entry.id()),
                    thumb_height: grid_size.slot,
                    placeholder: Glyph::Window,
                    title: entry.name(),
                    subtitle: "",
                    icon: has_icon(&entry.icon).then_some(&entry.icon),
                };
                let selected = index == self.selected;
                switch_tile(frame, &ctx, entry.id(), cell, &content, selected, self.spec.show_titles);
            }
        });
        frame
    }

    /// Starts the delay; with none to wait for, the card is there at once.
    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.reveal_at = now + self.spec.delay;
        self.visible = self.spec.delay.is_zero() || self.spec.hold.is_empty();
        self.appeared = false;
        state.focused = self.selected().map(Entry::id);
    }

    fn key(&mut self, key: &UiKey, _state: &mut WidgetState, _now: Duration) -> Reaction {
        let columns = self.columns.get();
        let to = match key.modified {
            Keysym::Return | Keysym::KP_Enter => return self.confirm(),
            Keysym::Tab if !key.mods.shift => arrow(self.selected, self.entries.len(), columns, 1, 0),
            Keysym::Tab | Keysym::ISO_Left_Tab => arrow(self.selected, self.entries.len(), columns, -1, 0),
            Keysym::Right | Keysym::KP_Right => arrow(self.selected, self.entries.len(), columns, 1, 0),
            Keysym::Left | Keysym::KP_Left => arrow(self.selected, self.entries.len(), columns, -1, 0),
            Keysym::Down | Keysym::KP_Down => arrow(self.selected, self.entries.len(), columns, 0, 1),
            Keysym::Up | Keysym::KP_Up => arrow(self.selected, self.entries.len(), columns, 0, -1),
            Keysym::Home | Keysym::KP_Home => 0,
            Keysym::End | Keysym::KP_End => self.entries.len().saturating_sub(1),
            _ => return Reaction::Ignored,
        };
        // Taken even when the selection stays: the manager's own navigation would move a focus
        // nobody sees.
        self.selected = to;
        Reaction::Changed
    }

    fn repeats(&self, key: &UiKey) -> bool {
        !matches!(
            key.modified,
            Keysym::Return | Keysym::KP_Enter | Keysym::Home | Keysym::KP_Home | Keysym::End | Keysym::KP_End
        )
    }

    fn cycle(&mut self, backward: bool) -> Option<Reaction> {
        Some(match self.step(backward) {
            true => Reaction::Changed,
            false => Reaction::Ignored,
        })
    }

    fn modifiers_released(&mut self, mods: &ModifiersState, _now: Duration) -> Reaction {
        match self.spec.hold.released(mods) {
            true => self.confirm(),
            false => Reaction::Ignored,
        }
    }

    fn hover_changed(&mut self, hover: Option<WidgetId>) -> bool {
        match hover.and_then(|id| self.index_of(id)) {
            Some(index) => std::mem::replace(&mut self.selected, index) != index,
            None => false,
        }
    }

    fn selection(&self) -> Option<WidgetId> {
        self.selected().map(Entry::id)
    }

    fn activate(&mut self, id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
        match self.index_of(id) {
            Some(index) => {
                self.selected = index;
                self.confirm()
            }
            None => Reaction::Ignored,
        }
    }

    fn refresh(&mut self, skarn: &mut Skarn) -> bool {
        let fresh = skarn.switcher_entries();
        self.update(&fresh)
    }

    /// Ends the delay.
    fn tick(&mut self, now: Duration) -> bool {
        if self.visible || now + SLACK < self.reveal_at {
            return false;
        }
        self.visible = true;
        self.appeared = true;
        true
    }

    /// The card and the scrim come up: every output is drawn again.
    fn take_damage(&mut self) -> DamagedOutputs {
        match std::mem::take(&mut self.appeared) {
            true => DamagedOutputs::All,
            false => DamagedOutputs::None,
        }
    }

    /// Nothing is left to switch to: it ends as cancelled.
    fn done(&mut self) -> Option<Outcome> {
        self.entries
            .is_empty()
            .then_some(Outcome::Switcher(SwitcherOutcome::Cancel(Cancel::Dismissed)))
    }

    /// No scrim while it pends: nothing of it is drawn.
    fn scrim(&self) -> bool {
        self.visible
    }

    fn preferred_host(&self) -> Option<String> {
        self.spec.host.clone()
    }

    fn thumbnail<'a>(&'a self, key: ThumbKey, capture: Option<&'a CaptureState>) -> Option<ThumbImage<'a>> {
        self.thumbs.picture(key, capture?)
    }

    /// Gives the tiles nearest the selection their live pictures ([`MAX_THUMBS`] at most).
    fn update_thumbnails(&mut self, skarn: &mut Skarn, frame: &Frame, scale: f64, now: Duration) {
        if !self.visible {
            return;
        }
        let sources: Vec<(ThumbKey, CaptureSource)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let toplevel = skarn.capture.toplevel(&entry.identifier)?;
                Some((
                    ThumbKey(entry.id()),
                    CaptureSource::Toplevel(toplevel.identifier.clone()),
                ))
            })
            .collect();
        let mut slots = thumbs::in_view(frame, scale);
        let distance = |key: ThumbKey| {
            let index = self.entries.iter().position(|entry| entry.id() == key.0).unwrap_or(0);
            index.abs_diff(self.selected)
        };
        slots.sort_by_key(|slot| distance(slot.key));
        slots.truncate(MAX_THUMBS);
        self.thumbs.update(&mut skarn.capture, &slots, &sources, now);
    }

    /// Gives the pictures back.
    fn closed(&mut self, skarn: &mut Skarn) {
        self.thumbs.clear(&mut skarn.capture);
    }
}
