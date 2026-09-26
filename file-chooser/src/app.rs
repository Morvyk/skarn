//! The dialog's glue to iced (04 §7): the window, the messages its widgets and workers send,
//! and what the model's effects become.
//!
//! Everything the dialog decides is the model's ([`Model`]); iced lives here and in the view. A
//! [`Message`] is an input the model takes: a key, a click, a batch from a folder scan, an icon
//! the icon worker found. What the model asks for in return ([`Effect`]) becomes a task: a
//! scan on a thread of its own, a widget operation (the keyboard focus, a selection in a text
//! input, the list's scroll position), or the answer, after which the dialog remembers what it
//! leaves behind and ends.
//!
//! Two things iced does not tell the model. Which text input has the keyboard: iced sends no
//! focus events, so the keys whose meaning depends on it wait for one widget operation that
//! looks it up (04 §10.2), and the keys pressed after them wait their turn ([`KeyQueue`]). And
//! time: the executor has no timers, so the one delay the dialog needs, before the list says a
//! folder is still being read, runs on a thread.
//!
//! The first folder's scan starts before the window, whose Wayland connection and first frame
//! take a few dozen milliseconds: a folder of a fast disk is listed by then. Nothing started
//! before the window touches Wayland or the environment behind std's back (contract §4.1): the
//! scan, and the watch on the folder that starts with it, are plain file I/O. The icon worker,
//! which may run `gsettings`, starts once the window's connection has taken the dialog's socket
//! out of the environment.
//!
//! The startup trace ([`Startup`]) hears from here when the dialog is prepared, connected and
//! listed, and watches the window's frames until the first.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use iced::advanced::widget::operation::{focusable, Focusable, Outcome};
use iced::advanced::widget::{operate, Id, Operation};
use iced::futures::channel::oneshot;
use iced::keyboard::key::{Named, Physical};
use iced::keyboard::{self, Key};
use iced::task;
use iced::widget::{operation, scrollable};
use iced::window::settings::PlatformSpecific;
use iced::{event, window, Event, Rectangle, Size, Subscription, Task};
use skarn_file_chooser::ipc::{Request, Response};
use tracing::{debug, info, warn};

use crate::icons::{self, Chain, IconEvent, IconHandle, IconKey, IconWorker, Tool};
use crate::mime::{MimeDb, MimeId};
use crate::model::entry::{Entry, EntryFlags, EntryId};
use crate::model::fsprobe::RealFs;
use crate::model::keys::{KeyCode, KeyPress, Mods, TextFocus};
use crate::model::sort::SortColumn;
use crate::model::{Effect, Env, Model, PromptAnswer};
use crate::places::{Place, Places};
use crate::scan::{self, ScanError, ScanEvent};
use crate::state_store::{self, StateStore, MIN_SIZE};
use crate::theme::Theme;
use crate::watch::{self, Change, Watch, WatchEvent};
use crate::{trace_awaits_first_frame, trace_startup, view, Startup};

/// The application id of the dialog's window: what Skarn, and the `.desktop` file that gives
/// the titlebar its icon, know it by.
pub const APP_ID: &str = "skarn-file-chooser";

/// How long a folder is read before the list says "Loading…": a folder of a fast disk is
/// listed by then, and a note that shows for a frame is only a flicker (04 §8.2).
const LOADING_DELAY: Duration = Duration::from_millis(150);

/// Everything the dialog hears of: the window's input, its widgets and its workers.
#[derive(Clone, Debug)]
pub enum Message {
    // The window.
    /// A key pressed; its `focus` is not known yet (see [`needs_focus`] and [`KeyQueue`]).
    Key(KeyPress),
    /// A key whose meaning depends on the focus, with the focus looked up.
    FocusedKey(KeyPress),
    Modifiers(keyboard::Modifiers),
    Resized(Size),
    /// The window's scale factor changed: icons are looked up for the new one.
    Rescaled(f32),
    /// The window's close button.
    CloseRequested,
    /// The window's first frame, drawn from that instant: the end of the startup trace.
    FirstFrame(Instant),

    // The workers.
    ScanBatch(u64, Vec<Entry>),
    ScanDone(u64, Result<(), ScanError>),
    /// The scan of that generation has run for [`LOADING_DELAY`].
    ScanSlow(u64),
    /// The watch of that generation found entries of the folder on show new, changed or gone.
    EntriesChanged(u64, Vec<Change>),
    /// The watch of that generation saw the folder on show change more than it could tell.
    FolderChanged(u64),
    Completions(u64, Vec<(OsString, bool)>),
    Icon(IconEvent),

    // The list.
    RowPressed(EntryId),
    RowEntered(EntryId),
    RowLeft(EntryId),
    HeaderClicked(SortColumn),
    ListScrolled(scrollable::Viewport),
    NewFolderEdited(String),
    NewFolderSubmitted,

    // The header, the location entry and the sidebar.
    /// A place of the sidebar or a breadcrumb.
    Navigate(PathBuf),
    Back,
    Forward,
    Up,
    NewFolder,
    ToggleLocation,
    LocationEdited(String),
    LocationSubmitted,
    /// The completion shown at that index was clicked.
    CompletionPicked(usize),

    // The footer.
    NameEdited(String),
    NameSubmitted,
    FilterPicked(usize),
    /// Option `.1` of the list choice `.0`.
    ChoicePicked(usize, usize),
    ChoiceToggled(usize, bool),
    /// The menu of a pick list opened.
    MenuOpened(Menu),
    /// The menu of a pick list closed at a click outside it. A click on an option closes it too
    /// but says so only by the option picked.
    MenuClosed(Menu),
    HiddenToggled(bool),
    Accept,
    Cancel,

    // Over the list.
    Prompt(PromptAnswer),
    DismissBanner,
}

/// A pick list of the footer, whose menu opens over the dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Filter,
    /// The list choice at that index.
    Choice(usize),
}

/// Shows the dialog for `request` until it has answered. An error is iced's: the window or its
/// renderer could not be made, and the dialog has not answered.
pub fn run(request: Request) -> iced::Result {
    let (mut app, effects) = App::new(&request);
    let first = app.run(effects);
    trace_startup(Startup::Prepared);
    let settings = iced::Settings {
        default_font: app.theme.font,
        default_text_size: app.theme.text_size.into(),
        ..iced::Settings::default()
    };
    let window = app.window_settings();
    // iced boots the dialog through an `Fn`, once, when the window exists.
    let boot = Cell::new(Some((app, first)));
    let boot = move || {
        trace_startup(Startup::Connected);
        let (mut app, first) = boot.take().expect("the dialog boots once");
        let icons = app.start_icon_worker();
        // The scale icons are looked up for: the window's now, `Rescaled` when it changes.
        let scale = window::latest()
            .and_then(window::scale_factor)
            .map(Message::Rescaled);
        (app, Task::batch([first, icons, scale]))
    };
    iced::application(boot, App::update, view::view)
        .title(App::title)
        .theme(App::iced_theme)
        .subscription(App::subscription)
        .settings(settings)
        .window(window)
        .run()
}

/// The dialog: its model, and what it takes to show it and to let it work.
pub struct App {
    model: Model,
    theme: Theme,
    iced_theme: iced::Theme,
    mime: Arc<MimeDb>,
    icons: Icons,
    /// Where the dialog remembers its state; `None` without a state directory.
    store: Option<StateStore>,
    /// The requesting application's key in the store.
    app_key: String,
    scan: Option<RunningScan>,
    /// Whether the scan under way has run long enough to say so.
    slow_scan: bool,
    /// The watch on the folder on show; `None` when the folder cannot be watched.
    watch: Option<RunningWatch>,
    /// The completion's listing under way: its generation, and its task, stopped when the
    /// names of another folder are wanted instead.
    listing: Option<(u64, task::Handle)>,
    /// The keys waiting for the focus to be looked up, or for a key before them to.
    keys: KeyQueue,
    /// The pick list whose menu is open, if any.
    menu: Option<Menu>,
    /// When the dialog started: the list's dates are "today" or "yesterday" from then.
    now: SystemTime,
    /// Writes the answer: [`crate::respond`], or a recorder in the tests.
    respond: fn(&Response),
}

/// The folder scan under way.
struct RunningScan {
    generation: u64,
    cancel: Arc<AtomicBool>,
    task: task::Handle,
}

/// The watch on the folder on show, and the task that hands on what it reports. The model tells
/// its reports from those of the watches before by their generation.
struct RunningWatch {
    /// Stops the watch's thread when dropped.
    _watch: Watch,
    task: task::Handle,
}

impl App {
    /// The dialog for `request`, and the effects its model starts with: the first folder's
    /// watch and scan, and a Save dialog's focus on the name.
    fn new(request: &Request) -> (App, Vec<Effect>) {
        let theme = Theme::load();
        let store = StateStore::open();
        let app_key = state_store::app_key(request).to_owned();
        let memory = store
            .as_ref()
            .map(|store| store.load(&app_key))
            .unwrap_or_default();
        let mime = Arc::new(MimeDb::load());
        let env = Env {
            home: dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            places: Places::load(),
            mime: Arc::clone(&mime),
            fs: Box::new(RealFs),
        };
        let (model, effects) = Model::new(request, env, &memory);
        let mut app = App::with(model, theme, mime);
        app.store = store;
        app.app_key = app_key;
        (app, effects)
    }

    /// The dialog showing `model`, with no store to remember it in and no icon worker yet.
    fn with(model: Model, theme: Theme, mime: Arc<MimeDb>) -> App {
        App {
            model,
            iced_theme: theme.iced(),
            theme,
            mime,
            icons: Icons::new(),
            store: None,
            app_key: String::new(),
            scan: None,
            slow_scan: false,
            watch: None,
            listing: None,
            keys: KeyQueue::default(),
            menu: None,
            now: SystemTime::now(),
            respond: crate::respond,
        }
    }

    /// The window: at the size the application's dialog was left at, never smaller than the
    /// dialog can be laid out in, closing only when the dialog has answered.
    fn window_settings(&self) -> window::Settings {
        let size = self.model.window_size();
        window::Settings {
            size: Size::new(size.width as f32, size.height as f32),
            min_size: Some(Size::new(MIN_SIZE.width as f32, MIN_SIZE.height as f32)),
            // The close button cancels, and the dialog ends once it has answered.
            exit_on_close_request: false,
            platform_specific: PlatformSpecific {
                application_id: APP_ID.to_owned(),
                ..PlatformSpecific::default()
            },
            ..window::Settings::default()
        }
    }

    /// Starts the icon worker, whose answers come back as [`Message::Icon`], and asks it
    /// whether the bookmarks' folders exist, after the first icons.
    fn start_icon_worker(&mut self) -> Task<Message> {
        let (worker, events) = IconWorker::spawn(self.theme.icon_theme.clone());
        self.icons.worker = Some(worker);
        self.request_icons();
        let bookmarks = &self.model.places().bookmarks;
        let folders = bookmarks.iter().map(|place| place.path.clone()).collect();
        self.icons.check_folders(folders);
        Task::run(events, Message::Icon)
    }

    // What the view shows.

    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Whether the folder being read has taken long enough for the list to say so.
    pub fn slow_scan(&self) -> bool {
        self.slow_scan
    }

    /// The time the list's dates are shown relative to.
    pub fn now(&self) -> SystemTime {
        self.now
    }

    /// The icon of the row `id`: the icon theme's, once the worker found it, else the
    /// dialog's own folder or file icon.
    pub fn entry_icon(&self, id: EntryId) -> IconHandle {
        let key = self
            .icons
            .key(self.chain(self.model.entry(id)), icons::LIST_SIZE);
        self.icons.handle(&key)
    }

    /// The icon of the folder being made: a plain folder's.
    pub fn new_folder_icon(&self) -> IconHandle {
        self.icons.handle(&self.new_folder_key())
    }

    fn new_folder_key(&self) -> IconKey {
        self.icons
            .key(Chain::folder(Path::new(""), &[]), icons::LIST_SIZE)
    }

    /// The icon of `place` in the sidebar.
    pub fn place_icon(&self, place: &Place) -> IconHandle {
        let key = self.icons.key(Chain::place(place), icons::SIDEBAR_SIZE);
        self.icons.handle(&key)
    }

    /// The icon of the first breadcrumb, `icon`: that of the place the crumbs start at (Home,
    /// a volume, Computer), which the sidebar shows too. It is the sidebar's icon, asked for
    /// with the places', drawn smaller.
    pub fn crumb_icon(&self, icon: &str) -> IconHandle {
        let key = self
            .icons
            .key(Chain::place_named(icon), icons::SIDEBAR_SIZE);
        self.icons.handle(&key)
    }

    /// The icon of a toolbar button.
    pub fn tool_icon(&self, tool: Tool) -> IconHandle {
        let key = self.icons.key(Chain::tool(tool), icons::TOOLBAR_SIZE);
        self.icons.handle(&key)
    }

    /// Whether the folder `place` opens was found missing: a bookmark of a folder removed
    /// since, or on a disk that is not mounted.
    pub fn is_missing(&self, place: &Place) -> bool {
        self.icons.missing.contains(&place.path)
    }

    fn title(&self) -> String {
        self.model.title().to_owned()
    }

    pub fn iced_theme(&self) -> iced::Theme {
        self.iced_theme.clone()
    }

    // Input.

    fn subscription(&self) -> Subscription<Message> {
        let events = event::listen_with(on_event);
        // Frames that are only watched cost nothing: the first is the window's first drawing,
        // and the watch ends with it.
        if trace_awaits_first_frame() {
            Subscription::batch([events, window::frames().map(Message::FirstFrame)])
        } else {
            events
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        // A focus to look up after the widget operations of the effects.
        let mut look_up = None;
        let effects = match message {
            Message::Key(key) => match self.keys.pressed(key) {
                Some(Turn::Handle(key)) => self.key(key),
                Some(Turn::LookUp(key)) => {
                    look_up = Some(key);
                    Vec::new()
                }
                None => Vec::new(),
            },
            // The keys that waited behind this one follow it, up to the next that needs the
            // focus, which is looked up once theirs have moved it (a Tab's).
            Message::FocusedKey(key) => {
                let mut effects = self.key(key);
                for turn in self.keys.focused() {
                    match turn {
                        Turn::Handle(key) => effects.extend(self.key(key)),
                        Turn::LookUp(key) => look_up = Some(key),
                    }
                }
                effects
            }
            Message::Modifiers(modifiers) => {
                self.model.modifiers_changed(mods(modifiers));
                Vec::new()
            }
            Message::Resized(size) => {
                self.resized(size);
                Vec::new()
            }
            Message::Rescaled(factor) => {
                self.icons.scale = icons::lookup_scale(factor);
                Vec::new()
            }
            Message::CloseRequested | Message::Cancel => self.model.cancel(),
            Message::FirstFrame(drawn) => {
                trace_startup(Startup::FirstFrame(drawn));
                Vec::new()
            }

            Message::ScanBatch(generation, entries) => self.model.scan_batch(generation, entries),
            Message::ScanDone(generation, result) => {
                if self
                    .scan
                    .as_ref()
                    .is_some_and(|scan| scan.generation == generation)
                {
                    self.scan = None;
                }
                let effects = self.model.scan_done(generation, result);
                trace_startup(Startup::Listed(self.model.rows().len()));
                effects
            }
            Message::ScanSlow(generation) => {
                if self
                    .scan
                    .as_ref()
                    .is_some_and(|scan| scan.generation == generation)
                {
                    self.slow_scan = true;
                }
                Vec::new()
            }
            Message::EntriesChanged(generation, changes) => {
                self.model.entries_changed(generation, changes)
            }
            Message::FolderChanged(generation) => self.model.folder_changed(generation),
            Message::Completions(generation, names) => {
                if self
                    .listing
                    .as_ref()
                    .is_some_and(|&(listing, _)| listing == generation)
                {
                    self.listing = None;
                }
                self.model.completions(generation, names)
            }
            Message::Icon(event) => {
                self.icons.answered(event);
                Vec::new()
            }

            Message::RowPressed(id) => self.model.row_pressed(id, Instant::now()),
            Message::RowEntered(id) => {
                self.model.row_hovered(Some(id));
                Vec::new()
            }
            // The row the pointer left, unless it entered another already: rows higher in
            // the list hear of the pointer first.
            Message::RowLeft(id) => {
                if self.model.hovered() == Some(id) {
                    self.model.row_hovered(None);
                }
                Vec::new()
            }
            Message::HeaderClicked(column) => self.model.header_clicked(column),
            Message::ListScrolled(viewport) => {
                let height = viewport.bounds().height;
                self.model.scrolled(viewport.absolute_offset().y, height);
                Vec::new()
            }
            Message::NewFolderEdited(name) => {
                self.model.new_folder_edited(name);
                Vec::new()
            }
            Message::NewFolderSubmitted => self.model.new_folder_submitted(),

            Message::Navigate(dir) => self.model.navigate(dir),
            Message::Back => self.model.go_back(),
            Message::Forward => self.model.go_forward(),
            Message::Up => self.model.go_up(),
            Message::NewFolder => self.model.new_folder(),
            Message::ToggleLocation => self.model.toggle_location(),
            Message::LocationEdited(text) => self.model.location_edited(text),
            Message::LocationSubmitted => self.model.location_submitted(),
            Message::CompletionPicked(index) => self.model.completion_picked(index),

            Message::NameEdited(name) => self.model.name_edited(name),
            Message::NameSubmitted => self.model.name_submitted(),
            Message::FilterPicked(index) => {
                self.menu_closed(Menu::Filter);
                self.model.filter_picked(index)
            }
            Message::ChoicePicked(choice, option) => {
                self.menu_closed(Menu::Choice(choice));
                self.model.choice_picked(choice, option)
            }
            Message::ChoiceToggled(choice, on) => self.model.choice_toggled(choice, on),
            Message::HiddenToggled(on) => self.model.set_hidden(on),
            // A click on another pick list closes the open one and opens its own, in the
            // order of the two in the window.
            Message::MenuOpened(menu) => {
                self.menu = Some(menu);
                Vec::new()
            }
            Message::MenuClosed(menu) => {
                self.menu_closed(menu);
                Vec::new()
            }
            Message::Accept => self.model.accept(),

            Message::Prompt(answer) => self.model.prompt_answer(answer),
            Message::DismissBanner => {
                self.model.dismiss_banner();
                Vec::new()
            }
        };
        let look_up = match look_up {
            Some(key) => look_up_focus(key),
            None => Task::none(),
        };
        let task = self.run_then(effects, look_up);
        self.request_icons();
        task
    }

    /// Hands `key` to the model, the keys pressed before it having been.
    ///
    /// Esc with a pick list's menu open is the menu's, to close it, but iced's menu takes no
    /// keys, and the model would take it for the dialog's own, cancelling the whole request
    /// with nothing else open. It does nothing; the menu closes at the next click.
    fn key(&mut self, key: KeyPress) -> Vec<Effect> {
        if key.key == KeyCode::Escape && self.menu.is_some() {
            return Vec::new();
        }
        self.model.key(key, Instant::now())
    }

    /// The menu of `menu` closed, unless another opened since.
    fn menu_closed(&mut self, menu: Menu) {
        if self.menu == Some(menu) {
            self.menu = None;
        }
    }

    /// The window's new size, which the model remembers when it is the user's doing. Wayland
    /// sends the size again when the scale changes, which is no resize.
    fn resized(&mut self, size: Size) {
        let known = self.model.window_size();
        let (width, height) = (size.width.round() as u32, size.height.round() as u32);
        if (width, height) != (known.width, known.height) {
            self.model.resized(size.width, size.height);
        }
    }

    // Effects.

    /// What the model asked for, as one task. Workers run side by side; the widget operations
    /// run one after the other in the model's order, as a text input's selection must follow
    /// its focus, which puts the text cursor at the end.
    fn run(&mut self, effects: Vec<Effect>) -> Task<Message> {
        self.run_then(effects, Task::none())
    }

    /// What the model asked for, as [`run`](Self::run) makes it, and `then` after its widget
    /// operations.
    fn run_then(&mut self, effects: Vec<Effect>, then: Task<Message>) -> Task<Message> {
        let mut tasks = Vec::new();
        let mut operations = Task::none();
        for effect in effects {
            let operation = match effect {
                Effect::Watch { dir, generation } => {
                    tasks.push(self.watch(dir, generation));
                    continue;
                }
                Effect::StartScan { dir, generation } => {
                    tasks.push(self.start_scan(dir, generation));
                    continue;
                }
                Effect::ListCompletions { dir, generation } => {
                    tasks.push(self.list_completions(dir, generation));
                    continue;
                }
                Effect::Finish(response) => {
                    tasks.push(self.finish(&response));
                    continue;
                }
                Effect::ScrollTo { y } => operation::scroll_to(
                    view::LIST,
                    operation::AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                ),
                Effect::Focus(field) => operation::focus(view::input_id(field)),
                Effect::Unfocus => operate(focusable::unfocus()),
                Effect::Select(field, start, end) => {
                    operation::select_range(view::input_id(field), start, end)
                }
            };
            operations = operations.chain(operation);
        }
        tasks.push(operations.chain(then));
        Task::batch(tasks)
    }

    /// Lists `dir` for the model, in place of the scan under way, which is stopped.
    fn start_scan(&mut self, dir: PathBuf, generation: u64) -> Task<Message> {
        self.stop_scan();
        let cancel = Arc::new(AtomicBool::new(false));
        let events = scan::spawn(dir, Arc::clone(&self.mime), generation, Arc::clone(&cancel));
        let (scan, task) = Task::run(events, |event| match event {
            ScanEvent::Batch(generation, entries) => Message::ScanBatch(generation, entries),
            ScanEvent::Done(generation, result) => Message::ScanDone(generation, result),
        })
        .abortable();
        self.scan = Some(RunningScan {
            generation,
            cancel,
            task,
        });
        self.slow_scan = false;
        let slow = after(LOADING_DELAY).map(move |()| Message::ScanSlow(generation));
        Task::batch([scan, slow])
    }

    /// Stops the scan under way: its thread at the next entry, and its task at once, so no
    /// batch it has sent is handed on.
    fn stop_scan(&mut self) {
        if let Some(scan) = self.scan.take() {
            scan.cancel.store(true, Ordering::Relaxed);
            scan.task.abort();
        }
    }

    /// Watches `dir` for the model, in place of the folder watched before, whose watch stops.
    /// The watch follows the path: a folder that is not there is waited for, and listed when
    /// it comes (see [`crate::watch`]). A folder that cannot be watched is shown as it was
    /// listed, until the user lists it again.
    fn watch(&mut self, dir: PathBuf, generation: u64) -> Task<Message> {
        self.stop_watch();
        let (watch, events) = match watch::spawn(dir.clone(), Arc::clone(&self.mime), generation) {
            Ok(watch) => watch,
            Err(err) => {
                let dir = dir.display();
                // A folder that is unreadable says so in the list. Any other folder is shown
                // without following its changes: the user's inotify limits are hit.
                match err.kind() {
                    io::ErrorKind::PermissionDenied => {
                        debug!(%dir, "cannot watch the folder: {err}");
                    }
                    _ => info!(%dir, "cannot watch the folder for changes: {err}"),
                }
                return Task::none();
            }
        };
        let (reports, task) = Task::run(events, |event| match event {
            WatchEvent::Changed(generation, changes) => {
                Message::EntriesChanged(generation, changes)
            }
            WatchEvent::Rescan(generation) => Message::FolderChanged(generation),
        })
        .abortable();
        self.watch = Some(RunningWatch {
            _watch: watch,
            task,
        });
        reports
    }

    /// Stops the watch on the folder: its thread, and its task at once, so nothing it has
    /// reported is handed on.
    fn stop_watch(&mut self) {
        if let Some(watch) = self.watch.take() {
            watch.task.abort();
        }
    }

    /// Lists the names of `dir` for the completion, as [`Message::Completions`], in place of
    /// the listing under way, whose names are of no use any more. A lister that could not
    /// start lists nothing.
    fn list_completions(&mut self, dir: PathBuf, generation: u64) -> Task<Message> {
        if let Some((_, task)) = self.listing.take() {
            task.abort();
        }
        let (names, task) = Task::future(scan::spawn_names(dir))
            .map(move |names| Message::Completions(generation, names.unwrap_or_default()))
            .abortable();
        self.listing = Some((generation, task));
        names
    }

    /// Answers the request (04 §4.5, step 9): writes the response line, remembers the
    /// dialog's state for the application's next dialog, and ends. The model takes no input
    /// after this.
    fn finish(&mut self, response: &Response) -> Task<Message> {
        (self.respond)(response);
        self.stop_scan();
        self.stop_watch();
        if let Some(store) = &self.store {
            // Nothing precious: the answer is out, and the next dialog starts from the
            // defaults.
            if let Err(err) = store.save(&self.app_key, &self.model.memory()) {
                warn!(dir = %store.dir().display(), "cannot remember the dialog's state: {err}");
            }
        }
        iced::exit()
    }

    // Icons.

    /// The icon chain of `entry`: its type's, made once per type, or that of the folder or
    /// broken link it is.
    fn chain(&self, entry: &Entry) -> Chain {
        if entry.is_dir() || entry.flags.contains(EntryFlags::BROKEN) {
            let special = &self.model.places().places;
            return Chain::entry(entry, self.model.cwd(), &self.mime, special);
        }
        let mut files = self.icons.file_chains.borrow_mut();
        let chain = files
            .entry(entry.mime)
            .or_insert_with(|| Chain::file(&self.mime, entry.mime));
        chain.clone()
    }

    /// Asks the icon worker for the icons the window draws that it was not asked for yet: the
    /// rows the list builds, the new folder's, and those of the places and the toolbar, which
    /// are asked for once per scale.
    fn request_icons(&mut self) {
        if self.icons.worker.is_none() {
            return;
        }
        let rows = &self.model.rows()[view::list::built_rows(&self.model)];
        let mut keys: Vec<IconKey> = rows
            .iter()
            .map(|&id| {
                self.icons
                    .key(self.chain(self.model.entry(id)), icons::LIST_SIZE)
            })
            .collect();
        if self.model.new_folder_name().is_some() {
            keys.push(self.new_folder_key());
        }
        if self.icons.fixed_scale != Some(self.icons.scale) {
            self.icons.fixed_scale = Some(self.icons.scale);
            for place in self.model.places().iter() {
                keys.push(self.icons.key(Chain::place(place), icons::SIDEBAR_SIZE));
            }
            for tool in Tool::ALL {
                keys.push(self.icons.key(Chain::tool(tool), icons::TOOLBAR_SIZE));
            }
        }
        self.icons.ask(keys);
    }
}

#[cfg(test)]
impl App {
    /// The dialog showing `model`, for the tests, started with `effects` as the model's first:
    /// in Skarn's default colours, answering into `respond`, with neither a store nor an icon
    /// worker.
    pub fn for_tests(
        model: Model,
        effects: Vec<Effect>,
        mime: Arc<MimeDb>,
        respond: fn(&Response),
    ) -> App {
        let theme = Theme::new(&crate::theme::Decorations::default());
        let mut app = App::with(model, theme, mime);
        app.respond = respond;
        let _ = app.run(effects);
        app
    }

    /// Takes `message` as the running dialog does. The tasks it makes are dropped: a key that
    /// waits for the focus to be looked up waits, and the keys after it with it, until the
    /// test sends its [`Message::FocusedKey`]; and scans run but send nothing.
    pub fn send(&mut self, message: Message) {
        let _ = self.update(message);
    }

    /// The generation of the folder scan under way.
    pub fn scanning(&self) -> Option<u64> {
        self.scan.as_ref().map(|scan| scan.generation)
    }

    /// Whether the folder on show is watched.
    pub fn watching(&self) -> bool {
        self.watch.is_some()
    }

    /// The generation of the completion's listing under way.
    pub fn listing(&self) -> Option<u64> {
        self.listing.as_ref().map(|&(generation, _)| generation)
    }

    pub fn model_mut(&mut self) -> &mut Model {
        &mut self.model
    }
}

/// The icons the window draws: what the icon worker found, and what it was asked for; and the
/// folders it found missing.
struct Icons {
    worker: Option<IconWorker>,
    /// The scale icons are looked up at (see [`icons::lookup_scale`]).
    scale: u16,
    /// The scale the places' and the toolbar's icons were asked for at.
    fixed_scale: Option<u16>,
    found: HashMap<IconKey, IconHandle>,
    asked: HashSet<IconKey>,
    /// The bookmarked folders the worker found missing.
    missing: HashSet<PathBuf>,
    /// The icon chain of each file type met: the MIME database lists a type's icon names
    /// anew on each call, and the view asks for every row on every frame.
    file_chains: RefCell<HashMap<MimeId, Chain>>,
}

impl Icons {
    /// No icons yet, and no worker to find them, at scale 1 until the window says otherwise.
    fn new() -> Icons {
        Icons {
            worker: None,
            scale: 1,
            fixed_scale: None,
            found: HashMap::new(),
            asked: HashSet::new(),
            missing: HashSet::new(),
            file_chains: RefCell::new(HashMap::new()),
        }
    }

    fn key(&self, chain: Chain, size: u16) -> IconKey {
        IconKey::new(chain, size, self.scale)
    }

    /// The icon of `key` as found, else what stands in for it until then.
    fn handle(&self, key: &IconKey) -> IconHandle {
        match self.found.get(key) {
            Some(handle) => handle.clone(),
            None => key.placeholder(),
        }
    }

    /// Asks the worker for those of `keys` it was not asked for yet, each once.
    fn ask(&mut self, keys: Vec<IconKey>) {
        let Some(worker) = &self.worker else {
            return;
        };
        let mut new = Vec::new();
        for key in keys {
            if self.asked.insert(key.clone()) {
                new.push(key);
            }
        }
        if !new.is_empty() {
            debug!(icons = new.len(), "asking for icons");
            worker.resolve(new);
        }
    }

    /// Asks the worker whether the folders at `paths` exist.
    fn check_folders(&self, paths: Vec<PathBuf>) {
        if let Some(worker) = &self.worker {
            worker.check_folders(paths);
        }
    }

    fn answered(&mut self, event: IconEvent) {
        match event {
            IconEvent::Resolved(key, handle) => {
                self.found.insert(key, handle);
            }
            IconEvent::FolderChecked(path, true) => {
                self.missing.remove(&path);
            }
            IconEvent::FolderChecked(path, false) => {
                debug!(path = %path.display(), "bookmarked folder missing");
                self.missing.insert(path);
            }
        }
    }
}

/// The window's events the dialog takes: keys, and what happens to the window.
pub fn on_event(event: Event, status: event::Status, _window: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            text,
            repeat,
            ..
        }) => Some(Message::Key(KeyPress {
            key: key_code(&key, physical_key),
            mods: mods(modifiers),
            text: text.map(|text| text.to_string()),
            captured: status == event::Status::Captured,
            focus: TextFocus::None,
            repeat,
        })),
        Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
            Some(Message::Modifiers(modifiers))
        }
        Event::Window(window::Event::Resized(size)) => Some(Message::Resized(size)),
        Event::Window(window::Event::Rescaled(factor)) => Some(Message::Rescaled(factor)),
        Event::Window(window::Event::CloseRequested) => Some(Message::CloseRequested),
        _ => None,
    }
}

/// `key` as the model's key map knows it. A character key is the character its key has on a
/// Latin layout, in lower case, so Ctrl+L is Ctrl+L on a Cyrillic layout too, as Skarn's
/// bindings are.
fn key_code(key: &Key, physical: Physical) -> KeyCode {
    match key {
        Key::Named(named) => match named {
            Named::ArrowUp => KeyCode::Up,
            Named::ArrowDown => KeyCode::Down,
            Named::ArrowLeft => KeyCode::Left,
            Named::ArrowRight => KeyCode::Right,
            Named::PageUp => KeyCode::PageUp,
            Named::PageDown => KeyCode::PageDown,
            Named::Home => KeyCode::Home,
            Named::End => KeyCode::End,
            Named::Enter => KeyCode::Enter,
            Named::Escape => KeyCode::Escape,
            Named::Backspace => KeyCode::Backspace,
            Named::Tab => KeyCode::Tab,
            Named::Space => KeyCode::Space,
            Named::F5 => KeyCode::F5,
            _ => KeyCode::Other,
        },
        Key::Character(text) if text.as_str() == " " => KeyCode::Space,
        _ => match key.to_latin(physical) {
            Some(c) => KeyCode::Char(c.to_lowercase().next().unwrap_or(c)),
            None => KeyCode::Other,
        },
    }
}

fn mods(modifiers: keyboard::Modifiers) -> Mods {
    Mods {
        ctrl: modifiers.control(),
        shift: modifiers.shift(),
        alt: modifiers.alt(),
        logo: modifiers.logo(),
    }
}

/// Whether what `key` does depends on the text input that has the keyboard, which the glue
/// then looks up (04 §10.2): the arrows and pages move the list's cursor or the completion's
/// highlight, Space selects in the list, Tab completes or moves the focus. A text input takes
/// the other keys it handles itself, which `captured` tells.
fn needs_focus(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Space
            | KeyCode::Tab
    )
}

/// The keys pressed, in the order they reach the model (04 §10.2).
///
/// A key whose meaning depends on the focus ([`needs_focus`]) waits for a widget operation to
/// look the focus up, whose answer comes back as a message of its own
/// ([`Message::FocusedKey`]), a turn of the event loop or more later. The keys pressed
/// meanwhile wait behind it. Handled at once, a Down and an Enter pressed within one turn (a
/// slow frame, a macro) would be Enter, then Down, and open the file the cursor was on before.
#[derive(Debug, Default)]
struct KeyQueue {
    /// Whether a key waits for the focus to be looked up.
    waiting: bool,
    /// The keys pressed after it, in order.
    queued: VecDeque<KeyPress>,
}

/// What becomes of a key now.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// The model takes it.
    Handle(KeyPress),
    /// The focus is looked up for it, and the keys after it wait.
    LookUp(KeyPress),
}

impl KeyQueue {
    /// `key` was pressed: what becomes of it now, or `None` while it waits behind another.
    fn pressed(&mut self, key: KeyPress) -> Option<Turn> {
        if self.waiting {
            self.queued.push_back(key);
            None
        } else if needs_focus(key.key) {
            self.waiting = true;
            Some(Turn::LookUp(key))
        } else {
            Some(Turn::Handle(key))
        }
    }

    /// The focus of the key that waited was found: what becomes of the keys behind it, in
    /// order, up to the next that needs the focus, behind which the others go on waiting.
    fn focused(&mut self) -> Vec<Turn> {
        self.waiting = false;
        let mut turns = Vec::new();
        while let Some(key) = self.queued.pop_front() {
            if needs_focus(key.key) {
                self.waiting = true;
                turns.push(Turn::LookUp(key));
                break;
            }
            turns.push(Turn::Handle(key));
        }
        turns
    }
}

/// Looks up the text input that has the keyboard for `key`, which comes back with it as a
/// [`Message::FocusedKey`].
fn look_up_focus(key: KeyPress) -> Task<Message> {
    operate(FocusedInput::default()).map(move |focus| {
        Message::FocusedKey(KeyPress {
            focus,
            ..key.clone()
        })
    })
}

/// Finds the dialog's text input that has the keyboard focus.
///
/// It always answers, [`TextFocus::None`] when no input has the focus. iced's own
/// `is_focused` answers only when its input is on screen, and a task waiting for an input that
/// is not (the name entry of an Open dialog) would wait for ever, and the key with it.
#[derive(Default)]
struct FocusedInput(TextFocus);

impl Operation<TextFocus> for FocusedInput {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<TextFocus>)) {
        operate(self);
    }

    fn focusable(&mut self, id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        if state.is_focused() {
            if let Some(focus) = id.and_then(view::focus_of) {
                self.0 = focus;
            }
        }
    }

    fn finish(&self) -> Outcome<TextFocus> {
        Outcome::Some(self.0)
    }
}

/// A task that ends after `delay`, timed on a thread of its own: the executor has no timers.
/// If the thread cannot start, it ends at once.
fn after(delay: Duration) -> Task<()> {
    let (done, finished) = oneshot::channel();
    let timer = thread::Builder::new().name("timer".into()).spawn(move || {
        thread::sleep(delay);
        let _ = done.send(());
    });
    if let Err(err) = timer {
        warn!("cannot start a timer: {err}");
    }
    Task::future(finished).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use iced::futures::executor::block_on;
    use iced::futures::StreamExt;
    use iced::keyboard::key::Code;
    use iced::keyboard::Modifiers;
    use iced_test::runtime::task::into_stream;
    use iced_test::runtime::Action;
    use skarn_file_chooser::ipc::{FsPath, RequestKind};

    const IGNORED: event::Status = event::Status::Ignored;

    /// What the window's key press becomes.
    fn press(
        key: Key,
        physical: Physical,
        modifiers: Modifiers,
        text: Option<&str>,
        status: event::Status,
    ) -> KeyPress {
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: physical,
            location: keyboard::Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat: false,
        });
        match on_event(event, status, window::Id::unique()) {
            Some(Message::Key(key)) => key,
            other => panic!("not a key: {other:?}"),
        }
    }

    fn character(text: &str) -> Key {
        Key::Character(text.into())
    }

    #[test]
    fn keys_are_taken_on_a_latin_layout() {
        // Ctrl+L on a Cyrillic layout is Ctrl+L.
        let key = press(
            character("д"),
            Physical::Code(Code::KeyL),
            Modifiers::CTRL,
            None,
            IGNORED,
        );
        assert_eq!(key.key, KeyCode::Char('l'));
        assert!(key.mods.ctrl && !key.mods.shift);
        assert_eq!(key.focus, TextFocus::None);
        // A capital types its capital, and is its letter's key.
        let key = press(
            character("A"),
            Physical::Code(Code::KeyA),
            Modifiers::SHIFT,
            Some("A"),
            IGNORED,
        );
        assert_eq!(key.key, KeyCode::Char('a'));
        assert_eq!(key.text.as_deref(), Some("A"));
        assert!(key.mods.shift);
        assert_eq!(key.printable(), Some("A"));
        // `~` opens the location entry.
        let key = press(
            character("~"),
            Physical::Code(Code::Backquote),
            Modifiers::SHIFT,
            Some("~"),
            IGNORED,
        );
        assert_eq!(key.key, KeyCode::Char('~'));
    }

    #[test]
    fn named_keys_and_space() {
        let unidentified = Physical::Unidentified(keyboard::key::NativeCode::Unidentified);
        let named = |named: Named| {
            let key = press(
                Key::Named(named),
                unidentified,
                Modifiers::default(),
                None,
                IGNORED,
            );
            key.key
        };
        assert_eq!(named(Named::ArrowUp), KeyCode::Up);
        assert_eq!(named(Named::ArrowLeft), KeyCode::Left);
        assert_eq!(named(Named::PageDown), KeyCode::PageDown);
        assert_eq!(named(Named::End), KeyCode::End);
        assert_eq!(named(Named::Enter), KeyCode::Enter);
        assert_eq!(named(Named::Escape), KeyCode::Escape);
        assert_eq!(named(Named::Backspace), KeyCode::Backspace);
        assert_eq!(named(Named::Tab), KeyCode::Tab);
        assert_eq!(named(Named::F5), KeyCode::F5);
        assert_eq!(named(Named::F6), KeyCode::Other);
        assert_eq!(named(Named::Space), KeyCode::Space);
        // winit names Space; iced's simulator types it.
        let space = press(
            character(" "),
            unidentified,
            Modifiers::default(),
            Some(" "),
            IGNORED,
        );
        assert_eq!(space.key, KeyCode::Space);
        assert_eq!(space.printable(), Some(" "));
        // A text input took Enter: captured.
        let enter = press(
            Key::Named(Named::Enter),
            unidentified,
            Modifiers::default(),
            None,
            event::Status::Captured,
        );
        assert!(enter.captured);
        assert!(!enter.repeat);
        // A key held down repeats, which answers no prompt.
        let held = Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter),
            modified_key: Key::Named(Named::Enter),
            physical_key: unidentified,
            location: keyboard::Location::Standard,
            modifiers: Modifiers::default(),
            text: None,
            repeat: true,
        });
        match on_event(held, IGNORED, window::Id::unique()) {
            Some(Message::Key(held)) => assert!(held.repeat && held.key == KeyCode::Enter),
            other => panic!("not a key: {other:?}"),
        }
    }

    #[test]
    fn only_the_list_and_completion_keys_ask_for_the_focus() {
        for key in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Space,
            KeyCode::Tab,
        ] {
            assert!(needs_focus(key), "{key:?}");
        }
        for key in [
            KeyCode::Enter,
            KeyCode::Escape,
            KeyCode::Home,
            KeyCode::Backspace,
            KeyCode::Char('l'),
        ] {
            assert!(!needs_focus(key), "{key:?}");
        }
    }

    #[test]
    fn keys_wait_behind_a_key_whose_focus_is_looked_up() {
        let key = KeyPress::new;
        let mut keys = KeyQueue::default();
        assert_eq!(
            keys.pressed(key(KeyCode::Enter)),
            Some(Turn::Handle(key(KeyCode::Enter)))
        );
        assert_eq!(
            keys.pressed(key(KeyCode::Down)),
            Some(Turn::LookUp(key(KeyCode::Down)))
        );
        for code in [
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Char('a'),
            KeyCode::Up,
        ] {
            assert_eq!(keys.pressed(key(code)), None);
        }
        // Up to the next key whose focus is looked up, after those before it.
        assert_eq!(
            keys.focused(),
            [
                Turn::Handle(key(KeyCode::Enter)),
                Turn::LookUp(key(KeyCode::Tab))
            ]
        );
        assert_eq!(keys.pressed(key(KeyCode::Escape)), None);
        assert_eq!(
            keys.focused(),
            [
                Turn::Handle(key(KeyCode::Char('a'))),
                Turn::LookUp(key(KeyCode::Up))
            ]
        );
        assert_eq!(keys.focused(), [Turn::Handle(key(KeyCode::Escape))]);
        assert!(keys.focused().is_empty());
        assert_eq!(
            keys.pressed(key(KeyCode::Home)),
            Some(Turn::Handle(key(KeyCode::Home)))
        );
    }

    #[test]
    fn window_events() {
        let id = window::Id::unique();
        let window = |event| on_event(Event::Window(event), IGNORED, id);
        assert!(matches!(
            window(window::Event::CloseRequested),
            Some(Message::CloseRequested)
        ));
        assert!(matches!(
            window(window::Event::Resized(Size::new(800.0, 600.0))),
            Some(Message::Resized(size)) if size == Size::new(800.0, 600.0)
        ));
        assert!(matches!(
            window(window::Event::Rescaled(1.5)),
            Some(Message::Rescaled(1.5))
        ));
        assert!(window(window::Event::Focused).is_none());
        let modifiers = Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::ALT));
        assert!(matches!(
            on_event(modifiers, IGNORED, id),
            Some(Message::Modifiers(Modifiers::ALT))
        ));
        assert_eq!(
            mods(Modifiers::CTRL | Modifiers::LOGO),
            Mods {
                ctrl: true,
                logo: true,
                ..Mods::default()
            }
        );
    }

    /// A focusable widget's state, for [`FocusedInput`].
    struct State(bool);

    impl Focusable for State {
        fn is_focused(&self) -> bool {
            self.0
        }

        fn focus(&mut self) {
            self.0 = true;
        }

        fn unfocus(&mut self) {
            self.0 = false;
        }
    }

    #[test]
    fn the_focused_input_is_always_answered() {
        let bounds = Rectangle::default();
        let mut operation = FocusedInput::default();
        // Focused widgets that are not the dialog's inputs, and inputs without the focus.
        operation.focusable(None, bounds, &mut State(true));
        operation.focusable(Some(&view::LIST), bounds, &mut State(true));
        operation.focusable(Some(&view::LOCATION), bounds, &mut State(false));
        assert!(matches!(operation.finish(), Outcome::Some(TextFocus::None)));
        operation.focusable(Some(&view::NEW_FOLDER), bounds, &mut State(true));
        assert!(matches!(
            operation.finish(),
            Outcome::Some(TextFocus::NewFolder)
        ));
    }

    /// The folder on show is watched from the start, each folder the dialog goes to in place of
    /// the one before, until the dialog answers.
    #[test]
    fn the_folder_on_show_is_watched_until_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::create_dir(path.join("sub")).unwrap();
        let mime = Arc::new(MimeDb::fixture());
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.current_folder = Some(FsPath::Utf8(path.to_str().unwrap().into()));
        let env = Env {
            home: path.to_owned(),
            places: Places::default(),
            mime: Arc::clone(&mime),
            fs: Box::new(RealFs),
        };
        let (model, effects) = Model::new(&request, env, &state_store::AppMemory::default());
        let mut app = App::for_tests(model, effects, mime, |_| {});
        assert!(app.watching());
        // A folder that is not there is waited for.
        app.send(Message::Navigate(path.join("missing")));
        assert!(app.watching());
        // One that cannot be watched is shown without.
        let locked = path.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        app.send(Message::Navigate(locked.clone()));
        let privileged = std::fs::read_dir(&locked).is_ok();
        std::fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(app.watching(), privileged);
        app.send(Message::Navigate(path.join("sub")));
        assert!(app.watching());
        app.send(Message::Cancel);
        assert!(!app.watching());
    }

    #[test]
    fn the_timer_ends_after_its_delay() {
        let start = Instant::now();
        let delay = Duration::from_millis(30);
        let mut actions = into_stream(after(delay)).expect("a task that does something");
        assert!(matches!(block_on(actions.next()), Some(Action::Output(()))));
        assert!(start.elapsed() >= delay);
    }
}
