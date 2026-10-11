//! The screencast picker: what the user shares when an application asks the portal to share
//! the screen (`skarn_screencast_picker_v1`).
//!
//! The same picker chooses what a screenshot shows, when the portal asks for one through
//! `skarn_screenshot_manager_v1` ([`PickerPurpose::Screenshot`]): its heading reads "Take a
//! screenshot" and its confirm button "Take Screenshot", one source is chosen, and there is no
//! "Remember" switch. Everything else is as described below.
//!
//! # What it offers
//!
//! The portal says what may be shared ([`PickerSpec`]): monitors, "All monitors" (all
//! outputs: every output as laid out) and windows, one source or several. The picker shows a
//! tile for each. The monitors come left to right as they are laid out, each named as its EDID
//! names it (the monitor name, else the vendor and product code) with its connector, mode and
//! scale under the name. "All monitors" follows them, only with two outputs or more. The
//! windows are those the toplevel list shows, which are the windows that can be captured,
//! minus the portal's own dialogs (the file chooser); the topmost comes first, each with its
//! title, the name of its application and its icon.
//!
//! The tick keeps the tiles in step with the compositor ([`Dialog::refresh`]): a monitor plugged
//! in or out, a window opened, closed or retitled shows within a tick, and a source that went
//! away leaves the selection.
//!
//! # Choosing
//!
//! With a single selection a click or Space selects a tile, and Enter or a double click
//! selects it and shares at once. With several, clicks, Space and Enter toggle tiles; "All
//! monitors" and the single monitors exclude each other (selecting one kind drops the other),
//! while windows go with either. The answer lists the sources in the order they were selected.
//!
//! Share works once something is selected, and never in the first half second after the
//! picker appeared ([`GUARD`]): a click or a key meant for the window underneath, landing on a
//! picker that appeared in its way, must not share the screen. A picker that came up while the
//! session was on another virtual terminal, or that moved to another output, waits as long
//! again from when the user can see it. Ctrl+Enter shares from anywhere; Esc and Cancel
//! cancel. An application has one picker up or waiting at a time: another one it asks for
//! meanwhile is answered `unavailable`.
//!
//! "Show cursor" starts on unless the application asked for the cursor to be hidden. A
//! "Remember" switch appears only when the application asked to keep the choice, in the state
//! the portal asks for (on, unless the portal was built otherwise).
//!
//! What the portal preselects (a remembered choice that could only partly be restored) is
//! selected when the picker opens, as far as it is offered; a single selection takes the first
//! of it. The first selected tile, else the first tile, has the keyboard focus, and the list
//! scrolls to show it. Right above Share the footer says what is selected, by the names of the
//! tiles, so that a selected tile out of view is never shared unseen.
//!
//! # Pictures
//!
//! Every tile has a picture slot keyed by [`thumb_key`] of its source, the id of the tile, which
//! shows a live thumbnail of the source ([`thumbs`]): of the monitor, of every monitor as laid
//! out, of the window's client area. The tiles in view and those a row away have one, drawn at
//! the size of the slot on the picker's output; each slot shows its placeholder (a monitor, a
//! window) until its thumbnail is first drawn. The thumbnails go when the picker closes.

use std::time::Duration;

use skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::{CancelReason, PersistMode, SourceType};
use smithay::{
    desktop::Window,
    input::keyboard::Keysym,
    output::Output,
    reexports::wayland_server::{backend::ObjectId, Resource},
    utils::{Logical, Physical, Point, Size},
    wayland::seat::WaylandFocus,
};
use tracing::debug;

use super::{
    kit::{
        columns, grid, grid_height, inset,
        paint::ThumbImage,
        rect, row_end, widget_id,
        widgets::{
            button, card, label, scroll_view, section, separator, switch, switch_height, switch_width, tile,
            tile_height, ButtonKind, Ctx, TileContent, BUTTON_HEIGHT, TILE_PADDING,
        },
        Align, Column, Frame, Rect, TextStyle, Theme, ThumbKey, WidgetId, WidgetState,
    },
    strings,
    thumbs::{self, ThumbSet},
    Activation, Dialog, Modal, ModalOwner, Outcome, PickerOutcome, Reaction, SourceKey, UiKey,
};
use crate::{
    capture::{CaptureSource, CaptureState},
    client::{client_role, ClientRole},
    decor::{buttons::Glyph, with_decoration, IconSource},
    state::Skarn,
};

/// How long Share ignores the user after the picker appeared (see the module documentation).
pub const GUARD: Duration = Duration::from_millis(500);

/// The most preselects of one picker that count; later ones are ignored.
pub const MAX_PRESELECTS: usize = 16;

// ---- what the portal asks for ---------------------------------------------------------------

/// What a picker is for: which manager request created it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickerPurpose {
    /// Sharing the screen (`skarn_portal_manager_v1.create_screencast_picker`).
    #[default]
    Screencast,
    /// Taking a screenshot (`skarn_screenshot_manager_v1.create_screenshot_picker`): one source,
    /// never remembered.
    Screenshot,
}

/// What the portal asked the picker for (its `set_*` and `preselect_*` requests), with the
/// protocol's defaults for what it did not send: no application, no parent, monitors, a single
/// selection, the cursor hidden, nothing remembered, nothing preselected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerSpec {
    /// What the picker is for; a screenshot picker's requests never ask for several sources or
    /// to remember the choice.
    pub purpose: PickerPurpose,
    /// The application asking (`set_app`).
    pub app_id: String,
    /// Its name, when the portal knows it.
    pub app_name: String,
    /// The window it asks from (`set_parent_window`), as xdg-desktop-portal names windows.
    pub parent_window: String,
    /// What may be shared.
    pub types: SourceType,
    /// Whether several sources may be shared at once.
    pub multiple: bool,
    /// How "Show cursor" starts.
    pub cursor_visible: bool,
    /// Whether and for how long the application keeps the choice; with `None` there is no
    /// "Remember" switch.
    pub persist: PersistMode,
    /// How "Remember" starts.
    pub remember: bool,
    /// What to select when the picker opens, at most [`MAX_PRESELECTS`].
    pub preselect: Vec<SourceKey>,
}

impl Default for PickerSpec {
    fn default() -> Self {
        PickerSpec {
            purpose: PickerPurpose::Screencast,
            app_id: String::new(),
            app_name: String::new(),
            parent_window: String::new(),
            types: SourceType::Monitor,
            multiple: false,
            cursor_visible: false,
            persist: PersistMode::None,
            remember: false,
            preselect: Vec::new(),
        }
    }
}

/// The application asking, as the picker's heading names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppInfo {
    /// Its name; `None` when nothing tells ("An application wants …").
    pub name: Option<String>,
    /// Its icon; an empty source shows a generic picture.
    pub icon: IconSource,
}

// ---- what it offers -------------------------------------------------------------------------

/// A monitor the picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputEntry {
    /// The connector name (`DP-1`), which the answer names it by.
    pub name: String,
    /// What the user knows it as ([`monitor_label`]).
    pub label: String,
    /// Connector, mode and scale (`DP-1 · 3840×2160 · 150%`).
    pub detail: String,
    /// Its size in pixels, turned as it is shown, for the shape of its picture.
    pub size: Size<i32, Physical>,
}

impl OutputEntry {
    /// The entry of `output` as it is now.
    pub fn of(output: &Output) -> OutputEntry {
        let name = output.name();
        let properties = output.physical_properties();
        let label = monitor_label(&properties.make, &properties.model, &name);
        let (size, detail) = match output.current_mode() {
            Some(mode) => {
                let size = output.current_transform().transform_size(mode.size);
                let scale = output.current_scale().fractional_scale();
                (size, strings::output_detail(&name, size.w, size.h, scale))
            }
            None => (Size::default(), name.clone()),
        };
        OutputEntry {
            name,
            label,
            detail,
            size,
        }
    }
}

/// What a monitor is called on its tile, from what its EDID says (`make` is the vendor,
/// `model` the monitor name or else the product code as four hex digits, both "Unknown"
/// without an EDID): the monitor name; for a laptop's panel without one "Built-in display";
/// else vendor and product code; else the connector.
pub fn monitor_label(make: &str, model: &str, connector: &str) -> String {
    let (make, model) = (make.trim(), model.trim());
    let known = |s: &str| !s.is_empty() && s != "Unknown";
    let product_code = model.len() == 4 && model.bytes().all(|byte| byte.is_ascii_hexdigit());
    if known(model) && !product_code {
        return model.to_owned();
    }
    if ["eDP", "LVDS", "DSI"].iter().any(|panel| connector.starts_with(panel)) {
        return strings::BUILT_IN_DISPLAY.to_owned();
    }
    if known(make) && known(model) {
        return format!("{make} {model}");
    }
    connector.to_owned()
}

/// A window the picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowEntry {
    /// Its identifier in the toplevel list, which the answer names it by.
    pub identifier: String,
    /// Its title.
    pub title: String,
    /// Its application's name: the `.desktop` file's, else the app id.
    pub app: String,
    /// Its icon.
    pub icon: IconSource,
    /// Its client area in logical pixels, which the answer reports.
    pub size: Size<i32, Logical>,
}

/// Whether `icon` names anything to draw.
pub(super) fn has_icon(icon: &IconSource) -> bool {
    icon.name.is_some() || !icon.buffers.is_empty() || !icon.app_id.is_empty()
}

/// The id of the tile of `key`, which is also the key of its picture ([`thumb_key`]).
pub fn tile_id(key: &SourceKey) -> WidgetId {
    match key {
        SourceKey::Output(name) => widget_id(&format!("tile/output/{name}")),
        SourceKey::Toplevel(identifier) => widget_id(&format!("tile/window/{identifier}")),
        SourceKey::AllOutputs => widget_id("tile/all-outputs"),
    }
}

/// The key of the picture of `key`'s tile: whatever draws live pictures for the picker's tiles
/// draws the one of `key` under this key.
pub fn thumb_key(key: &SourceKey) -> ThumbKey {
    ThumbKey(tile_id(key))
}

/// Whether one selection cannot hold both `a` and `b`: "All monitors" and a single monitor.
fn exclusive(a: &SourceKey, b: &SourceKey) -> bool {
    matches!(
        (a, b),
        (SourceKey::AllOutputs, SourceKey::Output(_)) | (SourceKey::Output(_), SourceKey::AllOutputs)
    )
}

// ---- the picker -----------------------------------------------------------------------------

const CANCEL: WidgetId = widget_id("button/cancel");
const SHARE: WidgetId = widget_id("button/share");
const CURSOR: WidgetId = widget_id("switch/cursor");
const REMEMBER: WidgetId = widget_id("switch/remember");
const LIST: WidgetId = widget_id("list");
const TILES: WidgetId = widget_id("tiles");
const HEADER_ICON_ID: WidgetId = widget_id("header/icon");
const RULE: WidgetId = widget_id("footer/rule");

/// The screencast picker (see the module documentation).
#[derive(Debug)]
pub struct ScreencastPicker {
    spec: PickerSpec,
    app: AppInfo,
    /// Every output, left to right, whether monitors are offered or not ("All monitors" needs
    /// two).
    outputs: Vec<OutputEntry>,
    /// The windows offered, topmost first.
    windows: Vec<WindowEntry>,
    /// What is selected, in the order it was.
    selected: Vec<SourceKey>,
    cursor_visible: bool,
    remember: bool,
    /// When it appeared.
    shown_at: Option<Duration>,
    /// [`GUARD`] has passed since, as the last tick saw it.
    armed: bool,
    /// The preselects were applied, to the first model.
    preselected: bool,
    /// The live pictures of the tiles.
    thumbs: ThumbSet,
}

impl ScreencastPicker {
    /// A picker for `spec`, asked for by `app`. It offers nothing until
    /// [`ScreencastPicker::update`] (or [`Dialog::refresh`]) gives it outputs and windows. A
    /// screenshot picker chooses one source and remembers nothing, whatever `spec` says.
    pub fn new(mut spec: PickerSpec, app: AppInfo) -> ScreencastPicker {
        if spec.purpose == PickerPurpose::Screenshot {
            spec.multiple = false;
            (spec.persist, spec.remember) = (PersistMode::None, false);
        }
        ScreencastPicker {
            cursor_visible: spec.cursor_visible,
            remember: spec.remember,
            spec,
            app,
            outputs: Vec::new(),
            windows: Vec::new(),
            selected: Vec::new(),
            shown_at: None,
            armed: false,
            preselected: false,
            thumbs: ThumbSet::default(),
        }
    }

    /// Brings the outputs (left to right) and the windows (topmost first) up to date. The first
    /// time the preselects are selected; every time, what is no longer offered leaves the
    /// selection. Returns whether anything changed.
    pub fn update(&mut self, outputs: Vec<OutputEntry>, windows: Vec<WindowEntry>) -> bool {
        let windows = if self.spec.types.contains(SourceType::Window) {
            windows
        } else {
            Vec::new()
        };
        let mut changed = outputs != self.outputs || windows != self.windows;
        self.outputs = outputs;
        self.windows = windows;
        if !self.preselected {
            self.preselected = true;
            for key in self.spec.preselect.clone() {
                changed |= self.preselect(key);
            }
        }
        let offered = self.offered();
        let before = self.selected.len();
        self.selected.retain(|key| offered.contains(key));
        changed || self.selected.len() != before
    }

    /// Selects the preselected `key` if it is offered and fits the selection: a single
    /// selection keeps the first, and "All monitors" and single monitors exclude each other
    /// (the first wins). Returns whether it was selected.
    fn preselect(&mut self, key: SourceKey) -> bool {
        let fits = self.offers(&key)
            && !self.selected.contains(&key)
            && (self.spec.multiple || self.selected.is_empty())
            && !self.selected.iter().any(|selected| exclusive(selected, &key));
        if fits {
            self.selected.push(key);
        }
        fits
    }

    /// Whether monitors may be shared.
    fn monitors(&self) -> bool {
        self.spec.types.contains(SourceType::Monitor)
    }

    /// Whether "All monitors" is offered: allowed, and there are two outputs or more.
    fn offers_all_outputs(&self) -> bool {
        self.spec.types.contains(SourceType::AllOutputs) && self.outputs.len() >= 2
    }

    /// Whether `key` has a tile.
    fn offers(&self, key: &SourceKey) -> bool {
        match key {
            SourceKey::Output(name) => self.monitors() && self.outputs.iter().any(|output| output.name == *name),
            SourceKey::AllOutputs => self.offers_all_outputs(),
            SourceKey::Toplevel(identifier) => self.windows.iter().any(|window| window.identifier == *identifier),
        }
    }

    /// The tiles of the screens section: the monitors, then "All monitors".
    fn screens(&self) -> Vec<SourceKey> {
        let monitors = self.monitors().then_some(&self.outputs).into_iter().flatten();
        monitors
            .map(|output| SourceKey::Output(output.name.clone()))
            .chain(self.offers_all_outputs().then_some(SourceKey::AllOutputs))
            .collect()
    }

    /// Every tile, in order.
    fn offered(&self) -> Vec<SourceKey> {
        let windows = self
            .windows
            .iter()
            .map(|window| SourceKey::Toplevel(window.identifier.clone()));
        self.screens().into_iter().chain(windows).collect()
    }

    /// The label of the "Remember" switch; `None` when there is none.
    fn remember_label(&self) -> Option<&'static str> {
        match self.spec.persist {
            PersistMode::Transient => Some(strings::REMEMBER_WHILE_RUNNING),
            PersistMode::Persistent => Some(strings::REMEMBER),
            _ => None,
        }
    }

    /// What the tile of `key` does when activated: a click selects (or, with several sources,
    /// toggles) it.
    fn click(&mut self, key: SourceKey) {
        if !self.spec.multiple {
            self.selected = vec![key];
        } else if let Some(index) = self.selected.iter().position(|selected| *selected == key) {
            self.selected.remove(index);
        } else {
            self.selected.retain(|selected| !exclusive(selected, &key));
            self.selected.push(key);
        }
    }

    /// The name of the tile of `key`, as the tile shows it; `None` when it has none.
    fn title(&self, key: &SourceKey) -> Option<&str> {
        match key {
            SourceKey::Output(name) => self
                .outputs
                .iter()
                .find(|output| output.name == *name)
                .map(|output| output.label.as_str()),
            SourceKey::AllOutputs => Some(strings::ALL_MONITORS),
            SourceKey::Toplevel(identifier) => self
                .windows
                .iter()
                .find(|window| window.identifier == *identifier)
                .map(window_title),
        }
    }

    /// What the footer says is selected: the tiles' names, in the order they were selected.
    fn summary(&self) -> String {
        let names: Vec<&str> = self.selected.iter().filter_map(|key| self.title(key)).collect();
        strings::selection_summary(&names)
    }

    /// Whether Share works at `now`: something is selected and the picker has been up for
    /// [`GUARD`].
    fn can_share(&self, now: Duration) -> bool {
        !self.selected.is_empty() && self.shown_at.is_some_and(|shown| now >= shown + GUARD)
    }

    /// Whether Share is drawn enabled: as [`ScreencastPicker::can_share`], at the last tick.
    fn share_enabled(&self) -> bool {
        self.armed && !self.selected.is_empty()
    }

    /// The answer Share gives: the selection in order, windows with their size, and the
    /// switches.
    fn answer(&self) -> Outcome {
        let sources = self
            .selected
            .iter()
            .map(|key| {
                let size = match key {
                    SourceKey::Toplevel(identifier) => self
                        .windows
                        .iter()
                        .find(|window| window.identifier == *identifier)
                        .map(|window| window.size),
                    _ => None,
                };
                (key.clone(), size)
            })
            .collect();
        Outcome::Picker(PickerOutcome::Share {
            sources,
            cursor_visible: self.cursor_visible,
            remember: self.remember && self.remember_label().is_some(),
        })
    }

    /// Shares, if Share works at `now`.
    fn share(&self, now: Duration) -> Reaction {
        if self.can_share(now) {
            Reaction::Answer(self.answer())
        } else {
            Reaction::Ignored
        }
    }
}

impl Dialog for ScreencastPicker {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        layout(self, theme, state, host)
    }

    /// Starts the guard, and gives the first selected tile (else the first tile) the focus.
    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.shown_at = Some(now);
        self.armed = false;
        let first = self
            .selected
            .first()
            .cloned()
            .or_else(|| self.offered().into_iter().next());
        state.focused = first.as_ref().map(tile_id);
    }

    /// Starts the guard again: Share waits as long as when the picker appeared.
    fn reshown(&mut self, now: Duration) -> bool {
        self.shown_at = Some(now);
        std::mem::replace(&mut self.armed, false)
    }

    /// An application has one picker up or waiting at a time (see [`super::Ui::enqueue`]).
    fn one_per_app(&self) -> Option<&str> {
        Some(self.spec.app_id.trim()).filter(|app_id| !app_id.is_empty())
    }

    /// Ctrl+Enter shares, wherever the focus is.
    fn key(&mut self, key: &UiKey, _state: &mut WidgetState, now: Duration) -> Reaction {
        let enter = matches!(key.modified, Keysym::Return | Keysym::KP_Enter);
        if enter && key.mods.ctrl && !key.mods.alt && !key.mods.logo {
            return self.share(now);
        }
        Reaction::Ignored
    }

    fn activate(&mut self, id: WidgetId, how: Activation, now: Duration) -> Reaction {
        match id {
            CANCEL => Reaction::Answer(Outcome::Picker(PickerOutcome::Cancel(CancelReason::Dismissed))),
            SHARE => self.share(now),
            CURSOR => {
                self.cursor_visible = !self.cursor_visible;
                Reaction::Changed
            }
            REMEMBER if self.remember_label().is_some() => {
                self.remember = !self.remember;
                Reaction::Changed
            }
            _ => {
                let Some(key) = self.offered().into_iter().find(|key| tile_id(key) == id) else {
                    return Reaction::Ignored;
                };
                self.click(key);
                // With a single selection, Enter and a double click share what they selected.
                let shares = matches!(how, Activation::Enter | Activation::Click { double: true });
                if !self.spec.multiple && shares && self.can_share(now) {
                    return Reaction::Answer(self.answer());
                }
                Reaction::Changed
            }
        }
    }

    fn refresh(&mut self, skarn: &mut Skarn) -> bool {
        let outputs = skarn.picker_outputs();
        let windows = if self.spec.types.contains(SourceType::Window) {
            skarn.picker_windows()
        } else {
            Vec::new()
        };
        self.update(outputs, windows)
    }

    /// Enables Share once [`GUARD`] has passed.
    fn tick(&mut self, now: Duration) -> bool {
        let due = self.shown_at.is_some_and(|shown| now >= shown + GUARD);
        let changed = due && !self.armed;
        self.armed |= due;
        changed
    }

    fn thumbnail<'a>(&'a self, key: ThumbKey, capture: Option<&'a CaptureState>) -> Option<ThumbImage<'a>> {
        self.thumbs.picture(key, capture?)
    }

    /// Gives the tiles in view (and a row around them) their thumbnails; see [`thumbs`].
    fn update_thumbnails(&mut self, skarn: &mut Skarn, frame: &Frame, scale: f64, now: Duration) {
        let sources: Vec<(ThumbKey, CaptureSource)> = self
            .offered()
            .iter()
            .filter_map(|key| Some((thumb_key(key), skarn.picker_source(key)?)))
            .collect();
        let slots = thumbs::in_view(frame, scale);
        self.thumbs.update(&mut skarn.capture, &slots, &sources, now);
    }

    /// Drops the thumbnails: each one of an output keeps a copy of the whole output.
    fn closed(&mut self, skarn: &mut Skarn) {
        self.thumbs.clear(&mut skarn.capture);
    }
}

// ---- layout ---------------------------------------------------------------------------------

/// Padding inside the card.
const PAD: i32 = 24;
/// Space between the parts of the picker, and between tiles.
const GAP: i32 = 16;
/// Room inside the list's viewport around the tiles, where their rings go.
const MARGIN: i32 = 8;
/// The header: the application's icon beside the heading and one line.
const HEADER: i32 = 48;
/// The size of the application's icon in the header.
const HEADER_ICON: i32 = 40;
/// Space between a section's heading and its tiles.
const HEADING_GAP: i32 = 8;
/// The card keeps this far from the edges of its output.
const SCREEN_MARGIN: i32 = 32;
/// The card's width: that of its tiles, at least [`WIDE_CARD`] where the output has room, at
/// most [`MAX_CARD`] (four monitor tiles side by side), and never less than [`NARROW_CARD`].
const WIDE_CARD: i32 = 720;
const MAX_CARD: i32 = 4 * NORMAL_TILES.monitor + 3 * GAP + 2 * PAD;
const NARROW_CARD: i32 = 360;
/// What the list shows at least, scrolling, on an output too low for all of it.
const MIN_LIST: i32 = 120;
/// The footer's buttons.
const BUTTON_WIDTH: i32 = 96;
const BUTTON_GAP: i32 = 8;
/// Room for the screenshot picker's longer confirm label, "Take Screenshot", in font sizes, and
/// the button's padding on either side of it (the kit's).
const TAKE_SCREENSHOT_LABEL: f32 = 9.0;
const BUTTON_PADDING: i32 = 8;
/// Space between the switches and the buttons when the footer takes two rows.
const FOOTER_ROW_GAP: i32 = 12;
/// Space between the line that says what is selected and the buttons under it.
const SUMMARY_GAP: i32 = 6;
/// Room for the switches' labels, in font sizes: "Show cursor", and the longer of the
/// "Remember" labels, with some to spare.
const CURSOR_LABEL: f32 = 7.5;
const REMEMBER_LABEL: f32 = 15.5;
/// On an output smaller than this (logical pixels) the tiles are compact.
const COMPACT_BELOW: (i32, i32) = (960, 640);
/// The flattest and the tallest shape a monitor's picture slot takes (width over height).
const SLOT_ASPECT: (f64, f64) = (1.0, 3.6);
/// The shape of a window's picture slot (width over height).
const WINDOW_SLOT_ASPECT: f64 = 184.0 / 116.0;

/// The narrowest tiles.
#[derive(Clone, Copy, Debug)]
struct TileSizes {
    /// A monitor tile (and "All monitors").
    monitor: i32,
    /// A window tile.
    window: i32,
}

const NORMAL_TILES: TileSizes = TileSizes {
    monitor: 232,
    window: 196,
};

const COMPACT_TILES: TileSizes = TileSizes {
    monitor: 160,
    window: 140,
};

impl TileSizes {
    /// The tiles for an output of logical size `host`: compact on a small one, so that more
    /// fits before the list scrolls.
    fn for_host(host: Size<i32, Logical>) -> TileSizes {
        if host.w < COMPACT_BELOW.0 || host.h < COMPACT_BELOW.1 {
            COMPACT_TILES
        } else {
            NORMAL_TILES
        }
    }
}

/// The height of the picture slots of monitor tiles `width` wide: the slot fits the tallest of
/// `outputs` (its shape kept within [`SLOT_ASPECT`]), so the tiles line up; 16:9 without
/// outputs.
fn monitor_slot(width: i32, outputs: &[OutputEntry]) -> i32 {
    let width = f64::from(width - 2 * TILE_PADDING);
    let height = |aspect: f64| (width / aspect.clamp(SLOT_ASPECT.0, SLOT_ASPECT.1)).round() as i32;
    outputs
        .iter()
        .filter(|output| output.size.w > 0 && output.size.h > 0)
        .map(|output| height(f64::from(output.size.w) / f64::from(output.size.h)))
        .max()
        .unwrap_or_else(|| height(16.0 / 9.0))
}

/// The height of the picture slots of window tiles `width` wide.
fn window_slot(width: i32) -> i32 {
    (f64::from(width - 2 * TILE_PADDING) / WINDOW_SLOT_ASPECT).round() as i32
}

/// The width of `count` cells of `cell` side by side, `GAP` apart.
fn row_width(count: usize, cell: i32) -> i32 {
    let count = count as i32;
    if count == 0 {
        0
    } else {
        count * cell + (count - 1) * GAP
    }
}

/// The tiles of one section.
#[derive(Clone, Copy, Debug)]
struct Grid {
    /// How many there are.
    count: usize,
    /// How many go in a row.
    columns: i32,
    /// Their width.
    width: i32,
}

impl Grid {
    /// `count` tiles at least `min` wide in a column `width` wide, as many to a row as fit.
    /// Tiles that fill a row are widened to fill it exactly, so the rows of every section end at
    /// the same place.
    fn new(count: usize, min: i32, width: i32) -> Grid {
        let columns = columns(width, min, GAP);
        let width = if (count as i32) < columns {
            min
        } else {
            (width - (columns - 1) * GAP) / columns
        };
        Grid { count, columns, width }
    }

    /// The width its widest row takes in a column `width` wide, its tiles `min` wide.
    fn row_width(count: usize, min: i32, width: i32) -> i32 {
        row_width(count.min(columns(width, min, GAP) as usize), min)
    }

    /// The height of its tiles laid out `tile` high.
    fn height(&self, tile: i32) -> i32 {
        let rows = (self.count as i32 + self.columns - 1) / self.columns.max(1);
        grid_height(rows, tile, GAP)
    }

    /// Where its tiles, `tile` high, go with the first at `origin`.
    fn cells(&self, origin: Point<i32, Logical>, tile: i32) -> Vec<Rect> {
        grid(origin, (self.width, tile).into(), GAP, self.columns, self.count)
    }
}

/// Where the footer's widgets go, relative to its top-left corner.
struct Footer {
    cursor: Rect,
    remember: Option<Rect>,
    /// The line that says what is selected.
    summary: Rect,
    cancel: Rect,
    share: Rect,
    height: i32,
}

impl Footer {
    /// The footer of `picker`, `width` wide: the switches left of the buttons, or above them
    /// when one row is too narrow for both (the second switch then gets what is left of its
    /// row, its label ellipsised), and right above the buttons a line as wide as the footer
    /// that says what is selected, ending where Share does. Take Screenshot is wider than
    /// Share, for its longer label.
    fn new(picker: &ScreencastPicker, theme: &Theme, width: i32) -> Footer {
        let label = |em: f32| (theme.font_size * em).ceil() as i32;
        let switch_h = switch_height(theme, false);
        let cursor_w = switch_width(label(CURSOR_LABEL)).min(width);
        let remember_w = picker.remember_label().map(|_| switch_width(label(REMEMBER_LABEL)));
        let switches_w = cursor_w + remember_w.map_or(0, |w| GAP + w);
        let confirm_w = match picker.spec.purpose {
            PickerPurpose::Screencast => BUTTON_WIDTH,
            PickerPurpose::Screenshot => BUTTON_WIDTH.max(label(TAKE_SCREENSHOT_LABEL) + 2 * BUTTON_PADDING),
        };
        let buttons_w = BUTTON_WIDTH + BUTTON_GAP + confirm_w;
        let summary_h = theme.line(TextStyle::Caption);
        let (switch_y, summary_y, buttons_y) = if switches_w + 2 * GAP + buttons_w <= width {
            let buttons_y = summary_h + SUMMARY_GAP;
            (buttons_y + (BUTTON_HEIGHT - switch_h) / 2, 0, buttons_y)
        } else {
            let summary_y = switch_h + FOOTER_ROW_GAP;
            (0, summary_y, summary_y + summary_h + SUMMARY_GAP)
        };
        let height = buttons_y + BUTTON_HEIGHT;
        let remember = remember_w.map(|w| {
            let x = cursor_w + GAP;
            rect(x, switch_y, w.min(width - x), switch_h)
        });
        let buttons = row_end(
            rect(0, buttons_y, width, BUTTON_HEIGHT),
            &[BUTTON_WIDTH, confirm_w],
            BUTTON_GAP,
        );
        Footer {
            cursor: rect(0, switch_y, cursor_w, switch_h),
            remember,
            summary: rect(0, summary_y, width, summary_h),
            cancel: buttons[0],
            share: buttons[1],
            height,
        }
    }
}

/// `r` moved by (`x`, `y`).
fn moved(r: Rect, x: i32, y: i32) -> Rect {
    rect(r.loc.x + x, r.loc.y + y, r.size.w, r.size.h)
}

/// Lays the picker out for an output of logical size `host`: the header, the list of tiles
/// (which scrolls when the output is too low for it) and the footer with the switches and the
/// buttons, on a card as wide as its tiles need within what the output allows.
fn layout(picker: &ScreencastPicker, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
    let ctx = Ctx { theme, state };
    let sizes = TileSizes::for_host(host);
    let screens = picker.screens();
    let windows_section = picker.spec.types.contains(SourceType::Window);

    // As wide as the rows of tiles, within what the output allows.
    let max_card = (host.w - 2 * SCREEN_MARGIN).clamp(NARROW_CARD, MAX_CARD);
    let max_content = max_card - 2 * PAD;
    let tiles_w = Grid::row_width(screens.len(), sizes.monitor, max_content).max(Grid::row_width(
        picker.windows.len(),
        sizes.window,
        max_content,
    ));
    let card_w = (tiles_w + 2 * PAD).clamp(WIDE_CARD.min(max_card), max_card);
    let content_w = card_w - 2 * PAD;
    let screen_grid = Grid::new(screens.len(), sizes.monitor, content_w);
    let window_grid = Grid::new(picker.windows.len(), sizes.window, content_w);
    let screen_slot = monitor_slot(screen_grid.width, &picker.outputs);
    let window_slot = window_slot(window_grid.width);
    let (monitor_h, window_h) = (tile_height(theme, screen_slot), tile_height(theme, window_slot));

    // The list: the sections, with room for rings around them.
    let heading = theme.line(TextStyle::Heading);
    let screens_h = if screens.is_empty() {
        0
    } else {
        heading + HEADING_GAP + screen_grid.height(monitor_h)
    };
    let windows_h = match (windows_section, picker.windows.is_empty()) {
        (false, _) => 0,
        (true, true) => heading + HEADING_GAP + theme.line(TextStyle::Body),
        (true, false) => heading + HEADING_GAP + window_grid.height(window_h),
    };
    let between = if screens_h > 0 && windows_h > 0 { GAP } else { 0 };
    let content_h = MARGIN + screens_h + between + windows_h + MARGIN;

    // Header, gap, list, gap, rule, gap, footer; the list gets what the output leaves.
    let footer = Footer::new(picker, theme, content_w);
    let chrome = PAD + HEADER + GAP + GAP + 1 + GAP + footer.height + PAD;
    let card_h = (chrome + content_h)
        .min(host.h - 2 * SCREEN_MARGIN)
        .max(chrome + MIN_LIST.min(content_h))
        .min(host.h);

    let mut frame = Frame::new((card_w, card_h).into());
    let bounds = frame.bounds();
    card(&mut frame, &ctx, bounds);
    header(&mut frame, &ctx, picker, content_w);

    let list_top = PAD + HEADER + GAP;
    let list_h = card_h - chrome;
    let viewport = rect(PAD - MARGIN, list_top, content_w + 2 * MARGIN, list_h);
    scroll_view(&mut frame, &ctx, LIST, viewport, content_h, |frame, top| {
        let mut column = Column::new(PAD, top + MARGIN, content_w);
        frame.grouped(TILES, |frame| {
            if !screens.is_empty() {
                section(frame, &ctx, column.take(heading), strings::SCREENS);
                column.skip(HEADING_GAP);
                let cells = screen_grid.cells((PAD, column.y()).into(), monitor_h);
                column.skip(screen_grid.height(monitor_h) + between);
                for (key, r) in screens.iter().zip(cells) {
                    screen_tile(frame, &ctx, picker, key, r, screen_slot);
                }
            }
            if windows_section {
                section(frame, &ctx, column.take(heading), strings::WINDOWS);
                column.skip(HEADING_GAP);
                if picker.windows.is_empty() {
                    let r = column.take(theme.line(TextStyle::Body));
                    let dim = Some(theme.text_dim);
                    label(frame, &ctx, r, strings::NO_WINDOWS, TextStyle::Body, dim, Align::Start);
                }
                let cells = window_grid.cells((PAD, column.y()).into(), window_h);
                for (window, r) in picker.windows.iter().zip(cells) {
                    window_tile(frame, &ctx, picker, window, r, window_slot);
                }
            }
        });
    });

    let rule = list_top + list_h + GAP;
    separator(&mut frame, &ctx, RULE, rect(PAD, rule, content_w, 1));
    let (x, y) = (PAD, rule + 1 + GAP);
    switch(
        &mut frame,
        &ctx,
        CURSOR,
        moved(footer.cursor, x, y),
        strings::SHOW_CURSOR,
        None,
        picker.cursor_visible,
    );
    if let (Some(r), Some(text)) = (footer.remember, picker.remember_label()) {
        let r = moved(r, x, y);
        switch(&mut frame, &ctx, REMEMBER, r, text, None, picker.remember);
    }
    let summary = moved(footer.summary, x, y);
    let dim = Some(theme.text_dim);
    label(
        &mut frame,
        &ctx,
        summary,
        &picker.summary(),
        TextStyle::Caption,
        dim,
        Align::End,
    );
    let cancel = moved(footer.cancel, x, y);
    button(
        &mut frame,
        &ctx,
        CANCEL,
        cancel,
        strings::CANCEL,
        ButtonKind::Secondary,
        true,
    );
    let share = moved(footer.share, x, y);
    let enabled = picker.share_enabled();
    let confirm = match picker.spec.purpose {
        PickerPurpose::Screencast => strings::SHARE,
        PickerPurpose::Screenshot => strings::TAKE_SCREENSHOT,
    };
    button(&mut frame, &ctx, SHARE, share, confirm, ButtonKind::Primary, enabled);
    frame
}

/// The header: the application's icon (a monitor without one), the heading by what may be
/// shared (or that a screenshot is taken), and who asks.
fn header(frame: &mut Frame, ctx: &Ctx<'_>, picker: &ScreencastPicker, content_w: i32) {
    let theme = ctx.theme;
    let icon = rect(PAD, PAD + 4, HEADER_ICON, HEADER_ICON);
    if has_icon(&picker.app.icon) {
        frame.icon((HEADER_ICON_ID, 0), icon, &picker.app.icon);
    } else {
        frame.glyph((HEADER_ICON_ID, 1), inset(icon, 4), Glyph::Monitor, theme.text_dim);
    }
    let types = picker.spec.types;
    let app = picker.app.name.as_deref();
    let (heading, body) = match picker.spec.purpose {
        PickerPurpose::Screencast => {
            let heading = strings::picker_heading(
                types.intersects(SourceType::Monitor | SourceType::AllOutputs),
                types.contains(SourceType::Window),
            );
            (heading, strings::picker_body(app))
        }
        PickerPurpose::Screenshot => (strings::SCREENSHOT_HEADING, strings::screenshot_body(app)),
    };
    let x = PAD + HEADER_ICON + GAP;
    let w = content_w - HEADER_ICON - GAP;
    let title_h = theme.line(TextStyle::Title);
    let title = rect(x, PAD, w, title_h);
    label(frame, ctx, title, heading, TextStyle::Title, None, Align::Start);
    let line = rect(x, PAD + title_h + 4, w, theme.line(TextStyle::Body));
    label(
        frame,
        ctx,
        line,
        &body,
        TextStyle::Body,
        Some(theme.text_dim),
        Align::Start,
    );
}

/// The tile of a monitor or of "All monitors" at `r`, its picture slot `slot` high.
fn screen_tile(frame: &mut Frame, ctx: &Ctx<'_>, picker: &ScreencastPicker, key: &SourceKey, r: Rect, slot: i32) {
    let names = || picker.outputs.iter().map(|output| output.name.as_str());
    let (title, subtitle) = match key {
        SourceKey::Output(name) => match picker.outputs.iter().find(|output| output.name == *name) {
            Some(output) => (output.label.as_str(), output.detail.clone()),
            None => return,
        },
        SourceKey::AllOutputs => (strings::ALL_MONITORS, strings::all_monitors_detail(names())),
        SourceKey::Toplevel(_) => return,
    };
    let content = TileContent {
        thumb: thumb_key(key),
        thumb_height: slot,
        placeholder: Glyph::Monitor,
        title,
        subtitle: &subtitle,
        icon: None,
    };
    tile(frame, ctx, tile_id(key), r, &content, picker.selected.contains(key));
}

/// The name of `window`'s tile: its title, else its application's name.
fn window_title(window: &WindowEntry) -> &str {
    [window.title.trim(), window.app.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or(strings::UNTITLED)
}

/// The tile of `window` at `r`, its picture slot `slot` high: its title (else its
/// application's name) beside its icon, and its application's name.
fn window_tile(frame: &mut Frame, ctx: &Ctx<'_>, picker: &ScreencastPicker, window: &WindowEntry, r: Rect, slot: i32) {
    let key = SourceKey::Toplevel(window.identifier.clone());
    let title = window_title(window);
    let content = TileContent {
        thumb: thumb_key(&key),
        thumb_height: slot,
        placeholder: Glyph::Window,
        title,
        subtitle: &window.app,
        icon: has_icon(&window.icon).then_some(&window.icon),
    };
    tile(frame, ctx, tile_id(&key), r, &content, picker.selected.contains(&key));
}

// ---- the compositor's side ------------------------------------------------------------------

/// Whether `window` belongs to one of the portal's dialog clients (the file chooser), which is
/// never offered for sharing.
pub(crate) fn is_portal_dialog(window: &Window) -> bool {
    window
        .wl_surface()
        .and_then(|surface| surface.client())
        .is_some_and(|client| matches!(client_role(&client), Some(ClientRole::PortalDialog { .. })))
}

impl Skarn {
    /// Shows the screencast picker the portal configured as `spec` through its object `picker`
    /// (the object's `show`): now, or after the dialogs before it. The answer goes back through
    /// [`Skarn::ui_answer`]; the parent window's closing cancels it.
    pub fn show_screencast_picker(&mut self, picker: ObjectId, spec: PickerSpec) {
        let parent = self.resolve_parent_window(&spec.parent_window);
        let app = self.dialog_app(&spec.app_id, &spec.app_name, parent.as_ref());
        debug!(
            ?picker,
            app_id = spec.app_id,
            app = app.name,
            types = ?spec.types,
            multiple = spec.multiple,
            parent = parent.is_some(),
            "screencast picker asked for"
        );
        let dialog = ScreencastPicker::new(spec, app);
        self.ui_open(Modal::new(dialog), ModalOwner::Picker(picker), parent);
    }

    /// Who asks, for the heading of a dialog the application `app_id` asked for from the window
    /// `parent`: the name the portal gave (`app_name`), else the application's `.desktop` name,
    /// else its app id, else the same for the parent window's application; the application's
    /// icon, else the parent window's, else none (a generic picture) when neither can be found.
    pub(crate) fn dialog_app(&mut self, app_id: &str, app_name: &str, parent: Option<&Window>) -> AppInfo {
        let mut named = |app_id: &str| {
            let app_id = app_id.trim();
            (!app_id.is_empty()).then(|| self.decorations.app_name(app_id).unwrap_or_else(|| app_id.to_owned()))
        };
        let parent_app_id = parent.map(crate::window::app_id).unwrap_or_default();
        let name = Some(app_name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .or_else(|| named(app_id))
            .or_else(|| named(&parent_app_id));
        let app_icon = (!app_id.trim().is_empty()).then(|| IconSource {
            app_id: app_id.trim().to_owned(),
            ..IconSource::default()
        });
        let parent_icon = parent.map(|parent| with_decoration(parent, |deco| deco.icon_source.clone()));
        // Decoded once here (the decorations keep it), so an icon that is not installed leaves
        // no hole in the heading.
        let icon = [app_icon, parent_icon]
            .into_iter()
            .flatten()
            .find(|icon| self.decorations.icon(icon, HEADER_ICON as u32 * 2).is_some())
            .unwrap_or_default();
        AppInfo { name, icon }
    }

    /// What the tile of `key` shows, for its thumbnail; `None` when the source is gone.
    fn picker_source(&self, key: &SourceKey) -> Option<CaptureSource> {
        match key {
            SourceKey::Output(name) => self
                .space
                .outputs()
                .find(|output| output.name() == *name)
                .map(|output| CaptureSource::Output(output.downgrade())),
            SourceKey::Toplevel(identifier) => self
                .capture
                .toplevel(identifier)
                .map(|toplevel| CaptureSource::Toplevel(toplevel.identifier.clone())),
            SourceKey::AllOutputs => Some(CaptureSource::AllOutputs),
        }
    }

    /// The outputs the picker offers, left to right (and top to bottom) as they are laid out.
    pub(crate) fn picker_outputs(&self) -> Vec<OutputEntry> {
        let mut outputs: Vec<_> = self
            .space
            .outputs()
            .filter_map(|output| Some((self.space.output_geometry(output)?.loc, OutputEntry::of(output))))
            .collect();
        outputs.sort_by_key(|(at, _)| (at.x, at.y));
        outputs.into_iter().map(|(_, entry)| entry).collect()
    }

    /// The windows the picker offers: the listed toplevels (the windows that can be captured,
    /// those of hidden workspaces and minimized ones included) but the portal's dialogs, the
    /// topmost first, then those of hidden workspaces, minimized windows last.
    pub(crate) fn picker_windows(&mut self) -> Vec<WindowEntry> {
        let mut stacking: Vec<&Window> = self.managed_windows().collect();
        let mapped = self.space.elements().count().min(stacking.len());
        stacking[..mapped].reverse();
        let mut listed: Vec<_> = self
            .capture
            .toplevels()
            .filter(|toplevel| !is_portal_dialog(toplevel.window))
            .map(|toplevel| {
                let rank = stacking.iter().position(|window| *window == toplevel.window);
                let window = toplevel.window.clone();
                let text = (toplevel.title.to_owned(), toplevel.app_id.to_owned());
                (
                    rank.unwrap_or(usize::MAX),
                    toplevel.identifier.to_string(),
                    window,
                    text,
                )
            })
            .collect();
        listed.sort_by_key(|(rank, ..)| *rank);
        listed
            .into_iter()
            .map(|(_, identifier, window, (title, app_id))| {
                let app = if app_id.is_empty() {
                    String::new()
                } else {
                    self.decorations.app_name(&app_id).unwrap_or_else(|| app_id.clone())
                };
                let mut icon = with_decoration(&window, |deco| deco.icon_source.clone());
                if icon.app_id.is_empty() {
                    icon.app_id = app_id;
                }
                WindowEntry {
                    identifier,
                    title,
                    app,
                    icon,
                    size: window.geometry().size,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use smithay::{
        input::keyboard::{Keycode, ModifiersState},
        output::{Mode, PhysicalProperties, Subpixel},
        utils::Transform,
    };

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{grow, nav, widgets::RING_REACH, FocusStop, Prim},
    };

    const ZERO: Duration = Duration::ZERO;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    const ALL: SourceType = SourceType::all();

    /// A monitor named `name` of `w` x `h` pixels.
    fn monitor(name: &str, w: i32, h: i32) -> OutputEntry {
        OutputEntry {
            name: name.into(),
            label: format!("Monitor {name}"),
            detail: strings::output_detail(name, w, h, 1.0),
            size: (w, h).into(),
        }
    }

    /// The first `count` of three monitors, left to right.
    fn monitors(count: usize) -> Vec<OutputEntry> {
        ["DP-1", "HDMI-A-1", "DP-2"][..count]
            .iter()
            .map(|name| monitor(name, 2560, 1440))
            .collect()
    }

    /// A window with the identifier `id`, of 1280 x 800.
    fn window(id: &str) -> WindowEntry {
        WindowEntry {
            identifier: id.into(),
            title: format!("Window {id}"),
            app: "Foot".into(),
            icon: IconSource {
                app_id: "foot".into(),
                ..IconSource::default()
            },
            size: (1280, 800).into(),
        }
    }

    fn output(name: &str) -> SourceKey {
        SourceKey::Output(name.into())
    }

    fn toplevel(id: &str) -> SourceKey {
        SourceKey::Toplevel(id.into())
    }

    /// A picker for `types`, of several sources or one, over `outputs` and `windows`, shown at 0.
    fn picker(
        types: SourceType,
        multiple: bool,
        outputs: Vec<OutputEntry>,
        windows: Vec<WindowEntry>,
    ) -> ScreencastPicker {
        let spec = PickerSpec {
            types,
            multiple,
            cursor_visible: true,
            ..PickerSpec::default()
        };
        shown(spec, outputs, windows).0
    }

    /// A picker for `spec` over `outputs` and `windows`, shown at 0, and its widget state.
    fn shown(
        spec: PickerSpec,
        outputs: Vec<OutputEntry>,
        windows: Vec<WindowEntry>,
    ) -> (ScreencastPicker, WidgetState) {
        let mut picker = ScreencastPicker::new(spec, AppInfo::default());
        picker.update(outputs, windows);
        let mut state = WidgetState::default();
        picker.shown(&mut state, ZERO);
        (picker, state)
    }

    /// Clicks the tile of `key` at `now`.
    fn click(picker: &mut ScreencastPicker, key: &SourceKey, now: Duration) -> Reaction {
        picker.activate(tile_id(key), Activation::Click { double: false }, now)
    }

    /// The sources a reaction shares, if it shares.
    fn shared(reaction: &Reaction) -> Option<Vec<SourceKey>> {
        match reaction {
            Reaction::Answer(Outcome::Picker(PickerOutcome::Share { sources, .. })) => {
                Some(sources.iter().map(|(key, _)| key.clone()).collect())
            }
            _ => None,
        }
    }

    fn ctrl_enter() -> UiKey {
        UiKey {
            keycode: Keycode::new(36),
            modified: Keysym::Return,
            raw_latin: Some(Keysym::Return),
            text: None,
            mods: ModifiersState {
                ctrl: true,
                ..ModifiersState::default()
            },
        }
    }

    /// The texts of widget `id` in `frame`, in order.
    fn texts(frame: &Frame, id: WidgetId) -> Vec<String> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { key, text, .. } if key.0 == id => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether `frame` shows `text` anywhere.
    fn shows(frame: &Frame, text: &str) -> bool {
        frame
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Text { text: shown, .. } if shown == text))
    }

    #[test]
    fn monitors_are_named_as_their_edid_names_them() {
        assert_eq!(monitor_label("Dell", "DELL U2723QE", "DP-1"), "DELL U2723QE");
        // No monitor name: the vendor and the product code; a laptop's panel says what it is.
        assert_eq!(monitor_label("Samsung", "0F2A", "HDMI-A-1"), "Samsung 0F2A");
        assert_eq!(monitor_label("BOE", "0BCA", "eDP-1"), strings::BUILT_IN_DISPLAY);
        assert_eq!(monitor_label("AU Optronics", "B140HAN06.8", "eDP-1"), "B140HAN06.8");
        // No EDID at all.
        assert_eq!(monitor_label("Unknown", "Unknown", "DP-3"), "DP-3");
        assert_eq!(monitor_label("", "", "Virtual-1"), "Virtual-1");

        // An output as the compositor has it: turned, at a fractional scale.
        let properties = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "LG".into(),
            model: "LG ULTRAGEAR".into(),
            serial_number: String::new(),
        };
        let output = Output::new("DP-2".into(), properties);
        assert_eq!(OutputEntry::of(&output).detail, "DP-2", "no mode yet");
        let mode = Mode {
            size: (2560, 1440).into(),
            refresh: 144_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::_90),
            Some(smithay::output::Scale::Fractional(1.25)),
            None,
        );
        let entry = OutputEntry::of(&output);
        assert_eq!(entry.label, "LG ULTRAGEAR");
        assert_eq!(entry.detail, "DP-2 · 1440×2560 · 125%");
        assert_eq!(entry.size, Size::from((1440, 2560)));
    }

    #[test]
    fn a_single_selection_holds_one_source_and_enter_shares_it() {
        let mut picker = picker(ALL, false, monitors(2), vec![window("a")]);
        assert!(matches!(
            click(&mut picker, &output("DP-1"), ms(100)),
            Reaction::Changed
        ));
        assert!(matches!(click(&mut picker, &toplevel("a"), ms(200)), Reaction::Changed));
        assert_eq!(picker.selected, [toplevel("a")], "a click replaces the selection");
        // Space selects without sharing; Enter and a double click share, once the guard is over.
        let space = picker.activate(tile_id(&SourceKey::AllOutputs), Activation::Space, ms(600));
        assert!(matches!(space, Reaction::Changed));
        assert_eq!(picker.selected, [SourceKey::AllOutputs]);
        let early = picker.activate(tile_id(&output("HDMI-A-1")), Activation::Enter, ms(499));
        assert!(
            matches!(early, Reaction::Changed),
            "within the guard: selected, not shared"
        );
        assert_eq!(picker.selected, [output("HDMI-A-1")]);
        let enter = picker.activate(tile_id(&output("DP-1")), Activation::Enter, ms(500));
        assert_eq!(shared(&enter), Some(vec![output("DP-1")]));
        let double = picker.activate(tile_id(&toplevel("a")), Activation::Click { double: true }, ms(700));
        assert_eq!(shared(&double), Some(vec![toplevel("a")]));
        // Something that is not a widget of the picker does nothing.
        assert!(matches!(
            picker.activate(widget_id("tile/output/DP-9"), Activation::Enter, ms(800)),
            Reaction::Ignored
        ));
    }

    #[test]
    fn several_sources_toggle_and_all_monitors_excludes_single_monitors() {
        let mut picker = picker(ALL, true, monitors(3), vec![window("a"), window("b")]);
        for key in [toplevel("b"), output("DP-2"), output("DP-1"), toplevel("a")] {
            assert!(matches!(click(&mut picker, &key, ms(10)), Reaction::Changed));
        }
        assert_eq!(
            picker.selected,
            [toplevel("b"), output("DP-2"), output("DP-1"), toplevel("a")]
        );
        // A second click deselects; Enter and Space toggle as well, and never share.
        click(&mut picker, &output("DP-2"), ms(20));
        let enter = picker.activate(tile_id(&toplevel("a")), Activation::Enter, ms(900));
        assert!(matches!(enter, Reaction::Changed));
        assert_eq!(picker.selected, [toplevel("b"), output("DP-1")]);
        // "All monitors" drops the single monitors, a single monitor drops "All monitors";
        // windows stay with either.
        click(&mut picker, &SourceKey::AllOutputs, ms(30));
        assert_eq!(picker.selected, [toplevel("b"), SourceKey::AllOutputs]);
        click(&mut picker, &toplevel("a"), ms(40));
        click(&mut picker, &output("HDMI-A-1"), ms(50));
        assert_eq!(picker.selected, [toplevel("b"), toplevel("a"), output("HDMI-A-1")]);
        // A double click is two clicks: the second toggles back.
        let double = picker.activate(tile_id(&toplevel("a")), Activation::Click { double: true }, ms(900));
        assert!(matches!(double, Reaction::Changed));
        // The answer: in the order selected, windows with their size, the switches.
        match picker.activate(SHARE, Activation::Click { double: false }, ms(900)) {
            Reaction::Answer(Outcome::Picker(PickerOutcome::Share {
                sources,
                cursor_visible,
                remember,
            })) => {
                assert_eq!(
                    sources,
                    [
                        (toplevel("b"), Some(Size::from((1280, 800)))),
                        (output("HDMI-A-1"), None)
                    ]
                );
                assert!(cursor_visible);
                assert!(!remember, "no Remember switch without persistence");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn all_monitors_needs_two_outputs_and_the_all_outputs_type() {
        let offered = |types, outputs| picker(types, true, monitors(outputs), Vec::new()).offered();
        assert_eq!(offered(ALL, 1), [output("DP-1")]);
        assert_eq!(
            offered(ALL, 2),
            [output("DP-1"), output("HDMI-A-1"), SourceKey::AllOutputs]
        );
        assert_eq!(
            offered(SourceType::Monitor, 3),
            [output("DP-1"), output("HDMI-A-1"), output("DP-2")]
        );
        assert_eq!(offered(SourceType::AllOutputs, 2), [SourceKey::AllOutputs]);
        assert!(offered(SourceType::AllOutputs, 1).is_empty());
        assert!(offered(SourceType::Window, 2).is_empty(), "no windows open");

        // Unplugging down to one output takes "All monitors" out of the selection.
        let mut picker = picker(ALL, true, monitors(2), Vec::new());
        click(&mut picker, &SourceKey::AllOutputs, ms(10));
        assert!(picker.update(monitors(1), Vec::new()));
        assert!(picker.selected.is_empty());
        assert!(!picker.offered().contains(&SourceKey::AllOutputs));
    }

    #[test]
    fn sources_that_go_away_leave_the_selection() {
        let mut picker = picker(ALL, true, monitors(2), vec![window("a"), window("b")]);
        click(&mut picker, &toplevel("a"), ms(10));
        click(&mut picker, &output("HDMI-A-1"), ms(10));
        click(&mut picker, &toplevel("b"), ms(10));
        // The same model: nothing changed.
        assert!(!picker.update(monitors(2), vec![window("a"), window("b")]));
        // Window a closed and HDMI-A-1 was unplugged; the order of the rest stays.
        assert!(picker.update(monitors(1), vec![window("b"), window("c")]));
        assert_eq!(picker.selected, [toplevel("b")]);
        assert_eq!(shared(&picker.share(ms(600))), Some(vec![toplevel("b")]));
        // A retitled window is a change too; clicking a tile that is gone does nothing.
        let mut retitled = window("b");
        retitled.title = "Another title".into();
        assert!(picker.update(monitors(1), vec![retitled, window("c")]));
        assert!(matches!(click(&mut picker, &toplevel("a"), ms(700)), Reaction::Ignored));
        // Everything selected went: nothing to share.
        assert!(picker.update(monitors(1), Vec::new()));
        assert!(picker.selected.is_empty());
        assert!(matches!(picker.share(ms(800)), Reaction::Ignored));
    }

    #[test]
    fn share_waits_for_the_guard_and_a_selection() {
        let theme = theme();
        let host = Size::from((1920, 1080));
        let enabled = |picker: &ScreencastPicker| {
            let frame = picker.layout(&theme, &WidgetState::default(), host);
            let stop = frame.stop_of(SHARE).is_some();
            assert_eq!(stop, frame.hits.iter().any(|hit| hit.id == SHARE));
            stop
        };
        // Nothing selected: Share stays disabled, whatever the time.
        let mut empty = picker(ALL, false, monitors(2), Vec::new());
        assert!(!empty.tick(ms(250)));
        assert!(empty.tick(ms(500)), "armed after 500 ms");
        assert!(!empty.tick(ms(750)), "once");
        assert!(!enabled(&empty));
        let mut state = WidgetState::default();
        assert!(matches!(
            empty.key(&ctrl_enter(), &mut state, ms(900)),
            Reaction::Ignored
        ));

        // Selected before the guard is over: Share, Ctrl+Enter and the Share button wait.
        let mut picker = picker(ALL, false, monitors(2), Vec::new());
        click(&mut picker, &output("DP-1"), ms(50));
        assert!(!enabled(&picker));
        assert!(matches!(
            picker.key(&ctrl_enter(), &mut state, ms(499)),
            Reaction::Ignored
        ));
        assert!(matches!(
            picker.activate(SHARE, Activation::Enter, ms(499)),
            Reaction::Ignored
        ));
        assert!(!picker.tick(ms(499)));
        assert!(!enabled(&picker));
        assert!(picker.tick(ms(510)));
        assert!(enabled(&picker));
        assert_eq!(
            shared(&picker.key(&ctrl_enter(), &mut state, ms(510))),
            Some(vec![output("DP-1")])
        );
        // Only Ctrl+Enter: with Alt too, or Enter alone, is no chord of the picker's.
        let mut other = ctrl_enter();
        other.mods.alt = true;
        assert!(matches!(picker.key(&other, &mut state, ms(600)), Reaction::Ignored));
        other.mods = ModifiersState::default();
        assert!(matches!(picker.key(&other, &mut state, ms(600)), Reaction::Ignored));

        // The guard starts when the picker is shown, not when it was asked for: a picker that
        // waited behind another one is guarded when it appears.
        picker.shown(&mut WidgetState::default(), ms(10_000));
        assert!(!enabled(&picker));
        assert!(!picker.tick(ms(10_400)));
        assert!(matches!(picker.share(ms(10_400)), Reaction::Ignored));
        assert!(picker.tick(ms(10_500)));
        assert!(shared(&picker.share(ms(10_500))).is_some());
        // Seen again (back from another virtual terminal, on another output): it waits again,
        // for Enter on a tile too.
        assert!(picker.reshown(ms(20_000)), "Share is drawn disabled again");
        assert!(!enabled(&picker));
        assert!(matches!(picker.share(ms(20_400)), Reaction::Ignored));
        let enter = picker.activate(tile_id(&output("DP-1")), Activation::Enter, ms(20_400));
        assert!(matches!(enter, Reaction::Changed), "selected, not shared");
        assert!(picker.tick(ms(20_500)));
        assert!(shared(&picker.share(ms(20_500))).is_some());
    }

    #[test]
    fn the_footer_says_what_is_selected_right_above_share() {
        let theme = theme();
        // What the footer says, and where, laid out for `host`.
        let summary = |picker: &ScreencastPicker, host: (i32, i32)| {
            let frame = picker.layout(&theme, &WidgetState::default(), host.into());
            // Share, enabled or not: its body, inside its rings.
            let share = frame
                .prims
                .iter()
                .filter_map(|prim| match prim {
                    Prim::Fill { key, rect, .. } if key.0 == SHARE => Some(*rect),
                    _ => None,
                })
                .min_by_key(|rect| rect.size.w)
                .expect("a Share button");
            let text = frame.prims.iter().find_map(|prim| match prim {
                Prim::Text { text, rect, align, .. } if text.contains("selected") || text.starts_with("Selected") => {
                    Some((text.clone(), *rect, *align))
                }
                _ => None,
            });
            let (text, rect, align) = text.expect("the footer says what is selected");
            // Right above Share, and ending where it does.
            assert_eq!(align, Align::End);
            assert_eq!(rect.loc.x + rect.size.w, share.loc.x + share.size.w, "{text}");
            assert!(rect.loc.y + rect.size.h <= share.loc.y, "{text}");
            assert!(share.loc.y - (rect.loc.y + rect.size.h) <= GAP, "{text}");
            text
        };
        let mut picker = picker(ALL, true, monitors(2), vec![window("a"), window("b")]);
        assert_eq!(summary(&picker, (1920, 1080)), "Nothing selected");
        // By the names of the tiles, in the order they were selected.
        click(&mut picker, &toplevel("b"), ms(10));
        assert_eq!(summary(&picker, (1920, 1080)), "Selected: Window b");
        click(&mut picker, &output("HDMI-A-1"), ms(20));
        assert_eq!(summary(&picker, (1920, 1080)), "2 selected: Window b, Monitor HDMI-A-1");
        click(&mut picker, &SourceKey::AllOutputs, ms(30));
        assert_eq!(summary(&picker, (640, 360)), "2 selected: Window b, All monitors");
        // A window without a title goes by its application's name, as on its tile.
        let mut untitled = window("c");
        untitled.title = String::new();
        let (picker, _) = shown(
            PickerSpec {
                types: ALL,
                preselect: vec![toplevel("c")],
                persist: PersistMode::Persistent,
                ..PickerSpec::default()
            },
            monitors(1),
            vec![untitled],
        );
        assert_eq!(summary(&picker, (1920, 1080)), "Selected: Foot");
    }

    #[test]
    fn preselects_select_what_is_offered() {
        let preselect = vec![
            toplevel("gone"),
            output("DP-9"),
            output("HDMI-A-1"),
            SourceKey::AllOutputs,
            toplevel("a"),
            output("DP-1"),
        ];
        let spec = |types, multiple| PickerSpec {
            types,
            multiple,
            preselect: preselect.clone(),
            ..PickerSpec::default()
        };
        // Several: everything offered, but what excludes an earlier preselect.
        let (picker, state) = shown(spec(ALL, true), monitors(2), vec![window("a")]);
        assert_eq!(picker.selected, [output("HDMI-A-1"), toplevel("a"), output("DP-1")]);
        assert_eq!(state.focused, Some(tile_id(&output("HDMI-A-1"))), "the first selected");
        assert!(!state.focus_visible);
        // One: the first that is offered.
        let (picker, _) = shown(spec(ALL, false), monitors(2), vec![window("a")]);
        assert_eq!(picker.selected, [output("HDMI-A-1")]);
        // Types that are not allowed are ignored, and so is "All monitors" with one output.
        let (picker, _) = shown(spec(SourceType::Window, true), monitors(2), vec![window("a")]);
        assert_eq!(picker.selected, [toplevel("a")]);
        let (picker, _) = shown(spec(SourceType::AllOutputs, true), monitors(1), Vec::new());
        assert!(picker.selected.is_empty());
        let (picker, _) = shown(spec(SourceType::AllOutputs, true), monitors(2), Vec::new());
        assert_eq!(picker.selected, [SourceKey::AllOutputs]);
        // Preselects apply to the first model only: deselecting sticks.
        let (mut picker, _) = shown(spec(ALL, true), monitors(2), vec![window("a")]);
        click(&mut picker, &toplevel("a"), ms(10));
        picker.update(monitors(2), vec![window("a"), window("b")]);
        assert_eq!(picker.selected, [output("HDMI-A-1"), output("DP-1")]);
        // Without a preselect the first tile has the focus; without tiles nothing has.
        let (_, state) = shown(PickerSpec::default(), monitors(2), Vec::new());
        assert_eq!(state.focused, Some(tile_id(&output("DP-1"))));
        let (_, state) = shown(PickerSpec::default(), Vec::new(), Vec::new());
        assert_eq!(state.focused, None);
    }

    #[test]
    fn the_switches_start_as_asked() {
        let spec = |cursor_visible, persist, remember| PickerSpec {
            cursor_visible,
            persist,
            remember,
            preselect: vec![output("DP-1")],
            ..PickerSpec::default()
        };
        let answer = |picker: &ScreencastPicker| match picker.answer() {
            Outcome::Picker(PickerOutcome::Share {
                cursor_visible,
                remember,
                ..
            }) => (cursor_visible, remember),
            other => panic!("{other:?}"),
        };
        let theme = theme();
        let switches = |picker: &ScreencastPicker| {
            let frame = picker.layout(&theme, &WidgetState::default(), (1920, 1080).into());
            (texts(&frame, CURSOR), texts(&frame, REMEMBER))
        };

        // Persistent, remembered by default (the portal's REMEMBER_DEFAULT).
        let (mut picker, _) = shown(spec(true, PersistMode::Persistent, true), monitors(1), Vec::new());
        assert_eq!(answer(&picker), (true, true));
        assert_eq!(
            switches(&picker),
            (vec![strings::SHOW_CURSOR.into()], vec![strings::REMEMBER.into()])
        );
        assert!(matches!(
            picker.activate(CURSOR, Activation::Space, ZERO),
            Reaction::Changed
        ));
        let click = Activation::Click { double: false };
        assert!(matches!(picker.activate(REMEMBER, click, ZERO), Reaction::Changed));
        assert_eq!(answer(&picker), (false, false));
        // While the app runs: its own label; the cursor hidden as the application asked.
        let (picker, _) = shown(spec(false, PersistMode::Transient, false), monitors(1), Vec::new());
        assert_eq!(answer(&picker), (false, false));
        assert_eq!(switches(&picker).1, [strings::REMEMBER_WHILE_RUNNING]);
        // Nothing to remember: no switch, and never remembered.
        let (mut picker, _) = shown(spec(true, PersistMode::None, true), monitors(1), Vec::new());
        assert!(switches(&picker).1.is_empty());
        assert!(matches!(
            picker.activate(REMEMBER, Activation::Space, ZERO),
            Reaction::Ignored
        ));
        assert_eq!(answer(&picker), (true, false));
        // Cancel dismisses, at any time.
        assert!(matches!(
            picker.activate(CANCEL, Activation::Enter, ZERO),
            Reaction::Answer(Outcome::Picker(PickerOutcome::Cancel(CancelReason::Dismissed)))
        ));
    }

    #[test]
    fn a_screenshot_picker_takes_one_source_and_remembers_nothing() {
        let theme = theme();
        // Asked for several sources and to remember them, which a screenshot picker ignores.
        let spec = PickerSpec {
            purpose: PickerPurpose::Screenshot,
            types: ALL,
            multiple: true,
            persist: PersistMode::Persistent,
            remember: true,
            preselect: vec![output("DP-1"), toplevel("a")],
            ..PickerSpec::default()
        };
        let (mut picker, _) = shown(spec, monitors(2), vec![window("a")]);
        assert_eq!(picker.selected, [output("DP-1")], "the first preselect only");
        click(&mut picker, &toplevel("a"), ms(10));
        assert_eq!(picker.selected, [toplevel("a")], "a click replaces the selection");
        let frame = picker.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        assert!(shows(&frame, strings::SCREENSHOT_HEADING));
        assert!(shows(&frame, &strings::screenshot_body(None)));
        assert_eq!(texts(&frame, SHARE), [strings::TAKE_SCREENSHOT]);
        assert!(texts(&frame, REMEMBER).is_empty(), "no Remember switch");
        assert_eq!(texts(&frame, CURSOR), [strings::SHOW_CURSOR]);
        // Its confirm button is wider than Share, for its label, and ends the footer as Share does
        // (enabled or not: its body, inside its rings).
        let body = |frame: &Frame, id: WidgetId| {
            let fills = frame.prims.iter().filter_map(|prim| match prim {
                Prim::Fill { key, rect, .. } if key.0 == id => Some(*rect),
                _ => None,
            });
            fills.min_by_key(|rect| rect.size.w).expect("a button")
        };
        let screencast = self::picker(ALL, false, monitors(2), vec![window("a")]);
        let share = screencast.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        let (take, share) = (body(&frame, SHARE), body(&share, SHARE));
        assert!(take.size.w > share.size.w, "{take:?} {share:?}");
        assert_eq!(take.loc.x + take.size.w, share.loc.x + share.size.w);
        // Enter on a tile takes the screenshot of it once the guard is over; never remembered.
        match picker.activate(tile_id(&output("DP-1")), Activation::Enter, GUARD) {
            Reaction::Answer(Outcome::Picker(PickerOutcome::Share { sources, remember, .. })) => {
                assert_eq!(sources, [(output("DP-1"), None)]);
                assert!(!remember);
            }
            other => panic!("{other:?}"),
        }
        for host in HOSTS {
            check_layout(
                &picker,
                &WidgetState::default(),
                host.into(),
                &format!("screenshot on {host:?}"),
            );
        }
    }

    /// Asserts what every layout of the picker must hold, for `what`, and returns it.
    fn check_layout(picker: &ScreencastPicker, state: &WidgetState, host: Size<i32, Logical>, what: &str) -> Frame {
        let theme = theme();
        let frame = picker.layout(&theme, state, host);
        let bounds = frame.bounds();
        assert!(
            frame.size.w <= host.w && frame.size.h <= host.h,
            "{what}: card {:?}",
            frame.size
        );
        // Everything is in the card; what scrolls shows only through its viewport.
        for prim in &frame.prims {
            match prim.clip() {
                Some(clip) => assert!(bounds.contains_rect(clip), "{what}: clip {clip:?}"),
                None => assert!(bounds.contains_rect(prim.rect()), "{what}: {prim:?} leaves the card"),
            }
        }
        // The pointer never has two widgets under it; the keyboard reaches all of them.
        for (i, a) in frame.hits.iter().enumerate() {
            assert!(bounds.contains_rect(a.rect), "{what}: {a:?}");
            for b in &frame.hits[i + 1..] {
                assert!(!a.rect.overlaps(b.rect), "{what}: {a:?} and {b:?} overlap");
            }
            assert!(frame.stop_of(a.id).is_some(), "{what}: {a:?} has no focus stop");
        }
        // No focus ring covers another widget.
        for (i, a) in frame.stops.iter().enumerate() {
            for b in frame.stops[i + 1..].iter().filter(|b| b.scroll == a.scroll) {
                assert!(
                    !grow(a.rect, RING_REACH).overlaps(b.rect),
                    "{what}: the ring of {a:?} covers {b:?}"
                );
            }
        }
        let mut keys = HashSet::new();
        for prim in frame.prims.iter().filter(|prim| matches!(prim, Prim::Fill { .. })) {
            assert!(keys.insert(prim.key()), "{what}: {prim:?} shares its key");
        }
        // Every tile, in order, in the list and in the tiles' group; then the rest.
        let tiles: Vec<WidgetId> = picker.offered().iter().map(tile_id).collect();
        let stops: Vec<WidgetId> = frame
            .stops
            .iter()
            .filter(|stop| stop.group == Some(TILES) && stop.scroll == Some(LIST))
            .map(|stop| stop.id)
            .collect();
        assert_eq!(stops, tiles, "{what}");
        assert!(
            frame.stop_of(CANCEL).is_some() && frame.stop_of(CURSOR).is_some(),
            "{what}"
        );
        assert_eq!(frame, picker.layout(&theme, state, host), "{what}: not a pure function");
        frame
    }

    /// Output sizes from a large monitor down to a 1280x720 laptop at scale 2.
    const HOSTS: [(i32, i32); 6] = [
        (1920, 1080),
        (1707, 960),
        (2560, 1440),
        (1366, 768),
        (1280, 720),
        (640, 360),
    ];

    #[test]
    fn the_picker_is_laid_out_inside_its_card() {
        let many: Vec<WindowEntry> = (0..20).map(|i| window(&format!("w{i}"))).collect();
        let cases = [
            ("one monitor", SourceType::Monitor, 1, Vec::new(), PersistMode::None),
            ("two and windows", ALL, 2, many[..3].to_vec(), PersistMode::Persistent),
            ("three, no window", ALL, 3, Vec::new(), PersistMode::Transient),
            ("many windows", ALL, 2, many.clone(), PersistMode::Persistent),
            (
                "windows only",
                SourceType::Window,
                2,
                many[..5].to_vec(),
                PersistMode::None,
            ),
        ];
        for (name, types, outputs, windows, persist) in cases {
            for host in HOSTS {
                let host = Size::from(host);
                let spec = PickerSpec {
                    types,
                    multiple: true,
                    persist,
                    preselect: vec![output("DP-1"), toplevel("w1")],
                    ..PickerSpec::default()
                };
                let (mut picker, mut state) = shown(spec, monitors(outputs), windows.clone());
                picker.tick(GUARD);
                let what = format!("{name} on {host:?}");
                let frame = check_layout(&picker, &state, host, &what);
                assert!(frame.stop_of(SHARE).is_some(), "{what}: something is selected");
                // Scrolled to the end, with the focus ring showing.
                state.scroll.insert(LIST, 100_000);
                state.focus_visible = true;
                check_layout(&picker, &state, host, &format!("{what}, scrolled"));
            }
        }
    }

    #[test]
    fn the_card_fits_its_tiles_and_scrolls_what_does_not_fit() {
        let theme = theme();
        let layout = |outputs, windows: usize, host: (i32, i32)| {
            let windows = (0..windows).map(|i| window(&format!("w{i}"))).collect();
            let picker = picker(ALL, true, monitors(outputs), windows);
            picker.layout(&theme, &WidgetState::default(), host.into())
        };
        let tiles_in_first_row = |frame: &Frame| {
            let y = frame.stops[0].rect.loc.y;
            let first_row = |stop: &&FocusStop| stop.group == Some(TILES) && stop.rect.loc.y == y;
            frame.stops.iter().filter(first_row).count()
        };
        // One monitor: not a card as wide as the screen, but wide enough for its footer.
        let frame = layout(1, 0, (1920, 1080));
        assert_eq!(frame.size.w, WIDE_CARD);
        assert_eq!(frame.scrolls[0].max_offset(), 0);
        // Three monitors and "All monitors" side by side, left to right as laid out.
        let frame = layout(3, 0, (1920, 1080));
        assert_eq!(frame.size.w, MAX_CARD);
        assert_eq!(tiles_in_first_row(&frame), 4);
        let xs: Vec<i32> = frame.stops[..4].iter().map(|stop| stop.rect.loc.x).collect();
        assert!(xs.windows(2).all(|pair| pair[0] < pair[1]), "{xs:?}");
        // Many windows: the list scrolls, header and footer stay.
        let frame = layout(2, 30, (1920, 1080));
        assert!(frame.size.h <= 1080 - 2 * SCREEN_MARGIN);
        assert!(frame.scrolls[0].max_offset() > 0);
        // Two monitors, "All monitors" and many windows: the card as wide as a row of windows,
        // the screens widened to end where the windows do.
        let frame = layout(2, 14, (1920, 1080));
        assert_eq!(frame.size.w, 4 * NORMAL_TILES.window + 3 * GAP + 2 * PAD);
        // (within the pixels a division into columns leaves over)
        for index in [2, 6] {
            let end = frame.stops[index].rect.loc.x + frame.stops[index].rect.size.w;
            assert!(
                (0..3).contains(&(frame.size.w - PAD - end)),
                "tile {index} ends at {end}"
            );
        }
        assert!(frame.stops[0].rect.size.w > NORMAL_TILES.monitor);
        // A small output: compact tiles, more to a row; a narrow one: the footer in two rows.
        let frame = layout(3, 0, (640, 360));
        let width = frame.stops[0].rect.size.w;
        assert!(
            (COMPACT_TILES.monitor..NORMAL_TILES.monitor).contains(&width),
            "{width}"
        );
        assert_eq!(tiles_in_first_row(&frame), 3);
        let footer_in_two_rows = |host: (i32, i32)| {
            let spec = PickerSpec {
                persist: PersistMode::Persistent,
                ..PickerSpec::default()
            };
            let (picker, _) = shown(spec, monitors(1), Vec::new());
            let frame = picker.layout(&theme, &WidgetState::default(), host.into());
            let [cursor, cancel] = [CURSOR, CANCEL].map(|id| frame.stop_of(id).unwrap().rect);
            cursor.loc.y + cursor.size.h <= cancel.loc.y
        };
        assert!(footer_in_two_rows((640, 360)));
        assert!(!footer_in_two_rows((1920, 1080)));
        // Portrait monitors get square picture slots (the shape is kept within 1:1 and 3.6:1),
        // and the tiles of a row share the tallest slot.
        let slot = |sizes: &[(i32, i32)]| {
            let outputs: Vec<_> = sizes.iter().map(|(w, h)| monitor("DP-1", *w, *h)).collect();
            monitor_slot(NORMAL_TILES.monitor, &outputs)
        };
        assert_eq!(slot(&[(1440, 2560)]), 220);
        assert_eq!(slot(&[(1920, 1080)]), 124);
        assert_eq!(slot(&[(5120, 1440)]), 62);
        assert_eq!(slot(&[(10240, 1440)]), 61);
        assert_eq!(slot(&[(5120, 1440), (1920, 1080)]), 124);
        assert_eq!(slot(&[]), 124);
        assert_eq!(
            (window_slot(NORMAL_TILES.window), window_slot(COMPACT_TILES.window)),
            (116, 81)
        );
    }

    #[test]
    fn tiles_show_names_and_placeholder_pictures() {
        let theme = theme();
        let mut untitled = window("b");
        untitled.title = String::new();
        let mut nameless = window("c");
        (nameless.title, nameless.app, nameless.icon) = (String::new(), String::new(), IconSource::default());
        let windows = vec![window("a"), untitled, nameless];
        let picker = picker(ALL, false, monitors(2), windows);
        let frame = picker.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        let icons = |id: WidgetId| {
            let icon = |prim: &&Prim| matches!(prim, Prim::Icon { key, .. } if key.0 == id);
            frame.prims.iter().filter(icon).count()
        };
        // Monitors: the EDID name, and connector, mode and scale; "All monitors" lists them.
        assert_eq!(
            texts(&frame, tile_id(&output("DP-1"))),
            ["Monitor DP-1", "DP-1 · 2560×1440 · 100%"]
        );
        assert_eq!(
            texts(&frame, tile_id(&SourceKey::AllOutputs)),
            [strings::ALL_MONITORS, "DP-1 + HDMI-A-1"]
        );
        // Windows: the title beside the icon, the application under it.
        let a = tile_id(&toplevel("a"));
        assert_eq!(texts(&frame, a), ["Window a", "Foot"]);
        assert_eq!(icons(a), 1);
        assert_eq!(texts(&frame, tile_id(&toplevel("b"))), ["Foot", "Foot"]);
        let c = tile_id(&toplevel("c"));
        assert_eq!(texts(&frame, c), [strings::UNTITLED]);
        assert_eq!(icons(c), 0, "nothing to draw an icon from");
        // Every tile has a picture slot under its own key, and shows its placeholder.
        let slots: Vec<(ThumbKey, Glyph)> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Thumb {
                    source, placeholder, ..
                } => Some((*source, *placeholder)),
                _ => None,
            })
            .collect();
        let keys: Vec<ThumbKey> = picker.offered().iter().map(thumb_key).collect();
        assert_eq!(slots.iter().map(|(key, _)| *key).collect::<Vec<_>>(), keys);
        assert_eq!(slots[0].1, Glyph::Monitor);
        assert_eq!(slots[2].1, Glyph::Monitor, "All monitors");
        assert_eq!(slots[3].1, Glyph::Window);
        assert!(slots.iter().all(|(key, _)| picker.thumbnail(*key, None).is_none()));
        // The heading says what may be shared; an unknown application is "An application".
        assert!(shows(&frame, strings::picker_heading(true, true)));
        assert!(shows(&frame, &strings::picker_body(None)));

        // Monitors only: no window section.
        let monitors_only = self::picker(SourceType::Monitor, false, monitors(1), Vec::new());
        let frame = monitors_only.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        assert!(shows(&frame, &strings::SCREENS.to_uppercase()));
        assert!(!shows(&frame, &strings::WINDOWS.to_uppercase()));
        assert!(!shows(&frame, strings::NO_WINDOWS));
        assert!(shows(&frame, strings::picker_heading(true, false)));
        // Windows allowed but none open.
        let none_open = self::picker(ALL, false, monitors(1), Vec::new());
        let frame = none_open.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        assert!(shows(&frame, strings::NO_WINDOWS));
        // A named application.
        let app = AppInfo {
            name: Some("Firefox".into()),
            icon: IconSource::default(),
        };
        let named = ScreencastPicker::new(PickerSpec::default(), app);
        let frame = named.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        assert!(shows(&frame, &strings::picker_body(Some("Firefox"))));
    }

    #[test]
    fn only_tiles_in_view_and_a_row_around_them_get_pictures() {
        let theme = theme();
        let windows = (0..24).map(|i| window(&format!("w{i}"))).collect();
        let picker = picker(ALL, true, monitors(2), windows);
        let host = Size::from((1920, 1080));
        // The slots that get a thumbnail at scale 1.5, checked against the frame: every picture
        // that shows has one, and none is further from the list's viewport than its tile is
        // high.
        let slots_at = |offset: i32| {
            let mut state = WidgetState::default();
            state.scroll.insert(LIST, offset);
            let frame = picker.layout(&theme, &state, host);
            let slots = thumbs::in_view(&frame, 1.5);
            for prim in &frame.prims {
                let Prim::Thumb {
                    key,
                    rect,
                    source,
                    clip: Some(viewport),
                    ..
                } = prim
                else {
                    continue;
                };
                let slot = slots.iter().find(|slot| slot.key == *source);
                if rect.overlaps(*viewport) {
                    assert!(slot.is_some(), "{source:?} shows at {offset}");
                }
                let tile = frame.stop_of(key.0).expect("a tile").rect;
                let (top, bottom) = (viewport.loc.y, viewport.loc.y + viewport.size.h);
                let away = (tile.loc.y - bottom).max(top - (tile.loc.y + tile.size.h)).max(0);
                assert_eq!(slot.is_some(), away < tile.size.h, "{source:?} at {offset}");
                if let Some(slot) = slot {
                    let pixels = rect.size.to_f64().to_physical(1.5).to_i32_round();
                    assert_eq!(slot.size, pixels);
                }
            }
            slots.iter().map(|slot| slot.key).collect::<Vec<_>>()
        };
        // At the top: the monitors and the first windows, not the last.
        let top = slots_at(0);
        assert_eq!(top[0], thumb_key(&output("DP-1")));
        assert!(top.contains(&thumb_key(&SourceKey::AllOutputs)));
        assert!(!top.contains(&thumb_key(&toplevel("w23"))));
        assert!(top.len() < picker.offered().len());
        // At the end: the last windows, not the monitors.
        let end = slots_at(100_000);
        assert!(!end.contains(&thumb_key(&output("DP-1"))));
        assert_eq!(end.last(), Some(&thumb_key(&toplevel("w23"))));
    }

    #[test]
    fn arrows_walk_the_tiles_in_reading_order() {
        let theme = theme();
        let windows = (0..6).map(|i| window(&format!("w{i}"))).collect();
        let (picker, _) = shown(
            PickerSpec {
                types: ALL,
                ..PickerSpec::default()
            },
            monitors(2),
            windows,
        );
        let frame = picker.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        let go = |from: &SourceKey, direction| nav::spatial(&frame.stops, Some(tile_id(from)), direction);
        // From "All monitors", the end of the first row, Right goes to the first window, not to
        // the buttons; from the last window it stays.
        assert_eq!(
            go(&SourceKey::AllOutputs, nav::Direction::Right),
            Some(tile_id(&toplevel("w0")))
        );
        assert_eq!(
            go(&toplevel("w0"), nav::Direction::Left),
            Some(tile_id(&SourceKey::AllOutputs))
        );
        assert_eq!(go(&toplevel("w5"), nav::Direction::Right), None);
        // Down from the last row reaches the footer.
        let down = go(&toplevel("w5"), nav::Direction::Down);
        assert!([CURSOR, REMEMBER, CANCEL, SHARE].map(Some).contains(&down), "{down:?}");
    }
}
