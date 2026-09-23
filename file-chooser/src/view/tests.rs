//! View tests (04 §16): the dialog's window in iced's headless simulator, on the tiny-skia
//! renderer the dialog draws with.
//!
//! A test builds the dialog for a request against a [`FakeFs`], answers its folder scans with
//! what the fake disk holds, and then clicks and types in the simulated window. The messages
//! the widgets send go through the dialog's own `update`, and the tests check both: that a
//! widget sends what it should, and what the model makes of it, down to the answer.
//!
//! `SKARN_FC_PREVIEW=<dir> cargo test -p skarn-file-chooser preview -- --ignored` draws the
//! dialog's main states into PNG files in `<dir>`, for looking at.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use iced::keyboard::key::{Named, Physical};
use iced::keyboard::{self, Key};
use iced::{mouse, window, Event, Point, Settings, Size};
use iced_test::selector::{self, Candidate, Target};
use iced_test::simulator::{click, Simulator};
use skarn_file_chooser::ipc::{Choice, Filter, FsPath, Options, Request, RequestKind, Response};
use skarn_file_chooser::uri;

use super::footer::FILTER;
use super::*;
use crate::app::{App, Message};
use crate::mime::{MimeDb, MimeId};
use crate::model::entry::{Entry, EntryFlags, EntryId, Kind};
use crate::model::fsprobe::FakeFs;
use crate::model::keys::{KeyCode, KeyPress, Mods};
use crate::model::sort::SortColumn;
use crate::model::{Env, Model, ScanState};
use crate::places::Places;
use crate::scan::ScanError;
use crate::state_store::AppMemory;

const HOME: &str = "/home/u";
const DOCS: &str = "/home/u/docs";

/// The window size the tests lay the dialog out at: the dialog's default.
const WINDOW: Size = Size::new(960.0, 640.0);

thread_local! {
    /// The answers the dialogs of this test thread gave.
    static ANSWERS: RefCell<Vec<Response>> = const { RefCell::new(Vec::new()) };
}

fn record(response: &Response) {
    ANSWERS.with(|answers| answers.borrow_mut().push(response.clone()));
}

/// The answers given so far on this thread, taken.
fn answers() -> Vec<Response> {
    ANSWERS.with(|answers| answers.take())
}

/// A dialog under test.
struct Dialog {
    app: App,
    fs: FakeFs,
    db: Arc<MimeDb>,
}

impl Dialog {
    /// The dialog for `request` on the disk `fs`, its first folder scanned.
    fn new(request: Request, fs: &FakeFs) -> Dialog {
        let mut dialog = Dialog::unscanned(request, fs);
        dialog.scan();
        dialog
    }

    /// The dialog for `request`, its first folder still being read.
    fn unscanned(request: Request, fs: &FakeFs) -> Dialog {
        answers();
        let db = Arc::new(MimeDb::fixture());
        let env = Env {
            home: HOME.into(),
            places: Places::default(),
            mime: Arc::clone(&db),
            fs: Box::new(fs.clone()),
        };
        let (model, effects) = Model::new(&request, env, &AppMemory::default());
        Dialog {
            app: App::for_tests(model, effects, Arc::clone(&db), record),
            fs: fs.clone(),
            db,
        }
    }

    /// Answers the scan under way with the fake disk's entries of the folder on show.
    fn scan(&mut self) {
        let generation = self.app.scanning().expect("a scan under way");
        let dir = self.app.model().cwd().to_owned();
        let now = SystemTime::now();
        let entries = self
            .fs
            .list(&dir)
            .into_iter()
            .enumerate()
            .map(|(index, (name, is_dir))| {
                let mut entry = scanned(&self.db, EntryId(index as u32), name, is_dir);
                entry.mtime = Some(now - Duration::from_secs(3600));
                entry
            })
            .collect();
        self.app.send(Message::ScanBatch(generation, entries));
        self.app.send(Message::ScanDone(generation, Ok(())));
    }

    fn send(&mut self, message: Message) {
        self.app.send(message);
    }

    /// Sends what the simulator's widgets sent.
    fn send_all(&mut self, messages: Vec<Message>) {
        for message in messages {
            self.send(message);
        }
    }

    /// The window, in the simulator.
    fn ui(&self) -> Simulator<'_, Message> {
        let settings = Settings {
            default_font: self.app.theme().font,
            default_text_size: self.app.theme().text_size.into(),
            ..Settings::default()
        };
        Simulator::with_size(settings, WINDOW, view(&self.app))
    }

    /// Clicks what `selector` finds, and returns what the widgets sent.
    fn click<S>(&self, selector: S) -> Vec<Message>
    where
        S: iced_test::Selector + Send,
        S::Output: iced_test::selector::Bounded + Clone + Send + Sync + 'static,
    {
        let mut ui = self.ui();
        ui.click(selector).expect("something to click");
        ui.into_messages().collect()
    }

    /// Whether the window shows the text `text`.
    fn shows(&self, text: &str) -> bool {
        self.ui().find(text).is_ok()
    }

    fn id(&self, name: &str) -> EntryId {
        let model = self.app.model();
        let mut rows = model.rows().iter().copied();
        rows.find(|&id| &*model.entry(id).display == name)
            .unwrap_or_else(|| panic!("no row {name:?}"))
    }

    /// The one answer the dialog gave.
    fn answer(&self) -> Response {
        let mut answers = answers();
        assert_eq!(answers.len(), 1, "{answers:?}");
        answers.remove(0)
    }
}

/// A selector of the `n`th text that reads `text` (0 is the first), in the order the window
/// lays them out: a prompt's buttons come after the footer's of the same name.
fn nth(text: &'static str, n: usize) -> impl FnMut(Candidate<'_>) -> Option<Target> {
    let mut seen = 0;
    move |candidate| {
        let Candidate::Text { content, .. } = &candidate else {
            return None;
        };
        if *content != text {
            return None;
        }
        seen += 1;
        (seen > n).then(|| Target::from(candidate))
    }
}

/// Asserts that the widgets sent `expected`, compared by their debug text: some messages carry
/// what cannot be compared (a scroll's viewport).
#[track_caller]
fn assert_sent(messages: &[Message], expected: &[Message]) {
    assert_eq!(format!("{messages:?}"), format!("{expected:?}"));
}

/// An entry as the scanner makes it: hidden by its name, typed by the MIME database, a file of
/// 1234 bytes.
fn scanned(db: &MimeDb, id: EntryId, name: OsString, is_dir: bool) -> Entry {
    let (kind, mime) = if is_dir {
        (Kind::Dir, MimeId::DIRECTORY)
    } else {
        (Kind::File, db.lookup(&name))
    };
    let hidden = name.to_string_lossy().starts_with('.');
    let mut entry = Entry::new(id, name, kind, mime);
    if hidden {
        entry.flags.insert(EntryFlags::HIDDEN);
    }
    if !is_dir {
        entry.size = 1234;
    }
    entry
}

fn request(kind: RequestKind, options: Options) -> Request {
    Request {
        options,
        ..Request::new(kind)
    }
}

fn in_docs(options: Options) -> Options {
    Options {
        current_folder: Some(FsPath::Utf8(DOCS.into())),
        ..options
    }
}

fn filter(name: &str, patterns: &[(u32, &str)]) -> Filter {
    let patterns = patterns
        .iter()
        .map(|&(kind, pattern)| (kind, pattern.to_owned()))
        .collect();
    (name.to_owned(), patterns)
}

fn choice(id: &str, label: &str, options: &[(&str, &str)], initial: &str) -> Choice {
    let options = options
        .iter()
        .map(|&(id, label)| (id.to_owned(), label.to_owned()))
        .collect();
    (id.to_owned(), label.to_owned(), options, initial.to_owned())
}

fn uri(path: &str) -> String {
    uri::file_uri(Path::new(path)).unwrap()
}

fn uris(response: &Response) -> Vec<String> {
    assert_eq!(response.response, Response::SUCCESS, "{response:?}");
    response.results.uris.clone().expect("uris")
}

/// The key `named` pressed alone, as the window reports it.
fn key_event(named: Named) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::default(),
        text: None,
        repeat: false,
    })
}

/// A folder of text files and a sub-folder.
fn docs() -> FakeFs {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt")
        .file("/home/u/docs/b.txt")
        .dir("/home/u/docs/sub");
    fs
}

#[test]
fn the_default_button_is_disabled_without_a_selection() {
    let open = || request(RequestKind::OpenFile, in_docs(Options::default()));
    // The cursor sits on the first row, a folder, which Open goes into.
    let mut dialog = Dialog::new(open(), &docs());
    assert_eq!(dialog.app.model().cursor(), Some(dialog.id("sub")));
    let messages = dialog.click("Open");
    assert_sent(&messages, &[Message::Accept]);
    dialog.send_all(messages);
    assert_eq!(dialog.app.model().cwd(), Path::new("/home/u/docs/sub"));
    assert!(answers().is_empty());

    // On a file, with nothing selected, Open does nothing.
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt").file("/home/u/docs/b.txt");
    let mut dialog = Dialog::new(open(), &fs);
    assert_eq!(dialog.app.model().cursor(), Some(dialog.id("a.txt")));
    assert!(dialog.click("Open").is_empty());

    // A click on a row selects it, and Open opens it.
    let messages = dialog.click("b.txt");
    let b = dialog.id("b.txt");
    assert_sent(&messages, &[Message::RowEntered(b), Message::RowPressed(b)]);
    dialog.send_all(messages);
    let messages = dialog.click("Open");
    assert_sent(&messages, &[Message::Accept]);
    dialog.send_all(messages);
    let answer = dialog.answer();
    assert_eq!(uris(&answer), [uri("/home/u/docs/b.txt")]);
    assert_eq!(answer.results.writable, Some(true));
}

#[test]
fn cancel_and_the_close_button_answer_cancelled() {
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, Options::default()), &docs());
    let messages = dialog.click("Cancel");
    assert_sent(&messages, &[Message::Cancel]);
    dialog.send_all(messages);
    assert_eq!(dialog.answer(), Response::cancelled());
    // One answer only: the dialog takes no input after it.
    dialog.send(Message::Cancel);
    dialog.send(Message::CloseRequested);
    assert!(answers().is_empty());

    let mut dialog = Dialog::new(request(RequestKind::OpenFile, Options::default()), &docs());
    dialog.send(Message::CloseRequested);
    assert_eq!(dialog.answer(), Response::cancelled());
}

#[test]
fn typing_into_the_name_edits_it() {
    let options = in_docs(Options {
        current_name: Some("x.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &docs());
    let mut ui = dialog.ui();
    ui.click(NAME).unwrap();
    ui.typewrite("y");
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_sent(&messages, &[Message::NameEdited("x.txty".into())]);
    dialog.send_all(messages);
    assert_eq!(dialog.app.model().name(), "x.txty");
    // Save's Enter is the input's.
    dialog.send(Message::NameSubmitted);
    assert_eq!(uris(&dialog.answer()), [uri("/home/u/docs/x.txty")]);
}

#[test]
fn a_filter_is_picked_from_its_menu() {
    let options = in_docs(Options {
        filters: Some(vec![
            filter("Text", &[(0, "*.txt")]),
            filter("Images", &[(1, "image/*")]),
        ]),
        ..Options::default()
    });
    let fs = docs();
    fs.file("/home/u/docs/c.png");
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, options), &fs);
    assert!(dialog.shows("a.txt"));
    assert!(!dialog.shows("c.png"));

    let mut ui = dialog.ui();
    let list = ui.click(FILTER).unwrap();
    // The menu opens above the pick list, which is at the bottom of the window: one option
    // per line of text, the pick list's padding around each.
    let bounds = list.bounds();
    let theme = dialog.app.theme();
    let option = theme.text_size * 1.3 + 8.0;
    let images = Point::new(bounds.center_x(), bounds.y - option / 2.0);
    ui.point_at(images);
    ui.simulate([Event::Mouse(mouse::Event::CursorMoved { position: images })]);
    ui.simulate(click());
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_sent(&messages, &[Message::FilterPicked(1)]);
    dialog.send_all(messages);
    assert!(!dialog.shows("a.txt"));
    assert!(dialog.shows("c.png"));
}

#[test]
fn choices_show_their_labels_and_toggle() {
    let options = in_docs(Options {
        choices: Some(vec![
            choice(
                "encoding",
                "Encoding",
                &[("utf8", "Unicode (UTF-8)"), ("latin15", "Western")],
                "latin15",
            ),
            choice("reencode", "Reencode", &[], "false"),
        ]),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, options), &docs());
    assert!(dialog.shows("Encoding"));
    assert!(dialog.shows("Reencode"));
    assert!(dialog.shows("Show hidden"));
    let messages = dialog.click("Reencode");
    assert_sent(&messages, &[Message::ChoiceToggled(1, true)]);
    dialog.send_all(messages);
    dialog.send(Message::ChoicePicked(0, 0));
    dialog.send(Message::RowPressed(dialog.id("a.txt")));
    dialog.send(Message::Accept);
    let choices = dialog.answer().results.choices;
    assert_eq!(
        choices,
        Some(vec![
            ("encoding".to_owned(), "utf8".to_owned()),
            ("reencode".to_owned(), "true".to_owned())
        ])
    );
}

#[test]
fn show_hidden_shows_hidden_files() {
    let fs = docs();
    fs.file("/home/u/docs/.secret");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    assert!(!dialog.shows(".secret"));
    let messages = dialog.click("Show hidden");
    assert_sent(&messages, &[Message::HiddenToggled(true)]);
    dialog.send_all(messages);
    assert!(dialog.shows(".secret"));
}

/// Save over a file: the prompt's buttons, and Replace answering with the file.
#[test]
fn the_overwrite_prompt_routes_its_buttons() {
    let options = in_docs(Options {
        current_name: Some("a.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &docs());
    dialog.send(Message::Accept);
    assert!(dialog.shows("A file named “a.txt” already exists."));
    // The footer's Cancel is under the prompt, which takes the click: nothing.
    assert!(dialog.click("Cancel").is_empty());
    // The prompt's Cancel goes back to the dialog.
    let messages = dialog.click(nth("Cancel", 1));
    assert_sent(&messages, &[Message::Prompt(PromptAnswer::Cancel)]);
    dialog.send_all(messages);
    assert!(dialog.app.model().prompt().is_none());
    assert!(answers().is_empty());

    dialog.send(Message::Accept);
    let messages = dialog.click("Replace");
    assert_sent(&messages, &[Message::Prompt(PromptAnswer::Replace)]);
    dialog.send_all(messages);
    assert_eq!(uris(&dialog.answer()), [uri("/home/u/docs/a.txt")]);
}

#[test]
fn a_file_the_user_may_not_write_cannot_be_replaced() {
    let fs = docs();
    fs.read_only("/home/u/docs/a.txt");
    let options = in_docs(Options {
        current_name: Some("a.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &fs);
    dialog.send(Message::Accept);
    assert!(dialog.shows("You do not have permission to replace it."));
    assert!(dialog.click("Replace").is_empty());
}

/// SaveFiles over files already there: the prompt lists them, and Enter keeps both.
#[test]
fn enter_keeps_both_on_the_save_files_prompt() {
    let names = ["a.txt", "b.txt", "c.txt"];
    let options = in_docs(Options {
        files: Some(
            names
                .iter()
                .map(|&name| FsPath::Utf8(name.into()))
                .collect(),
        ),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFiles, options), &docs());
    // Files are shown for context only, dimmed.
    assert!(dialog.app.model().is_dimmed(dialog.id("a.txt")));
    dialog.send(Message::Accept);
    assert!(dialog.shows("2 files already exist in “docs”:"));
    assert!(dialog.shows("Keep both"));
    assert!(dialog.shows("Replace"));

    // Enter, as the window reports it: a key no input took.
    let status = iced::event::Status::Ignored;
    let message = crate::app::on_event(key_event(Named::Enter), status, window::Id::unique())
        .expect("a message for Enter");
    dialog.send(message);
    assert_eq!(
        uris(&dialog.answer()),
        [
            uri("/home/u/docs/a (1).txt"),
            uri("/home/u/docs/b (1).txt"),
            uri("/home/u/docs/c.txt")
        ]
    );
}

#[test]
fn rows_and_headers_send_their_messages() {
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &docs(),
    );
    assert!(dialog.shows("a.txt"));
    assert!(dialog.shows("1.2 kB"));
    assert_sent(
        &dialog.click("Size"),
        &[Message::HeaderClicked(SortColumn::Size)],
    );
    // The sorted column is marked.
    assert!(dialog.shows("Name ▲"));
    dialog.send(Message::HeaderClicked(SortColumn::Name));
    assert!(dialog.shows("Name ▼"));
    let rows: Vec<String> = dialog
        .app
        .model()
        .rows()
        .iter()
        .map(|&id| dialog.app.model().entry(id).display.to_string())
        .collect();
    // Folders first either way.
    assert_eq!(rows, ["sub", "b.txt", "a.txt"]);

    // A double-click on a folder goes into it.
    let sub = dialog.id("sub");
    dialog.send(Message::RowPressed(sub));
    dialog.send(Message::RowPressed(sub));
    assert_eq!(dialog.app.model().cwd(), Path::new("/home/u/docs/sub"));
}

/// Only the rows in view are widgets; scrolling builds the others.
#[test]
fn the_list_is_virtualised() {
    let fs = FakeFs::new();
    for i in 0..1000 {
        fs.file(format!("/home/u/docs/file-{i:04}.txt"));
    }
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    assert!(dialog.shows("file-0000.txt"));
    assert!(dialog.shows("file-0010.txt"));
    assert!(!dialog.shows("file-0500.txt"));
    let rows = list::built_rows(dialog.app.model());
    assert!(rows.len() < 40, "{rows:?}");

    dialog
        .app
        .model_mut()
        .scrolled(500.0 * crate::model::ROW_HEIGHT, 400.0);
    assert!(dialog.shows("file-0500.txt"));
    assert!(!dialog.shows("file-0000.txt"));
    // End moves the cursor to the last row, and scrolls the list there.
    dialog.send(Message::Key(KeyPress::new(KeyCode::End)));
    assert!(dialog.shows("file-0999.txt"));
}

/// "Loading…" only once a folder takes a while, and what an empty folder says.
#[test]
fn a_slow_folder_says_it_is_loading() {
    let fs = FakeFs::new();
    fs.dir(DOCS);
    let mut dialog = Dialog::unscanned(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    assert_eq!(dialog.app.model().scan_state(), &ScanState::Loading);
    assert!(!dialog.shows("Loading…"));
    let generation = dialog.app.scanning().unwrap();
    // A stale scan's timer changes nothing.
    dialog.send(Message::ScanSlow(generation - 1));
    assert!(!dialog.shows("Loading…"));
    dialog.send(Message::ScanSlow(generation));
    assert!(dialog.shows("Loading…"));
    dialog.scan();
    assert!(!dialog.shows("Loading…"));
    assert!(dialog.shows("This folder is empty"));
}

/// A folder that cannot be read says why, under what it listed before it failed.
#[test]
fn a_folder_that_cannot_be_read_says_why() {
    let fs = docs();
    fs.file("/home/u/docs/sub/x.txt");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    dialog.send(Message::Navigate(PathBuf::from("/home/u/docs/sub")));
    let generation = dialog.app.scanning().unwrap();
    let entry = scanned(&dialog.db, EntryId(0), "x.txt".into(), false);
    dialog.send(Message::ScanBatch(generation, vec![entry]));
    let failure = Err(ScanError::Other("Input/output error".into()));
    dialog.send(Message::ScanDone(generation, failure));
    assert!(dialog.shows("x.txt"));
    assert!(dialog.shows("This folder cannot be read: Input/output error"));

    dialog.send(Message::Back);
    let generation = dialog.app.scanning().unwrap();
    dialog.send(Message::ScanDone(
        generation,
        Err(ScanError::PermissionDenied),
    ));
    assert!(dialog.shows("You don't have permission to view this folder"));
}

#[test]
fn the_banner_says_what_went_wrong_and_goes() {
    let options = in_docs(Options {
        current_name: Some("missing/x.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &docs());
    dialog.send(Message::Accept);
    assert!(dialog.shows("The folder “/home/u/docs/missing” does not exist"));
    let messages = dialog.click("×");
    assert_sent(&messages, &[Message::DismissBanner]);
    dialog.send_all(messages);
    assert!(!dialog.shows("The folder “/home/u/docs/missing” does not exist"));
}

/// Ctrl+Shift+N names a new folder in a row of its own; Enter makes it.
#[test]
fn a_new_folder_is_named_in_its_row() {
    let options = in_docs(Options::default());
    let fs = docs();
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &fs);
    let mut key = KeyPress::new(KeyCode::Char('n')).with(Mods {
        ctrl: true,
        shift: true,
        ..Mods::default()
    });
    key.text = None;
    dialog.send(Message::Key(key));
    let mut ui = dialog.ui();
    let input = ui.find(NEW_FOLDER).unwrap();
    assert!(matches!(input, Target::TextInput { ref content, .. } if content == "New Folder"));
    drop(ui);
    dialog.send(Message::NewFolderEdited("Letters".into()));
    dialog.send(Message::NewFolderSubmitted);
    assert!(fs
        .list(Path::new(DOCS))
        .iter()
        .any(|(name, _)| name == "Letters"));
    dialog.scan();
    let letters = dialog.id("Letters");
    assert!(dialog.app.model().is_selected(letters));
}

/// The header's and the sidebar's messages reach the model (their views are M5.11's).
#[test]
fn navigation_messages_reach_the_model() {
    let fs = docs();
    fs.dir("/home/u/music");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    dialog.send(Message::Navigate(PathBuf::from("/home/u/music")));
    assert_eq!(dialog.app.model().cwd(), Path::new("/home/u/music"));
    dialog.send(Message::Back);
    assert_eq!(dialog.app.model().cwd(), Path::new(DOCS));
    dialog.send(Message::Forward);
    assert_eq!(dialog.app.model().cwd(), Path::new("/home/u/music"));
    dialog.send(Message::Up);
    assert_eq!(dialog.app.model().cwd(), Path::new(HOME));

    dialog.send(Message::ToggleLocation);
    assert_eq!(dialog.app.model().location(), Some("/home/u/"));
    dialog.send(Message::LocationEdited("/home/u/docs".into()));
    dialog.send(Message::CompletionPicked(0));
    dialog.send(Message::LocationSubmitted);
    assert_eq!(dialog.app.model().cwd(), Path::new(DOCS));
    // Only where a new folder helps: not when opening files.
    dialog.send(Message::NewFolder);
    assert_eq!(dialog.app.model().new_folder_name(), None);
}

/// A resize remembers the size; the size sent again at a new scale does not.
#[test]
fn only_a_real_resize_is_remembered() {
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, Options::default()), &docs());
    dialog.send(Message::Resized(Size::new(960.2, 639.8)));
    assert_eq!(dialog.app.model().memory().size, None);
    dialog.send(Message::Rescaled(1.5));
    dialog.send(Message::Resized(Size::new(1000.0, 700.0)));
    let size = dialog.app.model().memory().size.unwrap();
    assert_eq!((size.width, size.height), (1000, 700));
}

/// The input that has the keyboard, as the glue finds it for the keys that depend on it.
#[test]
fn the_focused_input_is_found() {
    let options = in_docs(Options {
        current_name: Some("x.txt".into()),
        ..Options::default()
    });
    let dialog = Dialog::new(request(RequestKind::SaveFile, options), &docs());
    let mut ui = dialog.ui();
    assert!(ui.find(selector::is_focused()).is_err());
    ui.click(NAME).unwrap();
    let Target::Focusable { id: Some(id), .. } = ui.find(selector::is_focused()).unwrap() else {
        panic!("no focused input");
    };
    assert_eq!(focus_of(&id), Some(TextFocus::Name));
    assert_eq!(focus_of(&LIST), None);
    for field in [Field::Name, Field::Location, Field::NewFolder] {
        assert!(focus_of(&input_id(field)).is_some());
    }
}

/// Draws the dialog's main states into `$SKARN_FC_PREVIEW` as PNG files, for a person to look
/// at: the iced_test snapshot at twice the window's size.
#[test]
#[ignore = "draws PNG files for a person to look at"]
fn preview() {
    let Some(dir) = std::env::var_os("SKARN_FC_PREVIEW").map(PathBuf::from) else {
        eprintln!("SKARN_FC_PREVIEW is not set: nothing drawn");
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let draw = |dialog: &Dialog, name: &str| {
        let path = dir.join(format!("{name}.png"));
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with(&format!("{name}-")) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        let snapshot = dialog.ui().snapshot(&dialog.app.iced_theme()).unwrap();
        assert!(snapshot.matches_image(&path).unwrap());
    };

    let fs = docs();
    for (name, dir) in [
        ("Holidays", true),
        ("notes.md", false),
        ("photo.png", false),
    ] {
        if dir {
            fs.dir(format!("/home/u/docs/{name}"));
        } else {
            fs.file(format!("/home/u/docs/{name}"));
        }
    }
    let open = in_docs(Options {
        multiple: Some(true),
        filters: Some(vec![
            filter("All files", &[(0, "*")]),
            filter("Text", &[(0, "*.txt")]),
        ]),
        choices: Some(vec![
            choice(
                "encoding",
                "Encoding",
                &[("utf8", "Unicode (UTF-8)"), ("latin15", "Western")],
                "utf8",
            ),
            choice("reencode", "Reencode", &[], "true"),
        ]),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, open), &fs);
    dialog.send(Message::RowPressed(dialog.id("b.txt")));
    dialog.send(Message::RowEntered(dialog.id("notes.md")));
    draw(&dialog, "open");

    let save = in_docs(Options {
        current_name: Some("a.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, save), &fs);
    draw(&dialog, "save");
    dialog.send(Message::Accept);
    draw(&dialog, "save-overwrite");

    let files = in_docs(Options {
        files: Some(
            ["a.txt", "b.txt", "new.txt"]
                .iter()
                .map(|&name| FsPath::Utf8(name.into()))
                .collect(),
        ),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFiles, files), &fs);
    draw(&dialog, "save-files");
    dialog.send(Message::Accept);
    draw(&dialog, "save-files-conflict");

    let empty = FakeFs::new();
    empty.dir(DOCS);
    let mut dialog = Dialog::unscanned(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &empty,
    );
    let generation = dialog.app.scanning().unwrap();
    dialog.send(Message::ScanSlow(generation));
    draw(&dialog, "loading");
}
