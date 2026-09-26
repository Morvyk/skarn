//! View tests (04 §16): the dialog's window in iced's headless simulator, on the tiny-skia
//! renderer the dialog draws with.
//!
//! A test builds the dialog for a request against a [`FakeFs`], answers its folder scans and
//! completion listings with what the fake disk holds, and then clicks and types in the
//! simulated window. The messages the widgets send go through the dialog's own `update`, and
//! the tests check both: that a widget sends what it should, and what the model makes of it,
//! down to the answer.
//!
//! Each look at the window builds it anew, as the running dialog does after every message, but
//! with fresh widget state: the keyboard focus the model gave an input is gone, so a test
//! clicks into an input before it types, and sends the keys that depend on the focus
//! ([`Message::FocusedKey`]) itself.
//!
//! `SKARN_FC_PREVIEW=<dir> cargo test -p skarn-file-chooser preview -- --ignored` draws the
//! dialog's main states into PNG files in `<dir>`, for looking at.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use iced::advanced::input_method;
use iced::keyboard::key::{Code, Named, Physical};
use iced::keyboard::{self, Key};
use iced::{mouse, window, Event, Point, Settings, Size};
use iced_test::selector::{self, Candidate, Target};
use iced_test::simulator::{click, Simulator};
use skarn_file_chooser::ipc::{Choice, Filter, FsPath, Options, Request, RequestKind, Response};
use skarn_file_chooser::uri;

use super::footer::FILTER;
use super::header::{BACK, CREATE_FOLDER, FORWARD, TOGGLE_LOCATION, UP};
use super::*;
use crate::app::{App, Menu, Message};
use crate::icons::IconEvent;
use crate::mime::{MimeDb, MimeId};
use crate::model::entry::{Entry, EntryFlags, EntryId, Kind};
use crate::model::fsprobe::FakeFs;
use crate::model::keys::{KeyCode, KeyPress, Mods};
use crate::model::sort::SortColumn;
use crate::model::{Effect, Env, Model, PromptAnswer, ScanState, MAX_CANDIDATES};
use crate::places::{Place, Places};
use crate::scan::ScanError;
use crate::state_store::AppMemory;
use crate::watch::Change;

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
    /// The generation of the watch on the first folder, which the fake disk has none of.
    watch: u64,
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
            places: places(),
            mime: Arc::clone(&db),
            fs: Box::new(fs.clone()),
        };
        let (model, effects) = Model::new(&request, env, &AppMemory::default());
        let watch = effects.iter().find_map(|effect| match effect {
            Effect::Watch { generation, .. } => Some(*generation),
            _ => None,
        });
        Dialog {
            app: App::for_tests(model, effects, Arc::clone(&db), record),
            fs: fs.clone(),
            db,
            watch: watch.expect("the first folder is watched"),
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

    /// Answers the completion's listing under way with the fake disk's names in `dir`.
    fn list(&mut self, dir: &str) {
        let generation = self.app.listing().expect("a listing under way");
        let names = self.fs.list(Path::new(dir));
        self.app.send(Message::Completions(generation, names));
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
        self.ui_at(WINDOW)
    }

    /// The window at `size`, in the simulator.
    fn ui_at(&self, size: Size) -> Simulator<'_, Message> {
        let settings = Settings {
            default_font: self.app.theme().font,
            default_text_size: self.app.theme().text_size.into(),
            ..Settings::default()
        };
        Simulator::with_size(settings, size, view(&self.app))
    }

    /// Clicks into the text input `input`, then does `edit` to it, and returns what the input
    /// sent.
    fn edit(&self, input: Id, edit: impl FnOnce(&mut Simulator<'_, Message>)) -> Vec<Message> {
        let mut ui = self.ui();
        ui.click(input).expect("the input");
        edit(&mut ui);
        ui.into_messages().collect()
    }

    /// The text in the text input `input`, if the window shows it.
    fn input_text(&self, input: Id) -> Option<String> {
        match self.ui().find(input) {
            Ok(Target::TextInput { content, .. }) => Some(content),
            _ => None,
        }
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

/// The sidebar of the user of the tests: Home and two user directories, a bookmark and one of
/// a folder the icon worker will find missing, a disk and Computer.
fn places() -> Places {
    let place = |label: &str, path: &str, icon| Place {
        label: label.into(),
        path: path.into(),
        icon,
    };
    Places {
        places: vec![
            place("Home", HOME, "user-home"),
            place("Documents", DOCS, "folder-documents"),
            place("Music", "/home/u/music", "folder-music"),
        ],
        bookmarks: vec![
            place("Projects", "/srv/projects", "user-bookmarks"),
            place("Old disk", "/mnt/old", "user-bookmarks"),
        ],
        devices: vec![
            place("HDD", "/mnt/HDD", "drive-harddisk"),
            place("Computer", "/", "computer"),
        ],
    }
}

/// Selects the whole text of the input that has the keyboard, as Ctrl+A does.
fn select_all(ui: &mut Simulator<'_, Message>) {
    let a = Key::Character("a".into());
    ui.simulate([
        Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::CTRL)),
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: a.clone(),
            modified_key: a,
            physical_key: Physical::Code(Code::KeyA),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        }),
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::default(),
        )),
    ]);
}

/// Pastes `text` into the input that has the keyboard. The simulator's clipboard is always
/// empty, so this is an input method's commit, which the input pastes as it pastes Ctrl+V's.
fn paste(ui: &mut Simulator<'_, Message>, text: &str) {
    ui.simulate([Event::InputMethod(input_method::Event::Commit(
        text.to_owned(),
    ))]);
}

/// The key `code`, pressed in the location entry: what the glue makes of a key that depends
/// on the focus once it looked the focus up.
fn in_location(code: KeyCode) -> Message {
    Message::FocusedKey(KeyPress::new(code).in_field(TextFocus::Location))
}

/// A selector of the `n`th text that reads `text` (0 is the first), in the order the window
/// lays them out: the header's come first, then the sidebar's, the list's and the footer's,
/// and a prompt's buttons after the footer's of the same name.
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
    assert_sent(
        &messages,
        &[Message::MenuOpened(Menu::Filter), Message::FilterPicked(1)],
    );
    dialog.send_all(messages);
    assert!(!dialog.shows("a.txt"));
    assert!(dialog.shows("c.png"));
}

/// Esc with the menu of a pick list open cancels nothing: iced's menu takes no keys, and the
/// dialog would take the Esc for its own. The menu closes at the next click.
#[test]
fn escape_with_a_menu_open_does_not_cancel() {
    let options = in_docs(Options {
        filters: Some(vec![
            filter("Text", &[(0, "*.txt")]),
            filter("Images", &[(1, "image/*")]),
        ]),
        choices: Some(vec![choice(
            "encoding",
            "Encoding",
            &[("utf8", "Unicode"), ("latin15", "Western")],
            "utf8",
        )]),
        ..Options::default()
    });
    let escape = || {
        let status = iced::event::Status::Ignored;
        crate::app::on_event(key_event(Named::Escape), status, window::Id::unique())
            .expect("a message for Esc")
    };
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, options.clone()), &docs());
    let mut ui = dialog.ui();
    ui.click(FILTER).unwrap();
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_sent(&messages, &[Message::MenuOpened(Menu::Filter)]);
    dialog.send_all(messages);
    dialog.send(escape());
    assert!(answers().is_empty());

    // A click on the choice's pick list, right of its label, opens its menu and closes the
    // filter's, which says so after.
    let choice = |ui: &mut Simulator<'_, Message>| {
        let label = ui.find("Encoding").unwrap().bounds();
        Point::new(label.x + label.width + SPACING + 20.0, label.center_y())
    };
    let mut ui = dialog.ui();
    ui.click(FILTER).unwrap();
    let at = choice(&mut ui);
    ui.point_at(at);
    ui.simulate(click());
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_sent(
        &messages,
        &[
            Message::MenuOpened(Menu::Filter),
            Message::MenuOpened(Menu::Choice(0)),
            Message::MenuClosed(Menu::Filter),
        ],
    );
    dialog.send_all(messages);
    dialog.send(escape());
    assert!(answers().is_empty());

    // A click beside the menu closes it: Esc is the dialog's again.
    let mut ui = dialog.ui();
    let at = choice(&mut ui);
    ui.point_at(at);
    ui.simulate(click());
    ui.click("Encoding").unwrap();
    let messages: Vec<Message> = ui.into_messages().collect();
    assert_sent(
        &messages,
        &[
            Message::MenuOpened(Menu::Choice(0)),
            Message::MenuClosed(Menu::Choice(0)),
        ],
    );
    dialog.send_all(messages);
    dialog.send(escape());
    assert_eq!(dialog.answer(), Response::cancelled());

    // So does an option picked, which the pick list does not report as a close.
    let mut dialog = Dialog::new(request(RequestKind::OpenFile, options), &docs());
    dialog.send(Message::MenuOpened(Menu::Filter));
    dialog.send(Message::FilterPicked(1));
    dialog.send(escape());
    assert_eq!(dialog.answer(), Response::cancelled());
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

/// What the watch on the folder reports shows at once, the selection kept (04 FC-11); a folder
/// listed again after a change says nothing of loading.
#[test]
fn the_list_follows_the_folder() {
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &docs(),
    );
    dialog.send(Message::RowPressed(dialog.id("b.txt")));
    assert!(!dialog.shows("new.txt"));
    let entry = scanned(&dialog.db, EntryId(0), "new.txt".into(), false);
    let changes = vec![Change::Entry(entry), Change::Gone("a.txt".into())];
    dialog.send(Message::EntriesChanged(dialog.watch, changes));
    assert!(dialog.shows("new.txt"));
    assert!(!dialog.shows("a.txt"));
    assert!(dialog.app.model().is_selected(dialog.id("b.txt")));

    dialog.fs.file("/home/u/docs/c.txt");
    dialog.send(Message::FolderChanged(dialog.watch));
    let generation = dialog.app.scanning().expect("the folder listed again");
    dialog.send(Message::ScanSlow(generation));
    assert!(!dialog.shows("Loading…"));
    assert!(dialog.shows("new.txt"));
    dialog.scan();
    assert!(dialog.shows("c.txt"));
    assert!(dialog.shows("a.txt"));
    assert!(!dialog.shows("new.txt"));
    assert!(dialog.app.model().is_selected(dialog.id("b.txt")));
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

/// The toolbar's buttons, the breadcrumbs and the sidebar navigate: the crumbs start at Home,
/// and keep the folder the user came up from, to go back down.
#[test]
fn the_header_and_the_sidebar_navigate() {
    let fs = docs();
    fs.dir("/home/u/music").dir("/mnt/HDD/Pictures");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    let crumbs = |dialog: &Dialog| -> Vec<(String, bool)> {
        let crumbs = dialog.app.model().crumbs().into_iter();
        crumbs.map(|crumb| (crumb.label, crumb.current)).collect()
    };
    assert_eq!(
        crumbs(&dialog),
        [("Home".to_owned(), false), ("docs".to_owned(), true)]
    );
    // Nowhere to go back or forward to yet.
    assert!(dialog.click(BACK).is_empty());
    assert!(dialog.click(FORWARD).is_empty());

    let messages = dialog.click(UP);
    assert_sent(&messages, &[Message::Up]);
    dialog.send_all(messages);
    dialog.scan();
    assert_eq!(dialog.app.model().cwd(), Path::new(HOME));
    assert_eq!(
        crumbs(&dialog),
        [("Home".to_owned(), true), ("docs".to_owned(), false)]
    );
    // The crumb comes before the list's row of the same name.
    let messages = dialog.click(nth("docs", 0));
    assert_sent(&messages, &[Message::Navigate(DOCS.into())]);
    dialog.send_all(messages);
    dialog.scan();

    let messages = dialog.click(BACK);
    assert_sent(&messages, &[Message::Back]);
    dialog.send_all(messages);
    dialog.scan();
    assert_eq!(dialog.app.model().cwd(), Path::new(HOME));
    let messages = dialog.click(FORWARD);
    assert_sent(&messages, &[Message::Forward]);
    dialog.send_all(messages);
    dialog.scan();
    assert_eq!(dialog.app.model().cwd(), Path::new(DOCS));

    // The sidebar: its Home comes after the first crumb's.
    let messages = dialog.click("Music");
    assert_sent(&messages, &[Message::Navigate("/home/u/music".into())]);
    dialog.send_all(messages);
    dialog.scan();
    let messages = dialog.click(nth("Home", 1));
    assert_sent(&messages, &[Message::Navigate(HOME.into())]);
    // A folder on a disk: the crumbs start at the disk.
    dialog.send(Message::Navigate("/mnt/HDD/Pictures".into()));
    assert_eq!(
        crumbs(&dialog),
        [("HDD".to_owned(), false), ("Pictures".to_owned(), true)]
    );
    let messages = dialog.click(nth("HDD", 0));
    assert_sent(&messages, &[Message::Navigate("/mnt/HDD".into())]);
    // Up from the root: nowhere.
    dialog.send(Message::Navigate("/".into()));
    assert!(dialog.click(UP).is_empty());
}

/// A bookmark whose folder the icon worker found missing is dimmed and takes no clicks.
#[test]
fn a_missing_bookmark_cannot_be_opened() {
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &docs(),
    );
    assert!(dialog.shows("BOOKMARKS"));
    dialog.send(Message::Icon(IconEvent::FolderChecked(
        "/srv/projects".into(),
        true,
    )));
    dialog.send(Message::Icon(IconEvent::FolderChecked(
        "/mnt/old".into(),
        false,
    )));
    assert!(dialog.shows("Old disk"));
    assert!(dialog.click("Old disk").is_empty());
    assert_sent(
        &dialog.click("Projects"),
        &[Message::Navigate("/srv/projects".into())],
    );
    // Found again (the disk was mounted meanwhile): it opens.
    dialog.send(Message::Icon(IconEvent::FolderChecked(
        "/mnt/old".into(),
        true,
    )));
    assert_sent(
        &dialog.click("Old disk"),
        &[Message::Navigate("/mnt/old".into())],
    );
}

/// The location entry: its toggle, what typing sends, the popup of completions, Tab, and
/// Enter on a folder, which keeps completing inside it.
#[test]
fn the_location_entry_completes() {
    let fs = docs();
    fs.dir("/home/u/Documentaries")
        .dir("/home/u/Documents/lists")
        .file("/home/u/Documents/letter.txt")
        .dir("/home/u/Downloads");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    assert_eq!(dialog.input_text(LOCATION), None);
    let messages = dialog.click(TOGGLE_LOCATION);
    assert_sent(&messages, &[Message::ToggleLocation]);
    dialog.send_all(messages);
    assert_eq!(
        dialog.input_text(LOCATION).as_deref(),
        Some("/home/u/docs/")
    );
    // The toggle hides it again, and brings it back.
    dialog.send(Message::ToggleLocation);
    assert_eq!(dialog.input_text(LOCATION), None);
    dialog.send(Message::ToggleLocation);

    let messages = dialog.edit(LOCATION, |ui| {
        select_all(ui);
        ui.typewrite("~/Docu");
    });
    assert_sent(
        &messages[messages.len() - 1..],
        &[Message::LocationEdited("~/Docu".into())],
    );
    dialog.send_all(messages);
    dialog.list(HOME);
    assert!(dialog.shows("Documentaries/"));
    assert!(dialog.shows("Documents/"));
    assert!(!dialog.shows("Downloads/"));

    // Tab: what both names start with.
    dialog.send(in_location(KeyCode::Tab));
    assert_eq!(dialog.input_text(LOCATION).as_deref(), Some("~/Document"));
    // Down twice, and Enter in the entry: the second name, a folder, whose names follow.
    dialog.send(in_location(KeyCode::Down));
    dialog.send(in_location(KeyCode::Down));
    assert_eq!(dialog.app.model().completion().unwrap().highlight, Some(1));
    let messages = dialog.edit(LOCATION, |ui| {
        ui.tap_key(Named::Enter);
    });
    assert_sent(&messages, &[Message::LocationSubmitted]);
    dialog.send_all(messages);
    assert_eq!(dialog.input_text(LOCATION).as_deref(), Some("~/Documents/"));
    assert_eq!(dialog.app.model().cwd(), Path::new(DOCS));
    dialog.list("/home/u/Documents");
    assert!(dialog.shows("letter.txt"));
    assert!(dialog.shows("lists/"));

    // A click on a file opens it.
    let messages = dialog.click("letter.txt");
    assert_sent(&messages, &[Message::CompletionPicked(0)]);
    dialog.send_all(messages);
    assert_eq!(
        uris(&dialog.answer()),
        [uri("/home/u/Documents/letter.txt")]
    );
}

/// The popup shows the first few names only; Enter with none highlighted goes to the folder
/// typed.
#[test]
fn the_popup_shows_eight_names_at_most() {
    let fs = docs();
    for i in 1..=12 {
        fs.file(format!("/srv/notes/note-{i:02}.txt"));
    }
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    dialog.send(Message::Key(KeyPress::typing("/")));
    let messages = dialog.edit(LOCATION, |ui| {
        ui.typewrite("srv/notes/n");
    });
    dialog.send_all(messages);
    dialog.list("/srv/notes");
    assert_eq!(MAX_CANDIDATES, 8);
    assert!(dialog.shows("note-01.txt"));
    assert!(dialog.shows("note-08.txt"));
    assert!(!dialog.shows("note-09.txt"));

    dialog.send(Message::LocationEdited("/srv/notes".into()));
    dialog.send(Message::LocationSubmitted);
    assert_eq!(dialog.app.model().cwd(), Path::new("/srv/notes"));
    assert_eq!(dialog.input_text(LOCATION), None);
}

/// A `file://` address pasted into the location entry opens the file it names.
#[test]
fn a_pasted_file_uri_opens_its_file() {
    let fs = docs();
    fs.file("/home/u/My Files/été 1.txt");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    let ctrl_l = KeyPress::new(KeyCode::Char('l')).with(Mods::CTRL);
    dialog.send(Message::Key(ctrl_l));
    let address = "file:///home/u/My%20Files/%C3%A9t%C3%A9%201.txt";
    let messages = dialog.edit(LOCATION, |ui| {
        select_all(ui);
        paste(ui, address);
    });
    assert_sent(&messages, &[Message::LocationEdited(address.into())]);
    dialog.send_all(messages);
    // An address is not completed.
    assert!(dialog.app.model().completion().is_none());
    dialog.send(Message::LocationSubmitted);
    assert_eq!(uris(&dialog.answer()), [uri("/home/u/My Files/été 1.txt")]);
}

/// The breadcrumbs and the popup show names as the list does, their bidi formatting and
/// controls replaced, and a name picked from the popup is the file's own.
#[test]
fn names_in_the_header_are_shown_safely() {
    let fs = docs();
    fs.dir("/srv/Invoices\u{202E}fdp.exe")
        .file("/srv/notes\u{202E}fdp.exe");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    dialog.send(Message::Navigate("/srv/Invoices\u{202E}fdp.exe".into()));
    dialog.scan();
    assert!(dialog.shows("Invoices\u{FFFD}fdp.exe"));
    assert!(!dialog.shows("Invoices\u{202E}fdp.exe"));

    dialog.send(Message::Key(KeyPress::typing("/")));
    dialog.send(Message::LocationEdited("/srv/no".into()));
    dialog.list("/srv");
    assert!(dialog.shows("notes\u{FFFD}fdp.exe"));
    assert!(!dialog.shows("notes\u{202E}fdp.exe"));
    let messages = dialog.click("notes\u{FFFD}fdp.exe");
    assert_sent(&messages, &[Message::CompletionPicked(0)]);
    dialog.send_all(messages);
    assert_eq!(uris(&dialog.answer()), [uri("/srv/notes\u{202E}fdp.exe")]);
}

/// "New folder" in the header names a new folder in a row of its own; Enter makes it. Not
/// when opening files, and there is no location toggle when saving.
#[test]
fn the_header_makes_a_new_folder() {
    let fs = docs();
    let options = in_docs(Options::default());
    let dialog = Dialog::new(request(RequestKind::OpenFile, options.clone()), &fs);
    assert!(dialog.ui().find(CREATE_FOLDER).is_err());
    assert!(dialog.ui().find(TOGGLE_LOCATION).is_ok());

    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &fs);
    assert!(dialog.ui().find(TOGGLE_LOCATION).is_err());
    let messages = dialog.click(CREATE_FOLDER);
    assert_sent(&messages, &[Message::NewFolder]);
    dialog.send_all(messages);
    assert_eq!(dialog.input_text(NEW_FOLDER).as_deref(), Some("New Folder"));
    let messages = dialog.edit(NEW_FOLDER, |ui| {
        select_all(ui);
        ui.typewrite("Letters");
        ui.tap_key(Named::Enter);
    });
    assert_sent(
        &messages[messages.len() - 2..],
        &[
            Message::NewFolderEdited("Letters".into()),
            Message::NewFolderSubmitted,
        ],
    );
    dialog.send_all(messages);
    assert!(fs
        .list(Path::new(DOCS))
        .iter()
        .any(|(name, _)| name == "Letters"));
    assert_eq!(dialog.input_text(NEW_FOLDER), None);
    dialog.scan();
    assert!(dialog.app.model().is_selected(dialog.id("Letters")));
}

/// A Save dialog's name completes as the location entry does, its popup over the footer; a
/// file picked there raises the overwrite prompt, and Enter replaces the file.
#[test]
fn enter_replaces_on_the_overwrite_prompt() {
    let fs = docs();
    fs.file("/home/u/docs/sub/old.txt");
    let options = in_docs(Options {
        current_name: Some("x.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, options), &fs);
    let messages = dialog.edit(NAME, |ui| {
        select_all(ui);
        ui.typewrite("sub/");
    });
    dialog.send_all(messages);
    dialog.list("/home/u/docs/sub");
    let messages = dialog.click("old.txt");
    assert_sent(&messages, &[Message::CompletionPicked(0)]);
    dialog.send_all(messages);
    assert!(dialog.shows("A file named “old.txt” already exists."));
    assert!(answers().is_empty());

    // Enter, as the window reports it: a key no input took.
    let status = iced::event::Status::Ignored;
    let message = crate::app::on_event(key_event(Named::Enter), status, window::Id::unique())
        .expect("a message for Enter");
    dialog.send(message);
    assert_eq!(uris(&dialog.answer()), [uri("/home/u/docs/sub/old.txt")]);
}

/// Keys reach the model in the order they were pressed: those pressed while a key waits for
/// the focus to be looked up wait behind it, so Down then Enter opens the file Down went to.
#[test]
fn keys_keep_their_order() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt").file("/home/u/docs/b.txt");
    let mut dialog = Dialog::new(
        request(RequestKind::OpenFile, in_docs(Options::default())),
        &fs,
    );
    assert_eq!(dialog.app.model().cursor(), Some(dialog.id("a.txt")));
    // Down waits for its focus, and Enter behind it.
    dialog.send(Message::Key(KeyPress::new(KeyCode::Down)));
    dialog.send(Message::Key(KeyPress::new(KeyCode::Enter)));
    assert!(answers().is_empty());
    assert_eq!(dialog.app.model().cursor(), Some(dialog.id("a.txt")));
    dialog.send(Message::FocusedKey(KeyPress::new(KeyCode::Down)));
    assert_eq!(uris(&dialog.answer()), [uri("/home/u/docs/b.txt")]);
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
    let draw_at = |dialog: &Dialog, name: &str, size: Size| {
        let path = dir.join(format!("{name}.png"));
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with(&format!("{name}-")) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        let snapshot = dialog.ui_at(size).snapshot(&dialog.app.iced_theme());
        assert!(snapshot.unwrap().matches_image(&path).unwrap());
    };
    let draw = |dialog: &Dialog, name: &str| draw_at(dialog, name, WINDOW);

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
    dialog.send(Message::Icon(IconEvent::FolderChecked(
        "/mnt/old".into(),
        false,
    )));
    draw(&dialog, "open");

    // The location entry, completing in home, the second name highlighted.
    fs.dir("/home/u/Documents").dir("/home/u/Downloads");
    dialog.send(Message::ToggleLocation);
    dialog.send(Message::LocationEdited("~/Do".into()));
    dialog.list(HOME);
    dialog.send(in_location(KeyCode::Down));
    dialog.send(in_location(KeyCode::Down));
    draw(&dialog, "location");

    // Up from docs: the crumbs keep docs, to go back down.
    dialog.send(Message::ToggleLocation);
    dialog.send(Message::Up);
    dialog.scan();
    draw(&dialog, "up");

    // A toolbar button's tooltip, once the pointer has rested on it.
    let mut ui = dialog.ui();
    let back = ui.find(BACK).unwrap().visible_bounds().unwrap().center();
    ui.point_at(back);
    ui.simulate([Event::Mouse(mouse::Event::CursorMoved { position: back })]);
    std::thread::sleep(Duration::from_millis(700));
    let snapshot = ui.snapshot(&dialog.app.iced_theme()).unwrap();
    assert!(snapshot.matches_image(dir.join("tooltip.png")).unwrap());
    drop(ui);

    // Deep on a disk, in the smallest window: the crumbs start at the disk and show their end.
    let deep = "/mnt/HDD/Pictures/Holidays 2026/Summer in the mountains/Day 3";
    fs.file(format!("{deep}/IMG_0001.jpg"));
    dialog.send(Message::Navigate(deep.into()));
    dialog.scan();
    draw_at(&dialog, "narrow", Size::new(620.0, 420.0));

    let save = in_docs(Options {
        current_name: Some("a.txt".into()),
        ..Options::default()
    });
    let mut dialog = Dialog::new(request(RequestKind::SaveFile, save), &fs);
    draw(&dialog, "save");
    dialog.send(Message::Accept);
    draw(&dialog, "save-overwrite");
    dialog.send(Message::Prompt(PromptAnswer::Cancel));
    dialog.send(Message::NewFolder);
    draw(&dialog, "save-new-folder");
    dialog.send(Message::NewFolderEdited("Letters".into()));
    dialog.send(Message::NewFolderSubmitted);
    dialog.scan();
    // The name completes a folder's names, in a popup over the footer.
    fs.file("/home/u/docs/sub/report.txt")
        .file("/home/u/docs/sub/results.csv");
    dialog.send(Message::NameEdited("sub/re".into()));
    dialog.list("/home/u/docs/sub");
    draw(&dialog, "save-completion");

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
