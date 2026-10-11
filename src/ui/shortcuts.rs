//! The global shortcuts dialog: which keys an application gets as global shortcuts, when the
//! portal asks the user (`skarn_shortcuts_dialog_v1`).
//!
//! # What it shows
//!
//! The portal describes the dialog ([`ShortcutsSpec`]): the application, whether it asks for
//! shortcuts (bind mode: the user allows them) or the user changes the ones it has (configure
//! mode: the user saves them), and one row per shortcut in the order the portal added them:
//! what the shortcut does, the trigger the application suggests, the one the user gave it
//! before, and whether the application asks for it for the first time (a "NEW" badge). A row
//! shows its trigger on a chip as keyboards label keys (`Ctrl+Alt+R`), or "Not assigned".
//!
//! A row starts with the trigger the user gave it before, even when that is someone else's now
//! (the row then says whose); else with the application's suggestion, when that is a trigger an
//! application may have ([`Chord::is_safe`]) and nobody has it, the dialog's other rows
//! included; else unassigned.
//!
//! # Assigning a trigger
//!
//! Activating a chip (a click, Enter or Space) makes its row wait for a shortcut: the chip says
//! "Press a shortcut…" and shows the modifiers held as they go down and up ("Super+Shift+…").
//! The first other key makes the trigger with the modifiers held: the chord a key binding would
//! match ([`Chord::matches`]), the layout's latin key in lower case, so what the user pressed is
//! what will fire. A chord that could type text, without Super, Ctrl or Alt on a key that types,
//! is refused with the hint "Add Super, Ctrl or Alt", and the row waits on. Esc stops waiting and
//! leaves the trigger as it was; Backspace and Delete leave the row unassigned, as they do on a
//! row with the keyboard focus that does not wait.
//!
//! While a row waits every key is its, Tab and Enter included, but those that work whatever a
//! dialog does: switching virtual terminals and the `exit` and `vt` bindings ([`crate::input`]).
//! Skarn's other bindings and other applications' shortcuts can be pressed, then, and the row
//! says who has them; no global shortcut fires while a dialog is up.
//!
//! # Clashes
//!
//! A trigger that is someone else's is shown under its row in the danger colour, and Allow
//! (Save) does not work while any row has one:
//!
//! * a virtual terminal switch: "Switches to virtual terminal 2";
//! * a `[binds]` entry, by what it does in the config's words: "Used by Skarn: reload-config";
//! * another application's shortcut: "Used by Firefox: mute";
//! * another row of the dialog: "Also used for Toggle stream".
//!
//! The shortcuts of the rows are no clash where the application has them already: what the
//! dialog answers replaces them. Its other shortcuts, which another of its sessions bound, stay,
//! and clash as another application's do ("Used by OBS Studio: stream"). What Skarn and the
//! applications have ([`Taken`]) is read when the dialog appears and at every tick, so a config
//! reload or another application's new shortcut shows within a tick.
//!
//! # The answer
//!
//! Allow (Save) answers the trigger of every row in order, unassigned rows included
//! ([`ShortcutsOutcome::Done`]), and never in the first half second after the dialog appeared
//! ([`GUARD`], as the picker's Share). Esc and Cancel cancel (`dismissed`). The dialog registers
//! nothing itself: the portal stores the answer and registers the grabs.
//!
//! An application has one shortcuts dialog up or waiting at a time, as it has one picker
//! ([`Dialog::one_per_app`]): one that asked again for every dismissal would otherwise queue
//! dialogs that come up the moment the user dismissed the one before.

use std::time::Duration;

use skarn_protocols::portal::v1::server::skarn_shortcuts_dialog_v1::{CancelReason, Mode};
use smithay::{
    input::keyboard::{Keysym, ModifiersState},
    reexports::wayland_server::backend::ObjectId,
    utils::{Logical, Size},
};
use tracing::debug;

use super::{
    kit::{
        inset, rect, row_end, widget_id,
        widgets::{
            badge, button, card, chip, label, scroll_view, separator, ButtonKind, ChipState, Ctx, BUTTON_HEIGHT,
        },
        Align, Column, Frame, Rect, TextStyle, Theme, WidgetId, WidgetState,
    },
    picker::{AppInfo, GUARD},
    strings, Activation, Dialog, Modal, ModalOwner, Outcome, Reaction, ShortcutsOutcome, UiKey,
};
use crate::{
    config::{keysym_to_lower, parse_chord, Chord, Keybind},
    decor::buttons::Glyph,
    portal::shortcuts::{Conflict, GrabObject, ShortcutGrabs},
    state::Skarn,
};

// ---- what the portal asks for ---------------------------------------------------------------

/// One row the portal added (`add_shortcut`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowSpec {
    /// The application's id of the shortcut, which the answer names the row by.
    pub id: String,
    /// What the shortcut does.
    pub description: String,
    /// The trigger the application suggests, spelled as it spells it (`CTRL+ALT+r`).
    pub preferred: Option<String>,
    /// The trigger the user gave the shortcut before, in Skarn's canonical form.
    pub current: Option<String>,
    /// The application asks for the shortcut for the first time.
    pub new: bool,
}

/// What the portal asked the shortcuts dialog for (`create_shortcuts_dialog` and its rows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutsSpec {
    /// The application the shortcuts are for, as xdg-desktop-portal names it (`""` for one that
    /// is not sandboxed).
    pub app_id: String,
    /// Its name, when the portal knows it.
    pub app_name: String,
    /// The window it asks from, which only chooses the output the dialog goes on.
    pub parent_window: String,
    /// Allow new shortcuts, or save changed ones.
    pub mode: Mode,
    /// The rows, in order.
    pub rows: Vec<RowSpec>,
}

impl Default for ShortcutsSpec {
    fn default() -> Self {
        ShortcutsSpec {
            app_id: String::new(),
            app_name: String::new(),
            parent_window: String::new(),
            mode: Mode::Bind,
            rows: Vec::new(),
        }
    }
}

// ---- who has which chord --------------------------------------------------------------------

/// Who else has a row's trigger, which keeps the dialog from being confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Clash {
    /// Skarn switches to this virtual terminal with it.
    VtSwitch(i32),
    /// One of Skarn's key bindings, by what it does in the config's words.
    Skarn(String),
    /// Another application's shortcut, or one of the application's own that is none of the
    /// rows: the application's name (`None` when it is not known) and its id of the shortcut.
    App { app: Option<String>, shortcut: String },
    /// Another row of the dialog, by what it does.
    Row(String),
}

impl Clash {
    /// What the row says about it.
    fn text(&self) -> String {
        match self {
            Clash::VtSwitch(vt) => strings::switches_vt(*vt),
            Clash::Skarn(action) => strings::used_by_skarn(action),
            Clash::App { app, shortcut } => strings::used_by_app(app.as_deref(), shortcut),
            Clash::Row(description) => strings::also_used_for(description),
        }
    }
}

/// The chords that are someone else's as the dialog last read them ([`taken`]), with who has
/// each: Skarn's key bindings and the other applications' shortcuts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Taken(Vec<(Chord, Clash)>);

impl Taken {
    /// Who has `chord`: a virtual terminal switch, which is Skarn's without a binding, or what
    /// has it among the chords taken.
    pub fn clash(&self, chord: &Chord) -> Option<Clash> {
        if let Some(vt) = chord.vt_switch() {
            return Some(Clash::VtSwitch(vt));
        }
        self.0
            .iter()
            .find(|(taken, _)| taken == chord)
            .map(|(_, clash)| clash.clone())
    }
}

/// What a shortcuts dialog for the application `app_id` must not assign: the chords of `binds`
/// and of the active `grabs` but those of `app_id` for the dialog's `rows` (by shortcut id), each
/// with what [`ShortcutGrabs::conflict`] says has it. `app_name` names an application by its id,
/// when it can; an application without a name is called by its id, one without an id is "another
/// application".
///
/// A chord conflicts only with a virtual terminal switch or with one of these, so the list and
/// [`Chord::vt_switch`] ([`Taken::clash`]) answer for every chord a row can get.
pub fn taken<G: GrabObject>(
    grabs: &ShortcutGrabs<G>,
    binds: &[Keybind],
    app_id: &str,
    rows: &[&str],
    mut app_name: impl FnMut(&str) -> Option<String>,
) -> Taken {
    let chords = binds
        .iter()
        .map(Keybind::chord)
        .chain(grabs.iter().filter(|grab| grab.active).map(|grab| grab.chord))
        .chain(grabs.client_chords().map(|client| client.chord));
    let mut taken: Vec<(Chord, Clash)> = Vec::new();
    for chord in chords {
        if taken.iter().any(|(known, _)| *known == chord) {
            continue;
        }
        let clash = match grabs.conflict(&chord, binds, app_id, rows) {
            None => continue,
            Some(Conflict::VtSwitch) => Clash::VtSwitch(chord.vt_switch().unwrap_or_default()),
            Some(Conflict::Skarn(action)) => Clash::Skarn(action),
            Some(Conflict::App {
                app_id: owner,
                shortcut_id,
            }) => Clash::App {
                app: (!owner.is_empty()).then(|| app_name(&owner).unwrap_or(owner)),
                shortcut: shortcut_id,
            },
        };
        taken.push((chord, clash));
    }
    Taken(taken)
}

/// `trigger` as a chord an application may have: `None` when there is none, when it is no
/// chord, or when it is one that could type text.
fn usable(trigger: Option<&str>) -> Option<Chord> {
    let trigger = trigger?.trim();
    if trigger.is_empty() {
        return None;
    }
    match parse_chord(trigger) {
        Ok(chord) if chord.is_safe() => Some(chord),
        Ok(_) => {
            debug!(trigger, "a shortcut's trigger could type text; left out");
            None
        }
        Err(err) => {
            debug!(trigger, "a shortcut's trigger is left out: {err}");
            None
        }
    }
}

/// The four modifiers of `mods` a chord tells apart: Super, Ctrl, Alt, Shift.
fn held(mods: &ModifiersState) -> [bool; 4] {
    [mods.logo, mods.ctrl, mods.alt, mods.shift]
}

/// The chord a key press makes: the modifiers held and the key as [`Chord::matches`] reads it
/// (the layout-independent latin keysym, in lower case). `None` for a key without a keysym.
fn captured_chord(key: &UiKey) -> Option<Chord> {
    let keysym = keysym_to_lower(key.raw_latin.unwrap_or(key.modified));
    let [logo, ctrl, alt, shift] = held(&key.mods);
    (keysym != Keysym::NoSymbol).then_some(Chord {
        logo,
        ctrl,
        alt,
        shift,
        keysym,
    })
}

// ---- the dialog -----------------------------------------------------------------------------

const CANCEL: WidgetId = widget_id("button/cancel");
const CONFIRM: WidgetId = widget_id("button/confirm");
const LIST: WidgetId = widget_id("list");
const HEADER_ICON_ID: WidgetId = widget_id("header/icon");
const RULE: WidgetId = widget_id("footer/rule");

/// The id of the chip of row `index`.
pub fn chip_id(index: usize) -> WidgetId {
    widget_id(&format!("chip/{index}"))
}

/// One row of the dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    id: String,
    description: String,
    new: bool,
    /// What the application suggests, when an application may have it.
    preferred: Option<Chord>,
    /// What the user gave the shortcut before, when an application may still have it.
    current: Option<Chord>,
    /// The trigger the row has now.
    trigger: Option<Chord>,
    /// Who else has it.
    clash: Option<Clash>,
}

/// A row waiting for its new trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Capture {
    row: usize,
    /// The modifiers held ([`held`]).
    held: [bool; 4],
    /// A chord that could type text was pressed: the row shows the hint.
    refused: bool,
}

/// What a row says under itself.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Note {
    /// Who else has its trigger.
    Clash(String),
    /// The chord pressed could type text.
    Hint,
}

/// The global shortcuts dialog (see the module documentation).
#[derive(Clone, Debug)]
pub struct ShortcutsDialog {
    /// The application the shortcuts are for: its own shortcuts are no clash.
    app_id: String,
    mode: Mode,
    app: AppInfo,
    rows: Vec<Row>,
    /// What Skarn and the other applications have.
    taken: Taken,
    /// The row waiting for a shortcut.
    capture: Option<Capture>,
    /// When it appeared.
    shown_at: Option<Duration>,
    /// [`GUARD`] has passed since, as the last tick saw it.
    armed: bool,
    /// The rows got their first triggers, with the first model.
    started: bool,
}

impl ShortcutsDialog {
    /// A dialog for `spec`, asked for by `app`. Its rows get their first triggers with the first
    /// [`ShortcutsDialog::update`] (or [`Dialog::refresh`]), which says what is taken.
    pub fn new(spec: ShortcutsSpec, app: AppInfo) -> ShortcutsDialog {
        let rows = spec
            .rows
            .into_iter()
            .map(|row| Row {
                preferred: usable(row.preferred.as_deref()),
                current: usable(row.current.as_deref()),
                id: row.id,
                description: row.description,
                new: row.new,
                trigger: None,
                clash: None,
            })
            .collect();
        ShortcutsDialog {
            app_id: spec.app_id,
            mode: spec.mode,
            app,
            rows,
            taken: Taken::default(),
            capture: None,
            shown_at: None,
            armed: false,
            started: false,
        }
    }

    /// Brings what is taken up to date. The first time the rows get their first triggers (see
    /// the module documentation). Returns whether anything changed.
    pub fn update(&mut self, taken: Taken) -> bool {
        let first = !self.started;
        let changed = first || taken != self.taken;
        self.taken = taken;
        if first {
            self.started = true;
            self.start();
        }
        if changed {
            self.find_clashes();
        }
        changed
    }

    /// The first triggers: the ones the user gave before, then the application's suggestions
    /// that are free.
    fn start(&mut self) {
        for row in &mut self.rows {
            row.trigger = row.current;
        }
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            let Some(preferred) = row.preferred.filter(|_| row.trigger.is_none()) else {
                continue;
            };
            let free =
                self.taken.clash(&preferred).is_none() && !self.rows.iter().any(|row| row.trigger == Some(preferred));
            if free {
                self.rows[index].trigger = Some(preferred);
            }
        }
    }

    /// Who else has the trigger of each row.
    fn find_clashes(&mut self) {
        let clashes: Vec<Option<Clash>> = (0..self.rows.len()).map(|index| self.clash_of(index)).collect();
        for (row, clash) in self.rows.iter_mut().zip(clashes) {
            row.clash = clash;
        }
    }

    /// Who else has the trigger of row `index`: Skarn or another application, else another row.
    fn clash_of(&self, index: usize) -> Option<Clash> {
        let trigger = self.rows[index].trigger?;
        self.taken.clash(&trigger).or_else(|| {
            self.rows
                .iter()
                .enumerate()
                .find(|(other, row)| *other != index && row.trigger == Some(trigger))
                .map(|(_, row)| Clash::Row(row.description.clone()))
        })
    }

    /// Row `index` gets `trigger` (`None`: unassigned).
    fn assign(&mut self, index: usize, trigger: Option<Chord>) {
        self.rows[index].trigger = trigger;
        self.find_clashes();
    }

    /// The row whose chip is `id`.
    fn row_of(&self, id: WidgetId) -> Option<usize> {
        (0..self.rows.len()).find(|index| chip_id(*index) == id)
    }

    /// Whether the dialog is for changing the shortcuts (Save) rather than allowing them.
    fn configure(&self) -> bool {
        self.mode == Mode::Configure
    }

    /// Whether any row's trigger is someone else's.
    fn clashes(&self) -> bool {
        self.rows.iter().any(|row| row.clash.is_some())
    }

    /// Whether Allow (Save) works at `now`: no row clashes and the dialog has been up for
    /// [`GUARD`].
    fn can_confirm(&self, now: Duration) -> bool {
        !self.clashes() && self.shown_at.is_some_and(|shown| now >= shown + GUARD)
    }

    /// Whether Allow (Save) is drawn enabled: as [`ShortcutsDialog::can_confirm`], at the last
    /// tick.
    fn confirm_enabled(&self) -> bool {
        self.armed && !self.clashes()
    }

    /// The answer Allow (Save) gives: every row's trigger, in order.
    fn answer(&self) -> Outcome {
        let rows = self.rows.iter().map(|row| (row.id.clone(), row.trigger)).collect();
        Outcome::Shortcuts(ShortcutsOutcome::Done(rows))
    }

    /// What the chip of row `index` shows, and how.
    fn chip(&self, index: usize) -> (String, ChipState) {
        let row = &self.rows[index];
        match (self.capture.filter(|capture| capture.row == index), row.trigger) {
            (Some(Capture { held, .. }), _) if held.contains(&true) => {
                let [logo, ctrl, alt, shift] = held;
                (strings::modifiers_held(logo, ctrl, alt, shift), ChipState::Capturing)
            }
            (Some(_), _) => (strings::PRESS_SHORTCUT.to_owned(), ChipState::Capturing),
            (None, Some(trigger)) if row.clash.is_some() => (trigger.describe(), ChipState::Conflict),
            (None, Some(trigger)) => (trigger.describe(), ChipState::Normal),
            (None, None) => (strings::NOT_ASSIGNED.to_owned(), ChipState::Empty),
        }
    }

    /// What row `index` says under itself: the hint while it waits after a chord that could
    /// type, else who else has its trigger.
    fn note(&self, index: usize) -> Option<Note> {
        if self
            .capture
            .is_some_and(|capture| capture.row == index && capture.refused)
        {
            return Some(Note::Hint);
        }
        self.rows[index].clash.as_ref().map(|clash| Note::Clash(clash.text()))
    }
}

impl Dialog for ShortcutsDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        layout(self, theme, state, host)
    }

    /// Starts the guard, and gives the first row's chip the focus.
    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.shown_at = Some(now);
        self.armed = false;
        state.focused = (!self.rows.is_empty()).then(|| chip_id(0));
    }

    /// Starts the guard again: Allow (Save) waits as long as when the dialog appeared.
    fn reshown(&mut self, now: Duration) -> bool {
        self.shown_at = Some(now);
        std::mem::replace(&mut self.armed, false)
    }

    /// An application has one shortcuts dialog up or waiting at a time, whichever its mode (see
    /// [`super::Ui::enqueue`]); applications the portal could not name are not told apart.
    fn one_per_app(&self) -> Option<&str> {
        Some(self.app_id.trim()).filter(|app_id| !app_id.is_empty())
    }

    /// While a row waits, every key is its (see the module documentation); otherwise Backspace
    /// and Delete leave the row with the focus unassigned.
    fn key(&mut self, key: &UiKey, state: &mut WidgetState, _now: Duration) -> Reaction {
        let plain = !held(&key.mods).contains(&true);
        let erase = plain && matches!(key.modified, Keysym::BackSpace | Keysym::Delete | Keysym::KP_Delete);
        let Some(capture) = self.capture else {
            return match state.focused.and_then(|id| self.row_of(id)) {
                Some(index) if erase => {
                    self.assign(index, None);
                    Reaction::Changed
                }
                _ => Reaction::Ignored,
            };
        };
        let modifier = key.modified.is_modifier_key() || key.raw_latin.is_some_and(|sym| sym.is_modifier_key());
        if modifier {
            self.capture = Some(Capture {
                held: held(&key.mods),
                ..capture
            });
        } else if plain && key.modified == Keysym::Escape {
            self.capture = None;
        } else if erase {
            self.capture = None;
            self.assign(capture.row, None);
        } else {
            match captured_chord(key) {
                Some(chord) if chord.is_safe() => {
                    self.capture = None;
                    self.assign(capture.row, Some(chord));
                }
                Some(_) => {
                    self.capture = Some(Capture {
                        held: held(&key.mods),
                        refused: true,
                        ..capture
                    });
                }
                // A key without a keysym makes no trigger: the row waits on.
                None => {}
            }
        }
        Reaction::Changed
    }

    /// The chip of a row waiting for a shortcut follows the modifiers held.
    fn modifiers_changed(&mut self, mods: &ModifiersState) -> bool {
        let Some(capture) = self.capture else {
            return false;
        };
        let changed = capture.held != held(mods);
        self.capture = Some(Capture {
            held: held(mods),
            ..capture
        });
        changed
    }

    /// A chip makes its row wait for a shortcut (and another stop waiting); Allow (Save)
    /// answers once it works; Cancel cancels.
    fn activate(&mut self, id: WidgetId, _how: Activation, now: Duration) -> Reaction {
        match id {
            CANCEL => Reaction::Answer(Outcome::Shortcuts(ShortcutsOutcome::Cancel(CancelReason::Dismissed))),
            CONFIRM if self.can_confirm(now) => {
                self.capture = None;
                Reaction::Answer(self.answer())
            }
            _ => match self.row_of(id) {
                Some(row) if !self.capture.is_some_and(|capture| capture.row == row) => {
                    self.capture = Some(Capture {
                        row,
                        held: [false; 4],
                        refused: false,
                    });
                    Reaction::Changed
                }
                _ => Reaction::Ignored,
            },
        }
    }

    /// Reads what Skarn and the applications have now.
    fn refresh(&mut self, skarn: &mut Skarn) -> bool {
        let rows: Vec<&str> = self.rows.iter().map(|row| row.id.as_str()).collect();
        let taken = skarn.shortcuts_taken(&self.app_id, &rows);
        self.update(taken)
    }

    /// Enables Allow (Save) once [`GUARD`] has passed.
    fn tick(&mut self, now: Duration) -> bool {
        let due = self.shown_at.is_some_and(|shown| now >= shown + GUARD);
        let changed = due && !self.armed;
        self.armed |= due;
        changed
    }
}

// ---- layout ---------------------------------------------------------------------------------

/// Padding inside the card.
const PAD: i32 = 24;
/// Space between the parts of the dialog.
const GAP: i32 = 16;
/// Room inside the list's viewport around the rows, where the chips' rings go.
const MARGIN: i32 = 8;
/// The header: the application's icon beside the heading and one line.
const HEADER: i32 = 48;
/// The size of the application's icon in the header.
const HEADER_ICON: i32 = 40;
/// The card keeps this far from the edges of its output.
const SCREEN_MARGIN: i32 = 32;
/// The card's width, and the least it gets on a narrow output.
const CARD: i32 = 560;
const NARROW_CARD: i32 = 360;
/// What the list shows at least, scrolling, on an output too low for all of it.
const MIN_LIST: i32 = 120;
/// A row's height, without the line under it.
const ROW: i32 = 44;
/// The size of a row's chip.
const CHIP: (i32, i32) = (180, 32);
/// The size of the "NEW" badge.
const BADGE: (i32, i32) = (44, 20);
/// Space under the line under a row.
const NOTE_GAP: i32 = 4;
/// Space between the warning sign and the text of a clash.
const NOTE_GLYPH_GAP: i32 = 6;
/// The footer's buttons.
const BUTTON_WIDTH: i32 = 96;
const BUTTON_GAP: i32 = 8;

/// Lays the dialog out for an output of logical size `host`: the header, the rows (which
/// scroll when the output is too low for them) and the footer with the buttons.
fn layout(dialog: &ShortcutsDialog, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
    let ctx = Ctx { theme, state };
    let card_w = (host.w - 2 * SCREEN_MARGIN).clamp(NARROW_CARD, CARD).min(host.w);
    let content_w = card_w - 2 * PAD;

    // The rows, each with its line under it if it has one, and room for rings around them.
    let note_h = theme.line(TextStyle::Caption);
    let notes: Vec<Option<Note>> = (0..dialog.rows.len()).map(|index| dialog.note(index)).collect();
    let rows_h: i32 = notes
        .iter()
        .map(|note| ROW + note.as_ref().map_or(0, |_| note_h + NOTE_GAP))
        .sum();
    let content_h = MARGIN + rows_h + MARGIN;

    // Header, gap, list, gap, rule, gap, buttons; the list gets what the output leaves.
    let chrome = PAD + HEADER + GAP + GAP + 1 + GAP + BUTTON_HEIGHT + PAD;
    let card_h = (chrome + content_h)
        .min(host.h - 2 * SCREEN_MARGIN)
        .max(chrome + MIN_LIST.min(content_h))
        .min(host.h);

    let mut frame = Frame::new((card_w, card_h).into());
    let bounds = frame.bounds();
    card(&mut frame, &ctx, bounds);
    header(&mut frame, &ctx, dialog, content_w);

    let list_top = PAD + HEADER + GAP;
    let list_h = card_h - chrome;
    let viewport = rect(PAD - MARGIN, list_top, content_w + 2 * MARGIN, list_h);
    scroll_view(&mut frame, &ctx, LIST, viewport, content_h, |frame, top| {
        let mut column = Column::new(PAD, top + MARGIN, content_w);
        for (index, note) in notes.iter().enumerate() {
            row(frame, &ctx, dialog, index, column.take(ROW));
            if let Some(note) = note {
                let line = column.take(note_h + NOTE_GAP);
                note_line(
                    frame,
                    &ctx,
                    index,
                    note,
                    rect(line.loc.x, line.loc.y, line.size.w, note_h),
                );
            }
        }
    });

    let rule = list_top + list_h + GAP;
    separator(&mut frame, &ctx, RULE, rect(PAD, rule, content_w, 1));
    let buttons = row_end(
        rect(PAD, rule + 1 + GAP, content_w, BUTTON_HEIGHT),
        &[BUTTON_WIDTH, BUTTON_WIDTH],
        BUTTON_GAP,
    );
    button(
        &mut frame,
        &ctx,
        CANCEL,
        buttons[0],
        strings::CANCEL,
        ButtonKind::Secondary,
        true,
    );
    button(
        &mut frame,
        &ctx,
        CONFIRM,
        buttons[1],
        strings::shortcuts_confirm(dialog.configure()),
        ButtonKind::Primary,
        dialog.confirm_enabled(),
    );
    frame
}

/// The header: the application's icon (a window without one), the heading by the mode and who
/// asks, and what global shortcuts are.
fn header(frame: &mut Frame, ctx: &Ctx<'_>, dialog: &ShortcutsDialog, content_w: i32) {
    let theme = ctx.theme;
    let icon = rect(PAD, PAD + 4, HEADER_ICON, HEADER_ICON);
    let has_icon =
        dialog.app.icon.name.is_some() || !dialog.app.icon.buffers.is_empty() || !dialog.app.icon.app_id.is_empty();
    if has_icon {
        frame.icon((HEADER_ICON_ID, 0), icon, &dialog.app.icon);
    } else {
        frame.glyph((HEADER_ICON_ID, 1), inset(icon, 4), Glyph::Window, theme.text_dim);
    }
    let heading = strings::shortcuts_heading(dialog.app.name.as_deref(), dialog.configure());
    let x = PAD + HEADER_ICON + GAP;
    let w = content_w - HEADER_ICON - GAP;
    let title_h = theme.line(TextStyle::Title);
    let title = rect(x, PAD, w, title_h);
    label(frame, ctx, title, &heading, TextStyle::Title, None, Align::Start);
    let line = rect(x, PAD + title_h + 4, w, theme.line(TextStyle::Body));
    let dim = Some(theme.text_dim);
    label(
        frame,
        ctx,
        line,
        strings::SHORTCUTS_BODY,
        TextStyle::Body,
        dim,
        Align::Start,
    );
}

/// Row `index` at `r`: what the shortcut does, the "NEW" badge, and the chip with its trigger at
/// the end.
fn row(frame: &mut Frame, ctx: &Ctx<'_>, dialog: &ShortcutsDialog, index: usize, r: Rect) {
    let row = &dialog.rows[index];
    let chip_rect = rect(
        r.loc.x + r.size.w - CHIP.0,
        r.loc.y + (ROW - CHIP.1) / 2,
        CHIP.0,
        CHIP.1,
    );
    let mut text_w = r.size.w - CHIP.0 - GAP;
    if row.new {
        let badge_rect = rect(
            chip_rect.loc.x - GAP - BADGE.0,
            r.loc.y + (ROW - BADGE.1) / 2,
            BADGE.0,
            BADGE.1,
        );
        let id = widget_id(&format!("badge/{index}"));
        badge(frame, ctx, id, badge_rect, &strings::NEW.to_uppercase());
        text_w -= BADGE.0 + GAP;
    }
    let text = rect(r.loc.x, r.loc.y, text_w.max(0), ROW);
    label(frame, ctx, text, &row.description, TextStyle::Body, None, Align::Start);
    let (trigger, state) = dialog.chip(index);
    chip(frame, ctx, chip_id(index), chip_rect, &trigger, state);
}

/// The line under row `index` at `r`: a clash in the danger colour after a warning sign, or the
/// hint, dimmed.
fn note_line(frame: &mut Frame, ctx: &Ctx<'_>, index: usize, note: &Note, r: Rect) {
    let theme = ctx.theme;
    let (text, colour) = match note {
        Note::Clash(text) => (text.as_str(), theme.danger),
        Note::Hint => (strings::ADD_MODIFIER, theme.text_dim),
    };
    let mut x = r.loc.x;
    if matches!(note, Note::Clash(_)) {
        let sign = rect(x, r.loc.y, r.size.h, r.size.h);
        frame.glyph((widget_id(&format!("note/{index}")), 0), sign, Glyph::Warning, colour);
        x += r.size.h + NOTE_GLYPH_GAP;
    }
    let text_rect = rect(x, r.loc.y, r.size.w - (x - r.loc.x), r.size.h);
    label(
        frame,
        ctx,
        text_rect,
        text,
        TextStyle::Caption,
        Some(colour),
        Align::Start,
    );
}

// ---- the compositor's side ------------------------------------------------------------------

impl Skarn {
    /// Shows the global shortcuts dialog the portal described as `spec` through its object
    /// `dialog` (the object's `show`): now, or after the dialogs before it. The answer goes back
    /// through [`Skarn::ui_answer`]. The window it was asked from only chooses its output: the
    /// dialog stays when that window closes.
    pub fn show_shortcuts_dialog(&mut self, dialog: ObjectId, spec: ShortcutsSpec) {
        let parent = self.resolve_parent_window(&spec.parent_window);
        let app = self.dialog_app(&spec.app_id, &spec.app_name, parent.as_ref());
        debug!(
            ?dialog,
            app_id = spec.app_id,
            app = app.name,
            mode = ?spec.mode,
            rows = spec.rows.len(),
            parent = parent.is_some(),
            "shortcuts dialog asked for"
        );
        let modal = ShortcutsDialog::new(spec, app);
        self.ui_open(Modal::new(modal), ModalOwner::Shortcuts(dialog), parent);
    }

    /// What a shortcuts dialog for the application `app_id` with the shortcuts `rows` must not
    /// assign ([`taken`]), the applications named as their `.desktop` files name them.
    fn shortcuts_taken(&mut self, app_id: &str, rows: &[&str]) -> Taken {
        let Skarn {
            portal,
            binds,
            decorations,
            ..
        } = self;
        taken(&portal.grabs, binds, app_id, rows, |id| decorations.app_name(id))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use skarn_protocols::portal::v1::server::skarn_shortcut_v1::RejectReason;
    use smithay::input::keyboard::Keycode;

    use super::*;
    use crate::{
        config::{parse_keybind, Action, Command},
        decor::{DecorationsConfig, IconSource},
        ui::kit::{grow, widgets::RING_REACH, Prim},
    };

    const ZERO: Duration = Duration::ZERO;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    fn chord(trigger: &str) -> Chord {
        parse_chord(trigger).unwrap()
    }

    /// A grab of another application's, which sends nothing.
    #[derive(Debug)]
    struct Grab(u32);

    impl GrabObject for Grab {
        type Id = u32;

        fn grab_id(&self) -> u32 {
            self.0
        }

        fn send_activated(&self, _time: Duration) {}

        fn send_deactivated(&self, _time: Duration) {}

        fn send_rejected(&self, _reason: RejectReason) {}
    }

    const OBS: &str = "com.obsproject.Studio";

    /// Skarn's bindings and applications' shortcuts: `Super+Shift+R` reloads the config,
    /// `Super+Return` starts a terminal, Firefox has `Ctrl+Alt+M` as "mute", an application
    /// that is not sandboxed `Ctrl+Alt+P` as "pause", OBS itself `Ctrl+Alt+S` as "stream"; as a
    /// dialog for `app_id` with the shortcuts `rows` reads them.
    fn taken_for(app_id: &str, rows: &[&str]) -> Taken {
        let binds = vec![
            parse_keybind("Super+Shift+R", Action::ReloadConfig {}).unwrap(),
            parse_keybind("Super+Return", Action::spawn(Command::Shell("kitty".into()))).unwrap(),
        ];
        let mut grabs = ShortcutGrabs::default();
        grabs.add(
            Grab(1),
            "org.mozilla.firefox".into(),
            "mute".into(),
            chord("Ctrl+Alt+m"),
        );
        grabs.add(Grab(2), String::new(), "pause".into(), chord("Ctrl+Alt+p"));
        grabs.add(Grab(3), OBS.into(), "stream".into(), chord("Ctrl+Alt+s"));
        let name = |app_id: &str| (app_id == "org.mozilla.firefox").then(|| "Firefox".to_owned());
        taken(&grabs, &binds, app_id, rows, name)
    }

    /// A row `id` doing `description`, suggesting `preferred`, given `current` before.
    fn spec_row(id: &str, preferred: Option<&str>, current: Option<&str>, new: bool) -> RowSpec {
        RowSpec {
            id: id.into(),
            description: format!("Do {id}"),
            preferred: preferred.map(Into::into),
            current: current.map(Into::into),
            new,
        }
    }

    /// OBS's dialog in `mode` with `rows`, given what is taken and shown at 0.
    fn dialog(mode: Mode, rows: Vec<RowSpec>) -> (ShortcutsDialog, WidgetState) {
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let spec = ShortcutsSpec {
            app_id: OBS.into(),
            mode,
            rows,
            ..ShortcutsSpec::default()
        };
        let app = AppInfo {
            name: Some("OBS Studio".into()),
            icon: IconSource::default(),
        };
        let mut dialog = ShortcutsDialog::new(spec, app);
        assert!(dialog.update(taken_for(OBS, &ids)), "the first model is a change");
        assert!(!dialog.update(taken_for(OBS, &ids)), "the same one is not");
        let mut state = WidgetState::default();
        dialog.shown(&mut state, ZERO);
        (dialog, state)
    }

    /// The triggers of the rows, as people read them.
    fn triggers(dialog: &ShortcutsDialog) -> Vec<Option<String>> {
        dialog
            .rows
            .iter()
            .map(|row| row.trigger.map(|t| t.describe()))
            .collect()
    }

    /// A press of `keysym` with `mods` (Super, Ctrl, Alt, Shift) held.
    fn key(keysym: Keysym, [logo, ctrl, alt, shift]: [bool; 4]) -> UiKey {
        UiKey {
            keycode: Keycode::new(38),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods: ModifiersState {
                logo,
                ctrl,
                alt,
                shift,
                ..ModifiersState::default()
            },
        }
    }

    const NONE: [bool; 4] = [false; 4];
    const SUPER: [bool; 4] = [true, false, false, false];
    const CTRL: [bool; 4] = [false, true, false, false];
    const CTRL_ALT: [bool; 4] = [false, true, true, false];

    /// Presses `keysym` with `mods` in `dialog`.
    fn press(dialog: &mut ShortcutsDialog, state: &mut WidgetState, keysym: Keysym, mods: [bool; 4]) -> Reaction {
        dialog.key(&key(keysym, mods), state, ms(100))
    }

    /// Activates the chip of row `index` with Enter.
    fn wait(dialog: &mut ShortcutsDialog, index: usize) -> Reaction {
        dialog.activate(chip_id(index), Activation::Enter, ms(100))
    }

    /// The answer, if `reaction` is one.
    fn answered(reaction: Reaction) -> Option<ShortcutsOutcome> {
        match reaction {
            Reaction::Answer(Outcome::Shortcuts(outcome)) => Some(outcome),
            _ => None,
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
    fn taken_names_what_has_each_chord() {
        let taken = taken_for(OBS, &["stream", "record"]);
        let clash = |trigger: &str| taken.clash(&chord(trigger));
        assert_eq!(clash("LOGO+SHIFT+r"), Some(Clash::Skarn("reload-config".into())));
        assert_eq!(clash("Super+Return"), Some(Clash::Skarn("spawn kitty".into())));
        // The exit binding every config has.
        assert_eq!(clash("Super+Shift+E"), None, "not in these binds");
        assert_eq!(
            clash("CTRL+ALT+m"),
            Some(Clash::App {
                app: Some("Firefox".into()),
                shortcut: "mute".into()
            })
        );
        assert_eq!(
            clash("Ctrl+Alt+p"),
            Some(Clash::App {
                app: None,
                shortcut: "pause".into()
            }),
            "an application without an id is another application"
        );
        // Virtual terminals are Skarn's without a binding.
        assert_eq!(clash("Ctrl+Alt+F2"), Some(Clash::VtSwitch(2)));
        assert_eq!(clash("XF86Switch_VT_7"), Some(Clash::VtSwitch(7)));
        // The application's shortcut of a row does not clash (the answer replaces it), nor does a
        // free chord.
        assert_eq!(clash("Ctrl+Alt+s"), None);
        assert_eq!(clash("Ctrl+Alt+r"), None);
        // Its shortcut of another session, which is none of the rows, does.
        assert_eq!(
            taken_for(OBS, &["record"]).clash(&chord("Ctrl+Alt+s")),
            Some(Clash::App {
                app: Some(OBS.into()),
                shortcut: "stream".into()
            })
        );
        // For another application, OBS's shortcut is one; an application without a name goes
        // by its id.
        assert_eq!(
            taken_for("org.example.App", &["stream"]).clash(&chord("Ctrl+Alt+s")),
            Some(Clash::App {
                app: Some(OBS.into()),
                shortcut: "stream".into()
            })
        );
        // And for the application without an id, its own shortcut is no clash when it is a row.
        assert_eq!(taken_for("", &["pause"]).clash(&chord("Ctrl+Alt+p")), None);
        assert_eq!(
            taken_for("", &["mute"]).clash(&chord("Ctrl+Alt+p")),
            Some(Clash::App {
                app: None,
                shortcut: "pause".into()
            })
        );

        assert_eq!(Clash::VtSwitch(2).text(), "Switches to virtual terminal 2");
        assert_eq!(
            Clash::Skarn("reload-config".into()).text(),
            "Used by Skarn: reload-config"
        );
        let firefox = Clash::App {
            app: Some("Firefox".into()),
            shortcut: "mute".into(),
        };
        assert_eq!(firefox.text(), "Used by Firefox: mute");
        assert_eq!(Clash::Row("Toggle stream".into()).text(), "Also used for Toggle stream");
    }

    #[test]
    fn rows_start_with_the_trigger_given_before_else_a_free_suggestion() {
        let rows = vec![
            // Suggested and free.
            spec_row("record", Some("CTRL+ALT+r"), None, true),
            // Given before: kept, even though Skarn has it now.
            spec_row("reload", Some("Ctrl+Alt+x"), Some("Super+Shift+r"), false),
            // Suggestions someone has: another application, Skarn, a terminal switch.
            spec_row("mute", Some("Ctrl+Alt+M"), None, true),
            spec_row("terminal", Some("LOGO+Return"), None, true),
            spec_row("switch", Some("Ctrl+Alt+F3"), None, true),
            // Suggestions that are no trigger or could type text, and nothing at all.
            spec_row("typing", Some("Shift+a"), Some("a"), true),
            spec_row("invalid", Some("CTRL+NUM+KP_1"), Some(""), true),
            spec_row("none", None, None, false),
            // The application's own shortcut is no clash; a suggestion a row has already is.
            spec_row("stream", Some("Ctrl+Alt+s"), None, false),
            spec_row("record-too", Some("Ctrl+Alt+r"), None, false),
            // A suggestion given to an earlier row before.
            spec_row("early", Some("F13"), None, false),
            spec_row("before", None, Some("F13"), false),
        ];
        let (dialog, state) = dialog(Mode::Bind, rows);
        assert_eq!(
            triggers(&dialog),
            [
                Some("Ctrl+Alt+R".into()),
                Some("Super+Shift+R".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                Some("Ctrl+Alt+S".into()),
                None,
                None,
                Some("F13".into()),
            ]
        );
        let clashes: Vec<Option<Clash>> = dialog.rows.iter().map(|row| row.clash.clone()).collect();
        assert_eq!(clashes[1], Some(Clash::Skarn("reload-config".into())));
        assert_eq!(clashes.iter().flatten().count(), 1);
        assert_eq!(state.focused, Some(chip_id(0)), "the first row has the focus");
        assert!(!state.focus_visible);
    }

    #[test]
    fn a_modifier_key_is_no_trigger_to_start_with() {
        // Suggested or given before: a grab on a modifier key would swallow every press of it.
        let rows = vec![
            spec_row("ctrl", Some("CTRL+Control_L"), None, true),
            spec_row("alt", Some("ALT+Alt_L"), None, true),
            spec_row("super", Some("LOGO+Super_L"), None, true),
            spec_row("group", Some("ALT+SHIFT+Shift_L"), None, true),
            spec_row("level3", None, Some("Ctrl+ISO_Level3_Shift"), false),
            // One given before that cannot be leaves the suggestion.
            spec_row("caps", Some("Ctrl+Alt+r"), Some("Ctrl+Caps_Lock"), false),
        ];
        let (dialog, _) = dialog(Mode::Bind, rows);
        assert_eq!(
            triggers(&dialog),
            [None, None, None, None, None, Some("Ctrl+Alt+R".into())]
        );
    }

    #[test]
    fn the_applications_shortcuts_of_other_sessions_clash() {
        // OBS has Ctrl+Alt+S as "stream", from another of its sessions: this dialog, whose one
        // row is "record", does not replace it, so Skarn would refuse the chord as taken.
        let (mut dialog, mut state) = dialog(Mode::Bind, vec![spec_row("record", Some("Ctrl+Alt+s"), None, true)]);
        assert_eq!(triggers(&dialog), [None], "the suggestion is taken");
        wait(&mut dialog, 0);
        press(&mut dialog, &mut state, Keysym::s, CTRL_ALT);
        assert_eq!(triggers(&dialog), [Some("Ctrl+Alt+S".into())]);
        assert_eq!(
            dialog.rows[0].clash,
            Some(Clash::App {
                app: Some(OBS.into()),
                shortcut: "stream".into()
            })
        );
        assert!(!dialog.can_confirm(ms(10_000)));
    }

    #[test]
    fn a_waiting_row_shows_the_modifiers_held_and_takes_the_next_key() {
        let (mut dialog, mut state) = dialog(Mode::Bind, vec![spec_row("record", Some("Ctrl+Alt+r"), None, true)]);
        assert_eq!(dialog.chip(0), ("Ctrl+Alt+R".into(), ChipState::Normal));
        assert!(matches!(wait(&mut dialog, 0), Reaction::Changed));
        assert_eq!(dialog.chip(0), (strings::PRESS_SHORTCUT.into(), ChipState::Capturing));
        // Activated again while it waits, nothing changes.
        assert!(matches!(wait(&mut dialog, 0), Reaction::Ignored));

        // Super goes down, then Shift; Shift comes up.
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::Super_L, SUPER),
            Reaction::Changed
        ));
        assert_eq!(dialog.chip(0).0, "Super+…");
        let super_shift = [true, false, false, true];
        press(&mut dialog, &mut state, Keysym::Shift_R, super_shift);
        assert_eq!(dialog.chip(0).0, "Super+Shift+…");
        let released = ModifiersState {
            logo: true,
            ..ModifiersState::default()
        };
        assert!(dialog.modifiers_changed(&released));
        assert!(!dialog.modifiers_changed(&released), "no change");
        assert_eq!(dialog.chip(0).0, "Super+…");
        // Caps Lock is no modifier of a chord.
        let locked = ModifiersState {
            caps_lock: true,
            ..released
        };
        assert!(!dialog.modifiers_changed(&locked));

        // The key: the trigger is set and the row stops waiting. A key pressed through Shift
        // counts as its latin key, lower case.
        let mut t = key(Keysym::T, super_shift);
        t.raw_latin = Some(Keysym::t);
        assert!(matches!(dialog.key(&t, &mut state, ms(100)), Reaction::Changed));
        assert_eq!(dialog.chip(0), ("Super+Shift+T".into(), ChipState::Normal));
        assert_eq!(dialog.rows[0].trigger, Some(chord("Super+Shift+t")));
        assert_eq!(dialog.capture, None);
        // Not waiting, the row cares for its modifiers no more, and keys are the manager's.
        assert!(!dialog.modifiers_changed(&ModifiersState::default()));
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::Tab, NONE),
            Reaction::Ignored
        ));
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::Escape, NONE),
            Reaction::Ignored
        ));
    }

    #[test]
    fn a_chord_that_could_type_is_refused_with_a_hint() {
        let (mut dialog, mut state) = dialog(Mode::Bind, vec![spec_row("record", None, None, true)]);
        let theme = theme();
        let host = Size::from((1920, 1080));
        wait(&mut dialog, 0);
        // Letters, with Shift or without, and the keys the manager would navigate with: every
        // key is the row's while it waits.
        for (keysym, mods) in [
            (Keysym::a, NONE),
            (Keysym::Tab, NONE),
            (Keysym::Return, NONE),
            (Keysym::space, NONE),
            (Keysym::Down, NONE),
            (Keysym::A, [false, false, false, true]),
        ] {
            let reaction = press(&mut dialog, &mut state, keysym, mods);
            assert!(matches!(reaction, Reaction::Changed), "{keysym:?}");
            assert!(dialog
                .capture
                .is_some_and(|capture| capture.row == 0 && capture.refused));
        }
        assert_eq!(dialog.rows[0].trigger, None);
        let frame = dialog.layout(&theme, &state, host);
        assert!(shows(&frame, strings::ADD_MODIFIER));
        assert_eq!(texts(&frame, chip_id(0)), ["Shift+…"], "Shift is still held");
        // A key without a keysym makes nothing.
        let mut nothing = key(Keysym::NoSymbol, CTRL);
        nothing.raw_latin = None;
        dialog.key(&nothing, &mut state, ms(100));
        assert!(dialog.capture.is_some());
        // Keys that type nothing need no modifier; the hint goes with the wait.
        press(&mut dialog, &mut state, Keysym::Print, NONE);
        assert_eq!(triggers(&dialog), [Some("Print".into())]);
        let frame = dialog.layout(&theme, &state, host);
        assert!(!shows(&frame, strings::ADD_MODIFIER));
    }

    #[test]
    fn esc_keeps_the_trigger_and_backspace_leaves_the_row_unassigned() {
        let rows = vec![
            spec_row("record", Some("Ctrl+Alt+r"), None, true),
            spec_row("talk", Some("Ctrl+Alt+t"), None, true),
            spec_row("pause", None, Some("Super+p"), false),
        ];
        let (mut dialog, mut state) = dialog(Mode::Bind, rows);
        // Esc: the row stops waiting, its trigger as it was.
        wait(&mut dialog, 0);
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::Escape, NONE),
            Reaction::Changed
        ));
        assert_eq!(dialog.capture, None);
        assert_eq!(triggers(&dialog)[0], Some("Ctrl+Alt+R".into()));
        // Backspace: unassigned. Delete too, on the focused row that does not wait.
        wait(&mut dialog, 0);
        press(&mut dialog, &mut state, Keysym::BackSpace, NONE);
        assert_eq!(dialog.capture, None);
        assert_eq!(triggers(&dialog)[0], None);
        state.focused = Some(chip_id(1));
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::Delete, NONE),
            Reaction::Changed
        ));
        assert_eq!(triggers(&dialog)[1], None);
        // With a modifier they are chords like any other.
        wait(&mut dialog, 2);
        press(&mut dialog, &mut state, Keysym::Escape, CTRL);
        assert_eq!(triggers(&dialog)[2], Some("Ctrl+Escape".into()));
        wait(&mut dialog, 2);
        press(&mut dialog, &mut state, Keysym::BackSpace, SUPER);
        assert_eq!(triggers(&dialog)[2], Some("Super+BackSpace".into()));
        // Backspace with the focus on no row, or with Ctrl, is not the dialog's.
        state.focused = Some(CANCEL);
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::BackSpace, NONE),
            Reaction::Ignored
        ));
        state.focused = Some(chip_id(2));
        assert!(matches!(
            press(&mut dialog, &mut state, Keysym::BackSpace, CTRL),
            Reaction::Ignored
        ));
        assert_eq!(triggers(&dialog)[2], Some("Super+BackSpace".into()));
    }

    #[test]
    fn clashes_say_who_has_the_trigger_and_block_allow() {
        let rows = vec![
            spec_row("record", Some("Ctrl+Alt+r"), None, true),
            spec_row("talk", None, None, true),
        ];
        let (mut dialog, mut state) = dialog(Mode::Bind, rows);
        dialog.tick(GUARD);
        let theme = theme();
        let host = Size::from((1920, 1080));
        let confirm_works = |dialog: &mut ShortcutsDialog| {
            let frame = dialog.layout(&theme, &WidgetState::default(), host);
            let enabled = frame.stop_of(CONFIRM).is_some();
            assert_eq!(enabled, frame.hits.iter().any(|hit| hit.id == CONFIRM));
            let reaction = dialog.activate(CONFIRM, Activation::Enter, ms(1000));
            assert_eq!(enabled, !matches!(reaction, Reaction::Ignored));
            enabled
        };
        assert!(confirm_works(&mut dialog.clone()));

        // Each of Skarn's and the other applications' chords shows who has it.
        let cases = [
            (Keysym::r, [true, false, false, true], "Used by Skarn: reload-config"),
            (Keysym::Return, SUPER, "Used by Skarn: spawn kitty"),
            (Keysym::m, CTRL_ALT, "Used by Firefox: mute"),
            (Keysym::p, CTRL_ALT, "Used by another application: pause"),
            (Keysym::F4, CTRL_ALT, "Switches to virtual terminal 4"),
        ];
        for (keysym, mods, text) in cases {
            wait(&mut dialog, 1);
            press(&mut dialog, &mut state, keysym, mods);
            assert_eq!(dialog.capture, None);
            assert_eq!(dialog.chip(1).1, ChipState::Conflict, "{text}");
            let frame = dialog.layout(&theme, &state, host);
            assert!(shows(&frame, text), "{text}");
            assert!(!confirm_works(&mut dialog.clone()), "{text}");
        }
        // Another row's trigger: both rows say so.
        wait(&mut dialog, 1);
        press(&mut dialog, &mut state, Keysym::r, CTRL_ALT);
        assert_eq!(dialog.rows[0].clash, Some(Clash::Row("Do talk".into())));
        assert_eq!(dialog.rows[1].clash, Some(Clash::Row("Do record".into())));
        assert!(!confirm_works(&mut dialog.clone()));
        // Cleared, both are free again, and Allow works.
        state.focused = Some(chip_id(0));
        press(&mut dialog, &mut state, Keysym::BackSpace, NONE);
        assert!(dialog.rows.iter().all(|row| row.clash.is_none()));
        assert!(confirm_works(&mut dialog));

        // What is taken changes under a row (a config reload): it clashes at once.
        let (mut dialog, _) = self::dialog(Mode::Bind, vec![spec_row("record", Some("Ctrl+Alt+r"), None, true)]);
        let mut taken = taken_for(OBS, &["record"]);
        taken.0.push((chord("Ctrl+Alt+r"), Clash::Skarn("cycle-window".into())));
        assert!(dialog.update(taken));
        assert_eq!(dialog.rows[0].clash, Some(Clash::Skarn("cycle-window".into())));
        assert_eq!(
            triggers(&dialog),
            [Some("Ctrl+Alt+R".into())],
            "the row keeps its trigger"
        );
    }

    #[test]
    fn allow_waits_for_the_guard_and_answers_every_row_in_order() {
        let rows = vec![
            spec_row("record", Some("Ctrl+Alt+r"), None, true),
            spec_row("talk", None, None, true),
            spec_row("pause", None, Some("Super+p"), false),
        ];
        let (mut dialog, mut state) = dialog(Mode::Bind, rows);
        wait(&mut dialog, 1);
        press(&mut dialog, &mut state, Keysym::t, CTRL_ALT);
        // Within the guard, Allow does nothing; neither is it drawn enabled before the tick.
        assert!(matches!(
            dialog.activate(CONFIRM, Activation::Enter, ms(499)),
            Reaction::Ignored
        ));
        assert!(!dialog.confirm_enabled());
        assert!(!dialog.tick(ms(499)));
        assert!(dialog.tick(ms(500)));
        assert!(!dialog.tick(ms(750)), "once");
        assert!(dialog.confirm_enabled());
        // A row waiting is let go of.
        wait(&mut dialog, 2);
        let click = Activation::Click { double: false };
        let outcome = answered(dialog.activate(CONFIRM, click, ms(500)));
        assert_eq!(
            outcome,
            Some(ShortcutsOutcome::Done(vec![
                ("record".into(), Some(chord("Ctrl+Alt+r"))),
                ("talk".into(), Some(chord("Ctrl+Alt+t"))),
                ("pause".into(), Some(chord("Super+p"))),
            ]))
        );
        assert_eq!(dialog.capture, None);
        // Cancel dismisses, at any time; Esc is the manager's (it dismisses too).
        assert_eq!(
            answered(dialog.activate(CANCEL, Activation::Space, ZERO)),
            Some(ShortcutsOutcome::Cancel(CancelReason::Dismissed))
        );
        // Something that is not a widget of the dialog does nothing.
        assert!(matches!(
            dialog.activate(chip_id(7), Activation::Enter, ZERO),
            Reaction::Ignored
        ));
        // The guard starts when the dialog is shown, not when it was asked for.
        dialog.shown(&mut WidgetState::default(), ms(10_000));
        assert!(!dialog.confirm_enabled());
        assert!(answered(dialog.activate(CONFIRM, click, ms(10_400))).is_none());
        assert!(answered(dialog.activate(CONFIRM, click, ms(10_500))).is_some());
        // Seen again (back from another virtual terminal, on another output): it waits again.
        assert!(dialog.tick(ms(10_500)));
        assert!(dialog.reshown(ms(20_000)), "Allow is drawn disabled again");
        assert!(!dialog.confirm_enabled());
        assert!(answered(dialog.activate(CONFIRM, click, ms(20_400))).is_none());
        assert!(!dialog.tick(ms(20_400)));
        assert!(dialog.tick(ms(20_500)));
        assert!(answered(dialog.activate(CONFIRM, click, ms(20_500))).is_some());
        assert!(dialog.reshown(ms(30_000)));
        assert!(!dialog.reshown(ms(30_100)), "not armed yet: nothing changes");
    }

    #[test]
    fn the_manager_gives_a_waiting_row_every_key_and_the_modifiers() {
        use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};

        use crate::ui::{RepeatInfo, Ui};

        let properties = PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        };
        let output = Output::new("TEST-1".into(), properties);
        let mode = OutputMode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        let (dialog, _) = dialog(Mode::Bind, vec![spec_row("record", None, None, true)]);
        let owner = ModalOwner::Shortcuts(ObjectId::null());
        let mut ui = Ui::default();
        ui.enqueue(Modal::new(dialog), owner.clone(), None);
        assert!(ui.apply_detached(Some(&output), ZERO).is_empty(), "shown");
        let repeat = RepeatInfo::new(600, 0);
        let chip = |ui: &Ui| {
            let active = ui.active.as_ref().expect("the dialog is up");
            let frame = active.entry.dialog.layout(&theme(), &active.state, (1920, 1080).into());
            texts(&frame, chip_id(0))
        };

        // Enter makes the row wait. Tab is the row's then, not a way to another widget; the
        // modifiers show as they go down and up.
        ui.key(&key(Keysym::Return, NONE), ms(100), repeat);
        ui.key(&key(Keysym::Tab, NONE), ms(110), repeat);
        assert_eq!(ui.widget_state().and_then(|state| state.focused), Some(chip_id(0)));
        ui.key(&key(Keysym::Super_L, SUPER), ms(120), repeat);
        assert_eq!(chip(&ui), ["Super+…"]);
        ui.modifiers_changed(&ModifiersState::default());
        assert_eq!(chip(&ui), [strings::PRESS_SHORTCUT]);
        // The first Esc ends the wait, the second closes the dialog.
        ui.key(&key(Keysym::Escape, NONE), ms(130), repeat);
        assert!(ui.apply_detached(Some(&output), ms(130)).is_empty());
        assert_eq!(chip(&ui), [strings::NOT_ASSIGNED]);
        ui.key(&key(Keysym::Escape, NONE), ms(140), repeat);
        let dismissed = Outcome::Shortcuts(ShortcutsOutcome::Cancel(CancelReason::Dismissed));
        assert_eq!(ui.apply_detached(Some(&output), ms(140)), [(owner, dismissed)]);
        assert!(!ui.is_modal());
    }

    #[test]
    fn a_click_on_another_chip_makes_that_row_wait() {
        let rows = vec![spec_row("record", None, None, true), spec_row("talk", None, None, true)];
        let (mut dialog, mut state) = dialog(Mode::Configure, rows);
        wait(&mut dialog, 0);
        press(&mut dialog, &mut state, Keysym::a, NONE);
        let click = Activation::Click { double: false };
        assert!(matches!(dialog.activate(chip_id(1), click, ZERO), Reaction::Changed));
        assert_eq!(
            dialog.capture,
            Some(Capture {
                row: 1,
                held: NONE,
                refused: false
            })
        );
        press(&mut dialog, &mut state, Keysym::F5, NONE);
        assert_eq!(triggers(&dialog), [None, Some("F5".into())]);
    }

    #[test]
    fn chords_are_captured_as_bindings_match_them() {
        // Through Shift: the latin key of the layout, lower case.
        let mut exclam = key(Keysym::exclam, [true, false, false, true]);
        exclam.raw_latin = Some(Keysym::_1);
        assert_eq!(captured_chord(&exclam), Some(chord("Super+Shift+1")));
        // A layout without a latin fallback: its own key, lower case.
        let mut ka = key(Keysym::Cyrillic_KA, [false, true, false, true]);
        ka.raw_latin = Some(Keysym::Cyrillic_KA);
        let captured = captured_chord(&ka).unwrap();
        assert_eq!(captured.keysym, Keysym::Cyrillic_ka);
        assert!(captured.matches(&ka.mods, ka.raw_latin, ka.modified));
        // No raw keysym: the modified one.
        let mut f13 = key(Keysym::F13, NONE);
        f13.raw_latin = None;
        assert_eq!(captured_chord(&f13), Some(chord("F13")));
        let mut nothing = key(Keysym::NoSymbol, SUPER);
        nothing.raw_latin = None;
        assert_eq!(captured_chord(&nothing), None);
        // Caps Lock and Num Lock are not part of it.
        let mut locked = key(Keysym::r, CTRL_ALT);
        (locked.mods.caps_lock, locked.mods.num_lock) = (true, true);
        assert_eq!(captured_chord(&locked), Some(chord("Ctrl+Alt+r")));
    }

    #[test]
    fn rows_show_their_description_badge_trigger_and_note() {
        let rows = vec![
            spec_row("record", Some("Ctrl+Alt+r"), None, true),
            spec_row("talk", None, None, false),
            spec_row("reload", None, Some("Super+Shift+r"), false),
        ];
        let (mut dialog, mut state) = dialog(Mode::Bind, rows);
        wait(&mut dialog, 1);
        press(&mut dialog, &mut state, Keysym::a, NONE);
        let theme = theme();
        let frame = dialog.layout(&theme, &state, (1920, 1080).into());
        assert!(shows(&frame, &strings::shortcuts_heading(Some("OBS Studio"), false)));
        assert!(shows(&frame, strings::SHORTCUTS_BODY));
        assert!(shows(&frame, "Do record") && shows(&frame, "Do talk"));
        assert_eq!(texts(&frame, widget_id("badge/0")), [strings::NEW.to_uppercase()]);
        assert!(texts(&frame, widget_id("badge/1")).is_empty());
        assert_eq!(texts(&frame, chip_id(0)), ["Ctrl+Alt+R"]);
        assert_eq!(texts(&frame, chip_id(1)), [strings::PRESS_SHORTCUT]);
        assert_eq!(texts(&frame, chip_id(2)), ["Super+Shift+R"]);
        assert!(shows(&frame, strings::ADD_MODIFIER));
        assert!(shows(&frame, "Used by Skarn: reload-config"));
        let signs = frame
            .prims
            .iter()
            .filter(|prim| {
                matches!(
                    prim,
                    Prim::Glyph {
                        glyph: Glyph::Warning,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(signs, 1, "a warning sign for the clash, none for the hint");
        assert_eq!(texts(&frame, CONFIRM), [strings::shortcuts_confirm(false)]);
        assert!(frame.stop_of(CONFIRM).is_none(), "the clash keeps Allow disabled");
        // The row waits no more: its chip says it has no trigger.
        press(&mut dialog, &mut state, Keysym::Escape, NONE);
        let frame = dialog.layout(&theme, &state, (1920, 1080).into());
        assert_eq!(texts(&frame, chip_id(1)), [strings::NOT_ASSIGNED]);
        assert!(!shows(&frame, strings::ADD_MODIFIER));

        // Configure mode, for an application nobody knows: Save, and a generic picture.
        let spec = ShortcutsSpec {
            mode: Mode::Configure,
            rows: vec![spec_row("record", None, None, false)],
            ..ShortcutsSpec::default()
        };
        let mut unknown = ShortcutsDialog::new(spec, AppInfo::default());
        unknown.update(Taken::default());
        let frame = unknown.layout(&theme, &WidgetState::default(), (1920, 1080).into());
        assert!(shows(&frame, &strings::shortcuts_heading(None, true)));
        assert_eq!(texts(&frame, CONFIRM), [strings::shortcuts_confirm(true)]);
        let glyph =
            |prim: &&Prim| matches!(prim, Prim::Glyph { key, glyph: Glyph::Window, .. } if key.0 == HEADER_ICON_ID);
        assert_eq!(frame.prims.iter().filter(glyph).count(), 1);
    }

    /// Asserts what every layout of the dialog must hold, for `what`, and returns it.
    fn check_layout(dialog: &ShortcutsDialog, state: &WidgetState, host: Size<i32, Logical>, what: &str) -> Frame {
        let theme = theme();
        let frame = dialog.layout(&theme, state, host);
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
        // Every chip, in order, in the list; then Cancel.
        let chips: Vec<WidgetId> = (0..dialog.rows.len()).map(chip_id).collect();
        let stops: Vec<WidgetId> = frame
            .stops
            .iter()
            .filter(|stop| stop.scroll == Some(LIST))
            .map(|stop| stop.id)
            .collect();
        assert_eq!(stops, chips, "{what}");
        assert!(frame.stop_of(CANCEL).is_some(), "{what}");
        assert_eq!(frame, dialog.layout(&theme, state, host), "{what}: not a pure function");
        frame
    }

    /// Output sizes from a large monitor down to a 1280x720 laptop at scale 2, and a sliver.
    const HOSTS: [(i32, i32); 7] = [
        (1920, 1080),
        (1707, 960),
        (2560, 1440),
        (1366, 768),
        (1280, 720),
        (640, 360),
        (400, 300),
    ];

    #[test]
    fn the_dialog_is_laid_out_inside_its_card() {
        let few = vec![
            spec_row("record", Some("Ctrl+Alt+r"), None, true),
            spec_row("reload", None, Some("Super+Shift+r"), false),
            spec_row("talk", None, None, true),
        ];
        let many: Vec<RowSpec> = (0..128)
            .map(|index| {
                spec_row(
                    &format!("row-{index}"),
                    Some(&format!("Ctrl+Alt+F{}", index % 24 + 1)),
                    None,
                    index % 3 == 0,
                )
            })
            .collect();
        for (name, rows) in [("few", few), ("many", many), ("none", Vec::new())] {
            for host in HOSTS {
                let host = Size::from(host);
                let (mut dialog, mut state) = dialog(Mode::Bind, rows.clone());
                dialog.tick(GUARD);
                let what = format!("{name} on {host:?}");
                let frame = check_layout(&dialog, &state, host, &what);
                if name == "many" {
                    assert!(frame.scrolls[0].max_offset() > 0, "{what}: the rows scroll");
                }
                // A row waiting with its hint, scrolled to the end, with the focus ring showing.
                if !rows.is_empty() {
                    wait(&mut dialog, rows.len() - 1);
                    press(&mut dialog, &mut state, Keysym::a, NONE);
                }
                state.scroll.insert(LIST, 100_000);
                state.focus_visible = true;
                check_layout(&dialog, &state, host, &format!("{what}, scrolled"));
            }
        }
        // The card is 560 wide where there is room, the rows 44 high, 63 with a line under
        // them.
        let rows = vec![
            spec_row("record", None, None, true),
            spec_row("reload", None, Some("Super+Shift+r"), false),
            spec_row("talk", None, None, true),
        ];
        let (dialog, state) = dialog(Mode::Bind, rows);
        let frame = dialog.layout(&theme(), &state, (1920, 1080).into());
        assert_eq!(frame.size.w, CARD);
        let ys: Vec<i32> = (0..3)
            .map(|index| frame.stop_of(chip_id(index)).unwrap().rect.loc.y)
            .collect();
        assert_eq!((ys[1] - ys[0], ys[2] - ys[1]), (ROW, ROW + 15 + NOTE_GAP));
    }
}
