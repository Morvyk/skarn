//! Thin iced adapter: draft operations are pure; validation and disk I/O run on the
//! executor, leaving the window responsive while the compositor checks a candidate.

use crate::{theme, validate, view, Options};
use iced::{Element, Subscription, Task, Theme};
use skarn_settings::document::{SaveError, SaveSession, Saved, Snapshot};
use skarn_settings::{model::Model, schema};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub enum Message {
    Page(String),
    Search(String),
    Edit(usize, String),
    Reset(usize),
    Apply,
    Saved(Result<Saved, SaveError>),
    Undo,
    Redo,
    Discard,
    External(Result<Snapshot, String>),
    Resolve(usize, bool),
    Help(usize),
    Key(iced::keyboard::Event),
    Icons(Vec<Option<iced::widget::svg::Handle>>),
    Monitor(crate::monitor_canvas::Edit),
}

pub struct App {
    pub model: Model,
    pub options: Options,
    pub report: String,
    pub saving: bool,
    pub invalid_source: Option<String>,
    pub expanded_help: BTreeSet<usize>,
    pub icons: Vec<Option<iced::widget::svg::Handle>>,
    pub monitors: skarn_settings::monitors::Layout,
    pub live_monitors: Vec<skarn_settings::monitors::Monitor>,
    session: Arc<Mutex<SaveSession>>,
}

impl App {
    pub fn open(options: Options) -> Result<Self, String> {
        let session = SaveSession::open(options.config.clone()).map_err(|e| e.to_string())?;
        let source = String::from_utf8(session.base.bytes.clone()).map_err(|e| e.to_string())?;
        let (model, invalid_source, report) = match Model::new(&source) {
            Ok(model) => (model, None, String::new()),
            Err(error) => {
                let mut model = Model::new("").unwrap();
                model.page = "Advanced".into();
                (model, Some(source), error)
            }
        };
        let monitors = skarn_settings::monitors::Layout::configured(&model.document);
        Ok(Self {
            model,
            options,
            report,
            saving: false,
            invalid_source,
            expanded_help: BTreeSet::new(),
            icons: Vec::new(),
            monitors,
            live_monitors: Vec::new(),
            session: Arc::new(Mutex::new(session)),
        })
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Monitor(edit) if !self.saving => {
                use crate::monitor_canvas::Edit;
                match edit {
                    Edit::Select(name) => self.monitors.selected = Some(name),
                    Edit::Fit => self.monitors.fit_revision += 1,
                    Edit::Rejected => self.report = "That position would separate or overlap enabled displays. Their edges must stay connected.".into(),
                    Edit::Move(name, position) => self.move_monitors(vec![(name, position)]),
                    Edit::Arrange => self.move_monitors(self.monitors.arranged()),
                }
            }
            Message::Icons(icons) => self.icons = icons,
            Message::Help(index) => {
                if !self.expanded_help.remove(&index) {
                    self.expanded_help.insert(index);
                }
            }
            Message::Key(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                if modifiers.control() && key.as_ref() == iced::keyboard::Key::Character("f") {
                    return iced::widget::operation::focus("search");
                }
                if key == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) {
                    self.model.search.clear();
                }
            }
            Message::Page(page) => self.model.page = page,
            Message::Search(text) => self.model.search = text,
            Message::Edit(index, text) if !self.saving => {
                self.model.edit(&schema::fields()[index], text)
            }
            Message::Reset(index) if !self.saving => {
                if let Err(error) = self.model.commit_field(&schema::fields()[index], true) {
                    self.report = error;
                }
            }
            Message::Undo if !self.saving => {
                self.model.undo();
                self.refresh_monitors();
            }
            Message::Redo if !self.saving => {
                self.model.redo();
                self.refresh_monitors();
            }
            Message::Discard if !self.saving => {
                if let Ok(model) = Model::new(self.model.document.original()) {
                    self.model = model;
                    self.refresh_monitors();
                }
            }
            Message::Apply
                if !self.saving
                    && self.invalid_source.is_none()
                    && self.model.conflicts.is_empty() =>
            {
                for field in schema::fields() {
                    if self.model.drafts.contains_key(&field.id()) {
                        if let Err(error) = self.model.commit_field(field, false) {
                            self.report = format!("{}: {error}", field.label);
                            return Task::none();
                        }
                    }
                }
                self.saving = true;
                let bytes = self.model.document.text().into_bytes();
                let session = self.session.clone();
                let validator = self.options.validator.clone();
                return Task::perform(
                    async move {
                        session
                            .lock()
                            .map_err(|_| SaveError::Io("Save worker stopped".into()))?
                            .save(&bytes, |path| validate::run(&validator, path))
                    },
                    Message::Saved,
                );
            }
            Message::Saved(result) => {
                self.saving = false;
                match result {
                    Ok(saved) => {
                        self.report = if saved.report.is_empty() { "Saved.".into() } else { saved.report };
                        if let Some(warning) = saved.durability_warning { self.report.push_str(&format!("\nSaved, but durability is uncertain: {warning}")); }
                        let page = self.model.page.clone();
                        if let Ok(model) = Model::new(&self.model.document.text()) { self.model = model; self.model.page = page; }
                    }
                    Err(SaveError::Conflict) => self.report = "The file changed outside Settings. Your draft is retained; reload and resolve the changes before saving.".into(),
                    Err(SaveError::Validation(error) | SaveError::Io(error)) => self.report = error,
                }
                // Watch events can arrive while the transaction is running. Re-read
                // once after it finishes, including after a detected save conflict.
                let path = self.options.config.clone();
                return Task::perform(
                    async move { Snapshot::read(&path).map_err(|e| e.to_string()) },
                    Message::External,
                );
            }
            Message::External(Ok(snapshot)) if !self.saving => {
                if self.session.lock().unwrap().base != snapshot {
                    match String::from_utf8(snapshot.bytes.clone())
                        .map_err(|e| e.to_string())
                        .and_then(|source| self.model.rebase(&source))
                    {
                        Ok(()) => {
                            self.invalid_source = None;
                            self.refresh_monitors();
                            self.session.lock().unwrap().base = snapshot;
                            self.report = if self.model.conflicts.is_empty() {
                                "Reloaded an external edit; your other changes were retained."
                                    .into()
                            } else {
                                "The file changed outside Settings. Choose which value to keep for the marked fields.".into()
                            };
                        }
                        Err(error) => {
                            self.report = format!("External edit could not be merged: {error}")
                        }
                    }
                }
            }
            Message::External(Err(error)) => self.report = format!("Config watch: {error}"),
            Message::Resolve(index, keep) => {
                if let Err(error) = self.model.resolve_conflict(&schema::fields()[index], keep) {
                    self.report = error;
                }
            }
            _ => {}
        }
        Task::none()
    }

    pub fn view(&self) -> Element<'_, Message> {
        view::view(self)
    }

    fn refresh_monitors(&mut self) {
        let mut live = self.live_monitors.clone();
        let base = skarn_settings::document::Document::parse(self.model.document.original()).ok();
        for monitor in &mut live {
            let path = skarn_settings::document::key_path(&["outputs", &monitor.name, "position"]);
            let value = self.model.document.value(&path).and_then(|v| v.as_value());
            let previous = base
                .as_ref()
                .and_then(|base| base.value(&path))
                .and_then(|v| v.as_value());
            if value.map(toml_edit::Value::to_string) != previous.map(toml_edit::Value::to_string) {
                if let (Some(rect), Some(array)) =
                    (&mut monitor.rect, value.and_then(|v| v.as_array()))
                {
                    if let (Some(x), Some(y)) = (
                        array.get(0).and_then(|v| v.as_integer()),
                        array.get(1).and_then(|v| v.as_integer()),
                    ) {
                        if let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) {
                            rect.x = x;
                            rect.y = y;
                        }
                    }
                }
            }
        }
        self.monitors.reconcile(&self.model.document, live);
    }

    fn move_monitors(&mut self, positions: Vec<(String, [i32; 2])>) {
        let result = self.model.transaction(|doc| {
            for (name, position) in &positions {
                let array: toml_edit::Array = position.iter().map(|n| i64::from(*n)).collect();
                doc.set(
                    &skarn_settings::document::key_path(&["outputs", name, "position"]),
                    Some(array.into()),
                )?;
            }
            Ok(())
        });
        if let Err(error) = result {
            self.report = error;
            return;
        }
        for (name, position) in positions {
            self.monitors.move_to(&name, position);
        }
    }
    pub fn theme(&self) -> Theme {
        theme::from_document(&self.model.document)
    }
    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            Subscription::run_with(self.options.config.clone(), |path| {
                crate::watch::events(path)
            }),
            iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(key) => Some(Message::Key(key)),
                _ => None,
            }),
        ])
    }
}

pub fn run(options: Options) -> Result<(), String> {
    let app = App::open(options)?;
    let font = theme::font(&app.model.document);
    let text_size = theme::text_size(&app.model.document);
    let icon_theme = app.model.field_text(
        schema::fields()
            .iter()
            .find(|f| f.id() == "decorations.icon_theme")
            .unwrap(),
    );
    let initial = Mutex::new(Some((app, icon_theme)));
    iced::application(
        move || {
            let (app, icons) = initial.lock().unwrap().take().expect("one settings window");
            (
                app,
                Task::perform(async move { theme::icons(icons) }, Message::Icons),
            )
        },
        App::update,
        App::view,
    )
    .title("Skarn Settings")
    .theme(App::theme)
    .subscription(App::subscription)
    .settings(iced::Settings {
        default_font: font,
        default_text_size: text_size.into(),
        ..Default::default()
    })
    .window_size((1100.0, 780.0))
    .window(iced::window::Settings {
        size: (1100.0, 780.0).into(),
        min_size: Some((720.0, 480.0).into()),
        platform_specific: iced::window::settings::PlatformSpecific {
            application_id: "skarn-settings".into(),
            ..Default::default()
        },
        ..Default::default()
    })
    .run()
    .map_err(|e| e.to_string())
}
