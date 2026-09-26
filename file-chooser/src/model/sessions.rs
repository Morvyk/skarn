//! Model sessions (04 §16): scripted input against a [`FakeFs`], with scans made from what the
//! fake disk holds, and the effects checked. The eleven sessions of the design come first; the
//! others go through the rest of the dialog's behaviour the same way.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use skarn_file_chooser::ipc::{Choice, Filter, FsPath, Options, Request, RequestKind};
use skarn_file_chooser::uri;

use super::*;
use crate::mime::MimeId;
use crate::model::entry::{EntryFlags, Kind};
use crate::model::filter::ChoiceValue;
use crate::model::fsprobe::FakeFs;

const HOME: &str = "/home/u";
const DOCS: &str = "/home/u/docs";

/// A dialog under test.
struct Session {
    model: Model,
    fs: FakeFs,
    db: Arc<MimeDb>,
    now: Instant,
    /// The effects of the last input.
    effects: Vec<Effect>,
    /// The scan the model started last and was not answered yet: its folder and generation.
    scan: Option<(PathBuf, u64)>,
    /// How many entries that scan has sent.
    sent: u32,
    /// The generation of the watch the model started last.
    watch: u64,
}

impl Session {
    fn start(request: Request, fs: &FakeFs) -> Session {
        Session::remembering(request, fs, &AppMemory::default())
    }

    fn remembering(request: Request, fs: &FakeFs, memory: &AppMemory) -> Session {
        let db = Arc::new(MimeDb::fixture());
        let env = Env {
            home: HOME.into(),
            places: Places::default(),
            mime: Arc::clone(&db),
            fs: Box::new(fs.clone()),
        };
        let (model, effects) = Model::new(&request, env, memory);
        let mut session = Session {
            model,
            fs: fs.clone(),
            db,
            now: Instant::now(),
            effects: Vec::new(),
            scan: None,
            sent: 0,
            watch: 0,
        };
        session.took(effects);
        session
    }

    /// Keeps `effects` as the last input's, noting a scan or a watch they start.
    fn took(&mut self, effects: Vec<Effect>) -> &[Effect] {
        for effect in &effects {
            match effect {
                Effect::StartScan { dir, generation } => {
                    self.scan = Some((dir.clone(), *generation));
                    self.sent = 0;
                }
                Effect::Watch { generation, .. } => self.watch = *generation,
                _ => {}
            }
        }
        self.effects = effects;
        &self.effects
    }

    /// What the watch reports: `changes` to the folder on show.
    fn changed(&mut self, changes: Vec<Change>) -> &[Effect] {
        let effects = self.model.entries_changed(self.watch, changes);
        self.took(effects)
    }

    /// The entry the watch reads for the file or folder `name` of the folder on show, which
    /// the fake disk then holds too.
    fn appeared(&self, name: &str, is_dir: bool) -> Change {
        let path = self.model.cwd().join(name);
        if is_dir {
            self.fs.dir(path);
        } else {
            self.fs.file(path);
        }
        Change::Entry(scanned(&self.db, EntryId(0), name.into(), is_dir))
    }

    /// What the watch reports for the file or folder `name`, deleted from the folder on show.
    fn deleted(&self, name: &str) -> Change {
        self.fs.remove(self.model.cwd().join(name));
        Change::Gone(name.into())
    }

    /// Answers the scan under way with what the fake disk holds, in batches of three, and
    /// ends it.
    fn scan(&mut self) -> &[Effect] {
        let (dir, _) = self.scan.clone().expect("a scan under way");
        let names: Vec<OsString> = self
            .fs
            .list(&dir)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let mut effects = Vec::new();
        for batch in names.chunks(3) {
            effects.extend(self.batch(batch));
        }
        effects.extend(self.done(Ok(())));
        self.took(effects)
    }

    /// The entries called `names` of the folder being scanned, as the scan sends them.
    fn batch(&mut self, names: &[OsString]) -> Vec<Effect> {
        let (dir, generation) = self.scan.clone().expect("a scan under way");
        let batch = names
            .iter()
            .map(|name| {
                let is_dir = self.fs.probe(&dir.join(name)) == Probe::Dir;
                let entry = scanned(&self.db, EntryId(self.sent), name.clone(), is_dir);
                self.sent += 1;
                entry
            })
            .collect();
        self.model.scan_batch(generation, batch)
    }

    fn done(&mut self, result: Result<(), ScanError>) -> Vec<Effect> {
        let (_, generation) = self.scan.take().expect("a scan under way");
        self.model.scan_done(generation, result)
    }

    fn key(&mut self, key: KeyPress) -> &[Effect] {
        self.now += Duration::from_millis(100);
        let effects = self.model.key(key, self.now);
        self.took(effects)
    }

    fn press(&mut self, code: KeyCode) -> &[Effect] {
        self.key(KeyPress::new(code))
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyPress::typing(&c.to_string()));
        }
    }

    /// A click on the row called `name`, after a pause long enough not to make a double-click.
    fn click(&mut self, name: &str) -> &[Effect] {
        self.now += Duration::from_secs(1);
        let effects = self.model.row_pressed(self.id(name), self.now);
        self.took(effects)
    }

    fn double_click(&mut self, name: &str) -> &[Effect] {
        self.click(name);
        self.now += Duration::from_millis(150);
        let effects = self.model.row_pressed(self.id(name), self.now);
        self.took(effects)
    }

    fn accept(&mut self) -> &[Effect] {
        let effects = self.model.accept();
        self.took(effects)
    }

    fn name(&self, id: EntryId) -> String {
        self.model.entry(id).display.to_string()
    }

    /// The rows, by name.
    fn rows(&self) -> Vec<String> {
        self.model.rows().iter().map(|&id| self.name(id)).collect()
    }

    fn id(&self, name: &str) -> EntryId {
        let mut rows = self.model.rows().iter().copied();
        rows.find(|&id| self.name(id) == name)
            .unwrap_or_else(|| panic!("no row {name:?} in {:?}", self.rows()))
    }

    fn selected(&self) -> Vec<String> {
        let rows = self.model.rows().iter().copied();
        rows.filter(|&id| self.model.is_selected(id))
            .map(|id| self.name(id))
            .collect()
    }

    fn cursor(&self) -> Option<String> {
        self.model.cursor().map(|id| self.name(id))
    }

    /// The response the last input answered with.
    fn response(&self) -> &Response {
        let finish = self.effects.iter().find_map(|effect| match effect {
            Effect::Finish(response) => Some(response),
            _ => None,
        });
        finish.unwrap_or_else(|| panic!("no answer in {:?}", self.effects))
    }

    fn finished(&self) -> bool {
        self.effects
            .iter()
            .any(|effect| matches!(effect, Effect::Finish(_)))
    }

    /// The URIs the last input answered with.
    fn uris(&self) -> Vec<String> {
        assert_eq!(self.response().response, Response::SUCCESS);
        self.response().results.uris.clone().expect("uris")
    }
}

/// An entry as the scanner makes it: hidden by its name, typed by the MIME database.
fn scanned(db: &MimeDb, id: EntryId, name: OsString, is_dir: bool) -> Entry {
    let (kind, mime) = if is_dir {
        (Kind::Dir, MimeId::DIRECTORY)
    } else {
        (Kind::File, db.lookup(&name))
    };
    let text = name.to_string_lossy();
    let hidden = text.starts_with('.') || text.ends_with('~');
    let mut entry = Entry::new(id, name, kind, mime);
    if hidden {
        entry.flags.insert(EntryFlags::HIDDEN);
    }
    entry
}

fn request(kind: RequestKind, options: Options) -> Request {
    Request {
        options,
        ..Request::new(kind)
    }
}

fn folder(path: &str) -> Option<FsPath> {
    Some(FsPath::Utf8(path.into()))
}

/// OpenFile in `DOCS`.
fn open_docs(multiple: bool, directory: bool) -> Request {
    request(
        RequestKind::OpenFile,
        Options {
            multiple: Some(multiple),
            directory: Some(directory),
            current_folder: folder(DOCS),
            ..Options::default()
        },
    )
}

/// SaveFile in `DOCS`, suggesting `name`.
fn save_docs(name: &str) -> Request {
    request(
        RequestKind::SaveFile,
        Options {
            current_name: Some(name.into()),
            current_folder: folder(DOCS),
            ..Options::default()
        },
    )
}

fn uri(path: &str) -> String {
    uri::file_uri(Path::new(path)).unwrap()
}

fn uris(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| uri(path)).collect()
}

fn names(names: &[&str]) -> Vec<OsString> {
    names.iter().map(OsString::from).collect()
}

fn filter(name: &str, patterns: &[(u32, &str)]) -> Filter {
    let patterns = patterns
        .iter()
        .map(|&(kind, pattern)| (kind, pattern.to_owned()));
    (name.to_owned(), patterns.collect())
}

fn shift(code: KeyCode) -> KeyPress {
    KeyPress::new(code).with(Mods::SHIFT)
}

fn ctrl(c: char) -> KeyPress {
    KeyPress::new(KeyCode::Char(c)).with(Mods::CTRL)
}

fn alt(code: KeyCode) -> KeyPress {
    KeyPress::new(code).with(Mods::ALT)
}

/// A folder of a few files and a subfolder.
fn docs() -> FakeFs {
    let fs = FakeFs::new();
    fs.dir("/home/u/docs/sub")
        .file("/home/u/docs/a.txt")
        .file("/home/u/docs/b.txt")
        .file("/home/u/docs/c.txt");
    fs
}

// The sessions of 04 §16.

/// 1. Open with `multiple`: Down, Shift+Down, Enter give both files, in list order, writable.
#[test]
fn session_1_open_several_files() {
    let mut s = Session::start(open_docs(true, false), &docs());
    assert_eq!(s.model.title(), "Open File");
    assert_eq!(s.model.accept_label(), "Open");
    s.scan();
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt"]);
    // The cursor waits on the first row, with nothing selected.
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    assert!(s.selected().is_empty());

    s.press(KeyCode::Down);
    s.key(shift(KeyCode::Down));
    assert_eq!(s.selected(), ["a.txt", "b.txt"]);
    s.press(KeyCode::Enter);
    assert_eq!(
        s.response(),
        &Response::success(Results {
            uris: Some(uris(&["/home/u/docs/a.txt", "/home/u/docs/b.txt"])),
            choices: None,
            current_filter: None,
            writable: Some(true),
        })
    );
    // An answered dialog takes no more input, and remembers the folder it ended in.
    assert!(s.press(KeyCode::Escape).is_empty());
    assert!(s.model.cancel().is_empty());
    assert_eq!(
        s.model.memory().last_folder.as_deref(),
        Some(Path::new(DOCS))
    );
}

/// 2. Enter on a folder goes into it, and answers nothing.
#[test]
fn session_2_enter_on_a_folder_goes_into_it() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    assert!(s.model.can_accept());
    let effects = s.press(KeyCode::Enter).to_vec();
    // The folder is watched before it is listed, so no change is missed (04 FC-11).
    assert_eq!(
        effects,
        [
            Effect::Watch {
                dir: "/home/u/docs/sub".into(),
                generation: 2
            },
            Effect::StartScan {
                dir: "/home/u/docs/sub".into(),
                generation: 2
            },
            Effect::ScrollTo { y: 0.0 },
        ]
    );
    assert!(!s.finished());
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert_eq!(s.model.scan_state(), &ScanState::Loading);
    assert_eq!(s.model.list_message(), None);
    s.scan();
    assert_eq!(s.model.scan_state(), &ScanState::Ready);
    assert_eq!(
        s.model.list_message().as_deref(),
        Some("This folder is empty")
    );
    assert!(!s.model.can_accept());
}

/// 3. Choosing a folder with nothing selected gives the folder on show.
#[test]
fn session_3_a_folder_dialog_takes_the_folder_on_show() {
    let fs = docs();
    fs.dir("/home/u/docs/other");
    let mut s = Session::start(open_docs(false, true), &fs);
    assert_eq!(s.model.title(), "Select Folder");
    assert_eq!(s.model.accept_label(), "Select");
    s.scan();
    // Files are there for context: dimmed, and never chosen.
    assert_eq!(s.rows(), ["other", "sub", "a.txt", "b.txt", "c.txt"]);
    assert!(s.model.is_dimmed(s.id("a.txt")));
    assert!(!s.model.is_dimmed(s.id("sub")));
    assert!(s.model.can_accept());
    s.accept();
    assert_eq!(s.uris(), [uri(DOCS)]);
    assert_eq!(s.response().results.writable, Some(true));
}

/// A folder dialog after the user moved: the cursor's folder; the files are passed over.
#[test]
fn a_folder_dialog_takes_the_folder_the_user_moved_to() {
    let mut s = Session::start(open_docs(false, true), &docs());
    s.scan();
    s.press(KeyCode::End);
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    // A click on a file moves the cursor there, but chooses nothing.
    s.click("b.txt");
    assert!(s.selected().is_empty());
    // Enter on a folder goes into it, as in GTK.
    s.click("sub");
    s.press(KeyCode::Enter);
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    s.scan();
    s.key(alt(KeyCode::Left));
    s.scan();
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    // Not the user's doing: the folder on show it is.
    s.accept();
    assert_eq!(s.uris(), [uri(DOCS)]);

    // The user moved the cursor, but onto a file: that is no folder.
    let mut s = Session::start(open_docs(false, true), &docs());
    s.scan();
    s.click("b.txt");
    s.accept();
    assert_eq!(s.uris(), [uri(DOCS)]);
}

/// 4. Saving over a file asks first; Esc goes back, Enter replaces (D48).
#[test]
fn session_4_saving_over_a_file_asks_first() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/report.pdf");
    let mut s = Session::start(save_docs("report.pdf"), &fs);
    // The name entry has the focus, with the stem selected.
    assert_eq!(
        s.effects[2..],
        [
            Effect::Focus(Field::Name),
            Effect::Select(Field::Name, 0, 6)
        ]
    );
    assert_eq!(s.model.title(), "Save File");
    assert_eq!(s.model.accept_label(), "Save");
    s.scan();

    assert_eq!(s.accept(), [Effect::Unfocus]);
    let overwrite = Prompt::Overwrite {
        target: "/home/u/docs/report.pdf".into(),
        writable: true,
    };
    assert_eq!(s.model.prompt(), Some(&overwrite));
    // The prompt holds the keyboard.
    assert!(s.press(KeyCode::Down).is_empty());
    assert!(s.model.accept().is_empty());
    assert_eq!(s.press(KeyCode::Escape), [Effect::Focus(Field::Name)]);
    assert_eq!(s.model.prompt(), None);
    assert!(!s.finished());

    s.accept();
    assert_eq!(s.model.prompt(), Some(&overwrite));
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), [uri("/home/u/docs/report.pdf")]);
    // Save has no `writable`.
    assert_eq!(s.response().results.writable, None);
}

/// The Enter that raised the prompt in the name entry does not answer it too, nor does that
/// key held down: the next press does.
#[test]
fn the_enter_that_raises_the_prompt_does_not_answer_it() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/report.pdf");
    let mut s = Session::start(save_docs("report.pdf"), &fs);
    s.scan();
    let effects = s.model.name_submitted();
    assert_eq!(s.took(effects), [Effect::Unfocus]);
    assert!(s.model.prompt().is_some());
    // The same key, which the name entry captured and submitted.
    let enter = KeyPress::new(KeyCode::Enter).in_field(TextFocus::Name);
    assert!(s.key(enter.clone()).is_empty());
    assert!(s.model.prompt().is_some());
    // The key held down: its repeats reach the list, the entry having let go of the keyboard.
    assert!(s.key(KeyPress::new(KeyCode::Enter).repeated()).is_empty());
    // An Enter the entry still took came with the one that raised the prompt, before the
    // prompt was on screen, or is its repeat: no answer either.
    assert!(s.model.name_submitted().is_empty());
    assert!(s.key(enter.repeated()).is_empty());
    assert!(s.model.prompt().is_some());
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), [uri("/home/u/docs/report.pdf")]);
}

/// A file the user may not write is never replaced; the prompt offers Cancel only.
#[test]
fn a_file_the_user_may_not_write_is_not_replaced() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/locked.pdf")
        .read_only("/home/u/docs/locked.pdf");
    let mut s = Session::start(save_docs("locked.pdf"), &fs);
    s.scan();
    s.accept();
    assert_eq!(
        s.model.prompt(),
        Some(&Prompt::Overwrite {
            target: "/home/u/docs/locked.pdf".into(),
            writable: false
        })
    );
    assert!(s.press(KeyCode::Enter).is_empty());
    assert!(s.model.prompt_answer(PromptAnswer::Replace).is_empty());
    assert!(s.model.prompt_answer(PromptAnswer::KeepBoth).is_empty());
    let effects = s.model.prompt_answer(PromptAnswer::Cancel);
    assert_eq!(effects, [Effect::Focus(Field::Name)]);
    assert!(s.model.prompt().is_none());
}

/// 5. A name with a folder in it saves in that folder.
#[test]
fn session_5_a_name_with_a_folder_saves_there() {
    let fs = docs();
    fs.file("/home/u/docs/sub/notes.txt");
    let mut s = Session::start(save_docs(""), &fs);
    s.scan();
    assert!(!s.model.can_accept());
    // A name with a `/` completes like a location.
    let effects = s.model.name_edited("sub/n".into());
    let listing = s.took(effects).to_vec();
    let [Effect::ListCompletions { dir, generation }] = &listing[..] else {
        panic!("{listing:?}");
    };
    assert_eq!(dir, Path::new("/home/u/docs/sub"));
    s.model.completions(*generation, s.fs.list(dir));
    let completion = s.model.completion().unwrap();
    assert_eq!(completion.field, Field::Name);
    assert_eq!(completion.candidates[0].text, "notes.txt");
    // Esc closes the popup, and the name gets the keyboard back.
    assert_eq!(s.press(KeyCode::Escape), [Effect::Focus(Field::Name)]);
    assert!(s.model.completion().is_none());
    assert_eq!(s.model.name(), "sub/n");

    let effects = s.model.name_edited("sub/new.txt".into());
    // The folder was listed already.
    assert!(effects.is_empty());
    assert!(s.model.completion().is_none());
    assert!(s.model.can_accept());
    s.accept();
    assert_eq!(s.uris(), [uri("/home/u/docs/sub/new.txt")]);
}

/// 6. SaveFiles with two names taken: "Keep both" numbers them, in `files` order.
#[test]
fn session_6_save_files_keeps_both() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt")
        .file("/home/u/docs/b.txt")
        .file("/home/u/docs/a (1).txt");
    let files = ["a.txt", "b.txt", "c.txt"];
    let options = Options {
        current_folder: folder(DOCS),
        files: Some(
            files
                .iter()
                .map(|&name| FsPath::Utf8(name.into()))
                .collect(),
        ),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFiles, options), &fs);
    assert_eq!(s.model.title(), "Save Files");
    s.scan();
    // Every file is shown for context, and none can be chosen.
    assert!(s.model.is_dimmed(s.id("a.txt")));
    assert_eq!(s.accept(), [Effect::Unfocus]);
    assert_eq!(
        s.model.prompt(),
        Some(&Prompt::SaveFilesConflict {
            dir: DOCS.into(),
            names: names(&files),
            conflicts: vec![0, 1],
        })
    );
    let effects = s.model.prompt_answer(PromptAnswer::KeepBoth);
    s.took(effects);
    assert_eq!(
        s.uris(),
        uris(&[
            "/home/u/docs/a (2).txt",
            "/home/u/docs/b (1).txt",
            "/home/u/docs/c.txt"
        ])
    );
    assert_eq!(s.response().results.writable, None);
}

/// Enter on the SaveFiles prompt keeps both: with several files at stake, the default is the
/// answer that loses nothing. The single file of a Save dialog is replaced (session 4).
#[test]
fn enter_on_the_save_files_prompt_keeps_both() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt");
    let options = Options {
        current_folder: folder(DOCS),
        files: Some(vec![
            FsPath::Utf8("a.txt".into()),
            FsPath::Utf8("b.txt".into()),
        ]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFiles, options), &fs);
    s.scan();
    s.accept();
    let prompt = s.model.prompt().expect("the conflict prompt");
    assert_eq!(prompt.default_answer(), PromptAnswer::KeepBoth);
    s.press(KeyCode::Enter);
    assert_eq!(
        s.uris(),
        uris(&["/home/u/docs/a (1).txt", "/home/u/docs/b.txt"])
    );
}

/// Replace keeps the names as given; without conflicts nothing is asked.
#[test]
fn save_files_replace_keeps_the_names() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt").dir("/home/u/docs/out");
    let options = |files: &[&str]| Options {
        current_folder: folder(DOCS),
        files: Some(
            files
                .iter()
                .map(|&name| FsPath::Utf8(name.into()))
                .collect(),
        ),
        ..Options::default()
    };
    let mut s = Session::start(
        request(RequestKind::SaveFiles, options(&["a.txt", "b.txt"])),
        &fs,
    );
    s.scan();
    s.accept();
    let effects = s.model.prompt_answer(PromptAnswer::Replace);
    s.took(effects);
    assert_eq!(
        s.uris(),
        uris(&["/home/u/docs/a.txt", "/home/u/docs/b.txt"])
    );

    // Into the folder selected, where nothing is taken.
    let mut s = Session::start(request(RequestKind::SaveFiles, options(&["a.txt"])), &fs);
    s.scan();
    s.click("out");
    s.accept();
    assert_eq!(s.uris(), uris(&["/home/u/docs/out/a.txt"]));
}

/// 7. Esc closes the completion, then the location entry, then cancels.
#[test]
fn session_7_escape_closes_the_innermost_first() {
    let fs = docs();
    fs.dir("/etc").dir("/home/u/music");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    let effects = s.key(KeyPress::typing("/")).to_vec();
    assert_eq!(s.model.location(), Some("/"));
    assert_eq!(
        effects[..2],
        [
            Effect::Focus(Field::Location),
            Effect::Select(Field::Location, 1, 1)
        ]
    );
    let Effect::ListCompletions { dir, generation } = &effects[2] else {
        panic!("{effects:?}");
    };
    assert_eq!(dir, Path::new("/"));
    s.model.completions(*generation, s.fs.list(dir));
    let texts = |s: &Session| -> Vec<String> {
        let completion = s.model.completion().unwrap();
        completion
            .candidates
            .iter()
            .map(|candidate| candidate.text.clone())
            .collect()
    };
    assert_eq!(texts(&s), ["etc/", "home/"]);
    // The listing of `/` serves the next edit too.
    assert!(s.model.location_edited("/ho".into()).is_empty());
    assert_eq!(texts(&s), ["home/"]);

    // The input let go of the keyboard at Esc, and gets it back: the next Enter is its own,
    // not the list's.
    assert_eq!(s.press(KeyCode::Escape), [Effect::Focus(Field::Location)]);
    assert!(s.model.completion().is_none());
    assert_eq!(s.model.location(), Some("/ho"));
    assert!(s.press(KeyCode::Escape).is_empty());
    assert_eq!(s.model.location(), None);
    s.press(KeyCode::Escape);
    assert_eq!(s.response(), &Response::cancelled());
    // A cancelled dialog leaves the remembered folder alone.
    assert_eq!(s.model.memory().last_folder, None);
}

/// 8. Backspace goes up, and selects the folder it came from once the scan has it.
#[test]
fn session_8_going_up_selects_the_folder_left() {
    let fs = FakeFs::new();
    fs.dir("/a/b").dir("/a/x").file("/a/y.txt").file("/a/z.txt");
    let options = Options {
        current_folder: folder("/a/b"),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::OpenFile, options), &fs);
    s.scan();
    let effects = s.press(KeyCode::Backspace).to_vec();
    assert_eq!(
        effects[1],
        Effect::StartScan {
            dir: "/a".into(),
            generation: 2
        }
    );
    s.batch(&names(&["y.txt", "x"]));
    assert!(s.selected().is_empty());
    assert_eq!(s.cursor().as_deref(), Some("x"));
    s.batch(&names(&["z.txt", "b"]));
    assert_eq!(s.selected(), ["b"]);
    assert_eq!(s.cursor().as_deref(), Some("b"));
    s.done(Ok(()));
    assert_eq!(s.rows(), ["b", "x", "y.txt", "z.txt"]);
    // The breadcrumbs still lead back down.
    let crumbs: Vec<String> = s
        .model
        .crumbs()
        .into_iter()
        .map(|crumb| crumb.label)
        .collect();
    assert_eq!(crumbs, ["Computer", "a", "b"]);
    assert!(s.model.can_go_back());
    assert!(!s.model.can_go_forward());
    assert!(s.model.can_go_up());
}

/// 9. Ctrl+H shows hidden files, keeping the selection, without listing the folder again.
#[test]
fn session_9_ctrl_h_toggles_hidden_files_without_a_rescan() {
    let fs = FakeFs::new();
    fs.dir("/home/u/docs/.config")
        .file("/home/u/docs/.bashrc")
        .file("/home/u/docs/notes.txt")
        .file("/home/u/docs/zeta.txt")
        .file("/home/u/docs/backup~");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    assert_eq!(s.rows(), ["notes.txt", "zeta.txt"]);
    s.click("zeta.txt");
    let effects = s.key(ctrl('h')).to_vec();
    assert!(!effects
        .iter()
        .any(|effect| matches!(effect, Effect::StartScan { .. })));
    assert!(s.model.show_hidden());
    assert_eq!(
        s.rows(),
        [".config", ".bashrc", "backup~", "notes.txt", "zeta.txt"]
    );
    assert_eq!(s.selected(), ["zeta.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("zeta.txt"));
    assert!(s.model.memory().show_hidden);

    // A hidden file selected goes with the hidden files.
    s.click(".bashrc");
    s.key(ctrl('h'));
    assert_eq!(s.rows(), ["notes.txt", "zeta.txt"]);
    assert!(s.selected().is_empty());
    assert_eq!(s.cursor(), None);
    assert!(s.model.set_hidden(false).is_empty());
}

/// 10. What a scan the dialog abandoned sends is dropped.
#[test]
fn session_10_a_stale_scan_is_ignored() {
    let mut s = Session::start(open_docs(false, false), &docs());
    let stale = s.scan.clone().unwrap();
    let effects = s.model.navigate("sub".into());
    s.took(effects);
    let entry = scanned(&s.db, EntryId(0), "a.txt".into(), false);
    assert!(s.model.scan_batch(stale.1, vec![entry]).is_empty());
    assert!(s.model.rows().is_empty());
    let effects = s.model.scan_done(stale.1, Err(ScanError::PermissionDenied));
    assert!(effects.is_empty());
    assert_eq!(s.model.scan_state(), &ScanState::Loading);
    // A listing nobody asked for is dropped too.
    assert!(s.model.completions(stale.1, Vec::new()).is_empty());
    assert!(s.model.completion().is_none());
    s.scan();
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert!(s.model.rows().is_empty());
}

/// 11. The choices and the filter come back exactly as the user left them.
#[test]
fn session_11_choices_and_filter_in_the_results() {
    let fs = FakeFs::new();
    fs.dir("/home/u/docs/sub")
        .file("/home/u/docs/a.png")
        .file("/home/u/docs/b.txt")
        .file("/home/u/docs/c.pdf");
    let images = filter("Images", &[(0, "*.png"), (1, "image/*")]);
    let text = filter("Text", &[(1, "text/plain")]);
    let choices: Vec<Choice> = vec![
        (
            "encoding".into(),
            "Encoding".into(),
            vec![
                ("utf8".into(), "Unicode".into()),
                ("latin15".into(), "Western".into()),
            ],
            "latin15".into(),
        ),
        (
            "reencode".into(),
            "Reencode".into(),
            Vec::new(),
            "false".into(),
        ),
    ];
    let options = Options {
        filters: Some(vec![images.clone(), text.clone()]),
        current_filter: Some(text),
        choices: Some(choices),
        current_folder: folder(DOCS),
        accept_label: Some("_Open __it".into()),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::OpenFile, options), &fs);
    assert_eq!(s.model.accept_label(), "Open _it");
    s.scan();
    // Files the filter refuses are hidden; folders never are.
    assert_eq!(s.rows(), ["sub", "b.txt"]);
    assert_eq!(s.model.filters().current_index(), Some(1));
    s.model.filter_picked(0);
    assert_eq!(s.rows(), ["sub", "a.png"]);
    s.model.choice_picked(0, 0);
    s.model.choice_toggled(1, true);
    assert_eq!(
        s.model.choices().items()[1].value,
        ChoiceValue::Toggle(true)
    );
    s.click("a.png");
    s.accept();
    assert_eq!(
        s.response(),
        &Response::success(Results {
            uris: Some(uris(&["/home/u/docs/a.png"])),
            choices: Some(vec![
                ("encoding".into(), "utf8".into()),
                ("reencode".into(), "true".into())
            ]),
            current_filter: Some(images),
            writable: Some(true),
        })
    );
}

// More of the dialog's behaviour.

/// Where the dialog opens (04 §9.1): the requested folder, the remembered one, home.
#[test]
fn the_first_folder() {
    let fs = docs();
    fs.dir("/srv/last");
    let memory = AppMemory {
        last_folder: Some("/srv/last".into()),
        ..AppMemory::default()
    };
    let open = |folder: Option<&str>| {
        let options = Options {
            current_folder: folder.map(|path| FsPath::Utf8(path.into())),
            ..Options::default()
        };
        request(RequestKind::OpenFile, options)
    };
    let cwd = |request: Request, memory: &AppMemory| {
        let s = Session::remembering(request, &fs, memory);
        s.model.cwd().to_owned()
    };
    assert_eq!(
        cwd(open(Some("/home/u/docs/../docs/")), &memory),
        Path::new(DOCS)
    );
    assert_eq!(cwd(open(Some("/nowhere")), &memory), Path::new("/srv/last"));
    assert_eq!(cwd(open(Some("docs")), &memory), Path::new("/srv/last"));
    assert_eq!(
        cwd(open(Some("/home/u/docs/a.txt")), &memory),
        Path::new("/srv/last")
    );
    assert_eq!(cwd(open(None), &AppMemory::default()), Path::new(HOME));
    let gone = AppMemory {
        last_folder: Some("/srv/gone".into()),
        ..AppMemory::default()
    };
    assert_eq!(cwd(open(None), &gone), Path::new(HOME));
}

/// Saving over a file: its folder, its name, and the file selected in the list.
#[test]
fn saving_over_a_file_starts_at_it() {
    let fs = docs();
    let options = Options {
        current_name: Some("ignored.txt".into()),
        current_file: Some(FsPath::Utf8("/home/u/docs/b.txt".into())),
        current_folder: folder("/home/u/docs/sub"),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFile, options), &fs);
    assert_eq!(s.model.cwd(), Path::new(DOCS));
    assert_eq!(s.model.name(), "b.txt");
    s.scan();
    assert_eq!(s.selected(), ["b.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("b.txt"));
}

/// A name the entry cannot show as it is keeps its bytes until the user edits it.
#[test]
fn names_that_are_not_text_are_saved_as_they_are() {
    use std::os::unix::ffi::OsStrExt;
    let raw = OsStr::from_bytes(b"caf\xe9.txt");
    let fs = FakeFs::new();
    fs.dir(DOCS);
    let options = Options {
        current_file: Some(FsPath::from_bytes(b"/home/u/docs/caf\xe9.txt".to_vec())),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFile, options), &fs);
    assert_eq!(s.model.name(), "caf\u{FFFD}.txt");
    s.scan();
    s.accept();
    let path = Path::new(DOCS).join(raw);
    assert_eq!(s.uris(), [uri::file_uri(&path).unwrap()]);

    let mut s = Session::start(save_docs("two\nlines.txt"), &fs);
    assert_eq!(s.model.name(), "two\u{FFFD}lines.txt");
    s.model.name_edited("two lines.txt".into());
    s.scan();
    s.accept();
    assert_eq!(s.uris(), [uri("/home/u/docs/two lines.txt")]);
}

/// Save: the list's files lend their names, and a double-click saves over one, after asking.
#[test]
fn save_takes_names_from_the_list() {
    let mut s = Session::start(save_docs("new.txt"), &docs());
    s.scan();
    s.press(KeyCode::Down);
    assert_eq!(s.cursor().as_deref(), Some("a.txt"));
    assert_eq!(s.model.name(), "a.txt");
    // Folders lend none.
    s.press(KeyCode::Up);
    assert_eq!(s.model.name(), "a.txt");
    s.double_click("c.txt");
    assert_eq!(s.model.name(), "c.txt");
    assert!(matches!(s.model.prompt(), Some(Prompt::Overwrite { .. })));
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), [uri("/home/u/docs/c.txt")]);
}

/// Save: an Enter the name entry did not take saves the name it shows. A click on the filter,
/// a place or a row takes the keyboard from the entry, and the Enter after it reaches the
/// list, whose cursor waits on the first row: that row is not the file to save over.
#[test]
fn enter_after_a_click_saves_the_name_as_typed() {
    // Another filter, whose extension the name takes.
    let fs = FakeFs::new();
    fs.file("/home/u/docs/aaa.md");
    let options = Options {
        current_name: Some("report.txt".into()),
        current_folder: folder(DOCS),
        filters: Some(vec![
            filter("Text", &[(0, "*.txt")]),
            filter("Markdown", &[(0, "*.md")]),
        ]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFile, options), &fs);
    s.scan();
    let effects = s.model.filter_picked(1);
    s.took(effects);
    assert_eq!(s.model.name(), "report.md");
    assert_eq!(s.cursor().as_deref(), Some("aaa.md"));
    // The pick list took the keyboard from the name, which gets it back.
    assert_eq!(s.effects.last(), Some(&Effect::Focus(Field::Name)));
    s.press(KeyCode::Enter);
    assert_eq!(s.model.prompt(), None);
    assert_eq!(s.uris(), [uri("/home/u/docs/report.md")]);

    // A place of the sidebar.
    let fs = docs();
    fs.file("/home/u/music/aaa.txt");
    let mut s = Session::start(save_docs("report.txt"), &fs);
    s.scan();
    let effects = s.model.navigate("/home/u/music".into());
    s.took(effects);
    assert_eq!(s.effects.last(), Some(&Effect::Focus(Field::Name)));
    s.scan();
    assert_eq!(s.cursor().as_deref(), Some("aaa.txt"));
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), [uri("/home/u/music/report.txt")]);

    // A row clicked, which lent its name, and a name typed after it.
    let mut s = Session::start(save_docs("new.txt"), &docs());
    s.scan();
    s.click("b.txt");
    assert_eq!(s.model.name(), "b.txt");
    s.model.name_edited("report.txt".into());
    s.press(KeyCode::Enter);
    assert_eq!(s.model.prompt(), None);
    assert_eq!(s.uris(), [uri("/home/u/docs/report.txt")]);

    // The first row is a folder: not gone into, unless the user moved onto it.
    let mut s = Session::start(save_docs("report.txt"), &docs());
    s.scan();
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), [uri("/home/u/docs/report.txt")]);
    let mut s = Session::start(save_docs("report.txt"), &docs());
    s.scan();
    s.press(KeyCode::Down);
    s.press(KeyCode::Up);
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    s.press(KeyCode::Enter);
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert_eq!(s.model.name(), "a.txt");
    // Keys that go somewhere leave the keyboard where it is: in the list here, whose next
    // Backspace goes up again rather than into the name.
    assert!(!s.effects.contains(&Effect::Focus(Field::Name)));
    assert!(!s.finished());
}

/// Save: a click on a choice, "Show hidden" or the toolbar gives the name entry the keyboard
/// back, which the click took; their keys leave it where it is.
#[test]
fn clicks_give_the_name_its_keyboard_back() {
    let fs = docs();
    fs.dir("/home/u/music");
    let options = Options {
        current_name: Some("report.txt".into()),
        current_folder: folder(DOCS),
        choices: Some(vec![
            (
                "encoding".into(),
                "Encoding".into(),
                vec![("utf8".into(), "Unicode".into())],
                "utf8".into(),
            ),
            ("backup".into(), "Backup".into(), Vec::new(), "".into()),
        ]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFile, options), &fs);
    s.scan();
    let focus = [Effect::Focus(Field::Name)];
    assert_eq!(s.model.choice_picked(0, 0), focus);
    assert_eq!(s.model.choice_toggled(1, true), focus);
    assert_eq!(s.model.set_hidden(true).last(), Some(&focus[0]));
    assert!(!s.key(ctrl('h')).contains(&focus[0]));
    let effects = s.model.navigate("/home/u/music".into());
    assert_eq!(s.took(effects).last(), Some(&focus[0]));
    s.scan();
    let effects = s.model.go_back();
    assert_eq!(s.took(effects).last(), Some(&focus[0]));
    s.scan();
    let effects = s.model.go_forward();
    assert_eq!(s.took(effects).last(), Some(&focus[0]));
    s.scan();
    let effects = s.model.go_up();
    assert_eq!(s.took(effects).last(), Some(&focus[0]));
    s.scan();
    assert!(!s.key(alt(KeyCode::Left)).contains(&focus[0]));
    // Opening files has no name to give it to.
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    let effects = s.model.navigate("/home/u".into());
    assert!(!effects
        .iter()
        .any(|effect| matches!(effect, Effect::Focus(_))));
}

/// Save: a name that names a folder goes there; a missing or read-only folder is refused.
#[test]
fn save_refuses_what_cannot_be_saved() {
    let fs = docs();
    fs.dir("/srv/share").read_only("/srv/share");
    let mut s = Session::start(save_docs("sub"), &fs);
    s.scan();
    s.accept();
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert_eq!(s.model.name(), "");
    assert!(s.accept().is_empty());

    s.model.name_edited("missing/x.txt".into());
    s.accept();
    assert_eq!(
        s.model.banner(),
        Some("The folder “/home/u/docs/sub/missing” does not exist")
    );
    s.model.dismiss_banner();
    assert_eq!(s.model.banner(), None);
    s.model.name_edited("/srv/share/x.txt".into());
    s.accept();
    assert_eq!(
        s.model.banner(),
        Some("You cannot save here: permission denied")
    );
    assert!(!s.finished());
}

/// Save: picking another filter swaps the extension it gave the name (04 §9.2).
#[test]
fn save_swaps_the_extension_with_the_filter() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.png").file("/home/u/docs/b.jpg");
    let options = Options {
        current_name: Some("report.png".into()),
        current_folder: folder(DOCS),
        filters: Some(vec![
            filter("PNG", &[(0, "*.png")]),
            filter("JPEG", &[(0, "*.jpg"), (0, "*.jpeg")]),
        ]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::SaveFile, options), &fs);
    s.scan();
    assert_eq!(s.rows(), ["a.png"]);
    s.model.filter_picked(1);
    assert_eq!(s.model.name(), "report.jpg");
    assert_eq!(s.rows(), ["b.jpg"]);
    // A name the user gave another extension keeps it.
    s.model.name_edited("report.gif".into());
    s.model.filter_picked(0);
    assert_eq!(s.model.name(), "report.gif");
    // The filter picked again changes nothing, but the click took the keyboard all the same.
    assert_eq!(s.model.filter_picked(0), [Effect::Focus(Field::Name)]);
    s.accept();
    assert_eq!(
        s.response().results.current_filter,
        Some(filter("PNG", &[(0, "*.png")]))
    );
}

/// A new folder is made in the folder on show, then selected (04 §9.6).
#[test]
fn new_folders() {
    let mut s = Session::start(save_docs("x.txt"), &docs());
    s.scan();
    assert!(s.model.can_create_folder());
    let new_folder = KeyPress::new(KeyCode::Char('n')).with(Mods {
        ctrl: true,
        shift: true,
        ..Mods::NONE
    });
    assert_eq!(
        s.key(new_folder.clone()),
        [
            Effect::Focus(Field::NewFolder),
            Effect::Select(Field::NewFolder, 0, 10)
        ]
    );
    assert_eq!(s.model.new_folder_name(), Some("New Folder"));
    for (name, refusal) in [
        ("", "A folder needs a name"),
        ("a/b", "A folder name cannot contain “/”"),
        ("..", "“..” cannot be a folder name"),
        ("sub", "A folder with that name already exists"),
    ] {
        s.model.new_folder_edited(name.into());
        assert!(s.model.new_folder_submitted().is_empty());
        assert_eq!(s.model.banner(), Some(refusal));
        assert_eq!(s.model.new_folder_name(), Some(name));
    }
    s.model.new_folder_edited("Photos".into());
    let effects = s.model.new_folder_submitted();
    s.took(effects);
    assert_eq!(s.fs.probe(Path::new("/home/u/docs/Photos")), Probe::Dir);
    assert_eq!(s.model.new_folder_name(), None);
    assert_eq!(s.model.banner(), None);
    s.scan();
    assert_eq!(s.selected(), ["Photos"]);
    assert_eq!(s.cursor().as_deref(), Some("Photos"));

    // Esc closes the row; opening files has none.
    s.model.new_folder();
    s.press(KeyCode::Escape);
    assert_eq!(s.model.new_folder_name(), None);
    assert!(!s.finished());
    let mut open = Session::start(open_docs(false, false), &docs());
    assert!(!open.model.can_create_folder());
    assert!(open.key(new_folder).is_empty());
    assert_eq!(open.model.new_folder_name(), None);
}

/// Type-ahead goes to the next name starting with what was typed, and starts over after a
/// pause.
#[test]
fn type_ahead() {
    let fs = FakeFs::new();
    for name in ["alpha", "beta", "report 1", "report 2", "Reports"] {
        fs.file(Path::new(DOCS).join(name));
    }
    let mut s = Session::start(open_docs(true, false), &fs);
    s.scan();
    s.type_text("re");
    assert_eq!(s.cursor().as_deref(), Some("report 1"));
    // Several can be chosen: type-ahead moves, it does not select (GTK).
    assert!(s.selected().is_empty());
    s.type_text("port 2");
    assert_eq!(s.cursor().as_deref(), Some("report 2"));
    s.now += Duration::from_secs(2);
    s.type_text("B");
    assert_eq!(s.cursor().as_deref(), Some("beta"));
    // Space outside a search selects.
    s.now += Duration::from_secs(2);
    s.press(KeyCode::Space);
    assert_eq!(s.selected(), ["beta"]);
    s.press(KeyCode::Space);
    assert!(s.selected().is_empty());
    s.key(ctrl('a'));
    assert_eq!(s.selected().len(), 5);

    // One file at a time: type-ahead selects.
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    s.type_text("rep");
    assert_eq!(s.selected(), ["report 1"]);
}

/// Clicks: Ctrl adds, Shift ranges, and a double-click opens.
#[test]
fn clicks() {
    let mut s = Session::start(open_docs(true, false), &docs());
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    assert_eq!(s.selected(), ["a.txt", "c.txt"]);
    // Shift ranges from the row clicked last, as in GTK, and replaces the selection.
    s.model.modifiers_changed(Mods::SHIFT);
    s.click("a.txt");
    assert_eq!(s.selected(), ["a.txt", "b.txt", "c.txt"]);
    s.model.modifiers_changed(Mods::NONE);
    s.model.row_hovered(Some(s.id("b.txt")));
    assert_eq!(s.model.hovered(), Some(s.id("b.txt")));
    s.model.row_hovered(None);
    assert_eq!(s.model.hovered(), None);
    // A double-click on a selected file opens the selection.
    s.double_click("c.txt");
    assert_eq!(s.uris().len(), 1);

    let mut s = Session::start(open_docs(true, false), &docs());
    s.scan();
    s.key(ctrl('a'));
    s.press(KeyCode::Down);
    s.key(KeyPress::new(KeyCode::Down).with(Mods::CTRL));
    assert_eq!(s.selected(), ["a.txt"]);
    // Enter on a file outside the selection opens that file alone.
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), uris(&["/home/u/docs/b.txt"]));
}

/// Open: only folders selected, or the cursor on one, open the folder.
#[test]
fn opening_folders_goes_into_them() {
    let fs = docs();
    fs.dir("/home/u/docs/other");
    let mut s = Session::start(open_docs(true, false), &fs);
    s.scan();
    s.click("other");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("sub");
    s.model.modifiers_changed(Mods::NONE);
    s.accept();
    assert!(!s.finished());
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    s.scan();
    let effects = s.model.go_back();
    // The watch, the scan and the scroll.
    assert_eq!(s.took(effects).len(), 3);
    s.scan();
    assert!(s.model.can_go_forward());
    let effects = s.model.go_forward();
    s.took(effects);
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert!(!s.model.can_go_forward());
}

/// Back and forward return to where the list was.
#[test]
fn history() {
    let fs = docs();
    fs.dir("/home/u/music");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    s.model.scrolled(56.0, 400.0);
    s.click("b.txt");
    s.model.go_to_home();
    let effects = s.model.go_to_home();
    assert!(effects.is_empty());
    s.scan.take();
    let effects = s.model.go_up();
    s.took(effects);
    assert_eq!(s.model.cwd(), Path::new("/home"));
    s.scan();
    assert_eq!(s.selected(), ["u"]);
    s.key(alt(KeyCode::Left));
    assert_eq!(s.model.cwd(), Path::new(HOME));
    s.scan();
    s.key(alt(KeyCode::Left));
    assert_eq!(s.model.cwd(), Path::new(DOCS));
    let effects = s.scan().to_vec();
    assert_eq!(effects, [Effect::ScrollTo { y: 56.0 }]);
    assert_eq!(s.model.scroll_y(), 56.0);
    assert_eq!(s.cursor().as_deref(), Some("b.txt"));
    s.key(alt(KeyCode::Right));
    assert_eq!(s.model.cwd(), Path::new(HOME));
    s.key(alt(KeyCode::Home));
    assert!(s.effects.is_empty());
    s.key(alt(KeyCode::Right));
    assert_eq!(s.model.cwd(), Path::new("/home"));
    // Going somewhere new drops the way forward.
    s.key(alt(KeyCode::Left));
    let effects = s.model.navigate("/etc".into());
    s.took(effects);
    assert!(!s.model.can_go_forward());
    // The root has no parent.
    let effects = s.model.navigate("/".into());
    s.took(effects);
    assert!(!s.model.can_go_up());
    assert!(s.model.go_up().is_empty());
}

/// The location entry: folders are gone to, a file is opened, and what is not there is
/// reported (04 §9.7).
#[test]
fn location_entry() {
    let fs = docs();
    fs.file("/etc/hosts");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    assert_eq!(
        s.key(ctrl('l')),
        [
            Effect::Focus(Field::Location),
            Effect::Select(Field::Location, 0, 13)
        ]
    );
    assert_eq!(s.model.location(), Some("/home/u/docs/"));
    s.model.location_edited("nowhere".into());
    s.model.location_submitted();
    assert_eq!(s.model.banner(), Some("No such file or folder"));
    s.model.location_edited("sftp://host/x".into());
    s.model.location_submitted();
    assert_eq!(
        s.model.banner(),
        Some("Only local files and folders can be opened")
    );
    s.model.location_edited("sub".into());
    let effects = s.model.location_submitted();
    s.took(effects);
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert_eq!(s.model.location(), None);
    assert_eq!(s.model.banner(), None);
    s.scan();

    s.key(KeyPress::typing("~"));
    assert_eq!(s.model.location(), Some("~"));
    // Ctrl+L keeps what the entry holds, and selects it.
    assert_eq!(
        s.key(ctrl('l')),
        [
            Effect::Focus(Field::Location),
            Effect::Select(Field::Location, 0, 1)
        ]
    );
    assert_eq!(s.model.location(), Some("~"));
    s.model.location_edited("".into());
    s.model.location_submitted();
    assert_eq!(s.model.location(), None);

    // The header's button shows and hides the entry.
    let effects = s.model.toggle_location();
    assert_eq!(effects[0], Effect::Focus(Field::Location));
    assert_eq!(s.model.location(), Some("/home/u/docs/sub/"));
    assert!(s.model.toggle_location().is_empty());
    assert_eq!(s.model.location(), None);

    s.key(KeyPress::typing("/"));
    s.model.location_edited("file:///etc/hosts".into());
    let effects = s.model.location_submitted();
    s.took(effects);
    assert_eq!(s.uris(), [uri("/etc/hosts")]);
    assert_eq!(
        s.model.memory().last_folder.as_deref(),
        Some(Path::new("/etc"))
    );
}

/// Tab completes the location; Up, Down and Enter pick a candidate.
#[test]
fn location_completion() {
    let fs = docs();
    fs.dir("/home/u/Documents")
        .dir("/home/u/Downloads")
        .file("/home/u/Documents/letter.txt");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    s.key(ctrl('l'));
    let listing = s.model.location_edited("~/Do".into());
    let [Effect::ListCompletions { dir, generation }] = &listing[..] else {
        panic!("{listing:?}");
    };
    assert_eq!(dir, Path::new(HOME));
    s.model.completions(*generation, s.fs.list(dir));
    let tab = |s: &mut Session| {
        let key = KeyPress::new(KeyCode::Tab).in_field(TextFocus::Location);
        s.key(key).to_vec()
    };
    // The names as typed first, then those that match ignoring case; they share "Do" only.
    let texts: Vec<&str> = s
        .model
        .completion()
        .unwrap()
        .candidates
        .iter()
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(texts, ["Documents/", "Downloads/", "docs/"]);
    assert!(tab(&mut s).is_empty());
    assert_eq!(s.model.location(), Some("~/Do"));
    let down = KeyPress::new(KeyCode::Down).in_field(TextFocus::Location);
    let up = KeyPress::new(KeyCode::Up).in_field(TextFocus::Location);
    s.key(up.clone());
    assert_eq!(s.model.completion().unwrap().highlight, Some(2));
    s.key(down.clone());
    assert_eq!(s.model.completion().unwrap().highlight, Some(0));
    s.key(down.clone());
    s.key(down);
    s.key(up);
    assert_eq!(s.model.completion().unwrap().highlight, Some(1));
    // Enter takes the folder and completes inside it.
    let effects = s.model.location_submitted();
    let listing = s.took(effects).to_vec();
    assert_eq!(s.model.location(), Some("~/Downloads/"));
    assert_eq!(listing[0], Effect::Select(Field::Location, 12, 12));
    let Effect::ListCompletions { generation, .. } = listing[1] else {
        panic!("{listing:?}");
    };
    s.model.completions(generation, Vec::new());
    assert!(s.model.completion().is_none());

    // Back in home: listed again, as only the last folder's names are kept.
    let listing = s.model.location_edited("~/Docu".into());
    assert_eq!(
        listing,
        [Effect::ListCompletions {
            dir: HOME.into(),
            generation: generation + 1
        }]
    );
    s.model
        .completions(generation + 1, s.fs.list(Path::new(HOME)));
    // A single candidate: Tab takes it whole.
    assert_eq!(
        tab(&mut s),
        [
            Effect::Select(Field::Location, 12, 12),
            Effect::ListCompletions {
                dir: "/home/u/Documents".into(),
                generation: generation + 2
            }
        ]
    );
    assert_eq!(s.model.location(), Some("~/Documents/"));
    s.model
        .completions(generation + 2, s.fs.list(Path::new("/home/u/Documents")));
    // A click on a file takes it, and opens it. The click took the focus from the entry,
    // which gets it back first.
    assert!(s.model.completion_picked(1).is_empty());
    let effects = s.model.completion_picked(0);
    assert_eq!(effects[0], Effect::Focus(Field::Location));
    s.took(effects);
    assert_eq!(s.uris(), [uri("/home/u/Documents/letter.txt")]);
}

/// Tab moves between the list and the entries; the list's own keys stay in the list.
#[test]
fn tab_moves_the_focus() {
    let mut s = Session::start(save_docs("x.txt"), &docs());
    s.scan();
    let tab = KeyPress::new(KeyCode::Tab);
    assert_eq!(s.key(tab.clone()), [Effect::Focus(Field::Name)]);
    assert_eq!(
        s.key(tab.clone().in_field(TextFocus::Name)),
        [Effect::Unfocus]
    );
    // Ctrl+L in a Save dialog selects the name.
    assert_eq!(
        s.key(ctrl('l')),
        [
            Effect::Focus(Field::Name),
            Effect::Select(Field::Name, 0, 5)
        ]
    );
    // Keys typed into the name are the entry's.
    assert!(s
        .key(KeyPress::typing("a").in_field(TextFocus::Name))
        .is_empty());
    let backspace = KeyPress::new(KeyCode::Backspace).in_field(TextFocus::Name);
    assert!(s.key(backspace).is_empty());
    assert_eq!(s.model.cwd(), Path::new(DOCS));
    let down = KeyPress::new(KeyCode::Down).in_field(TextFocus::Name);
    assert!(s.key(down).is_empty());
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    // `/` in a Save dialog's list is a name to search for, not a location.
    s.key(KeyPress::typing("/"));
    assert_eq!(s.model.location(), None);

    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    assert!(s.key(tab.clone()).is_empty());
    s.key(ctrl('l'));
    assert_eq!(s.key(tab.clone()), [Effect::Focus(Field::Location)]);
    assert_eq!(
        s.key(tab.clone().in_field(TextFocus::Location)),
        [Effect::Unfocus]
    );
    assert_eq!(s.key(tab.in_field(TextFocus::NewFolder)), [Effect::Unfocus]);
    // Keys the map does not know do nothing.
    assert!(s.press(KeyCode::Other).is_empty());
    assert!(s.press(KeyCode::Left).is_empty());
}

/// The first folder cannot be listed: home instead, once, with a banner.
#[test]
fn an_unreadable_first_folder_falls_back_home() {
    let mut s = Session::start(open_docs(false, false), &docs());
    let effects = s.done(Err(ScanError::PermissionDenied));
    s.took(effects);
    assert_eq!(s.model.cwd(), Path::new(HOME));
    assert_eq!(
        s.model.banner(),
        Some("You don't have permission to view this folder: /home/u/docs. Showing Home instead.")
    );
    // Only once, and it does not count as a step back.
    assert!(!s.model.can_go_back());
    s.done(Err(ScanError::NotFound));
    assert_eq!(
        s.model.scan_state(),
        &ScanState::Failed(ScanError::NotFound)
    );
    assert_eq!(
        s.model.list_message().as_deref(),
        Some("This folder no longer exists")
    );

    // A folder the user went to before the first one was listed is not the first one: it
    // stays, with its error in the list.
    let mut s = Session::start(open_docs(false, false), &docs());
    let effects = s.model.navigate("sub".into());
    s.took(effects);
    let effects = s.done(Err(ScanError::PermissionDenied));
    assert!(effects.is_empty());
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
    assert_eq!(s.model.banner(), None);
    assert_eq!(
        s.model.scan_state(),
        &ScanState::Failed(ScanError::PermissionDenied)
    );
}

/// Rows merged in above the folder the dialog came up from push it down; it is brought back
/// into view once the scan is done.
#[test]
fn a_cursor_put_back_is_revealed_when_the_rows_settle() {
    let fs = FakeFs::new();
    fs.dir("/a/b");
    for i in 0..30 {
        fs.dir(format!("/a/a{i:02}"));
    }
    let options = Options {
        current_folder: folder("/a/b"),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::OpenFile, options.clone()), &fs);
    s.scan();
    s.press(KeyCode::Backspace);
    assert!(s.batch(&names(&["b"])).is_empty());
    let others: Vec<OsString> = (0..30).map(|i| format!("a{i:02}").into()).collect();
    assert!(s.batch(&others).is_empty());
    assert_eq!(s.model.rows()[30], s.id("b"));
    // The window's list shows 15 rows before the list reports its height.
    let bottom = 31.0 * ROW_HEIGHT - (DEFAULT_WINDOW_SIZE.height as f32 - CHROME_HEIGHT);
    assert_eq!(s.done(Ok(())), [Effect::ScrollTo { y: bottom }]);

    // Unless the user has moved the cursor since.
    let mut s = Session::start(request(RequestKind::OpenFile, options), &fs);
    s.scan();
    s.press(KeyCode::Backspace);
    s.batch(&names(&["b"]));
    s.batch(&others);
    s.press(KeyCode::Home);
    assert!(s.done(Ok(())).is_empty());
}

/// The header sorts; Page and Home keys move by the list's height; the cursor stays in view.
#[test]
fn sorting_and_scrolling() {
    let fs = FakeFs::new();
    for i in 0..40 {
        fs.file(Path::new(DOCS).join(format!("f{i}.txt")));
    }
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    assert_eq!(s.rows()[..3], ["f0.txt", "f1.txt", "f2.txt"]);
    s.model.header_clicked(SortColumn::Name);
    assert_eq!(
        s.model.sort(),
        SortOrder::default().clicked(SortColumn::Name)
    );
    assert_eq!(s.rows()[..2], ["f39.txt", "f38.txt"]);
    s.model.header_clicked(SortColumn::Name);
    assert_eq!(s.model.memory().sort, SortOrder::default());

    // Ten rows show.
    s.model.scrolled(0.0, 10.0 * ROW_HEIGHT);
    s.press(KeyCode::PageDown);
    assert_eq!(s.cursor().as_deref(), Some("f10.txt"));
    assert_eq!(s.effects, [Effect::ScrollTo { y: ROW_HEIGHT }]);
    s.press(KeyCode::End);
    assert_eq!(s.cursor().as_deref(), Some("f39.txt"));
    assert_eq!(
        s.effects,
        [Effect::ScrollTo {
            y: 30.0 * ROW_HEIGHT
        }]
    );
    s.press(KeyCode::PageUp);
    assert_eq!(s.cursor().as_deref(), Some("f29.txt"));
    assert_eq!(
        s.effects,
        [Effect::ScrollTo {
            y: 29.0 * ROW_HEIGHT
        }]
    );
    s.press(KeyCode::Home);
    assert_eq!(s.effects, [Effect::ScrollTo { y: 0.0 }]);
    // Home typed into an entry is the entry's.
    let home = KeyPress {
        captured: true,
        ..KeyPress::new(KeyCode::Home)
    };
    s.press(KeyCode::Down);
    s.key(home);
    assert_eq!(s.cursor().as_deref(), Some("f1.txt"));
}

/// Everything filtered out, and the other things the list says.
#[test]
fn what_the_list_says() {
    let fs = FakeFs::new();
    fs.file("/home/u/docs/a.txt").file("/home/u/docs/.hidden");
    let options = Options {
        current_folder: folder(DOCS),
        filters: Some(vec![filter("PDF", &[(0, "*.pdf")])]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::OpenFile, options), &fs);
    s.scan();
    assert_eq!(
        s.model.list_message().as_deref(),
        Some("No files match the current filter")
    );
    let fs = FakeFs::new();
    fs.file("/home/u/docs/.hidden");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    assert_eq!(
        s.model.list_message().as_deref(),
        Some("This folder is empty")
    );
}

/// The window's size, the remembered one and then the one the user left it at, and the rest
/// the view reads.
#[test]
fn window_size() {
    let memory = AppMemory {
        size: Some(WindowSize {
            width: 100,
            height: 5000,
        }),
        ..AppMemory::default()
    };
    let mut s = Session::remembering(open_docs(false, false), &docs(), &memory);
    assert_eq!(
        s.model.window_size(),
        WindowSize {
            width: 620,
            height: 4096
        }
    );
    assert_eq!(s.model.memory().size, None);
    s.model.resized(1100.4, 700.0);
    assert_eq!(
        s.model.memory().size,
        Some(WindowSize {
            width: 1100,
            height: 700
        })
    );
    let s = Session::start(open_docs(false, false), &docs());
    assert_eq!(s.model.window_size(), DEFAULT_WINDOW_SIZE);
    assert!(s.model.places().places.is_empty());
    assert_eq!(
        s.model.mode(),
        &Mode::Open {
            multiple: false,
            directory: false
        }
    );
}

/// The last folder is only kept for accepting; F5 lists the folder again, keeping the
/// selection.
#[test]
fn reloading_keeps_the_selection() {
    let mut s = Session::start(open_docs(true, false), &docs());
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    s.model.modifiers_changed(Mods::NONE);
    s.fs.file("/home/u/docs/0.txt");
    s.press(KeyCode::F5);
    // Under a new watch: the folder may have been deleted and made again.
    assert!(matches!(
        s.effects[..],
        [Effect::Watch { .. }, Effect::StartScan { .. }]
    ));
    assert!(s.selected().is_empty());
    s.scan();
    assert_eq!(s.rows(), ["sub", "0.txt", "a.txt", "b.txt", "c.txt"]);
    assert_eq!(s.selected(), ["a.txt", "c.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("c.txt"));
    s.key(ctrl('r'));
    s.scan();
    assert_eq!(s.selected(), ["a.txt", "c.txt"]);
}

// The folder changing while it is on show (04 FC-11): what the watch reports, made up.

/// A file that appears is listed where it sorts; the selection and the cursor stay.
#[test]
fn a_file_that_appears_is_listed_where_it_sorts() {
    let mut s = Session::start(open_docs(true, false), &docs());
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    s.model.modifiers_changed(Mods::NONE);
    let (a, c) = (s.id("a.txt"), s.id("c.txt"));

    let change = s.appeared("b2.txt", false);
    assert!(s.changed(vec![change]).is_empty());
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "b2.txt", "c.txt"]);
    assert_eq!(s.selected(), ["a.txt", "c.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("c.txt"));
    // The entries that were there keep their ids.
    assert_eq!((s.id("a.txt"), s.id("c.txt")), (a, c));
    // Folders go with the folders, and hidden entries are hidden.
    let changes = vec![s.appeared("new", true), s.appeared(".cache", true)];
    s.changed(changes);
    assert_eq!(
        s.rows(),
        ["new", "sub", "a.txt", "b.txt", "b2.txt", "c.txt"]
    );
    s.model.set_hidden(true);
    assert_eq!(s.rows()[..3], [".cache", "new", "sub"]);
    s.accept();
    assert_eq!(
        s.uris(),
        uris(&["/home/u/docs/a.txt", "/home/u/docs/c.txt"])
    );
}

/// An entry that changed keeps its id, and with it the selection, wherever it sorts now.
#[test]
fn a_changed_entry_keeps_its_selection() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    s.model.header_clicked(SortColumn::Size);
    s.click("a.txt");
    let id = s.id("a.txt");
    let mut bigger = scanned(&s.db, EntryId(0), "a.txt".into(), false);
    bigger.size = 2048;
    s.changed(vec![Change::Entry(bigger.clone())]);
    assert_eq!(s.rows(), ["sub", "b.txt", "c.txt", "a.txt"]);
    assert_eq!(s.id("a.txt"), id);
    assert_eq!(s.model.entry(id).size, 2048);
    assert_eq!(s.selected(), ["a.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("a.txt"));
    // What did not change changes nothing.
    assert!(s.changed(vec![Change::Entry(bigger)]).is_empty());
    assert_eq!(s.rows(), ["sub", "b.txt", "c.txt", "a.txt"]);
}

/// An entry that goes takes its selection along, and passes the cursor on to the row after
/// it, else the one before.
#[test]
fn an_entry_that_goes_passes_the_cursor_on() {
    let mut s = Session::start(open_docs(true, false), &docs());
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    s.model.modifiers_changed(Mods::NONE);
    let change = s.deleted("c.txt");
    s.changed(vec![change]);
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt"]);
    assert_eq!(s.selected(), ["a.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("b.txt"));
    let changes = vec![s.deleted("a.txt"), s.deleted("b.txt")];
    s.changed(changes);
    assert_eq!(s.rows(), ["sub"]);
    assert!(s.selected().is_empty());
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    // The list goes on as usual, its entries numbered anew.
    let change = s.appeared("d.txt", false);
    s.changed(vec![change]);
    s.press(KeyCode::Down);
    assert_eq!(s.selected(), ["d.txt"]);
    let rows = s.model.rows();
    assert!(rows.iter().all(|&id| s.model.entry(id).id == id));
}

/// The folder the user chose goes: its neighbour gets the cursor, but is no choice.
#[test]
fn a_folder_dialog_does_not_take_the_neighbour_of_a_folder_that_went() {
    let fs = docs();
    fs.dir("/home/u/docs/other");
    let mut s = Session::start(open_docs(false, true), &fs);
    s.scan();
    s.click("other");
    assert_eq!(s.selected(), ["other"]);
    let change = s.deleted("other");
    s.changed(vec![change]);
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    assert!(s.selected().is_empty());
    // Enter meant the folder that went: there is nowhere to go, and nothing is answered.
    assert!(s.press(KeyCode::Enter).is_empty());
    assert_eq!(s.model.cwd(), Path::new(DOCS));
    s.accept();
    assert_eq!(s.uris(), [uri(DOCS)]);
}

/// The file the user chose goes just before they press Enter: Enter opens nothing, least of
/// all the neighbour the cursor moved on to, until the user puts the cursor somewhere.
#[test]
fn enter_does_not_open_the_neighbour_of_a_file_that_went() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    s.click("b.txt");
    let change = s.deleted("b.txt");
    s.changed(vec![change]);
    assert_eq!(s.cursor().as_deref(), Some("c.txt"));
    assert!(s.selected().is_empty());
    assert!(!s.model.can_accept());
    assert!(s.press(KeyCode::Enter).is_empty());
    // The user moves the cursor, which is theirs again.
    s.press(KeyCode::Up);
    assert_eq!(s.cursor().as_deref(), Some("a.txt"));
    s.press(KeyCode::Enter);
    assert_eq!(s.uris(), uris(&["/home/u/docs/a.txt"]));

    // Nor is a folder the cursor moved on to gone into, by Enter or by the default button.
    let fs = FakeFs::new();
    fs.dir("/home/u/docs/sub").file("/home/u/docs/x.txt");
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    s.click("x.txt");
    let change = s.deleted("x.txt");
    s.changed(vec![change]);
    assert_eq!(s.cursor().as_deref(), Some("sub"));
    assert!(!s.model.can_accept());
    assert!(s.press(KeyCode::Enter).is_empty());
    assert!(s.accept().is_empty());
    assert_eq!(s.model.cwd(), Path::new(DOCS));
    // Space chooses the row the cursor is on.
    s.press(KeyCode::Space);
    assert!(s.model.can_accept());
    s.press(KeyCode::Enter);
    assert_eq!(s.model.cwd(), Path::new("/home/u/docs/sub"));
}

/// Several files chosen, and the one the cursor was on goes: Enter neither opens the neighbour
/// nor drops what is still selected, which the default button opens.
#[test]
fn enter_keeps_the_rest_of_a_selection_whose_file_went() {
    let fs = docs();
    fs.file("/home/u/docs/d.txt");
    let mut s = Session::start(open_docs(true, false), &fs);
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    s.model.modifiers_changed(Mods::NONE);
    let change = s.deleted("c.txt");
    s.changed(vec![change]);
    assert_eq!(s.cursor().as_deref(), Some("d.txt"));
    assert_eq!(s.selected(), ["a.txt"]);
    assert!(s.press(KeyCode::Enter).is_empty());
    assert_eq!(s.selected(), ["a.txt"]);
    s.accept();
    assert_eq!(s.uris(), uris(&["/home/u/docs/a.txt"]));

    // A row the user selected is theirs, cursor or not: Ctrl+A, then Enter, opens them all.
    fs.file("/home/u/docs/c.txt");
    let mut s = Session::start(open_docs(true, false), &fs);
    s.scan();
    s.click("c.txt");
    let change = s.deleted("c.txt");
    s.changed(vec![change]);
    s.key(ctrl('a'));
    s.press(KeyCode::Enter);
    assert_eq!(
        s.uris(),
        uris(&[
            "/home/u/docs/a.txt",
            "/home/u/docs/b.txt",
            "/home/u/docs/d.txt"
        ])
    );
}

/// An entry that changed so that the filter refuses it leaves the list, as one gone does.
#[test]
fn an_entry_the_filter_now_refuses_leaves_the_list() {
    let options = Options {
        multiple: Some(true),
        current_folder: folder(DOCS),
        filters: Some(vec![filter("Text", &[(0, "*.txt")])]),
        ..Options::default()
    };
    let mut s = Session::start(request(RequestKind::OpenFile, options), &docs());
    s.scan();
    s.click("a.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("sub");
    s.model.modifiers_changed(Mods::NONE);
    assert_eq!(s.selected(), ["sub", "a.txt"]);
    // The folder is a file now, which the filter refuses.
    s.fs.remove("/home/u/docs/sub");
    let change = s.appeared("sub", false);
    s.changed(vec![change]);
    assert_eq!(s.rows(), ["a.txt", "b.txt", "c.txt"]);
    assert_eq!(s.selected(), ["a.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("a.txt"));
}

/// While the folder is listed, what the watch reports waits for the listing to be complete:
/// the listing may have read an entry before its change or after it.
#[test]
fn changes_while_the_folder_is_listed_wait_for_the_listing() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.batch(&names(&["sub", "a.txt"]));
    let changes = vec![s.deleted("a.txt"), s.appeared("z.txt", false)];
    assert!(s.changed(changes).is_empty());
    assert_eq!(s.rows(), ["sub", "a.txt"]);
    // The listing read the new file too, which is listed once.
    s.batch(&names(&["b.txt", "c.txt", "z.txt"]));
    let effects = s.done(Ok(()));
    assert!(s.took(effects).is_empty());
    assert_eq!(s.rows(), ["sub", "b.txt", "c.txt", "z.txt"]);

    // Asked to list the folder again while it is listed, the dialog lists it once more when
    // the listing is done.
    let mut s = Session::start(open_docs(false, false), &docs());
    s.batch(&names(&["sub", "a.txt", "b.txt", "c.txt"]));
    assert!(s.model.folder_changed(s.watch).is_empty());
    // What is reported after that is the next listing's.
    let change = s.appeared("x.txt", false);
    assert!(s.changed(vec![change]).is_empty());
    let (_, listing) = s.scan.clone().unwrap();
    let effects = s.done(Ok(()));
    assert_eq!(
        s.took(effects),
        [Effect::StartScan {
            dir: DOCS.into(),
            generation: listing + 1
        }]
    );
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt"]);
    s.scan();
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt", "x.txt"]);
}

/// What the watch cannot tell lists the folder again quietly: the list stays as it is until the
/// new listing is complete, which it then takes entry by entry.
#[test]
fn a_folder_that_changed_beyond_words_is_listed_again_quietly() {
    let fs = docs();
    let mut s = Session::start(open_docs(true, false), &fs);
    s.scan();
    s.click("b.txt");
    s.model.modifiers_changed(Mods::CTRL);
    s.click("c.txt");
    s.model.modifiers_changed(Mods::NONE);
    fs.file("/home/u/docs/0.txt").remove("/home/u/docs/a.txt");
    let effects = s.model.folder_changed(s.watch);
    // No new watch, and no scroll to the top.
    assert!(matches!(
        s.took(effects),
        [Effect::StartScan { dir, .. }] if dir == Path::new(DOCS)
    ));
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt"]);
    assert_eq!(s.model.scan_state(), &ScanState::Ready);
    assert_eq!(s.model.list_message(), None);
    // What the watch reports meanwhile goes in after the listing.
    let change = s.appeared("1.txt", false);
    assert!(s.changed(vec![change]).is_empty());
    s.batch(&names(&["c.txt", "0.txt"]));
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt"]);
    s.batch(&names(&["b.txt", "sub"]));
    let effects = s.done(Ok(()));
    s.took(effects);
    assert_eq!(s.rows(), ["sub", "0.txt", "1.txt", "b.txt", "c.txt"]);
    assert_eq!(s.selected(), ["b.txt", "c.txt"]);
    assert_eq!(s.cursor().as_deref(), Some("c.txt"));
    assert_eq!(s.model.scan_state(), &ScanState::Ready);
}

/// The folder on show deleted: the list says so, and the folder is listed again when the
/// watch hears of it anew: a change to a folder that could not be listed, or the rescan the
/// watch reports when a folder is back at the path.
#[test]
fn a_folder_that_went_away_says_so() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    s.click("a.txt");
    let effects = s.model.folder_changed(s.watch);
    s.took(effects);
    let effects = s.done(Err(ScanError::NotFound));
    assert!(s.took(effects).is_empty());
    assert!(s.rows().is_empty());
    assert_eq!(s.cursor(), None);
    assert_eq!(
        s.model.list_message().as_deref(),
        Some("This folder no longer exists")
    );
    let change = s.appeared("x.txt", false);
    assert!(matches!(
        s.changed(vec![change]),
        [Effect::StartScan { .. }]
    ));
    let effects = s.done(Err(ScanError::NotFound));
    assert!(s.took(effects).is_empty());
    // Under the same watch, which follows the path.
    let effects = s.model.folder_changed(s.watch);
    assert!(matches!(s.took(effects), [Effect::StartScan { .. }]));
    s.scan();
    assert_eq!(s.rows(), ["sub", "a.txt", "b.txt", "c.txt", "x.txt"]);
    assert_eq!(s.model.scan_state(), &ScanState::Ready);
    assert_eq!(s.model.list_message(), None);
}

/// The rows in view stay there whatever comes and goes above them; at its very top the list
/// stays at the top.
#[test]
fn the_rows_in_view_stay_where_they_are() {
    let fs = FakeFs::new();
    for i in 0..40 {
        fs.file(Path::new(DOCS).join(format!("f{i}.txt")));
    }
    let mut s = Session::start(open_docs(false, false), &fs);
    s.scan();
    // Ten rows show, from the eleventh on, scrolled a little into it.
    let y = 10.0 * ROW_HEIGHT + 5.0;
    s.model.scrolled(y, 10.0 * ROW_HEIGHT);
    let changes = vec![s.appeared("a.txt", false), s.appeared("b.txt", false)];
    assert_eq!(
        s.changed(changes),
        [Effect::ScrollTo {
            y: y + 2.0 * ROW_HEIGHT
        }]
    );
    assert_eq!(s.model.scroll_y(), y + 2.0 * ROW_HEIGHT);
    let change = s.appeared("z.txt", false);
    assert!(s.changed(vec![change]).is_empty());
    // Rows gone above: the list goes up by as much, the row at its top (f10.txt) gone too.
    let changes = vec![s.deleted("a.txt"), s.deleted("f10.txt")];
    assert_eq!(s.changed(changes), [Effect::ScrollTo { y: y + ROW_HEIGHT }]);
    // At the top, what appears first is seen.
    s.model.scrolled(0.0, 10.0 * ROW_HEIGHT);
    let change = s.appeared("0.txt", false);
    assert!(s.changed(vec![change]).is_empty());
    assert_eq!(s.rows()[..3], ["0.txt", "b.txt", "f0.txt"]);
    // At the bottom, rows gone pull the list up no further than its end: 19 rows go above
    // the top row, f31.txt, and 6 below, which leaves 17 rows.
    assert_eq!(s.rows().len(), 42);
    s.model.scrolled(32.0 * ROW_HEIGHT, 10.0 * ROW_HEIGHT);
    assert_eq!(s.rows()[32], "f31.txt");
    let mut changes: Vec<Change> = (0..20)
        .chain(35..40)
        .filter(|&i| i != 10)
        .map(|i| s.deleted(&format!("f{i}.txt")))
        .collect();
    changes.push(s.deleted("z.txt"));
    assert_eq!(
        s.changed(changes),
        [Effect::ScrollTo {
            y: 7.0 * ROW_HEIGHT
        }]
    );
    assert_eq!(s.rows().len(), 17);
}

/// What the watch of a folder the dialog left reports is dropped, as everything once the
/// dialog answered.
#[test]
fn reports_of_a_watch_left_behind_are_dropped() {
    let mut s = Session::start(open_docs(false, false), &docs());
    s.scan();
    let left = s.watch;
    let effects = s.model.navigate("sub".into());
    s.took(effects);
    assert!(s.watch > left);
    s.scan();
    let x = |s: &Session| Change::Entry(scanned(&s.db, EntryId(0), "x.txt".into(), false));
    assert!(s.model.entries_changed(left, vec![x(&s)]).is_empty());
    assert!(s.model.folder_changed(left).is_empty());
    assert!(s.rows().is_empty());
    s.model.cancel();
    assert!(s.model.entries_changed(s.watch, vec![x(&s)]).is_empty());
    assert!(s.model.folder_changed(s.watch).is_empty());
    assert!(s.rows().is_empty());
}
