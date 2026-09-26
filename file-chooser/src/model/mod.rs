//! The dialog's model: plain data and pure logic, without iced, threads or I/O beyond a few
//! file probes, so it is tested without a window (04 §7.1).
//!
//! Everything that happens to the dialog is a method call on [`Model`]: a key, a click, a batch
//! from the folder scan, an edit of a text input. The model changes its state and returns what
//! the dialog's glue has to do about it as [`Effect`]s: start a scan, move the keyboard focus,
//! scroll the list, or answer the request and end. The view draws what the accessors return.
//! The answer is only ever what the user confirmed (the default button, Enter, a double-click,
//! a prompt's button): a folder or name the request suggested is never returned on its own.
//!
//! The list is the folder's entries as the scanner found them, in `entries` and indexed by
//! [`EntryId`], and the sorted view of those the list shows. Which it shows depends on the mode
//! (04 §9.2): choosing files hides those the filter refuses, as GTK does, while choosing a
//! folder, or one to save several files into, shows every file dimmed, for context, and lets
//! the user choose folders only.
//!
//! The folder on show is watched while it is open (04 FC-11, [`crate::watch`]), and the list
//! follows what the watch reports without starting over ([`Model::entries_changed`]): an entry
//! that changed keeps its id, so the cursor, the selection and the rows in view stay with their
//! files. When the watch cannot say what changed, the folder is listed again quietly, the list
//! showing what it has until the new listing is complete ([`Model::folder_changed`]).

pub mod entry;
pub mod filter;
pub mod format;
pub mod fsprobe;
pub mod keys;
pub mod path;
pub mod save;
pub mod selection;
pub mod sort;

#[cfg(test)]
mod sessions;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use skarn_file_chooser::ipc::{Request, RequestKind, Response, Results};
use skarn_file_chooser::uri;
use unicode_segmentation::UnicodeSegmentation;

use self::entry::{Entry, EntryId};
use self::filter::{Choices, Filters};
use self::fsprobe::{FsProbe, Probe};
use self::keys::{KeyCode, KeyPress, Mods, TextFocus};
use self::path::{Candidate, CompletionQuery, Crumb, LocationError};
use self::save::Verdict;
use self::selection::{Extend, Selection, Step, TypeAhead};
use self::sort::{SortColumn, SortOrder};
use crate::mime::MimeDb;
use crate::places::Places;
use crate::scan::ScanError;
use crate::state_store::{AppMemory, WindowSize};
use crate::watch::{self, Change};

/// The height of a row of the list, in logical pixels: what the model scrolls by to keep the
/// cursor in view, and what the view draws (04 §8.1).
pub const ROW_HEIGHT: f32 = 28.0;

/// The window size the first dialog of all opens at (04 §8.1).
pub const DEFAULT_WINDOW_SIZE: WindowSize = WindowSize {
    width: 960,
    height: 640,
};

/// What the window has besides the list, roughly: the header, the list's column header and the
/// footer. It stands in for the list's height until the list has reported it.
const CHROME_HEIGHT: f32 = 220.0;

/// Two presses on one row within this time are a double-click (04 D12). The model counts them
/// itself: the list's rows are recycled as it scrolls, so a widget's own click state would
/// follow the widget rather than the file.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// How many folders back and forward remember each (04 §9.8).
const HISTORY_LIMIT: usize = 64;

/// The most completions the popup shows (04 §9.7).
pub const MAX_CANDIDATES: usize = 8;

/// The name a new folder starts with (04 §9.6).
const NEW_FOLDER_NAME: &str = "New Folder";

/// What the request asks the user to choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// OpenFile: files, or folders with `directory`; one, or any number with `multiple`.
    Open { multiple: bool, directory: bool },
    /// SaveFile: one file, by the name the user types.
    Save,
    /// SaveFiles: the folder to save `files` in, under these names.
    SaveFiles { files: Vec<OsString> },
}

impl Mode {
    /// The mode `request` asks for.
    pub fn of(request: &Request) -> Mode {
        let options = &request.options;
        match request.kind {
            RequestKind::OpenFile => Mode::Open {
                multiple: options.multiple.unwrap_or(false),
                directory: options.directory.unwrap_or(false),
            },
            RequestKind::SaveFile => Mode::Save,
            RequestKind::SaveFiles => Mode::SaveFiles {
                files: options
                    .files
                    .iter()
                    .flatten()
                    .map(|name| name.to_os_string())
                    .collect(),
            },
        }
    }

    /// The window title when the request has none.
    fn default_title(&self) -> &'static str {
        match self {
            Mode::Open {
                directory: false, ..
            } => "Open File",
            Mode::Open {
                directory: true, ..
            } => "Select Folder",
            Mode::Save => "Save File",
            Mode::SaveFiles { .. } => "Save Files",
        }
    }

    /// The default button's label when the request has none.
    fn default_accept_label(&self) -> &'static str {
        match self {
            Mode::Open {
                directory: false, ..
            } => "Open",
            Mode::Open {
                directory: true, ..
            } => "Select",
            Mode::Save | Mode::SaveFiles { .. } => "Save",
        }
    }

    fn multiple(&self) -> bool {
        matches!(self, Mode::Open { multiple: true, .. })
    }

    /// Whether files the filter refuses leave the list: when files are chosen. Choosing a
    /// folder shows them all, dimmed.
    fn filters_files(&self) -> bool {
        matches!(
            self,
            Mode::Open {
                directory: false,
                ..
            } | Mode::Save
        )
    }

    /// Whether the user can choose `entry`. The others are shown dimmed, never selected.
    fn selectable(&self, entry: &Entry) -> bool {
        self.filters_files() || entry.is_dir()
    }
}

/// What the model starts from besides the request.
pub struct Env {
    /// The user's home folder: `~` in typed paths, and the folder shown when nothing else is.
    pub home: PathBuf,
    /// The sidebar's places, whose devices also start the breadcrumbs.
    pub places: Places,
    /// The MIME database the filters test the scanned types against.
    pub mime: Arc<MimeDb>,
    /// The file system, as the model asks it when the user saves, types a location or makes a
    /// folder.
    pub fs: Box<dyn FsProbe>,
}

/// What the dialog's glue does for the model.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Watch `dir` (`watch::spawn`) in place of the folder watched before, and hand what the
    /// watch reports to [`Model::entries_changed`] and [`Model::folder_changed`]. It comes before
    /// the folder's scan, so that no change is missed once the scan has started.
    Watch { dir: PathBuf, generation: u64 },
    /// List `dir` (`scan::spawn`) and hand what the scan sends to [`Model::scan_batch`] and
    /// [`Model::scan_done`]. The scan before it is of no use any more and can be cancelled.
    StartScan { dir: PathBuf, generation: u64 },
    /// List the names in `dir` (`scan::spawn_names`) and hand them to [`Model::completions`].
    ListCompletions { dir: PathBuf, generation: u64 },
    /// Scroll the list so that `y` is at its top.
    ScrollTo { y: f32 },
    /// Give the text input the keyboard focus.
    Focus(Field),
    /// Take the keyboard focus from the text inputs, to the list: Tab out of an input, or a
    /// prompt coming up, whose Enter must reach the prompt rather than an input's submit.
    Unfocus,
    /// Select the graphemes `start..end` of the input's text; an empty range puts the text
    /// cursor there.
    Select(Field, usize, usize),
    /// Write `Response` and end the dialog. The model takes no input after it.
    Finish(Response),
}

/// The text inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The file name of a Save dialog.
    Name,
    /// The location entry (Ctrl+L), in every other dialog.
    Location,
    /// The name of a folder being made.
    NewFolder,
}

/// A question the dialog asks before it answers: the one way a file is ever replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// Save: a file of that name exists. Replace is only offered when it is `writable`.
    Overwrite { target: PathBuf, writable: bool },
    /// SaveFiles: files of the `names` at `conflicts` exist in `dir` already.
    SaveFilesConflict {
        dir: PathBuf,
        names: Vec<OsString>,
        conflicts: Vec<usize>,
    },
}

impl Prompt {
    /// The answer Enter gives, the prompt's default button. Replace for the one file of a Save
    /// dialog (D48): the user pressed Save once already, on a name they chose. Keep both when
    /// several files are at stake: their names came from the application, and replacing is
    /// the guess that loses data if it is wrong.
    pub fn default_answer(&self) -> PromptAnswer {
        match self {
            Prompt::Overwrite { .. } => PromptAnswer::Replace,
            Prompt::SaveFilesConflict { .. } => PromptAnswer::KeepBoth,
        }
    }
}

/// The buttons of a [`Prompt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptAnswer {
    Cancel,
    Replace,
    /// SaveFiles: save the conflicting files under new names.
    KeepBoth,
}

/// How far the folder on show is listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanState {
    /// The scan runs; the entries shown so far are there. The glue knows when it started, and
    /// the view shows "Loading…" only when it takes a while.
    Loading,
    Ready,
    /// The folder cannot be listed; what the list shows instead.
    Failed(ScanError),
}

/// The completion popup, as the view draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionView<'a> {
    /// The input the popup belongs to.
    pub field: Field,
    /// The candidates shown, at most [`MAX_CANDIDATES`].
    pub candidates: &'a [Candidate],
    /// The one Up and Down moved to, which Enter takes.
    pub highlight: Option<usize>,
}

/// What is open over the list besides it, at most one at a time (04 §7.4).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Overlay {
    None,
    /// The location entry, with its text.
    Location(String),
    /// The name of the folder being made.
    NewFolder(String),
    Prompt(Prompt),
}

/// A folder the user was in, for going back to it.
#[derive(Clone, Debug)]
struct Visit {
    dir: PathBuf,
    scroll_y: f32,
    /// The name of the entry the cursor was on.
    cursor: Option<OsString>,
}

/// What to do with the entries of the folder being scanned as they arrive: the cursor and the
/// selection to put back, by name, since ids are only known once the scan has found them.
#[derive(Debug, Default)]
struct Pending {
    cursor: Option<OsString>,
    selected: HashSet<OsString>,
    /// Where to scroll once the cursor's entry arrived: back to where the list was (history,
    /// a reload), or `None` to bring the entry into view.
    scroll_y: Option<f32>,
    /// Whether the cursor's entry arrived.
    found: bool,
}

impl Pending {
    /// Put the cursor on `name` and select it, in view.
    fn select(name: OsString) -> Pending {
        Pending {
            cursor: Some(name.clone()),
            selected: HashSet::from([name]),
            scroll_y: None,
            found: false,
        }
    }
}

/// The completion of the location entry or of a Save dialog's name.
#[derive(Clone, Debug)]
struct Completion {
    field: Field,
    query: CompletionQuery,
    /// Every name that completes the text; the popup shows the first [`MAX_CANDIDATES`].
    candidates: Vec<Candidate>,
    highlight: Option<usize>,
}

/// The names of a folder the completion asked for.
#[derive(Clone, Debug)]
struct Listing {
    dir: PathBuf,
    generation: u64,
    /// `None` until the lister answered.
    names: Option<Vec<(OsString, bool)>>,
}

/// The dialog's state.
pub struct Model {
    mode: Mode,
    title: String,
    accept_label: String,
    home: PathBuf,
    places: Places,
    fs: Box<dyn FsProbe>,
    filters: Filters,
    choices: Choices,

    /// The folder on show: absolute and normalised.
    cwd: PathBuf,
    /// Where the breadcrumbs end (see [`path::deepest`]).
    deepest: PathBuf,
    back: Vec<Visit>,
    forward: Vec<Visit>,

    /// The last generation handed to a scan or a completion listing.
    generation: u64,
    /// The generation of the scan of `cwd`: whatever another sends is stale.
    scan_generation: u64,
    scan: ScanState,
    /// The generation of the watch on `cwd`: whatever another reports is stale.
    watch_generation: u64,
    /// The entries of the scan under way when it lists the folder again quietly (see
    /// [`relist`](Self::relist)): the list goes on showing the entries it has meanwhile.
    relisted: Option<Vec<Entry>>,
    /// What the watch reported while the folder was being listed, by name: an entry as it is
    /// now, or `None` for one gone. Applied once the listing is complete, since the listing may
    /// have read those entries before the change or after it.
    held: HashMap<Box<OsStr>, Option<Entry>>,
    /// Whether the folder is to be listed again once the scan under way is done: the watch
    /// asked for it meanwhile.
    stale: bool,
    /// Whether a failure of the scan under way sends the dialog home: the first folder's only.
    fall_back_home: bool,
    /// Everything the scan of `cwd` found, at the index of its id.
    entries: Vec<Entry>,
    /// The entries the list shows, sorted.
    view: Vec<EntryId>,
    sort: SortOrder,
    show_hidden: bool,

    selection: Selection,
    /// Whether the cursor sits on the first row for want of another place: it stays there
    /// while batches arrive, until the user or a pending name moves it.
    auto_cursor: bool,
    pending: Pending,
    type_ahead: TypeAhead,
    /// The modifiers held, for clicks, which carry none.
    mods: Mods,
    last_press: Option<(EntryId, Instant)>,
    hovered: Option<EntryId>,

    /// A Save dialog's name, as the entry shows it.
    name: String,
    /// The bytes `name` stands for while the user has not edited it, when they differ from its
    /// text: the name of a file from the list, or the one the request suggested, that is not
    /// UTF-8 or holds characters the entry shows replaced.
    name_bytes: Option<OsString>,
    overlay: Overlay,
    completion: Option<Completion>,
    listing: Option<Listing>,
    banner: Option<String>,

    scroll_y: f32,
    /// The list's height, once the list reported it.
    viewport_height: Option<f32>,
    window: WindowSize,
    /// Whether the user resized the window: only then is the size remembered.
    resized: bool,
    /// The folder to remember for the application: set on accepting only.
    last_folder: Option<PathBuf>,
    /// The dialog answered: no input is taken any more.
    finished: bool,
}

impl Model {
    /// The dialog for `request`, and the effects that start it: the watch on the first folder
    /// and its scan and, to save, the name entry's focus with the name's stem selected, as GTK
    /// does (04 §9.1).
    pub fn new(request: &Request, env: Env, persisted: &AppMemory) -> (Model, Vec<Effect>) {
        let options = &request.options;
        let mode = Mode::of(request);
        // Every folder the dialog shows is absolute, so that every path it returns has a URI;
        // a `$HOME` that is not (set to something odd) gives way to the root.
        let home = if env.home.is_absolute() {
            path::normalize(&env.home)
        } else {
            PathBuf::from("/")
        };
        let current_file = match mode {
            Mode::Save => options
                .current_file
                .as_ref()
                .map(|file| path::normalize(file.as_path())),
            _ => None,
        };
        let cwd = initial_folder(
            &*env.fs,
            [
                current_file.as_deref().and_then(Path::parent),
                options.current_folder.as_ref().map(|dir| dir.as_path()),
                persisted.last_folder.as_deref(),
            ],
            &home,
        );
        let title = match request.title.as_str() {
            "" => mode.default_title().to_owned(),
            title => title.to_owned(),
        };
        let accept_label = options
            .accept_label
            .as_deref()
            .map(strip_mnemonic)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| mode.default_accept_label().to_owned());
        let window = persisted.size.unwrap_or(DEFAULT_WINDOW_SIZE).clamped();

        let mut model = Model {
            selection: Selection::new(mode.multiple()),
            mode,
            title,
            accept_label,
            home,
            places: env.places,
            fs: env.fs,
            filters: Filters::new(options, &env.mime),
            choices: Choices::new(options),
            deepest: cwd.clone(),
            cwd,
            back: Vec::new(),
            forward: Vec::new(),
            generation: 0,
            scan_generation: 0,
            scan: ScanState::Loading,
            watch_generation: 0,
            relisted: None,
            held: HashMap::new(),
            stale: false,
            fall_back_home: true,
            entries: Vec::new(),
            view: Vec::new(),
            sort: persisted.sort,
            show_hidden: persisted.show_hidden,
            auto_cursor: true,
            pending: Pending::default(),
            type_ahead: TypeAhead::default(),
            mods: Mods::default(),
            last_press: None,
            hovered: None,
            name: String::new(),
            name_bytes: None,
            overlay: Overlay::None,
            completion: None,
            listing: None,
            banner: None,
            scroll_y: 0.0,
            viewport_height: None,
            window,
            resized: false,
            last_folder: None,
            finished: false,
        };

        let mut pending = Pending::default();
        if model.mode == Mode::Save {
            // The name of the file to save over wins over the suggested name, as in GTK, and
            // that file is selected when it is in the folder shown.
            let file_name = current_file.as_deref().and_then(Path::file_name);
            match (file_name, &options.current_name) {
                (Some(name), _) => model.set_name_from(name),
                (None, Some(name)) => model.set_name_from(OsStr::new(name)),
                (None, None) => {}
            }
            let in_cwd = |file: &&PathBuf| file.parent() == Some(&*model.cwd);
            if let Some(file) = current_file.as_ref().filter(in_cwd) {
                pending = Pending::select(file.file_name().unwrap_or_default().to_owned());
            }
        }
        let mut effects = model.watch_and_rescan(pending);
        if model.mode == Mode::Save {
            let stem = &model.name[..save::stem_len(model.name.as_bytes())];
            effects.push(Effect::Focus(Field::Name));
            effects.push(Effect::Select(Field::Name, 0, graphemes(stem)));
        }
        (model, effects)
    }

    // What the view shows.

    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// The default button's label, without the mnemonic.
    pub fn accept_label(&self) -> &str {
        &self.accept_label
    }

    /// Whether the default button does something (04 §9.4): with files or a folder to open
    /// selected, or the cursor on a folder to go into (not one it only moved on to, see
    /// [`chosen_cursor`](Self::chosen_cursor)); with a name to save as; always when choosing a
    /// folder, which is the one on show if no other.
    pub fn can_accept(&self) -> bool {
        match &self.mode {
            Mode::Open {
                directory: false, ..
            } => {
                !self.selection.is_empty()
                    || self
                        .chosen_cursor()
                        .is_some_and(|id| self.entry(id).is_dir())
            }
            Mode::Open {
                directory: true, ..
            }
            | Mode::SaveFiles { .. } => true,
            Mode::Save => !self.name.is_empty(),
        }
    }

    /// The folder on show.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn crumbs(&self) -> Vec<Crumb> {
        path::crumbs(&self.cwd, &self.deepest, &self.home, &self.places.devices)
    }

    pub fn places(&self) -> &Places {
        &self.places
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn can_go_up(&self) -> bool {
        self.cwd.parent().is_some()
    }

    /// The list's rows, in order.
    pub fn rows(&self) -> &[EntryId] {
        &self.view
    }

    pub fn entry(&self, id: EntryId) -> &Entry {
        &self.entries[id.index()]
    }

    pub fn cursor(&self) -> Option<EntryId> {
        self.selection.cursor()
    }

    pub fn is_selected(&self, id: EntryId) -> bool {
        self.selection.is_selected(id)
    }

    /// Whether the row is shown for context only: a file while choosing folders.
    pub fn is_dimmed(&self, id: EntryId) -> bool {
        !self.mode.selectable(self.entry(id))
    }

    pub fn hovered(&self) -> Option<EntryId> {
        self.hovered
    }

    pub fn scan_state(&self) -> &ScanState {
        &self.scan
    }

    /// What the list says in place of rows: why the folder cannot be listed, or why it shows
    /// nothing (04 §8.2). `None` while there are rows or the scan runs.
    pub fn list_message(&self) -> Option<String> {
        match &self.scan {
            ScanState::Failed(err) => Some(err.to_string()),
            ScanState::Ready if self.view.is_empty() => {
                let filtered = self
                    .entries
                    .iter()
                    .any(|entry| self.show_hidden || !entry.is_hidden());
                Some(if filtered {
                    "No files match the current filter".into()
                } else {
                    "This folder is empty".into()
                })
            }
            _ => None,
        }
    }

    /// A Save dialog's file name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The location entry's text, when it is shown.
    pub fn location(&self) -> Option<&str> {
        match &self.overlay {
            Overlay::Location(text) => Some(text),
            _ => None,
        }
    }

    /// The name of the folder being made, while its row is shown.
    pub fn new_folder_name(&self) -> Option<&str> {
        match &self.overlay {
            Overlay::NewFolder(name) => Some(name),
            _ => None,
        }
    }

    /// The completion popup, when it has something to show.
    pub fn completion(&self) -> Option<CompletionView<'_>> {
        let completion = self.completion.as_ref()?;
        let shown = completion.candidates.len().min(MAX_CANDIDATES);
        (shown > 0).then(|| CompletionView {
            field: completion.field,
            candidates: &completion.candidates[..shown],
            highlight: completion.highlight,
        })
    }

    pub fn prompt(&self) -> Option<&Prompt> {
        match &self.overlay {
            Overlay::Prompt(prompt) => Some(prompt),
            _ => None,
        }
    }

    /// The error banner's text.
    pub fn banner(&self) -> Option<&str> {
        self.banner.as_deref()
    }

    pub fn filters(&self) -> &Filters {
        &self.filters
    }

    pub fn choices(&self) -> &Choices {
        &self.choices
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn sort(&self) -> SortOrder {
        self.sort
    }

    /// Whether the dialog offers "New folder": not when opening files, where a new folder is
    /// of no use (04 §8.2, §10.1).
    pub fn can_create_folder(&self) -> bool {
        !matches!(
            self.mode,
            Mode::Open {
                directory: false,
                ..
            }
        )
    }

    /// The size to open the window at.
    pub fn window_size(&self) -> WindowSize {
        self.window
    }

    /// How far the list is scrolled.
    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    /// What the dialog leaves behind for the next one (04 §12): the folder it ended in, if the
    /// user accepted; the window size, if the user changed it; the shared settings.
    pub fn memory(&self) -> AppMemory {
        AppMemory {
            last_folder: self.last_folder.clone(),
            size: self.resized.then_some(self.window.clamped()),
            show_hidden: self.show_hidden,
            sort: self.sort,
        }
    }

    // Input.

    /// A key pressed (04 §10.1).
    pub fn key(&mut self, key: KeyPress, now: Instant) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let KeyPress {
            key: code,
            mods,
            captured,
            focus,
            repeat,
            ..
        } = key;
        if code == KeyCode::Escape {
            return self.escape();
        }
        if let Overlay::Prompt(prompt) = &self.overlay {
            // The prompt holds the keyboard. Enter takes its default button (see
            // `Prompt::default_answer`), pressed afresh: the Enter that raised the prompt,
            // held down, repeats, and its repeats reach the list, as the name entry let go of
            // the keyboard. An input that still took an Enter answers nothing either (see
            // `name_submitted`).
            return if code == KeyCode::Enter && !captured && !repeat {
                let answer = prompt.default_answer();
                self.prompt_answer(answer)
            } else {
                Vec::new()
            };
        }
        // The list has the keyboard. Only the keys the glue asks the focus for know it (see
        // `KeyPress::focus`); the others are the list's unless an input took them.
        let list = focus == TextFocus::None;
        match code {
            KeyCode::Enter if !captured && self.mode == Mode::Save => self.enter_to_save(),
            KeyCode::Enter if !captured => self.activate_cursor(),
            KeyCode::Char('l') if mods.ctrl => self.focus_location(),
            KeyCode::Char('h') if mods.ctrl => self.show_hidden_files(!self.show_hidden),
            KeyCode::Char('r') if mods.ctrl => self.reload(),
            KeyCode::F5 => self.reload(),
            KeyCode::Char('n') if mods.ctrl && mods.shift => self.new_folder(),
            KeyCode::Char('a') if mods.ctrl && !captured => {
                let (mode, entries) = (&self.mode, &self.entries);
                self.selection
                    .select_all(&self.view, |id| mode.selectable(&entries[id.index()]));
                Vec::new()
            }
            KeyCode::Up if mods.alt => {
                if list {
                    self.go_to_parent()
                } else {
                    Vec::new()
                }
            }
            KeyCode::Backspace if !captured => self.go_to_parent(),
            KeyCode::Left if mods.alt => self.go_to_previous(),
            KeyCode::Right if mods.alt => self.go_to_next(),
            KeyCode::Home if mods.alt => self.go_to_home(),
            KeyCode::Up | KeyCode::Down if self.completes_arrows(focus) => {
                self.move_highlight(code == KeyCode::Down)
            }
            KeyCode::Up if list => self.step(Step::Up, mods),
            KeyCode::Down if list => self.step(Step::Down, mods),
            KeyCode::PageUp if list => self.step(Step::PageUp, mods),
            KeyCode::PageDown if list => self.step(Step::PageDown, mods),
            KeyCode::Home if list && !captured => self.step(Step::Home, mods),
            KeyCode::End if list && !captured => self.step(Step::End, mods),
            KeyCode::Tab => self.tab(focus),
            // Within a search, a space is part of the name searched for.
            KeyCode::Space if list && !captured && !self.type_ahead.active(now) => {
                self.toggle_cursor()
            }
            _ => match key.printable() {
                Some(text @ ("/" | "~")) if list && self.mode != Mode::Save => {
                    let text = text.to_owned();
                    self.open_location(text)
                }
                Some(text) if list => {
                    let text = text.to_owned();
                    self.type_ahead(&text, now)
                }
                _ => Vec::new(),
            },
        }
    }

    /// The modifiers changed: a click takes them from here.
    pub fn modifiers_changed(&mut self, mods: Mods) {
        self.mods = mods;
    }

    /// A row was pressed: it gets the cursor and is selected as the modifiers say, and a second
    /// press within [`DOUBLE_CLICK`] activates it, as Enter does.
    pub fn row_pressed(&mut self, id: EntryId, now: Instant) -> Vec<Effect> {
        if self.finished || matches!(self.overlay, Overlay::Prompt(_)) {
            return Vec::new();
        }
        let Some(row) = self.view.iter().position(|&shown| shown == id) else {
            return Vec::new();
        };
        let double = self.last_press.is_some_and(|(last, at)| {
            last == id && now.saturating_duration_since(at) < DOUBLE_CLICK
        });
        if double {
            self.last_press = None;
            let effects = self.activate(id);
            return self.refocus_name(effects);
        }
        self.last_press = Some((id, now));
        self.type_ahead.clear();
        let extend = Extend::click(self.mods, self.mode.multiple());
        self.place(row, extend)
    }

    pub fn row_hovered(&mut self, id: Option<EntryId>) {
        self.hovered = id;
    }

    /// A header of the list was clicked: sorts by that column, the other way on a second click.
    pub fn header_clicked(&mut self, column: SortColumn) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        self.sort = self.sort.clicked(column);
        self.refilter()
    }

    /// Entries the scan of `generation` found. A stale scan's are dropped. Those of a quiet
    /// listing wait for the listing to be complete.
    pub fn scan_batch(&mut self, generation: u64, batch: Vec<Entry>) -> Vec<Effect> {
        if self.finished || generation != self.scan_generation {
            return Vec::new();
        }
        if let Some(relisted) = &mut self.relisted {
            relisted.extend(batch);
            return Vec::new();
        }
        let first = self.entries.len();
        for mut entry in batch {
            // The scan numbers its entries the same way; this keeps the ids indices whatever
            // it sends.
            entry.id = EntryId(self.entries.len() as u32);
            self.entries.push(entry);
        }
        let shown: Vec<EntryId> = self.entries[first..]
            .iter()
            .filter(|entry| self.is_shown(entry))
            .map(|entry| entry.id)
            .collect();
        let (entries, order) = (&self.entries, self.sort);
        sort::merge_batch(&mut self.view, shown, |a, b| {
            order.compare(&entries[a.index()], &entries[b.index()])
        });
        self.arrived(first)
    }

    /// The scan of `generation` ended. When the first folder cannot be listed, the dialog shows
    /// home instead, once, with a banner saying why (04 §11.2). What the watch reported while
    /// the folder was being listed is caught up with now.
    pub fn scan_done(&mut self, generation: u64, result: Result<(), ScanError>) -> Vec<Effect> {
        if self.finished || generation != self.scan_generation {
            return Vec::new();
        }
        if let Some(relisted) = self.relisted.take() {
            return self.relist_done(relisted, result);
        }
        let pending = std::mem::take(&mut self.pending);
        let fall_back_home = std::mem::take(&mut self.fall_back_home);
        match result {
            Ok(()) => {
                self.scan = ScanState::Ready;
                // Rows merged in above the entry the cursor was put back on may have pushed it
                // out of view; unless the user has taken the cursor elsewhere since, it comes
                // back into view now that the rows stay where they are.
                let mut effects = if pending.found && !self.selection.moved() {
                    self.reveal_cursor()
                } else {
                    Vec::new()
                };
                effects.extend(self.catch_up());
                effects
            }
            Err(err) if fall_back_home && self.cwd != self.home => {
                let banner = format!("{err}: {}. Showing Home instead.", self.cwd.display());
                let home = self.home.clone();
                let effects = self.open_folder(home, Pending::default());
                self.banner = Some(banner);
                effects
            }
            Err(err) => {
                self.failed(err);
                Vec::new()
            }
        }
    }

    /// The watch of `generation` found entries of the folder on show new, changed or gone
    /// (04 FC-11). The list follows, keeping the cursor, the selection and the rows in view
    /// with their entries (see [`update_entries`](Self::update_entries)). While the folder is
    /// being listed, the changes wait for the listing to be complete.
    pub fn entries_changed(&mut self, generation: u64, changes: Vec<Change>) -> Vec<Effect> {
        if self.finished || generation != self.watch_generation {
            return Vec::new();
        }
        let changes = changes.into_iter().map(Change::into_parts);
        if self.listing_folder() {
            if !self.stale {
                self.held.extend(changes);
                // As many as the watch reports at once at most; more are a listing's work.
                if self.held.len() > watch::MAX_CHANGES {
                    self.held.clear();
                    self.stale = true;
                }
            }
            return Vec::new();
        }
        match self.scan {
            // The folder could not be listed, and something changed in it.
            ScanState::Failed(_) => self.relist(),
            _ => self.update_entries(changes.collect(), false),
        }
    }

    /// The watch of `generation` saw the folder on show change more than it could tell: it is
    /// listed again quietly (see [`relist`](Self::relist)), once the listing under way, if
    /// any, is done.
    pub fn folder_changed(&mut self, generation: u64) -> Vec<Effect> {
        if self.finished || generation != self.watch_generation {
            return Vec::new();
        }
        if self.listing_folder() {
            self.held.clear();
            self.stale = true;
            return Vec::new();
        }
        self.relist()
    }

    /// The names of the folder the completion listing `generation` was for.
    pub fn completions(&mut self, generation: u64, names: Vec<(OsString, bool)>) -> Vec<Effect> {
        match &mut self.listing {
            Some(listing) if listing.generation == generation && listing.names.is_none() => {
                listing.names = Some(names);
            }
            _ => return Vec::new(),
        }
        self.fill_candidates();
        Vec::new()
    }

    /// A place of the sidebar or a breadcrumb was clicked: opens `dir`.
    pub fn navigate(&mut self, dir: PathBuf) -> Vec<Effect> {
        let effects = self.go_to(dir);
        self.refocus_name(effects)
    }

    /// The toolbar's button to the parent folder (see [`go_to_parent`](Self::go_to_parent)).
    pub fn go_up(&mut self) -> Vec<Effect> {
        let effects = self.go_to_parent();
        self.refocus_name(effects)
    }

    /// The toolbar's back button (see [`go_to_previous`](Self::go_to_previous)).
    pub fn go_back(&mut self) -> Vec<Effect> {
        let effects = self.go_to_previous();
        self.refocus_name(effects)
    }

    /// The toolbar's forward button: undoes a [`go_back`](Self::go_back).
    pub fn go_forward(&mut self) -> Vec<Effect> {
        let effects = self.go_to_next();
        self.refocus_name(effects)
    }

    /// The name entry's text changed. A name with a `/`, or starting with `~`, is a path, which
    /// the entry completes as the location entry does (04 §9.7).
    pub fn name_edited(&mut self, text: String) -> Vec<Effect> {
        if self.finished || self.mode != Mode::Save || self.prompt().is_some() {
            return Vec::new();
        }
        self.name = text;
        self.name_bytes = None;
        if self.name.contains('/') || self.name.starts_with('~') {
            self.update_completion(Field::Name)
        } else {
            self.completion = None;
            Vec::new()
        }
    }

    /// Enter in the name entry: takes the highlighted completion, else saves.
    ///
    /// Under the overwrite prompt it answers nothing. The prompt takes the keyboard from the
    /// entry (`Effect::Unfocus`) in the same turn of the event loop as the Enter that raised
    /// it, so an Enter the entry still took was pressed with that one, before the prompt was on
    /// screen: a second press, or the first held down past the keyboard's repeat delay while
    /// the dialog was busy. Neither is the user's answer; the next Enter, which reaches the
    /// prompt, is.
    pub fn name_submitted(&mut self) -> Vec<Effect> {
        if self.finished || self.mode != Mode::Save || self.prompt().is_some() {
            return Vec::new();
        }
        match self.highlighted(Field::Name) {
            Some(index) => self.pick(index),
            None => self.accept(),
        }
    }

    /// The header's location button: shows the location entry as Ctrl+L does, or hides it.
    pub fn toggle_location(&mut self) -> Vec<Effect> {
        if self.finished || self.prompt().is_some() {
            return Vec::new();
        }
        if self.location().is_some() {
            self.close_location();
            return Vec::new();
        }
        self.focus_location()
    }

    /// The location entry's text changed.
    pub fn location_edited(&mut self, text: String) -> Vec<Effect> {
        let Overlay::Location(location) = &mut self.overlay else {
            return Vec::new();
        };
        *location = text;
        self.update_completion(Field::Location)
    }

    /// Enter in the location entry (04 §9.7): takes the highlighted completion, else goes to
    /// the folder typed, or opens the file typed; an empty entry goes away.
    pub fn location_submitted(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Overlay::Location(text) = &self.overlay else {
            return Vec::new();
        };
        if let Some(index) = self.highlighted(Field::Location) {
            return self.pick(index);
        }
        let path = match path::parse_location(text, &self.cwd, &self.home) {
            Ok(path) => path,
            Err(LocationError::Empty) => {
                self.close_location();
                return Vec::new();
            }
            Err(LocationError::NotLocal) => {
                self.banner = Some("Only local files and folders can be opened".into());
                return Vec::new();
            }
        };
        match self.fs.probe(&path) {
            Probe::Dir => self.go_to(path),
            Probe::File
                if matches!(
                    self.mode,
                    Mode::Open {
                        directory: false,
                        ..
                    }
                ) =>
            {
                // Typed out in full and confirmed with Enter: that file, whatever the list
                // shows.
                let effects = self.finish_with(std::slice::from_ref(&path));
                self.last_folder = path.parent().map(Path::to_owned);
                effects
            }
            Probe::File => {
                let parent = path.parent().unwrap_or(Path::new("/")).to_owned();
                self.go_to(parent)
            }
            Probe::Missing => {
                self.banner = Some("No such file or folder".into());
                Vec::new()
            }
        }
    }

    /// A completion was clicked: as Enter on it. The click took the keyboard from the input,
    /// which gets it back to go on typing.
    pub fn completion_picked(&mut self, index: usize) -> Vec<Effect> {
        let Some(view) = self.completion() else {
            return Vec::new();
        };
        if self.finished || index >= view.candidates.len() {
            return Vec::new();
        }
        let mut effects = vec![Effect::Focus(view.field)];
        effects.extend(self.pick(index));
        effects
    }

    /// Another filter was picked from the list of filters. A Save dialog's name gets the new
    /// filter's extension when the old filter gave it its extension (04 §9.2).
    pub fn filter_picked(&mut self, index: usize) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        if self.filters.current_index() == Some(index) {
            return self.refocus_name(Vec::new());
        }
        let swapped = match (self.filters.current(), self.filters.offered().get(index)) {
            (Some(previous), Some(next)) if self.mode == Mode::Save => {
                save::swap_extension(&self.name, previous, next)
            }
            _ => None,
        };
        if !self.filters.select(index) {
            return Vec::new();
        }
        if let Some(name) = swapped {
            self.name = name;
            self.name_bytes = None;
        }
        let effects = self.refilter();
        self.refocus_name(effects)
    }

    /// Option `option` of the list choice `choice` was picked.
    pub fn choice_picked(&mut self, choice: usize, option: usize) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        self.choices.pick(choice, option);
        self.refocus_name(Vec::new())
    }

    /// The checkbox choice `choice` was ticked or cleared.
    pub fn choice_toggled(&mut self, choice: usize, on: bool) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        self.choices.toggle(choice, on);
        self.refocus_name(Vec::new())
    }

    /// "Show hidden" was ticked or cleared (see [`show_hidden_files`](Self::show_hidden_files)).
    pub fn set_hidden(&mut self, on: bool) -> Vec<Effect> {
        let effects = self.show_hidden_files(on);
        self.refocus_name(effects)
    }

    /// "New folder": shows the row to name it in (04 §9.6).
    pub fn new_folder(&mut self) -> Vec<Effect> {
        if self.finished || !self.can_create_folder() || self.prompt().is_some() {
            return Vec::new();
        }
        self.close_location();
        self.overlay = Overlay::NewFolder(NEW_FOLDER_NAME.to_owned());
        vec![
            Effect::Focus(Field::NewFolder),
            Effect::Select(Field::NewFolder, 0, graphemes(NEW_FOLDER_NAME)),
        ]
    }

    pub fn new_folder_edited(&mut self, text: String) {
        if let Overlay::NewFolder(name) = &mut self.overlay {
            *name = text;
        }
    }

    /// Enter in the new folder's row: makes the folder in the one on show, then lists it again
    /// with the new one selected. A name that will not do, or a failure, goes to the banner
    /// and leaves the row open.
    pub fn new_folder_submitted(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Overlay::NewFolder(name) = &self.overlay else {
            return Vec::new();
        };
        let name = name.clone();
        let path = self.cwd.join(&name);
        let refusal = if name.is_empty() {
            Some("A folder needs a name".to_owned())
        } else if name.contains('/') {
            Some("A folder name cannot contain “/”".to_owned())
        } else if name == "." || name == ".." {
            Some(format!("“{name}” cannot be a folder name"))
        } else if self.fs.probe(&path) != Probe::Missing {
            Some("A folder with that name already exists".to_owned())
        } else {
            self.fs
                .mkdir(&path)
                .err()
                .map(|err| format!("The folder cannot be made: {err}"))
        };
        if let Some(refusal) = refusal {
            self.banner = Some(refusal);
            return Vec::new();
        }
        self.overlay = Overlay::None;
        self.banner = None;
        self.rescan(Pending::select(name.into()))
    }

    /// A button of the prompt, or Enter (its default) or Esc (Cancel) while it is up.
    pub fn prompt_answer(&mut self, answer: PromptAnswer) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Overlay::Prompt(prompt) = &self.overlay else {
            return Vec::new();
        };
        let paths = match (answer, prompt) {
            (PromptAnswer::Cancel, _) => {
                self.overlay = Overlay::None;
                return match self.mode {
                    Mode::Save => vec![Effect::Focus(Field::Name)],
                    _ => Vec::new(),
                };
            }
            (
                PromptAnswer::Replace,
                Prompt::Overwrite {
                    target,
                    writable: true,
                },
            ) => vec![target.clone()],
            (PromptAnswer::Replace, Prompt::SaveFilesConflict { dir, names, .. }) => {
                names.iter().map(|name| dir.join(name)).collect()
            }
            (PromptAnswer::KeepBoth, Prompt::SaveFilesConflict { dir, names, .. }) => {
                let exists = |name: &OsStr| self.fs.probe(&dir.join(name)) != Probe::Missing;
                save::keep_both(names, exists)
                    .iter()
                    .map(|name| dir.join(name))
                    .collect()
            }
            // Replace over a file the user may not write, Keep both for one file: not offered.
            (PromptAnswer::Replace | PromptAnswer::KeepBoth, _) => return Vec::new(),
        };
        self.finish_with(&paths)
    }

    /// The default button (04 §9.4).
    pub fn accept(&mut self) -> Vec<Effect> {
        if self.finished || self.prompt().is_some() {
            return Vec::new();
        }
        match self.mode {
            Mode::Open {
                directory: false, ..
            } => self.accept_files(),
            Mode::Open {
                directory: true, ..
            } => self.accept_folders(),
            Mode::Save => self.accept_save(),
            Mode::SaveFiles { .. } => self.accept_save_files(),
        }
    }

    /// Cancel, the window's close button, or Esc with nothing else to close.
    pub fn cancel(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        self.finish(Response::cancelled())
    }

    pub fn dismiss_banner(&mut self) {
        self.banner = None;
    }

    /// The list was scrolled to `y`, and is `viewport_height` high.
    pub fn scrolled(&mut self, y: f32, viewport_height: f32) {
        self.scroll_y = y;
        self.viewport_height = Some(viewport_height);
    }

    /// The window was resized, to a size remembered for the application's next dialog.
    pub fn resized(&mut self, width: f32, height: f32) {
        self.window = WindowSize {
            width: width.round() as u32,
            height: height.round() as u32,
        };
        self.resized = true;
    }

    // Keys.

    /// Esc closes what is open, innermost first, and cancels with nothing open (04 §10.1).
    fn escape(&mut self) -> Vec<Effect> {
        match self.overlay {
            Overlay::Prompt(_) => return self.prompt_answer(PromptAnswer::Cancel),
            // The input let go of the keyboard at Esc, as iced's text input does, and gets it
            // back: the user goes on typing, and the next Enter is the input's, not the list's.
            _ if self.completion().is_some() => {
                let field = self.completion.take().map(|completion| completion.field);
                return field.into_iter().map(Effect::Focus).collect();
            }
            Overlay::NewFolder(_) => self.overlay = Overlay::None,
            Overlay::Location(_) => self.close_location(),
            Overlay::None => return self.cancel(),
        }
        Vec::new()
    }

    /// Enter in the list: activates the cursor's row, or accepts when there is none. A cursor
    /// that moved on from the entry the user put it on, gone from the list, is on no row of
    /// theirs (see [`chosen_cursor`](Self::chosen_cursor)): the Enter was meant for the entry
    /// that went, and does nothing, rather than open the neighbour or go into it, until the
    /// user moves the cursor or selects its row. What is still selected, the default button
    /// takes.
    fn activate_cursor(&mut self) -> Vec<Effect> {
        match self.selection.cursor() {
            Some(id) if self.chosen_cursor() == Some(id) => self.activate(id),
            Some(_) => Vec::new(),
            None => self.accept(),
        }
    }

    /// The cursor's entry, when the user chose it: not when the cursor only took the place of
    /// the entry they put it on, gone from the list ([`Selection::stand_in`]), and they have
    /// not selected its row either. The watch moved it there, perhaps just before a key the
    /// user meant for the entry that went.
    fn chosen_cursor(&self) -> Option<EntryId> {
        let cursor = self.selection.cursor()?;
        (!self.selection.stand_in() || self.selection.is_selected(cursor)).then_some(cursor)
    }

    /// Enter in a Save dialog's list: saves the name the entry shows, unless the user moved
    /// the cursor onto a folder, which it goes into. The cursor may sit on the first row for
    /// want of another place, and a file the user moved to lent the entry its name, which the
    /// user may have changed since: neither is the file to save over. The Enter can come
    /// after a click anywhere, which takes the keyboard from the entry.
    fn enter_to_save(&mut self) -> Vec<Effect> {
        let folder = self
            .selection
            .cursor()
            .filter(|&id| self.selection.moved() && self.entry(id).is_dir());
        match folder {
            Some(id) => self.activate(id),
            None => self.accept(),
        }
    }

    /// Enter or a double-click on a row (04 §9.4): a folder is gone into, whatever the mode. A
    /// file is opened, or saved over after the overwrite prompt; files shown only for context
    /// do nothing.
    fn activate(&mut self, id: EntryId) -> Vec<Effect> {
        let entry = &self.entries[id.index()];
        if entry.is_dir() {
            let dir = self.cwd.join(&*entry.name);
            return self.go_to(dir);
        }
        match self.mode {
            Mode::Open {
                directory: false, ..
            } => {
                // The activated file is chosen: alone, unless it was selected with others.
                if !self.selection.is_selected(id) {
                    if let Some(row) = self.view.iter().position(|&shown| shown == id) {
                        self.place(row, Extend::Replace);
                    }
                }
                self.accept()
            }
            Mode::Save => {
                let name = entry.name.clone();
                self.set_name_from(&name);
                self.accept()
            }
            Mode::Open {
                directory: true, ..
            }
            | Mode::SaveFiles { .. } => Vec::new(),
        }
    }

    /// Moves the cursor with a key; see [`Extend::key`] for what the modifiers do.
    fn step(&mut self, step: Step, mods: Mods) -> Vec<Effect> {
        self.type_ahead.clear();
        let extend = Extend::key(mods, self.mode.multiple());
        let page = self.page_rows();
        let (mode, entries) = (&self.mode, &self.entries);
        let moved = self.selection.step(&self.view, step, page, extend, |id| {
            mode.selectable(&entries[id.index()])
        });
        match moved {
            Some(_) => self.moved(),
            None => Vec::new(),
        }
    }

    /// Puts the cursor on `row` as the user's doing.
    fn place(&mut self, row: usize, extend: Extend) -> Vec<Effect> {
        let (mode, entries) = (&self.mode, &self.entries);
        self.selection.place(&self.view, row, extend, |id| {
            mode.selectable(&entries[id.index()])
        });
        self.moved()
    }

    /// After the user moved the cursor: a Save dialog takes the name of the file it is on, as
    /// GTK's does, and the list scrolls it into view.
    fn moved(&mut self) -> Vec<Effect> {
        self.auto_cursor = false;
        if self.mode == Mode::Save {
            if let Some(id) = self.selection.cursor() {
                let entry = &self.entries[id.index()];
                if !entry.is_dir() {
                    let name = entry.name.clone();
                    self.set_name_from(&name);
                }
            }
        }
        self.reveal_cursor()
    }

    /// Space: selects the cursor's row, or takes it out of the selection when several can be
    /// chosen.
    fn toggle_cursor(&mut self) -> Vec<Effect> {
        let (mode, entries) = (&self.mode, &self.entries);
        self.selection
            .toggle_cursor(|id| mode.selectable(&entries[id.index()]));
        Vec::new()
    }

    /// Type-ahead: the cursor goes to the next row whose name starts with what was typed
    /// (04 §10.1). It selects that row only when one entry is chosen, as in GTK.
    fn type_ahead(&mut self, text: &str, now: Instant) -> Vec<Effect> {
        let search = self.type_ahead.push(text, now).to_owned();
        let start = self.selection.cursor_row(&self.view).unwrap_or(0);
        let (mode, entries) = (&self.mode, &self.entries);
        let found = selection::find_row(
            &self.view,
            start,
            &search,
            |id| &entries[id.index()].sort_key,
            |id| mode.selectable(&entries[id.index()]),
        );
        let Some(row) = found else {
            return Vec::new();
        };
        let extend = if self.mode.multiple() {
            Extend::Keep
        } else {
            Extend::Replace
        };
        self.place(row, extend)
    }

    /// Tab: completes the input that has candidates, else moves the focus between the list and
    /// the name or location entry.
    fn tab(&mut self, focus: TextFocus) -> Vec<Effect> {
        match focus {
            TextFocus::Name if self.completing(Field::Name) => self.complete(Field::Name),
            TextFocus::Location if self.completing(Field::Location) => {
                self.complete(Field::Location)
            }
            TextFocus::Name | TextFocus::Location | TextFocus::NewFolder => vec![Effect::Unfocus],
            TextFocus::None if self.mode == Mode::Save => vec![Effect::Focus(Field::Name)],
            TextFocus::None if self.location().is_some() => vec![Effect::Focus(Field::Location)],
            TextFocus::None => Vec::new(),
        }
    }

    /// Ctrl+L: the location entry, all its text selected, showing the folder on show when it
    /// was closed; in a Save dialog the name entry, which stands in for it.
    fn focus_location(&mut self) -> Vec<Effect> {
        let field = if self.mode == Mode::Save {
            Field::Name
        } else {
            if self.location().is_none() {
                let mut text = self.cwd.to_string_lossy().into_owned();
                if !text.ends_with('/') {
                    text.push('/');
                }
                self.completion = None;
                self.overlay = Overlay::Location(text);
            }
            Field::Location
        };
        let end = graphemes(self.text(field));
        vec![Effect::Focus(field), Effect::Select(field, 0, end)]
    }

    /// `/` or `~` typed in the list: the location entry, starting with it.
    fn open_location(&mut self, text: String) -> Vec<Effect> {
        let end = graphemes(&text);
        self.overlay = Overlay::Location(text);
        let mut effects = vec![
            Effect::Focus(Field::Location),
            Effect::Select(Field::Location, end, end),
        ];
        effects.extend(self.update_completion(Field::Location));
        effects
    }

    fn close_location(&mut self) {
        if let Overlay::Location(_) = self.overlay {
            self.overlay = Overlay::None;
        }
        if self
            .completion
            .as_ref()
            .is_some_and(|completion| completion.field == Field::Location)
        {
            self.completion = None;
        }
    }

    /// F5, Ctrl+R: lists the folder again from scratch, keeping the cursor and the selection by
    /// name.
    fn reload(&mut self) -> Vec<Effect> {
        let name = |id: EntryId| self.entries[id.index()].name.to_os_string();
        let pending = Pending {
            cursor: self.selection.cursor().map(name),
            selected: self
                .selection
                .selected(&self.view)
                .into_iter()
                .map(name)
                .collect(),
            scroll_y: Some(self.scroll_y),
            found: false,
        };
        // A new watch too: the last one may have ended, or never started, on a folder it could
        // not watch (its permissions, the inotify limits), which it may watch now.
        self.watch_and_rescan(pending)
    }

    // Completion.

    /// Up and Down move the completion's highlight in the location entry, and in the name
    /// entry while it completes.
    fn completes_arrows(&self, focus: TextFocus) -> bool {
        match focus {
            TextFocus::Location => true,
            TextFocus::Name => self.completing(Field::Name),
            TextFocus::None | TextFocus::NewFolder => false,
        }
    }

    /// Whether the popup shows candidates for `field`.
    fn completing(&self, field: Field) -> bool {
        self.completion().is_some_and(|view| view.field == field)
    }

    fn highlighted(&self, field: Field) -> Option<usize> {
        self.completion()
            .filter(|view| view.field == field)
            .and_then(|view| view.highlight)
    }

    fn move_highlight(&mut self, down: bool) -> Vec<Effect> {
        let shown = self.completion().map_or(0, |view| view.candidates.len());
        let Some(completion) = self.completion.as_mut().filter(|_| shown > 0) else {
            return Vec::new();
        };
        completion.highlight = Some(match (completion.highlight, down) {
            (None, true) => 0,
            (None, false) => shown - 1,
            (Some(at), true) => (at + 1) % shown,
            (Some(at), false) => (at + shown - 1) % shown,
        });
        Vec::new()
    }

    /// The text of `field`, which completes.
    fn text(&self, field: Field) -> &str {
        match (field, &self.overlay) {
            (Field::Name, _) => &self.name,
            (Field::Location, Overlay::Location(text)) => text,
            _ => "",
        }
    }

    fn set_text(&mut self, field: Field, text: String) {
        match field {
            Field::Name => {
                self.name = text;
                self.name_bytes = None;
            }
            Field::Location => self.overlay = Overlay::Location(text),
            Field::NewFolder => {}
        }
    }

    /// The completion of what `field` holds now: from the list when it completes in the folder
    /// on show, else from a listing of the folder it names, asked for once per folder.
    fn update_completion(&mut self, field: Field) -> Vec<Effect> {
        let Some(query) = CompletionQuery::new(self.text(field), &self.cwd, &self.home) else {
            self.completion = None;
            return Vec::new();
        };
        let dir = query.dir.clone();
        self.completion = Some(Completion {
            field,
            query,
            candidates: Vec::new(),
            highlight: None,
        });
        let listed = self
            .listing
            .as_ref()
            .is_some_and(|listing| listing.dir == dir);
        if dir != self.cwd && !listed {
            self.generation += 1;
            self.listing = Some(Listing {
                dir: dir.clone(),
                generation: self.generation,
                names: None,
            });
            return vec![Effect::ListCompletions {
                dir,
                generation: self.generation,
            }];
        }
        self.fill_candidates();
        Vec::new()
    }

    /// Fills the completion's candidates from the names at hand, if its folder's are: the
    /// list's, or the listing's.
    fn fill_candidates(&mut self) {
        let Some(completion) = &mut self.completion else {
            return;
        };
        // Sorted as the list sorts names, so the popup lists them as the folder does.
        let order = |a: &str, b: &str| {
            sort::natural_cmp(&a.to_lowercase(), &b.to_lowercase())
                .then_with(|| sort::natural_cmp(a, b))
        };
        let query = &completion.query;
        completion.candidates = if query.dir == self.cwd {
            let names = self
                .entries
                .iter()
                .map(|entry| (&*entry.name, entry.is_dir()));
            query.candidates(names, self.show_hidden, order)
        } else {
            match &self.listing {
                Some(Listing {
                    dir,
                    names: Some(names),
                    ..
                }) if *dir == query.dir => {
                    let names = names
                        .iter()
                        .map(|(name, is_dir)| (name.as_os_str(), *is_dir));
                    query.candidates(names, self.show_hidden, order)
                }
                _ => Vec::new(),
            }
        };
        completion.highlight = None;
    }

    /// Tab: the candidates' common start, or the only one (04 §9.7).
    fn complete(&mut self, field: Field) -> Vec<Effect> {
        let Some(completion) = &self.completion else {
            return Vec::new();
        };
        let Some(text) = completion.query.complete(&completion.candidates) else {
            return Vec::new();
        };
        self.completed(field, text)
    }

    /// Enter on, or a click on, the `index`th candidate shown: it goes into the input. A
    /// folder's name keeps the input completing inside it; a file's is submitted, as Enter
    /// would.
    fn pick(&mut self, index: usize) -> Vec<Effect> {
        let Some(completion) = &self.completion else {
            return Vec::new();
        };
        let candidate = completion.candidates[index].clone();
        let field = completion.field;
        let text = completion.query.pick(&candidate);
        let mut effects = self.completed(field, text);
        if !candidate.is_dir {
            self.completion = None;
            effects.extend(match field {
                Field::Location => self.location_submitted(),
                Field::Name | Field::NewFolder => self.accept(),
            });
        }
        effects
    }

    /// Puts `text` in `field` with the text cursor at its end, and completes it anew.
    fn completed(&mut self, field: Field, text: String) -> Vec<Effect> {
        let end = graphemes(&text);
        self.set_text(field, text);
        let mut effects = vec![Effect::Select(field, end, end)];
        effects.extend(self.update_completion(field));
        effects
    }

    // Accepting.

    /// Open: the selected files; or into the folder selected or under the cursor, one the user
    /// chose.
    fn accept_files(&mut self) -> Vec<Effect> {
        let selected = self.selection.selected(&self.view);
        let (dirs, files): (Vec<EntryId>, Vec<EntryId>) = selected
            .into_iter()
            .partition(|&id| self.entry(id).is_dir());
        if files.is_empty() {
            // Only folders: the cursor's, if it is one of them or nothing is selected, else
            // the first.
            let cursor = self
                .chosen_cursor()
                .filter(|&id| self.entry(id).is_dir())
                .filter(|id| dirs.is_empty() || dirs.contains(id));
            return match cursor.or_else(|| dirs.first().copied()) {
                Some(id) => {
                    let dir = self.cwd.join(&*self.entry(id).name);
                    self.go_to(dir)
                }
                None => Vec::new(),
            };
        }
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|&id| self.cwd.join(&*self.entry(id).name))
            .collect();
        self.finish_with(&paths)
    }

    /// Choosing folders: the selected ones, else the cursor's if the user moved it there,
    /// else the one on show. The cursor can be on a file, shown for context: that is no folder
    /// to return.
    fn accept_folders(&mut self) -> Vec<Effect> {
        let mut chosen = self.selection.selected(&self.view);
        if chosen.is_empty() && self.selection.moved() {
            let cursor = self.selection.cursor();
            chosen.extend(cursor.filter(|&id| self.entry(id).is_dir()));
        }
        let paths: Vec<PathBuf> = if chosen.is_empty() {
            vec![self.cwd.clone()]
        } else {
            chosen
                .iter()
                .map(|&id| self.cwd.join(&*self.entry(id).name))
                .collect()
        };
        self.finish_with(&paths)
    }

    /// Save: where the name points, checked (04 §9.5).
    fn accept_save(&mut self) -> Vec<Effect> {
        if self.name.is_empty() {
            return Vec::new();
        }
        let name = match &self.name_bytes {
            Some(bytes) => bytes.clone(),
            None => OsString::from(&self.name),
        };
        let target = save::resolve_target(&self.cwd, &name, &self.home);
        match save::check(&*self.fs, &target) {
            // The name named a folder: the name to save as there goes into the entry, which
            // gets the keyboard, whatever had it (the default button, the list).
            Verdict::Open(dir) => {
                self.name.clear();
                self.name_bytes = None;
                self.completion = None;
                let mut effects = self.go_to(dir);
                effects.push(Effect::Focus(Field::Name));
                effects
            }
            Verdict::NoFolder(dir) => {
                self.banner = Some(format!("The folder “{}” does not exist", dir.display()));
                Vec::new()
            }
            Verdict::NotWritable(_) => {
                self.banner = Some("You cannot save here: permission denied".into());
                Vec::new()
            }
            Verdict::Exists { writable } => self.ask(Prompt::Overwrite {
                target: target.path,
                writable,
            }),
            Verdict::Save => self.finish_with(&[target.path]),
        }
    }

    /// SaveFiles: into the folder selected, else the one on show, asking first when some of
    /// the names are taken there.
    fn accept_save_files(&mut self) -> Vec<Effect> {
        let dir = match self.selection.selected(&self.view).first() {
            Some(&id) => self.cwd.join(&*self.entry(id).name),
            None => self.cwd.clone(),
        };
        if self.fs.probe(&dir) != Probe::Dir {
            self.banner = Some(format!("The folder “{}” does not exist", dir.display()));
            return Vec::new();
        }
        if !self.fs.writable(&dir) {
            self.banner = Some("You cannot save here: permission denied".into());
            return Vec::new();
        }
        let Mode::SaveFiles { files } = &self.mode else {
            return Vec::new();
        };
        let conflicts: Vec<usize> = files
            .iter()
            .enumerate()
            .filter(|(_, name)| self.fs.probe(&dir.join(name)) != Probe::Missing)
            .map(|(index, _)| index)
            .collect();
        if !conflicts.is_empty() {
            let names = files.clone();
            return self.ask(Prompt::SaveFilesConflict {
                dir,
                names,
                conflicts,
            });
        }
        let paths: Vec<PathBuf> = files.iter().map(|name| dir.join(name)).collect();
        self.finish_with(&paths)
    }

    /// Puts up `prompt`. The inputs lose the focus, so that Enter reaches the prompt.
    fn ask(&mut self, prompt: Prompt) -> Vec<Effect> {
        self.completion = None;
        self.overlay = Overlay::Prompt(prompt);
        vec![Effect::Unfocus]
    }

    /// Answers with `paths` (04 §9.4): their URIs, the choices and the filter in use, and for
    /// Open `writable`, which is always true, as there is no read-only option (D46).
    fn finish_with(&mut self, paths: &[PathBuf]) -> Vec<Effect> {
        // The dialog's folders are absolute, and so every path it returns: each has a URI.
        let uris = paths
            .iter()
            .filter_map(|path| uri::file_uri(path))
            .collect();
        let results = Results {
            uris: Some(uris),
            choices: self.choices.results(),
            current_filter: self.filters.result(),
            writable: matches!(self.mode, Mode::Open { .. }).then_some(true),
        };
        self.last_folder = Some(self.cwd.clone());
        self.finish(Response::success(results))
    }

    fn finish(&mut self, response: Response) -> Vec<Effect> {
        self.finished = true;
        vec![Effect::Finish(response)]
    }

    // The list.

    /// Shows or hides hidden files: the list is filtered again, not scanned again, since the
    /// scan lists hidden files too (04 §11.1).
    fn show_hidden_files(&mut self, on: bool) -> Vec<Effect> {
        if self.finished || on == self.show_hidden {
            return Vec::new();
        }
        self.show_hidden = on;
        self.refilter()
    }

    /// Whether the list shows `entry`: hidden files with "Show hidden" only, and files the
    /// filter refuses only where the mode shows them for context.
    fn is_shown(&self, entry: &Entry) -> bool {
        (self.show_hidden || !entry.is_hidden())
            && (entry.is_dir()
                || !self.mode.filters_files()
                || self.filters.matches(&entry.display, entry.mime))
    }

    /// Builds the list again after the rules for what it shows or its order changed. The
    /// cursor and the selection stay on the entries still shown.
    fn refilter(&mut self) -> Vec<Effect> {
        let shown: Vec<bool> = self
            .entries
            .iter()
            .map(|entry| self.is_shown(entry))
            .collect();
        let (entries, order) = (&self.entries, self.sort);
        self.view = entries
            .iter()
            .filter(|entry| shown[entry.id.index()])
            .map(|entry| entry.id)
            .collect();
        self.view
            .sort_unstable_by(|a, b| order.compare(&entries[a.index()], &entries[b.index()]));
        self.selection.retain(|id| shown[id.index()]);
        self.settle_cursor();
        self.reveal_cursor()
    }

    /// Puts the cursor on the first row while nothing else placed it.
    fn settle_cursor(&mut self) {
        if self.auto_cursor && !self.selection.moved() {
            if let Some(&first) = self.view.first() {
                self.selection.restore_cursor(first);
            }
        }
    }

    /// After the entries from `first` on arrived: the pending cursor and selection go on them,
    /// else the cursor stays on the first row.
    fn arrived(&mut self, first: usize) -> Vec<Effect> {
        let mut effects = Vec::new();
        let pending = &self.pending;
        let found: Vec<(EntryId, bool, bool)> = self.entries[first..]
            .iter()
            .filter(|entry| self.is_shown(entry))
            .filter_map(|entry| {
                let cursor = pending.cursor.as_deref() == Some(&*entry.name);
                let selected = pending.selected.contains(&*entry.name);
                (cursor || selected).then_some((entry.id, cursor, selected))
            })
            .collect();
        for (id, cursor, selected) in found {
            if selected {
                self.selection.restore_selected(id);
            }
            if cursor {
                self.selection.restore_cursor(id);
                self.auto_cursor = false;
                self.pending.found = true;
                effects.extend(match self.pending.scroll_y {
                    Some(y) => {
                        self.scroll_y = y;
                        vec![Effect::ScrollTo { y }]
                    }
                    None => self.reveal_cursor(),
                });
            }
        }
        self.settle_cursor();
        effects
    }

    /// Scrolls the list as far as it takes to show the cursor's row whole.
    fn reveal_cursor(&mut self) -> Vec<Effect> {
        let Some(row) = self.selection.cursor_row(&self.view) else {
            return Vec::new();
        };
        let top = row as f32 * ROW_HEIGHT;
        let height = self.viewport_height();
        let y = if top < self.scroll_y {
            top
        } else if top + ROW_HEIGHT > self.scroll_y + height {
            (top + ROW_HEIGHT - height).max(0.0)
        } else {
            return Vec::new();
        };
        self.scroll_y = y;
        vec![Effect::ScrollTo { y }]
    }

    /// The list's height: as the list last reported it, else as the window leaves it.
    fn viewport_height(&self) -> f32 {
        self.viewport_height
            .unwrap_or(self.window.height as f32 - CHROME_HEIGHT)
            .max(ROW_HEIGHT)
    }

    /// How many rows PageUp and PageDown move by: a list's height.
    fn page_rows(&self) -> usize {
        ((self.viewport_height() / ROW_HEIGHT).floor() as usize).max(1)
    }

    // Folders.

    /// Opens `dir`: a place, a breadcrumb, a folder of the list, a typed location.
    fn go_to(&mut self, dir: PathBuf) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let dir = path::normalize(&self.cwd.join(dir));
        if dir == self.cwd {
            self.close_location();
            return Vec::new();
        }
        self.record(Leave::Navigate);
        self.open_folder(dir, Pending::default())
    }

    /// Opens the folder holding the one on show, with the one it came from selected (04 §9.8).
    fn go_to_parent(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Some(parent) = self.cwd.parent().map(Path::to_owned) else {
            return Vec::new();
        };
        let child = self.cwd.file_name().unwrap_or_default().to_owned();
        self.record(Leave::Navigate);
        self.open_folder(parent, Pending::select(child))
    }

    /// Goes back to the folder before, where its list was scrolled to and its cursor was.
    fn go_to_previous(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Some(visit) = self.back.pop() else {
            return Vec::new();
        };
        self.record(Leave::GoBack);
        self.revisit(visit)
    }

    /// Undoes a [`go_to_previous`](Self::go_to_previous).
    fn go_to_next(&mut self) -> Vec<Effect> {
        if self.finished {
            return Vec::new();
        }
        let Some(visit) = self.forward.pop() else {
            return Vec::new();
        };
        self.record(Leave::GoForward);
        self.revisit(visit)
    }

    fn go_to_home(&mut self) -> Vec<Effect> {
        let home = self.home.clone();
        self.go_to(home)
    }

    /// `effects`, then in a Save dialog the name entry's focus (04 §9.1), after a click on the
    /// sidebar, the toolbar, the filter, a choice or "Show hidden", or a double-click in the
    /// list. The click took the keyboard from the entry, as a text input lets go of it on any
    /// click outside it, and the keys that follow belong to the name: without it, typing would
    /// go to the list's type-ahead, whose row lends the entry its name, and Enter to the list.
    ///
    /// The keys that do the same leave the keyboard where it is: in the list, a second
    /// Backspace goes up again rather than into the name.
    fn refocus_name(&self, mut effects: Vec<Effect>) -> Vec<Effect> {
        if self.mode == Mode::Save && !self.finished && self.prompt().is_none() {
            effects.push(Effect::Focus(Field::Name));
        }
        effects
    }

    /// Remembers the folder on show, which the dialog is leaving, for going back or forward to
    /// it.
    fn record(&mut self, leave: Leave) {
        let visit = Visit {
            dir: self.cwd.clone(),
            scroll_y: self.scroll_y,
            cursor: self
                .selection
                .cursor()
                .map(|id| self.entries[id.index()].name.to_os_string()),
        };
        let stack = match leave {
            Leave::Navigate => {
                self.forward.clear();
                &mut self.back
            }
            Leave::GoBack => &mut self.forward,
            Leave::GoForward => &mut self.back,
        };
        if stack.len() == HISTORY_LIMIT {
            stack.remove(0);
        }
        stack.push(visit);
    }

    /// Opens a folder of the history, where it was left.
    fn revisit(&mut self, visit: Visit) -> Vec<Effect> {
        let pending = Pending {
            cursor: visit.cursor,
            selected: HashSet::new(),
            scroll_y: Some(visit.scroll_y),
            found: false,
        };
        self.open_folder(visit.dir, pending)
    }

    /// Shows `dir`, scrolled to the top, and watches and lists it. Whatever was open over the
    /// list belonged to the folder left and closes.
    fn open_folder(&mut self, dir: PathBuf, pending: Pending) -> Vec<Effect> {
        self.deepest = path::deepest(&self.deepest, &dir);
        self.cwd = dir;
        self.overlay = Overlay::None;
        self.completion = None;
        self.banner = None;
        self.fall_back_home = false;
        self.scroll_y = 0.0;
        let mut effects = self.watch_and_rescan(pending);
        effects.push(Effect::ScrollTo { y: 0.0 });
        effects
    }

    /// Lists the folder on show from scratch. What the watch reported before is in the new
    /// listing.
    fn rescan(&mut self, pending: Pending) -> Vec<Effect> {
        self.entries.clear();
        self.view.clear();
        self.selection.clear();
        self.type_ahead.clear();
        self.last_press = None;
        self.hovered = None;
        self.auto_cursor = true;
        self.pending = pending;
        self.scan = ScanState::Loading;
        self.relisted = None;
        self.forget_changes();
        self.generation += 1;
        self.scan_generation = self.generation;
        vec![Effect::StartScan {
            dir: self.cwd.clone(),
            generation: self.generation,
        }]
    }

    /// Lists the folder on show from scratch, as [`rescan`](Self::rescan) does, under a new
    /// watch, which starts first: no change after the listing started goes unheard.
    fn watch_and_rescan(&mut self, pending: Pending) -> Vec<Effect> {
        let scan = self.rescan(pending);
        self.watch_generation = self.scan_generation;
        let mut effects = vec![Effect::Watch {
            dir: self.cwd.clone(),
            generation: self.watch_generation,
        }];
        effects.extend(scan);
        effects
    }

    // Changes to the folder on show (04 FC-11).

    /// Whether the folder on show is being listed: from scratch, or quietly.
    fn listing_folder(&self) -> bool {
        self.scan == ScanState::Loading || self.relisted.is_some()
    }

    /// Lists the folder on show again quietly: the list goes on showing what it has, and takes
    /// the new listing entry by entry once it is complete (see
    /// [`update_entries`](Self::update_entries)), so the cursor, the selection and the rows in
    /// view stay where they are, and the list neither empties nor flickers.
    fn relist(&mut self) -> Vec<Effect> {
        self.relisted = Some(Vec::new());
        self.generation += 1;
        self.scan_generation = self.generation;
        vec![Effect::StartScan {
            dir: self.cwd.clone(),
            generation: self.generation,
        }]
    }

    /// The quiet listing ended with `listed`, which replaces the list: the whole folder, or
    /// what was listed of it before the listing failed, the list then saying why.
    fn relist_done(&mut self, listed: Vec<Entry>, result: Result<(), ScanError>) -> Vec<Effect> {
        let listing = listed
            .into_iter()
            .map(|entry| (entry.name.clone(), Some(entry)))
            .collect();
        let mut effects = self.update_entries(listing, true);
        match result {
            Ok(()) => {
                self.scan = ScanState::Ready;
                effects.extend(self.catch_up());
            }
            Err(err) => self.failed(err),
        }
        effects
    }

    /// The folder on show cannot be listed (any more): the list says why. What the watch
    /// reported meanwhile is of no use; the next change it reports lists the folder again, as
    /// does the rescan it reports when a folder that went is back at the path (see
    /// [`crate::watch`]).
    fn failed(&mut self, err: ScanError) {
        self.scan = ScanState::Failed(err);
        self.forget_changes();
    }

    /// After the folder on show was listed: what the watch reported meanwhile. A listing it
    /// asked for starts now; the changes it found go into the complete list.
    fn catch_up(&mut self) -> Vec<Effect> {
        if std::mem::take(&mut self.stale) {
            self.held.clear();
            return self.relist();
        }
        let held = std::mem::take(&mut self.held);
        if held.is_empty() {
            return Vec::new();
        }
        self.update_entries(held, false)
    }

    /// Drops what the watch reported during a listing: a listing from scratch has it all, and
    /// a folder that cannot be listed has nothing to apply it to.
    fn forget_changes(&mut self) {
        self.held.clear();
        self.stale = false;
    }

    /// Brings the list up to date with `changes`: by name, each entry as it is now, or `None`
    /// for one gone. With `whole`, `changes` is the folder's complete listing, and every entry
    /// it does not name is gone.
    ///
    /// An entry that changed keeps its id, and with it its place in the cursor and the
    /// selection. One that goes takes its selection along, and the cursor moves on to the
    /// entry after it (see [`Selection::replace_cursor`]). The row at the top of the list stays
    /// there, whatever comes and goes above it, unless the list is scrolled to its very top,
    /// where it stays: what appears first in the list is seen.
    fn update_entries(
        &mut self,
        mut changes: HashMap<Box<OsStr>, Option<Entry>>,
        whole: bool,
    ) -> Vec<Effect> {
        let top = self.top_row();

        // The entries that changed, by their ids now, those gone, and those new.
        let mut gone = vec![false; self.entries.len()];
        let mut changed = HashSet::new();
        for entry in &mut self.entries {
            let change = match changes.remove(&*entry.name) {
                Some(change) => change,
                None if whole => None,
                None => continue,
            };
            match change {
                Some(mut now) => {
                    now.id = entry.id;
                    if now != *entry {
                        *entry = now;
                        changed.insert(entry.id);
                    }
                }
                None => gone[entry.id.index()] = true,
            }
        }
        let mut added = Vec::new();
        for mut entry in changes.into_values().flatten() {
            entry.id = EntryId(self.entries.len() as u32);
            added.push(entry.id);
            self.entries.push(entry);
        }
        let removed = gone.contains(&true);
        if changed.is_empty() && added.is_empty() && !removed {
            return Vec::new();
        }

        // Entries that changed so that the list no longer shows them (a folder replaced by a
        // file the filter refuses) leave it as those gone do.
        let unshown: HashSet<EntryId> = changed
            .iter()
            .copied()
            .filter(|id| !self.is_shown(&self.entries[id.index()]))
            .collect();
        let leaves = |id: EntryId| gone[id.index()] || unshown.contains(&id);
        // Where the cursor goes if its entry leaves the list: to the next row that stays, else
        // the one before.
        let successor = self
            .selection
            .cursor_row(&self.view)
            .filter(|&row| leaves(self.view[row]))
            .and_then(|row| {
                let after = self.view[row + 1..].iter();
                let before = self.view[..row].iter().rev();
                after.chain(before).copied().find(|&id| !leaves(id))
            });

        // The entries gone leave, and the others are numbered anew, in order.
        let renumbered: Option<Vec<Option<EntryId>>> = removed.then(|| {
            let mut next = 0;
            (0..self.entries.len())
                .map(|index| {
                    if gone.get(index) == Some(&true) {
                        return None;
                    }
                    let id = EntryId(next);
                    next += 1;
                    Some(id)
                })
                .collect()
        });
        if let Some(renumbered) = &renumbered {
            self.entries
                .retain(|entry| renumbered[entry.id.index()].is_some());
            for (index, entry) in self.entries.iter_mut().enumerate() {
                entry.id = EntryId(index as u32);
            }
        }
        let renumber = |id: EntryId| match &renumbered {
            Some(renumbered) => renumbered[id.index()],
            None => Some(id),
        };
        // The new id of an entry the list goes on showing.
        let kept = |id: EntryId| renumber(id).filter(|_| !unshown.contains(&id));

        // The rows that stay stay in order, and those that changed or are new merge in where
        // they go now.
        let incoming: Vec<EntryId> = changed
            .iter()
            .chain(&added)
            .filter_map(|&id| kept(id))
            .filter(|id| self.is_shown(&self.entries[id.index()]))
            .collect();
        self.view.retain_mut(|id| match renumber(*id) {
            Some(new) if !changed.contains(id) => {
                *id = new;
                true
            }
            _ => false,
        });
        let (entries, order) = (&self.entries, self.sort);
        sort::merge_batch(&mut self.view, incoming, |a, b| {
            order.compare(&entries[a.index()], &entries[b.index()])
        });

        let mode = &self.mode;
        self.selection
            .remap(kept, |id| mode.selectable(&entries[id.index()]));
        if let Some(next) = successor.and_then(kept) {
            self.selection.replace_cursor(next);
        }
        self.hovered = self.hovered.and_then(kept);
        self.last_press = self
            .last_press
            .and_then(|(id, at)| kept(id).map(|id| (id, at)));
        self.settle_cursor();
        self.keep_top_row(top)
    }

    /// The entry the list shows at its top, as it is, and how far into its row the list is
    /// scrolled; `None` when the list is at its very top.
    fn top_row(&self) -> Option<(Entry, f32)> {
        if self.scroll_y <= 0.0 {
            return None;
        }
        let row = (self.scroll_y / ROW_HEIGHT).floor() as usize;
        let id = *self.view.get(row)?;
        let offset = self.scroll_y - row as f32 * ROW_HEIGHT;
        Some((self.entries[id.index()].clone(), offset))
    }

    /// Scrolls the list so that `top`, a [`top_row`](Self::top_row) from before the list
    /// changed, is at its top again: where the entry is now, or where it would be if it is gone
    /// or sorts elsewhere since. The list goes no further than its end.
    fn keep_top_row(&mut self, top: Option<(Entry, f32)>) -> Vec<Effect> {
        let y = match top {
            Some((top, offset)) => {
                let (entries, order) = (&self.entries, self.sort);
                let row = self.view.partition_point(|id| {
                    order.compare(&entries[id.index()], &top) == Ordering::Less
                });
                row as f32 * ROW_HEIGHT + offset
            }
            None => self.scroll_y,
        };
        let bottom = (self.view.len() as f32 * ROW_HEIGHT - self.viewport_height()).max(0.0);
        let y = y.min(bottom);
        if y == self.scroll_y {
            return Vec::new();
        }
        self.scroll_y = y;
        vec![Effect::ScrollTo { y }]
    }

    /// Makes the name entry show `name`, keeping its bytes when the text cannot hold them.
    fn set_name_from(&mut self, name: &OsStr) {
        let text = entry::display_name(name);
        self.name_bytes = (name.to_str() != Some(&*text)).then(|| name.to_owned());
        self.name = text.into();
    }
}

/// How the dialog leaves the folder on show, which decides the history stack it goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leave {
    /// To another folder: onto the back stack, and the forward stack is dropped.
    Navigate,
    /// Back: onto the forward stack.
    GoBack,
    /// Forward: onto the back stack, the rest of the forward stack kept.
    GoForward,
}

/// The folder the dialog opens in (04 §9.1): the first of `candidates` (the parent of the file
/// to save over, the requested folder, the application's last folder) that is an absolute path
/// of a folder, else home.
fn initial_folder(fs: &dyn FsProbe, candidates: [Option<&Path>; 3], home: &Path) -> PathBuf {
    candidates
        .into_iter()
        .flatten()
        .filter(|dir| dir.is_absolute())
        .map(path::normalize)
        .find(|dir| fs.probe(dir) == Probe::Dir)
        .unwrap_or_else(|| home.to_owned())
}

/// `label` without GTK's mnemonic marks: `_` goes, `__` is a `_`.
fn strip_mnemonic(label: &str) -> String {
    let mut stripped = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '_' || chars.next_if_eq(&'_').is_some() {
            stripped.push(c);
        }
    }
    stripped
}

/// The length of `text` as a text input counts it: in graphemes.
fn graphemes(text: &str) -> usize {
    text.graphemes(true).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    use skarn_file_chooser::ipc::{FsPath, Options};

    #[test]
    fn mnemonics_are_stripped() {
        let cases = [
            ("_Open", "Open"),
            ("Save _As", "Save As"),
            ("__init__", "_init_"),
            ("a___b", "a_b"),
            ("trailing_", "trailing"),
            ("_", ""),
            ("plain", "plain"),
            ("_Ärger", "Ärger"),
        ];
        for (label, stripped) in cases {
            assert_eq!(strip_mnemonic(label), stripped, "{label}");
        }
    }

    #[test]
    fn text_positions_are_graphemes() {
        assert_eq!(graphemes(""), 0);
        assert_eq!(graphemes("report"), 6);
        // An accent written as a combining mark is one character on screen.
        assert_eq!(graphemes("cafe\u{301}"), 4);
        assert_eq!(graphemes("🇩🇪.txt"), 5);
    }

    #[test]
    fn modes_and_their_words() {
        let request = |kind, options| Request {
            options,
            ..Request::new(kind)
        };
        let open = |multiple, directory| {
            let options = Options {
                multiple: Some(multiple),
                directory: Some(directory),
                ..Options::default()
            };
            Mode::of(&request(RequestKind::OpenFile, options))
        };
        assert_eq!(
            open(true, false),
            Mode::Open {
                multiple: true,
                directory: false
            }
        );
        assert_eq!(
            Mode::of(&Request::new(RequestKind::OpenFile)),
            Mode::Open {
                multiple: false,
                directory: false
            }
        );
        assert_eq!(Mode::of(&Request::new(RequestKind::SaveFile)), Mode::Save);
        let files = Options {
            files: Some(vec![
                FsPath::Utf8("a.txt".into()),
                FsPath::Bytes(b"b\xff".to_vec()),
            ]),
            ..Options::default()
        };
        let Mode::SaveFiles { files } = Mode::of(&request(RequestKind::SaveFiles, files)) else {
            panic!("not SaveFiles");
        };
        assert_eq!(files[1].as_encoded_bytes(), b"b\xff");
        assert_eq!(
            Mode::of(&Request::new(RequestKind::SaveFiles)),
            Mode::SaveFiles { files: Vec::new() }
        );

        assert_eq!(open(false, true).default_title(), "Select Folder");
        assert_eq!(open(true, true).default_accept_label(), "Select");
        assert!(open(true, true).multiple());
        assert!(!Mode::Save.multiple());
        // Only choosing files hides the files the filter refuses.
        assert!(open(false, false).filters_files());
        assert!(Mode::Save.filters_files());
        assert!(!open(false, true).filters_files());
        assert!(!Mode::SaveFiles { files: Vec::new() }.filters_files());
    }
}
