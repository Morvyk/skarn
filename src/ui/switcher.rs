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
//! * The tile under the pointer shows a close button in the corner of its picture
//!   ([`close_id`]). A click on it asks that window to close ([`Request::CloseWindow`]) and the
//!   switcher stays: the tile goes when the window has. It is the pointer's alone, no key
//!   reaches it.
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
        widgets::{card, scroll_view, switch_tile, switch_tile_height, tile_close, Ctx, TileContent, TILE_PADDING},
        Frame, Theme, ThumbKey, WidgetId, WidgetState,
    },
    picker::has_icon,
    strings,
    thumbs::{self, ThumbSet},
    Activation, Cancel, DamagedOutputs, Dialog, Outcome, Reaction, Request, SwitcherOutcome, UiKey,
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

    /// The id of its tile's close button.
    fn close(&self) -> WidgetId {
        close_id(&self.identifier)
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

/// The id of the close button on the tile of the window `identifier`.
pub fn close_id(identifier: &str) -> WidgetId {
    widget_id(&format!("switcher/close/{identifier}"))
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
/// then the one whose shape is nearest the output's. When not even [`MIN_TILE`]-wide tiles fit,
/// the tiles are that wide and the grid scrolls.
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
    // How far a grid's shape is from the output's, in thousandths of a doubling.
    let wanted = f64::from(host.w) / f64::from(host.h.max(1));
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
        let shape = f64::from(content.w) / f64::from(content.h.max(1));
        let off = ((shape / wanted).ln().abs() * 1000.0).round() as i32;
        let score = (tile, -(rows * columns - count), -off);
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
    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// The offered windows, in order.
    #[cfg(test)]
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

    /// The tile whose close button `id` names.
    fn close_of(&self, id: WidgetId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.close() == id)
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
                // After the tile, so that it is in front of it for the pointer.
                let pointed = state.hover == Some(entry.id());
                tile_close(frame, &ctx, entry.close(), cell, grid_size.slot, pointed);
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

    /// The pointer on a tile selects it, and so does the pointer on its close button: the
    /// button is a part of the tile.
    fn hover_changed(&mut self, hover: Option<WidgetId>) -> bool {
        match hover.and_then(|id| self.index_of(id).or_else(|| self.close_of(id))) {
            Some(index) => std::mem::replace(&mut self.selected, index) != index,
            None => false,
        }
    }

    fn selection(&self) -> Option<WidgetId> {
        self.selected().map(Entry::id)
    }

    fn activate(&mut self, id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
        if let Some(entry) = self.close_of(id).and_then(|index| self.entries.get(index)) {
            // The window is asked, and the switcher waits for what it does: its tile goes when
            // the window has ([`Switcher::update`]).
            return Reaction::Request(Request::CloseWindow(entry.identifier.clone()));
        }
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

#[cfg(test)]
mod tests {
    use smithay::input::keyboard::Keycode;

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{Prim, Rect},
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    fn entry(n: usize) -> Entry {
        Entry {
            identifier: format!("w{n}"),
            title: format!("Window {n}"),
            icon: IconSource::default(),
            minimized: false,
        }
    }

    fn entries(count: usize) -> Vec<Entry> {
        (0..count).map(entry).collect()
    }

    fn alt() -> ModifiersState {
        ModifiersState {
            alt: true,
            ..ModifiersState::default()
        }
    }

    fn spec(delay: u64, hold: Hold) -> Spec {
        Spec {
            delay: ms(delay),
            hold,
            columns_max: None,
            show_titles: true,
            host: None,
        }
    }

    /// A switcher of `count` windows opened with Alt held, shown at `now`.
    fn opened(count: usize, delay: u64, now: Duration) -> (Switcher, WidgetState) {
        let mut switcher = Switcher::new(spec(delay, Hold::of(&alt())), entries(count), 1);
        let mut state = WidgetState::default();
        switcher.shown(&mut state, now);
        (switcher, state)
    }

    fn key(modified: Keysym, mods: ModifiersState) -> UiKey {
        UiKey {
            keycode: Keycode::new(23),
            modified,
            raw_latin: Some(modified),
            mods,
            text: None,
        }
    }

    fn selected(switcher: &Switcher) -> &str {
        &switcher.selected().expect("a selection").identifier
    }

    fn activated(reaction: Reaction) -> Option<String> {
        match reaction {
            Reaction::Answer(Outcome::Switcher(SwitcherOutcome::Activate(identifier))) => Some(identifier),
            _ => None,
        }
    }

    /// The hosts (logical size) of the outputs the grid is tried on, with their scales: 1080p, a
    /// 1440p output at 1.5, a 4K one at 2, a 4K one at 1.5, a small laptop panel.
    const HOSTS: [((i32, i32), f64); 5] = [
        ((1920, 1080), 1.0),
        ((1707, 960), 1.5),
        ((1920, 1080), 2.0),
        ((2560, 1440), 1.5),
        ((1366, 768), 1.0),
    ];

    #[test]
    fn the_selection_starts_one_on_going_forward_and_at_the_end_going_back() {
        // The window that has the focus leads: a tap goes to the one used before.
        assert_eq!(first_selection(3, true, false), 1);
        assert_eq!(first_selection(3, true, true), 2);
        assert_eq!(first_selection(2, true, false), 1);
        // Nothing of the list has the focus: the first window is the next one.
        assert_eq!(first_selection(3, false, false), 0);
        assert_eq!(first_selection(3, false, true), 2);
        assert_eq!(first_selection(1, true, false), 0);
    }

    #[test]
    fn stepping_wraps_around_both_ways() {
        let (mut switcher, _) = opened(3, 0, ms(0));
        assert_eq!(selected(&switcher), "w1");
        assert!(switcher.step(false));
        assert_eq!(selected(&switcher), "w2");
        assert!(switcher.step(false));
        assert_eq!(selected(&switcher), "w0", "past the last");
        assert!(switcher.step(true));
        assert_eq!(selected(&switcher), "w2", "before the first");
        let (mut one, _) = opened(1, 0, ms(0));
        assert!(!one.step(false), "nowhere to go");
    }

    #[test]
    fn arrows_walk_the_grid_by_its_rows_and_wrap() {
        // Seven tiles in rows of three: 0 1 2 / 3 4 5 / 6.
        assert_eq!(arrow(0, 7, 3, 1, 0), 1);
        assert_eq!(arrow(2, 7, 3, 1, 0), 3, "right at the end of a row goes on to the next");
        assert_eq!(arrow(6, 7, 3, 1, 0), 0, "and wraps");
        assert_eq!(arrow(0, 7, 3, -1, 0), 6);
        assert_eq!(arrow(1, 7, 3, 0, 1), 4, "down keeps the column");
        assert_eq!(arrow(4, 7, 3, 0, 1), 6, "the last row is short: its only tile");
        assert_eq!(arrow(5, 7, 3, 0, 1), 6);
        assert_eq!(arrow(6, 7, 3, 0, 1), 0, "down from the last row wraps to the first");
        assert_eq!(arrow(1, 7, 3, 0, -1), 6, "up from the first row wraps to the last");
        assert_eq!(arrow(4, 7, 3, 0, -1), 1);
        assert_eq!(arrow(0, 1, 1, 1, 0), 0);
        assert_eq!(arrow(0, 0, 3, 1, 0), 0);
        // A row count that is wider than the list is the list.
        assert_eq!(arrow(1, 3, 9, 0, 1), 1);
    }

    #[test]
    fn the_modifiers_it_waits_for_are_those_it_was_opened_with() {
        let shift_alt = ModifiersState { shift: true, ..alt() };
        assert_eq!(
            Hold::of(&alt()),
            Hold {
                alt: true,
                ..Hold::default()
            }
        );
        assert_eq!(Hold::of(&shift_alt), Hold::of(&alt()), "Alt+Shift+Tab waits for Alt");
        let shift = ModifiersState {
            shift: true,
            ..ModifiersState::default()
        };
        assert_eq!(
            Hold::of(&shift),
            Hold {
                shift: true,
                ..Hold::default()
            }
        );
        let logo = ModifiersState {
            logo: true,
            ..ModifiersState::default()
        };
        assert!(Hold::of(&ModifiersState::default()).is_empty());

        assert!(!Hold::of(&alt()).released(&alt()));
        assert!(!Hold::of(&alt()).released(&shift_alt));
        assert!(Hold::of(&alt()).released(&shift), "Shift is not what it waits for");
        assert!(Hold::of(&alt()).released(&ModifiersState::default()));
        assert!(Hold::of(&logo).released(&ModifiersState::default()));
        let both = ModifiersState {
            ctrl: true,
            alt: true,
            ..ModifiersState::default()
        };
        assert!(!Hold::of(&both).released(&alt()), "Ctrl has gone, Alt has not");
        assert!(!Hold::of(&ModifiersState::default()).released(&ModifiersState::default()));
    }

    #[test]
    fn it_pends_for_the_delay_then_appears_once() {
        let (mut switcher, _) = opened(3, 150, ms(1000));
        assert!(
            !switcher.is_visible() && !switcher.scrim(),
            "nothing is drawn while it pends"
        );
        let pending = switcher.layout(&theme(), &WidgetState::default(), (1920, 1080).into());
        assert!(pending.prims.is_empty() && pending.stops.is_empty());
        assert!(!switcher.tick(ms(1100)));
        assert!(!switcher.is_visible());
        assert_eq!(switcher.take_damage(), DamagedOutputs::None);

        assert!(switcher.tick(ms(1150)), "the model changed: the card is laid out");
        assert!(switcher.is_visible() && switcher.scrim());
        assert_eq!(
            switcher.take_damage(),
            DamagedOutputs::All,
            "every output gets the scrim"
        );
        assert_eq!(switcher.take_damage(), DamagedOutputs::None, "once");
        assert!(!switcher.tick(ms(1200)), "and it does not change again");
    }

    #[test]
    fn a_switcher_opened_without_keys_to_wait_for_or_without_delay_shows_at_once() {
        let (switcher, _) = opened(3, 0, ms(0));
        assert!(switcher.is_visible());
        let mut sticky = Switcher::new(spec(150, Hold::default()), entries(3), 1);
        sticky.shown(&mut WidgetState::default(), ms(0));
        assert!(sticky.is_visible());
        // It waits for Enter, a click or Esc: no release confirms it.
        assert!(matches!(
            sticky.modifiers_released(&ModifiersState::default(), ms(10)),
            Reaction::Ignored
        ));
    }

    #[test]
    fn letting_go_of_the_modifiers_confirms_pending_or_shown() {
        // Pending: a quick tap.
        let (mut switcher, _) = opened(3, 150, ms(0));
        assert!(matches!(switcher.modifiers_released(&alt(), ms(10)), Reaction::Ignored));
        let answer = switcher.modifiers_released(&ModifiersState::default(), ms(40));
        assert_eq!(activated(answer).as_deref(), Some("w1"));
        assert!(!switcher.is_visible(), "it was never drawn");

        // Shown, after more steps.
        let (mut switcher, _) = opened(3, 0, ms(0));
        switcher.step(false);
        let answer = switcher.modifiers_released(&ModifiersState::default(), ms(900));
        assert_eq!(activated(answer).as_deref(), Some("w2"));
    }

    #[test]
    fn keys_move_the_selection_and_enter_confirms() {
        let (mut switcher, mut state) = opened(7, 0, ms(0));
        let none = ModifiersState::default();
        // Laid out once, so that it knows how many tiles a row has.
        let frame = switcher.layout(&theme(), &state, (1920, 1080).into());
        assert_eq!(frame.stops.len(), 7);
        let columns = switcher.columns.get();
        assert!(columns >= 2, "{columns}");
        let mut press = |switcher: &mut Switcher, sym: Keysym, mods: ModifiersState| {
            let reaction = switcher.key(&key(sym, mods), &mut state, ms(0));
            assert!(!matches!(reaction, Reaction::Ignored), "{sym:?} is taken");
        };
        press(&mut switcher, Keysym::Tab, none);
        assert_eq!(selected(&switcher), "w2");
        press(
            &mut switcher,
            Keysym::ISO_Left_Tab,
            ModifiersState { shift: true, ..none },
        );
        assert_eq!(selected(&switcher), "w1");
        press(&mut switcher, Keysym::Right, none);
        press(&mut switcher, Keysym::Left, none);
        assert_eq!(selected(&switcher), "w1");
        press(&mut switcher, Keysym::Down, none);
        assert_eq!(switcher.selected, (1 + columns).min(6));
        press(&mut switcher, Keysym::Up, none);
        assert_eq!(selected(&switcher), "w1");
        press(&mut switcher, Keysym::End, none);
        assert_eq!(selected(&switcher), "w6");
        press(&mut switcher, Keysym::Home, none);
        assert_eq!(selected(&switcher), "w0");
        press(&mut switcher, Keysym::KP_Right, none);
        assert_eq!(selected(&switcher), "w1");
        assert!(matches!(
            switcher.key(&key(Keysym::a, none), &mut state, ms(0)),
            Reaction::Ignored
        ));
        let answer = switcher.key(&key(Keysym::Return, none), &mut state, ms(0));
        assert_eq!(activated(answer).as_deref(), Some("w1"));
        // The keys the manager repeats are the ones that move.
        assert!(switcher.repeats(&key(Keysym::Tab, none)));
        assert!(switcher.repeats(&key(Keysym::Left, none)));
        assert!(!switcher.repeats(&key(Keysym::Return, none)));
        assert!(!switcher.repeats(&key(Keysym::Home, none)));
    }

    #[test]
    fn a_pointer_that_moves_onto_a_tile_selects_it_and_a_click_confirms_it() {
        let (mut switcher, _) = opened(4, 0, ms(0));
        let third = tile_id("w3");
        assert!(switcher.hover_changed(Some(third)));
        assert_eq!(selected(&switcher), "w3");
        assert_eq!(switcher.selection(), Some(third));
        assert!(!switcher.hover_changed(Some(third)), "no change");
        assert!(!switcher.hover_changed(None), "leaving a tile keeps the selection");
        assert!(!switcher.hover_changed(Some(widget_id("elsewhere"))));
        assert_eq!(selected(&switcher), "w3");
        let click = switcher.activate(tile_id("w0"), Activation::Click { double: false }, ms(5));
        assert_eq!(activated(click).as_deref(), Some("w0"));
        assert!(matches!(
            switcher.activate(widget_id("elsewhere"), Activation::Enter, ms(5)),
            Reaction::Ignored
        ));
    }

    /// The tile under the pointer has a close button in the corner of its picture, in front of
    /// the tile for the pointer; a click on it asks for that window to be closed, and the
    /// switcher stays as it is until the window has gone.
    #[test]
    fn the_tile_under_the_pointer_has_a_close_button_that_keeps_the_switcher() {
        use crate::ui::kit::widgets::tile_close_rect;

        let (mut switcher, _) = opened(4, 0, ms(0));
        let host: Size<i32, Logical> = (1920, 1080).into();
        // What shows of a button: its parts are always in the frame, transparent until it shows.
        let drawn = |frame: &Frame, id: WidgetId| {
            frame
                .prims
                .iter()
                .filter(|prim| match prim {
                    Prim::Fill { key, color, .. } | Prim::Glyph { key, color, .. } => key.0 == id && color.a > 0,
                    _ => false,
                })
                .count()
        };
        let parts = |frame: &Frame, id: WidgetId| frame.prims.iter().filter(|prim| prim.key().0 == id).count();
        let close = close_id("w2");
        assert_ne!(close, tile_id("w2"));

        // Nothing points at a tile: no button is drawn, and the corner is the button's all the
        // same, so that the pointer coming there finds it.
        let idle = switcher.layout(&theme(), &WidgetState::default(), host);
        assert!((0..4).all(|n| drawn(&idle, close_id(&format!("w{n}"))) == 0));
        let tile = idle.stop_of(tile_id("w2")).expect("the tile").rect;
        let chrome = switch_tile_height(&theme(), 0, true);
        let at = tile_close_rect(tile, tile.size.h - chrome);
        let centre = (f64::from(at.loc.x + at.size.w / 2), f64::from(at.loc.y + at.size.h / 2));
        assert_eq!(idle.hit_at(centre.into()).map(|hit| hit.id), Some(close));
        let inside = (f64::from(tile.loc.x + tile.size.w / 2), f64::from(tile.loc.y + tile.size.h / 2));
        assert_eq!(idle.hit_at(inside.into()).map(|hit| hit.id), Some(tile_id("w2")));
        assert!(idle.stop_of(close).is_none(), "no key reaches it");

        // The pointer on the tile: its button is drawn, and no other's.
        let on_tile = WidgetState {
            hover: Some(tile_id("w2")),
            ..WidgetState::default()
        };
        let pointed = switcher.layout(&theme(), &on_tile, host);
        assert_eq!(drawn(&pointed, close), 2, "its disc and its cross");
        assert!([0, 1, 3].into_iter().all(|n| drawn(&pointed, close_id(&format!("w{n}"))) == 0));
        // Showing it adds no part and takes none away: nothing else is drawn again for it.
        assert_eq!(parts(&pointed, close), parts(&idle, close));
        assert_eq!(pointed.prims.len(), idle.prims.len());
        // On the button itself: still drawn, in the danger colour, and the tile is selected.
        let on_button = WidgetState {
            hover: Some(close),
            ..WidgetState::default()
        };
        let hot = switcher.layout(&theme(), &on_button, host);
        let fill = |frame: &Frame| {
            frame.prims.iter().find_map(|prim| match prim {
                Prim::Fill { key, color, .. } if key.0 == close => Some(*color),
                _ => None,
            })
        };
        assert_eq!(fill(&hot), Some(theme().danger));
        assert_eq!(fill(&pointed), Some(theme().card.with_alpha(255)));
        assert_eq!(hot.prims.len(), idle.prims.len());
        assert!(switcher.hover_changed(Some(close)));
        assert_eq!(selected(&switcher), "w2");

        // A click: the window is to be closed, nothing is confirmed and nothing has gone yet.
        let click = switcher.activate(close, Activation::Click { double: false }, ms(5));
        assert!(matches!(click, Reaction::Request(Request::CloseWindow(ref identifier)) if identifier == "w2"));
        assert_eq!(switcher.entries().len(), 4);
        assert!(switcher.done().is_none());
        // The window went: its tile and its button with it.
        let fresh: Vec<Entry> = entries(4).into_iter().filter(|entry| entry.identifier != "w2").collect();
        assert!(switcher.update(&fresh));
        assert!(matches!(
            switcher.activate(close, Activation::Click { double: false }, ms(6)),
            Reaction::Ignored
        ));
        assert_eq!(selected(&switcher), "w3", "the tile that took its place");
    }

    #[test]
    fn windows_that_go_leave_the_grid_and_the_selection_moves_on() {
        let (mut switcher, _) = opened(5, 0, ms(0));
        assert_eq!(selected(&switcher), "w1");
        // The selected window closed: the tile that took its place.
        let fresh: Vec<Entry> = entries(5)
            .into_iter()
            .filter(|entry| entry.identifier != "w1")
            .collect();
        assert!(switcher.update(&fresh));
        assert_eq!(selected(&switcher), "w2");
        // One before it closed: the selection stays on its window.
        let fresh: Vec<Entry> = fresh.into_iter().filter(|entry| entry.identifier != "w0").collect();
        assert!(switcher.update(&fresh));
        assert_eq!(selected(&switcher), "w2");
        assert_eq!(switcher.entries().len(), 3);
        // The last, selected, one closed: the one before.
        switcher.step(false);
        switcher.step(false);
        assert_eq!(selected(&switcher), "w4");
        let fresh: Vec<Entry> = fresh.into_iter().filter(|entry| entry.identifier != "w4").collect();
        assert!(switcher.update(&fresh));
        assert_eq!(selected(&switcher), "w3");
        // Windows that opened meanwhile are not added; titles are brought up to date.
        let mut news = fresh.clone();
        news.push(entry(9));
        news[0].title = "Renamed".into();
        assert!(switcher.update(&news));
        assert_eq!(switcher.entries().len(), 2);
        assert_eq!(switcher.entries()[0].title, "Renamed");
        assert!(!switcher.update(&news), "nothing more to change");
        // Nothing is left: it ends.
        assert_eq!(switcher.done(), None);
        assert!(switcher.update(&[]));
        assert_eq!(
            switcher.done(),
            Some(Outcome::Switcher(SwitcherOutcome::Cancel(Cancel::Dismissed)))
        );
    }

    #[test]
    fn the_grid_fits_every_window_on_every_output_or_scrolls_at_the_smallest_tiles() {
        let chrome = switch_tile_height(&theme(), 0, true);
        for ((w, h), scale) in HOSTS {
            let host: Size<i32, Logical> = (w, h).into();
            let mut widest = i32::MAX;
            for count in 1..=60usize {
                let m = fit(count, host, None, chrome);
                let what = format!("{count} windows on {w}x{h} at {scale}: {m:?}");
                // Shape: every window has a cell and no row is empty.
                assert!(m.columns * m.rows >= count as i32, "{what}");
                assert!(m.columns * (m.rows - 1) < count as i32, "{what}");
                // Tiles: bounded, in the shape of a window, whose caption fits.
                assert!((MIN_TILE..=MAX_TILE).contains(&m.tile.w), "{what}");
                assert_eq!(m.tile.h, chrome + m.slot, "{what}");
                let shape = f64::from(m.tile.w - 2 * TILE_PADDING) / f64::from(m.slot);
                assert!((shape - ASPECT).abs() < 0.03, "{shape}: {what}");
                // The card keeps off the edges of its output.
                let (card_w, card_h) = (m.content.w + 2 * PAD, m.viewport + 2 * PAD);
                assert!(card_w <= w - 2 * SCREEN_MARGIN || m.columns == 1, "{what}");
                assert!(card_h <= h - 2 * SCREEN_MARGIN || m.tile.w == MIN_TILE, "{what}");
                // It scrolls only when the smallest tiles do not fit.
                if m.viewport < m.content.h {
                    assert_eq!(m.tile.w, MIN_TILE, "{what}");
                }
                // More windows never make bigger tiles.
                assert!(m.tile.w <= widest, "{what}");
                widest = m.tile.w;
                // The pictures' pixel sizes are whole at every scale.
                let slot: Size<i32, Logical> = (m.tile.w - 2 * TILE_PADDING, m.slot).into();
                let pixels = slot.to_f64().to_physical(scale).to_i32_round::<i32>();
                assert!(pixels.w > 0 && pixels.h > 0, "{what}");
            }
        }
    }

    #[test]
    fn a_few_windows_get_big_tiles_in_a_grid_like_the_output_and_many_get_small_ones() {
        let chrome = switch_tile_height(&theme(), 0, true);
        let host: Size<i32, Logical> = (1920, 1080).into();
        let one = fit(1, host, None, chrome);
        assert_eq!((one.columns, one.rows, one.tile.w), (1, 1, MAX_TILE));
        let two = fit(2, host, None, chrome);
        assert_eq!((two.columns, two.rows, two.tile.w), (2, 1, MAX_TILE), "side by side");
        let four = fit(4, host, None, chrome);
        assert_eq!((four.columns, four.rows), (2, 2));
        let nine = fit(9, host, None, chrome);
        assert_eq!((nine.columns, nine.rows), (3, 3));
        let thirty = fit(30, host, None, chrome);
        assert!(
            thirty.tile.w < MAX_TILE && thirty.viewport == thirty.content.h,
            "{thirty:?}"
        );
        let sixty = fit(60, host, None, chrome);
        assert!(sixty.tile.w < thirty.tile.w || sixty.tile.w == MIN_TILE, "{sixty:?}");
        // So many on a small panel that the grid scrolls, at the smallest tiles.
        let crowded = fit(60, (1024, 600).into(), None, chrome);
        assert_eq!(crowded.tile.w, MIN_TILE);
        assert!(crowded.viewport < crowded.content.h, "{crowded:?}");
        // `columns_max` caps a row.
        let capped = fit(8, host, Some(3), chrome);
        assert!(capped.columns <= 3 && capped.columns * capped.rows >= 8, "{capped:?}");
        let single = fit(5, host, Some(1), chrome);
        assert_eq!((single.columns, single.rows), (1, 5));
        // Without titles a tile is shorter, so more fit.
        let bare = switch_tile_height(&theme(), 0, false);
        assert!(bare < chrome);
        assert!(fit(40, host, None, bare).tile.w >= fit(40, host, None, chrome).tile.w);
    }

    /// The tiles of a laid-out card: their focus stops' rectangles.
    fn tiles(frame: &Frame) -> Vec<Rect> {
        frame.stops.iter().map(|stop| stop.rect).collect()
    }

    #[test]
    fn the_card_holds_every_tile_without_overlap_and_the_selected_one_has_a_ring() {
        for count in [2, 3, 7, 30, 60] {
            let host: Size<i32, Logical> = (1920, 1080).into();
            let (switcher, state) = opened(count, 0, ms(0));
            let frame = switcher.layout(&theme(), &state, host);
            let what = format!("{count} windows");
            assert_eq!(frame.stops.len(), count, "{what}");
            assert!(frame.size.w <= host.w && frame.size.h <= host.h, "{what}");
            let tiles = tiles(&frame);
            for (i, tile) in tiles.iter().enumerate() {
                assert!(frame.bounds().contains_rect(*tile), "{what}: {tile:?}");
                for other in &tiles[i + 1..] {
                    assert!(!tile.overlaps(*other), "{what}: {tile:?} {other:?}");
                }
            }
            // One selection ring is lit, on the selected tile.
            let lit: Vec<WidgetId> = frame
                .prims
                .iter()
                .filter_map(|prim| match prim {
                    Prim::Fill { key, color, .. } if key.1 == 1 && color.a > 0 && key.0 != widget_id("card") => {
                        Some(key.0)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(lit, [tile_id("w1")], "{what}");
            // A title and a picture slot each.
            let titles = frame
                .prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Text { .. }))
                .count();
            let pictures = frame
                .prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Thumb { .. }))
                .count();
            assert_eq!((titles, pictures), (count, count), "{what}");
        }
    }

    #[test]
    fn titles_can_be_left_out() {
        let mut bare = spec(0, Hold::of(&alt()));
        bare.show_titles = false;
        let mut switcher = Switcher::new(bare, entries(4), 1);
        let mut state = WidgetState::default();
        switcher.shown(&mut state, ms(0));
        let frame = switcher.layout(&theme(), &state, (1920, 1080).into());
        assert!(!frame
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Text { .. } | Prim::Icon { .. })));
        assert_eq!(frame.stops.len(), 4);
    }

    #[test]
    fn a_tile_without_a_title_is_named_untitled() {
        let mut nameless = entry(0);
        nameless.title = "  ".into();
        assert_eq!(nameless.name(), strings::UNTITLED);
        assert_eq!(entry(1).name(), "Window 1");
    }

    #[test]
    fn a_grid_that_scrolls_keeps_the_selected_tile_in_view_and_gives_pictures_to_a_few() {
        let host: Size<i32, Logical> = (1024, 600).into();
        let (mut switcher, mut state) = opened(60, 0, ms(0));
        let frame = switcher.layout(&theme(), &state, host);
        assert_eq!(frame.scrolls.len(), 1);
        assert!(frame.scrolls[0].max_offset() > 0);
        // Selected from the end: the manager scrolls it into view.
        switcher.selected = 59;
        let id = switcher.selection().unwrap();
        let frame = switcher.layout(&theme(), &state, host);
        assert!(crate::ui::kit::nav::scroll_into_view(&frame, &mut state, id));
        let frame = switcher.layout(&theme(), &state, host);
        let stop = frame.stop_of(id).unwrap().rect;
        let viewport = frame.scrolls[0].viewport;
        assert!(stop.overlaps(viewport), "{stop:?} {viewport:?}");
        assert!(stop.loc.y + stop.size.h <= viewport.loc.y + viewport.size.h);
        // Pictures: the slots in view and a row around them, not every window's.
        let slots = thumbs::in_view(&frame, 1.5);
        assert!(!slots.is_empty() && slots.len() < 60, "{}", slots.len());
        for slot in &slots {
            assert!(slot.size.w > 0 && slot.size.h > 0);
        }
    }

    #[test]
    fn pictures_are_made_at_the_pixel_size_of_their_slot_at_every_scale() {
        // The host a scale gives: a 3840x2160 output at 2 is 1920x1080 logical pixels.
        for (host, scale) in [((1920, 1080), 1.0), ((2560, 1440), 1.5), ((1920, 1080), 2.0)] {
            let (switcher, state) = opened(6, 0, ms(0));
            let frame = switcher.layout(&theme(), &state, host.into());
            let slots = thumbs::in_view(&frame, scale);
            assert_eq!(slots.len(), 6, "every picture of a grid that fits has a slot");
            let first = frame.prims.iter().find_map(|prim| match prim {
                Prim::Thumb { rect, .. } => Some(*rect),
                _ => None,
            });
            let rect = first.unwrap();
            let expected = rect.size.to_f64().to_physical(scale).to_i32_round::<i32>();
            assert_eq!(slots[0].size, expected, "at {scale}");
            assert!(slots.iter().all(|slot| slot.size == expected), "one size for all");
        }
    }

    #[test]
    fn it_goes_on_the_output_asked_for() {
        let mut asked = spec(0, Hold::default());
        asked.host = Some("DP-2".into());
        let switcher = Switcher::new(asked, entries(2), 0);
        assert_eq!(switcher.preferred_host().as_deref(), Some("DP-2"));
        assert_eq!(opened(2, 0, ms(0)).0.preferred_host(), None);
    }
}
