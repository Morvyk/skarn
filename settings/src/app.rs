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
    FirstFrame(std::time::Instant),
    Rule(crate::rule_view::Edit),
    Control(crate::controls::Edit),
    PageEdit(crate::pages::Edit),
    Hotkey(crate::hotkey_view::Edit),
    Search(String),
    Apply,
    BindsChecked(Result<Vec<skarn_ipc::model::Bind>, String>),
    Saved(Result<Saved, SaveError>),
    Undo,
    Redo,
    Discard,
    External(Result<Snapshot, String>),
    Key(iced::keyboard::Event),
    Icons(String, Vec<Option<iced::widget::svg::Handle>>),
    Monitor(crate::monitor_canvas::Edit),
    OutputSelect(String),
    OutputEdit(String, usize, String),
    OutputReset(String, usize),
    OutputName(String),
    AdvancedHdr,
    OutputPosition(String, usize, String),
    CommitPosition(String),
    OutputAdd,
    HardwareRefresh,
    HardwareReady(crate::hardware_client::Control),
    HardwareSet(String, f64),
    HardwareReply {
        discover: bool,
        sent: Option<(String, f64)>,
        result: Result<skarn_settings::hardware_protocol::Reply, String>,
    },
    Identify,
    Notice(Result<(), String>),
    LiveConnect(Result<(crate::live::Connection, crate::live::Snapshot), String>),
    LiveSnapshot(Result<crate::live::Snapshot, String>),
    LiveRefresh,
    LiveLost(String),
    PointerOutput(Option<String>),
    Reconnect,
    PreviewReady(Result<Trial, SaveError>),
    KeepPreview,
    RevertPreview,
    PreviewTick,
    PreviewStatus(Result<skarn_ipc::request::OutputPreviewReply, String>),
}

#[derive(Clone, Debug)]
pub struct Trial {
    pub lease: u64,
    pub deadline: std::time::Instant,
    pub prepared: Arc<Mutex<Option<skarn_settings::document::Prepared>>>,
    pub persisting: bool,
}

pub struct App {
    pub model: Model,
    pub rules: crate::rule_view::State,
    pub pages: crate::pages::State,
    pub hotkeys: crate::hotkeys::Editor,
    pub programs: Option<Vec<(String, String)>>,
    pub options: Options,
    pub report: String,
    pub saving: bool,
    pub invalid_source: Option<String>,
    pub icons: Vec<Option<iced::widget::svg::Handle>>,
    pub monitors: skarn_settings::monitors::Layout,
    pub live_monitors: Vec<skarn_settings::monitors::Monitor>,
    pub(crate) session: Arc<Mutex<SaveSession>>,
    pub connection: Option<crate::live::Connection>,
    pub live: Option<crate::live::Snapshot>,
    pub connection_notice: String,
    pub output_name: String,
    pub advanced_hdr: bool,
    pub trial: Option<Trial>,
    refreshing: bool,
    refresh_again: bool,
    keep_saving: bool,
    binds_checked: bool,
    pub hardware: Option<crate::hardware_client::Control>,
    pub hardware_open: bool,
    pub hardware_devices: Vec<skarn_settings::hardware_protocol::Device>,
    pub hardware_notice: String,
    pub hardware_drafts: std::collections::BTreeMap<String, f64>,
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
            rules: Default::default(),
            pages: crate::pages::State {
                font: theme::font(&model.document),
                ..Default::default()
            },
            model,
            hotkeys: Default::default(),
            programs: None,
            options,
            report,
            saving: false,
            invalid_source,
            icons: Vec::new(),
            monitors,
            live_monitors: Vec::new(),
            session: Arc::new(Mutex::new(session)),
            connection: None,
            live: None,
            connection_notice: "Not connected — editing the file only".into(),
            output_name: String::new(),
            advanced_hdr: false,
            trial: None,
            refreshing: false,
            refresh_again: false,
            keep_saving: false,
            binds_checked: false,
            hardware: None,
            hardware_open: false,
            hardware_devices: Vec::new(),
            hardware_notice: String::new(),
            hardware_drafts: Default::default(),
        })
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::FirstFrame(drawn) => {
                crate::startup::first_frame(drawn);
                return Task::none();
            }
            Message::Rule(edit) => return crate::rule_view::update(self, edit),
            Message::PageEdit(edit) => return crate::pages::update(self, edit),
            Message::Control(crate::controls::Edit::Choices) => {
                return Task::perform(async { crate::choices::installed() }, |items| {
                    Message::PageEdit(crate::pages::Edit::Installed(items))
                })
            }
            Message::Control(crate::controls::Edit::Browse(target)) => {
                return crate::pages::browse(self, crate::pages::Selection::Field(target))
            }
            Message::Control(edit) => return crate::controls::update(self, edit),
            Message::Hotkey(edit) => return crate::hotkey_view::update(self, edit),
            Message::AdvancedHdr => self.advanced_hdr = !self.advanced_hdr,
            Message::OutputPosition(name, axis, value) if !self.saving => {
                let Some((index, _)) =
                    crate::output_editor::fields().find(|(_, f)| f.path[2] == "position")
                else {
                    return Task::none();
                };
                let mut parts = crate::monitor_options::position_parts(self, &name);
                if axis > 1 {
                    return Task::none();
                }
                parts[axis] = value;
                let field = crate::output_editor::field(&self.model.document, index, &name);
                self.model
                    .edit(&field, format!("[{}, {}]", parts[0], parts[1]));
            }
            Message::CommitPosition(name) if !self.saving => {
                let parts = crate::monitor_options::position_parts(self, &name);
                match (
                    parts[0].trim().parse::<i32>(),
                    parts[1].trim().parse::<i32>(),
                ) {
                    (Ok(x), Ok(y)) => {
                        if let Some(placement) = self.monitors.placement(&name, [x, y], 0.0) {
                            self.move_monitors(vec![(name, [placement.rect.x, placement.rect.y])]);
                        } else {
                            self.report =
                                "That position would separate or overlap enabled monitors".into();
                        }
                    }
                    _ => self.report = "Positions must be whole logical pixels".into(),
                }
            }

            Message::HardwareRefresh => {
                self.hardware_open = true;
                self.hardware_notice = "Discovering hardware brightness controls…".into();
                if let Some(control) = &self.hardware {
                    control.refresh();
                }
            }
            Message::HardwareReady(control) => self.hardware = Some(control),
            Message::HardwareSet(token, value) => {
                self.hardware_drafts.insert(token.clone(), value);
                if let Some(control) = &self.hardware {
                    control.set(token, value);
                }
            }
            Message::HardwareReply {
                discover,
                sent,
                result,
            } => match result {
                Ok(reply) => {
                    self.hardware_notice = reply.warning.unwrap_or_else(|| {
                        if reply.devices.is_empty() {
                            "No hardware controls found. Software brightness remains available."
                                .into()
                        } else {
                            String::new()
                        }
                    });
                    if discover {
                        self.hardware_devices = reply.devices;
                        self.hardware_drafts.clear();
                    } else {
                        for device in reply.devices {
                            if let Some(previous) = self
                                .hardware_devices
                                .iter_mut()
                                .find(|d| d.token == device.token)
                            {
                                *previous = device;
                            }
                        }
                    }
                    if let Some((token, value)) = sent {
                        if self.hardware_drafts.get(&token) == Some(&value) {
                            self.hardware_drafts.remove(&token);
                        }
                    }
                }
                Err(error) => {
                    self.hardware_notice = error;
                    self.hardware = None;
                    self.hardware_open = false;
                }
            },

            Message::Identify => {
                if let Some(connection) = self.connection.clone() {
                    return Task::perform(
                        async move {
                            connection
                                .call(&skarn_ipc::request::IdentifyOutputsParams {})
                                .map(|_| ())
                        },
                        Message::Notice,
                    );
                }
            }
            Message::Notice(Err(error)) => self.report = error,
            Message::Notice(Ok(())) => {}
            Message::OutputSelect(name) => self.monitors.selected = Some(name),
            Message::OutputName(name) => self.output_name = name,
            Message::OutputAdd if !self.saving => {
                let name = self.output_name.trim().to_owned();
                if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                    self.report = "Enter a connector name".into();
                } else {
                    let result = self.model.transaction(|doc| {
                        doc.set(
                            &skarn_settings::document::key_path(&["outputs", &name, "enabled"]),
                            Some(true.into()),
                        )
                    });
                    if let Err(error) = result {
                        self.report = error;
                    } else {
                        self.refresh_monitors();
                        self.monitors.selected = Some(name);
                        self.output_name.clear();
                    }
                }
            }
            Message::OutputEdit(name, index, value) if !self.saving => {
                let field = crate::output_editor::field(&self.model.document, index, &name);
                self.model.edit(&field, value);
                self.refresh_monitors();
            }
            Message::OutputReset(name, index) if !self.saving => {
                let field = crate::output_editor::field(&self.model.document, index, &name);
                if let Err(error) = self.model.commit_field(&field, true) {
                    self.report = error;
                }
                self.refresh_monitors();
            }
            Message::Reconnect if !self.options.offline => {
                self.connection = None;
                let options = self.options.clone();
                return Task::perform(
                    async move { crate::live::connect(&options) },
                    Message::LiveConnect,
                );
            }
            Message::LiveConnect(Ok((connection, snapshot))) => {
                self.connection_notice = if crate::live::same_file(
                    &self.options.config,
                    std::path::Path::new(&snapshot.config.path),
                ) {
                    "Connected to Skarn".into()
                } else {
                    "Connected — this is a different config file; changes are saved to the file only".into()
                };
                self.connection = Some(connection);
                self.set_live(snapshot);
            }
            Message::LiveConnect(Err(error)) => {
                self.connection_notice = format!("Not connected — editing the file only. {error}")
            }
            Message::LiveRefresh if self.refreshing => self.refresh_again = true,
            Message::LiveRefresh => {
                if let Some(connection) = self.connection.clone() {
                    self.refreshing = true;
                    return Task::perform(
                        async move { connection.snapshot() },
                        Message::LiveSnapshot,
                    );
                }
            }
            Message::LiveSnapshot(result) => {
                self.refreshing = false;
                match result {
                    Ok(snapshot) => self.set_live(snapshot),
                    Err(error) => return self.update(Message::LiveLost(error)),
                }
                if std::mem::take(&mut self.refresh_again) {
                    return self.update(Message::LiveRefresh);
                }
            }
            Message::PointerOutput(name) => {
                for monitor in &mut self.live_monitors {
                    monitor.pointer = name.as_deref() == Some(&monitor.name);
                }
                for monitor in &mut self.monitors.monitors {
                    monitor.pointer = name.as_deref() == Some(&monitor.name);
                }
            }
            Message::LiveLost(error) => {
                if let Some(connection) = self.connection.take() {
                    connection
                        .alive
                        .store(false, std::sync::atomic::Ordering::Release);
                }
                self.hotkeys.capture = None;
                self.live = None;
                self.live_monitors.clear();
                self.connection_notice = format!("Disconnected: {error}");
                if self.trial.take().is_some() {
                    self.saving = self.keep_saving;
                    self.report = if self.keep_saving {
                        "Connection lost during saving. Waiting for the file operation's result."
                            .into()
                    } else {
                        "Connection lost during the trial. The compositor restores unconfirmed changes; your draft is retained.".into()
                    };
                }
                self.refresh_monitors();
            }
            Message::PreviewReady(Ok(trial)) => {
                if !self
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.alive.load(std::sync::atomic::Ordering::Acquire))
                {
                    return self.update(Message::Saved(Err(SaveError::Io(
                        "The compositor disconnected while preparing the trial".into(),
                    ))));
                }
                self.report = trial
                    .prepared
                    .lock()
                    .ok()
                    .and_then(|p| p.as_ref().map(|p| p.report().to_owned()))
                    .unwrap_or_default();
                self.trial = Some(trial);
            }
            Message::PreviewReady(Err(error)) => return self.update(Message::Saved(Err(error))),
            Message::KeepPreview => return self.keep_preview(),
            Message::RevertPreview => {
                if let (Some(trial), Some(connection)) =
                    (self.trial.as_ref(), self.connection.clone())
                {
                    if !trial.persisting {
                        let lease = trial.lease;
                        return Task::perform(
                            async move {
                                connection
                                    .call(&skarn_ipc::request::RevertOutputPreviewParams { lease })
                            },
                            Message::PreviewStatus,
                        );
                    }
                }
            }
            Message::PreviewTick => {
                if let (Some(trial), Some(connection)) =
                    (self.trial.as_ref(), self.connection.clone())
                {
                    let lease = trial.lease;
                    return Task::perform(
                        async move {
                            connection
                                .call(&skarn_ipc::request::OutputPreviewStatusParams { lease })
                        },
                        Message::PreviewStatus,
                    );
                }
            }
            Message::PreviewStatus(Ok(reply)) => {
                if self
                    .trial
                    .as_ref()
                    .is_none_or(|trial| trial.lease != reply.lease)
                {
                    return Task::none();
                }
                if !matches!(
                    reply.state.as_str(),
                    "applying" | "previewing" | "persisting" | "verifying"
                ) {
                    tracing::debug!(state = %reply.state, "output preview finished");
                    self.trial = None;
                    self.saving = self.keep_saving;
                    self.report = format!("{}: {}", reply.state, reply.message);
                    return self.update(Message::LiveRefresh);
                }
            }
            Message::PreviewStatus(Err(error)) => {
                self.report = error;
            }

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
            Message::Icons(theme, icons) if theme == self.pages.icon_theme => self.icons = icons,
            Message::Icons(..) => {}
            Message::Key(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                if modifiers.control()
                    && self.model.page == "Hotkeys"
                    && self.hotkeys.draft.is_some()
                    && key.as_ref() == iced::keyboard::Key::Character("z")
                {
                    return self.update(Message::Hotkey(if modifiers.shift() {
                        crate::hotkey_view::Edit::Redo
                    } else {
                        crate::hotkey_view::Edit::Undo
                    }));
                }
                if modifiers.control() && key.as_ref() == iced::keyboard::Key::Character("f") {
                    return iced::widget::operation::focus("search");
                }
                if key == iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape) {
                    if self.hotkeys.capture.is_some() {
                        self.hotkeys.capture = None;
                        return Task::none();
                    }
                    if self.trial.is_some() {
                        return self.update(Message::RevertPreview);
                    }
                    self.model.search.clear();
                }
            }
            Message::Page(page) => {
                self.hotkeys.capture = None;
                self.model.page = page;
            }
            Message::Search(text) => self.model.search = text,
            Message::Undo if !self.saving => {
                self.pages.errors.clear();
                self.model.undo();
                self.refresh_monitors();
            }
            Message::Redo if !self.saving => {
                self.pages.errors.clear();
                self.model.redo();
                self.refresh_monitors();
            }
            Message::Discard if !self.saving => {
                if let Ok(model) = Model::new(self.model.document.original()) {
                    self.model = model;
                    self.pages.errors.clear();
                    self.pages.list_inputs.clear();
                    self.refresh_monitors();
                }
            }
            Message::BindsChecked(result) => {
                self.saving = false;
                match result {
                    Ok(binds) => {
                        if self
                            .connection
                            .as_ref()
                            .is_none_or(|c| !c.alive.load(std::sync::atomic::Ordering::Acquire))
                        {
                            self.report = "The compositor disconnected while checking shortcuts. Reconnect before applying live changes.".into();
                            return Task::none();
                        }
                        self.hotkeys.conflicts = crate::hotkeys::application_conflicts(
                            &self.model.document,
                            &binds,
                            &self.hotkeys.approved,
                        );
                        if let Some(live) = self.live.as_mut() {
                            live.binds = binds;
                        }
                        if !self.hotkeys.conflicts.is_empty() {
                            self.model.page = "Hotkeys".into();
                            self.hotkeys.error = "An application shortcut now conflicts with your edits. Confirm which shortcut should take precedence.".into();
                            return Task::none();
                        }
                        self.binds_checked = true;
                        return self.update(Message::Apply);
                    }
                    Err(error) => {
                        self.report = format!("Could not check shortcut conflicts: {error}");
                    }
                }
            }
            Message::Apply
                if !self.saving
                    && self.invalid_source.is_none()
                    && self.model.conflicts.is_empty() =>
            {
                if self.pages.validating || self.pages.io_busy || self.pages.dialog.is_some() {
                    return Task::none();
                }
                if self.hotkeys.draft.is_some() {
                    self.report = "Save or cancel the shortcut edit before applying.".into();
                    return Task::none();
                }
                if !std::mem::take(&mut self.binds_checked) {
                    if let Some(connection) = self.connection.clone() {
                        self.saving = true;
                        return Task::perform(
                            async move {
                                connection
                                    .call(&skarn_ipc::request::BindsParams::default())
                                    .map(|reply| reply.binds)
                            },
                            Message::BindsChecked,
                        );
                    }
                }
                if self.pages.validating || self.pages.io_busy || self.pages.dialog.is_some() {
                    return Task::none();
                }
                if let Err(error) = crate::pages::commit_drafts(self) {
                    self.report = error;
                    return Task::none();
                }
                for field in schema::fields() {
                    if self.model.drafts.contains_key(&field.id()) {
                        if let Err(error) = self.model.commit_field(field, false) {
                            self.report = format!("{}: {error}", field.label);
                            return Task::none();
                        }
                    }
                }
                let mut names: BTreeSet<String> = self
                    .monitors
                    .monitors
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                names.insert("*".into());
                for name in names {
                    for (index, _) in crate::output_editor::fields() {
                        let field = crate::output_editor::field(&self.model.document, index, &name);
                        if self.model.drafts.contains_key(&field.id()) {
                            if let Err(error) = self.model.commit_field(&field, false) {
                                self.report = format!("{}: {error}", field.label);
                                return Task::none();
                            }
                        }
                    }
                }
                self.refresh_monitors();
                if let (Some(connection), Some(live)) =
                    (self.connection.clone(), self.live.as_ref())
                {
                    if crate::live::same_file(
                        &self.options.config,
                        std::path::Path::new(&live.config.path),
                    ) && crate::output_editor::changed_live_outputs(
                        &self.model.document,
                        &live.outputs,
                    ) {
                        if !connection.features.iter().any(|f| f == "output-preview") {
                            self.report = "This compositor cannot safely test output changes. Update Skarn or edit this file in offline mode.".into();
                            return Task::none();
                        }
                        let outputs = match crate::output_editor::patches(
                            &self.model.document,
                            &live.outputs,
                        ) {
                            Ok(outputs) => outputs,
                            Err(error) => {
                                self.report = error;
                                return Task::none();
                            }
                        };
                        let revision = live.outputs.revision.clone();
                        let config_reloads = live.outputs.config_reloads;
                        self.saving = true;
                        let bytes = self.model.document.text().into_bytes();
                        let session = self.session.clone();
                        let validator = self.options.validator.clone();
                        return Task::perform(
                            async move {
                                use sha2::{Digest, Sha256};
                                let prepared = session
                                    .lock()
                                    .map_err(|_| SaveError::Io("save worker stopped".into()))?
                                    .prepare(&bytes, |path| validate::run(&validator, path))?;
                                let candidate_sha256 =
                                    format!("{:x}", Sha256::digest(prepared.bytes()));
                                let started = std::time::Instant::now();
                                let reply = connection
                                    .call(&skarn_ipc::request::PreviewOutputsParams {
                                        outputs,
                                        revision,
                                        config_reloads,
                                        candidate_sha256,
                                    })
                                    .map_err(SaveError::Validation)?;
                                Ok(Trial {
                                    lease: reply.lease,
                                    deadline: started
                                        + std::time::Duration::from_millis(reply.remaining_ms),
                                    prepared: Arc::new(Mutex::new(Some(prepared))),
                                    persisting: false,
                                })
                            },
                            Message::PreviewReady,
                        );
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
                self.keep_saving = false;
                self.saving = self.trial.is_some();
                match result {
                    Ok(saved) => {
                        self.report = if saved.report.is_empty() { "Saved.".into() } else { saved.report };
                        if let Some(warning) = saved.durability_warning { self.report.push_str(&format!("\nSaved, but durability is uncertain: {warning}")); }
                        let page = self.model.page.clone();
                        if let Ok(model) = Model::new(&self.model.document.text()) { self.model = model; self.model.page = page; }
                    }
                    Err(SaveError::Conflict) => self.report = "The file changed outside Settings. Your draft is retained; reload and resolve the changes before saving.".into(),
                    Err(SaveError::Validation(error) | SaveError::Io(error)) => { crate::pages::show_diagnostic(self, &error); self.report = error; },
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
            _ => {}
        }
        crate::pages::refresh_theme(self)
    }

    fn keep_preview(&mut self) -> Task<Message> {
        let (Some(trial), Some(connection)) = (self.trial.as_mut(), self.connection.clone()) else {
            return Task::none();
        };
        if trial.persisting || std::time::Instant::now() >= trial.deadline {
            return Task::none();
        }
        trial.persisting = true;
        self.keep_saving = true;
        let lease = trial.lease;
        let prepared = trial.prepared.clone();
        let session = self.session.clone();
        Task::perform(
            async move {
                let started = std::time::Instant::now();
                let kept = connection
                    .call(&skarn_ipc::request::KeepOutputPreviewParams { lease })
                    .map_err(SaveError::Validation)?;
                let deadline = started
                    + std::time::Duration::from_millis(kept.remaining_ms.saturating_sub(200));
                let candidate = prepared
                    .lock()
                    .map_err(|_| SaveError::Io("save worker stopped".into()))?
                    .take()
                    .ok_or_else(|| SaveError::Io("candidate was already discarded".into()))?;
                let saved = session
                    .lock()
                    .map_err(|_| SaveError::Io("save worker stopped".into()))?
                    .commit(candidate, || {
                        let status = connection
                            .call(&skarn_ipc::request::OutputPreviewStatusParams { lease })?;
                        if status.state != "persisting"
                            || status.remaining_ms < 200
                            || std::time::Instant::now() >= deadline
                            || !connection.alive.load(std::sync::atomic::Ordering::Acquire)
                        {
                            return Err("The preview lease expired before saving".into());
                        }
                        Ok(())
                    });
                if saved.is_err() {
                    let _ =
                        connection.call(&skarn_ipc::request::RevertOutputPreviewParams { lease });
                }
                saved.map(|mut saved| {
                    if let Err(error) = connection.call(&skarn_ipc::Action::ReloadConfig {}) {
                        saved.report.push_str(&format!(
                            "\nFile saved; live reload could not be confirmed: {error}"
                        ));
                    }
                    saved
                })
            },
            Message::Saved,
        )
    }

    fn set_live(&mut self, snapshot: crate::live::Snapshot) {
        use skarn_settings::{geometry::Rect, monitors::Monitor};
        self.live_monitors = snapshot
            .outputs
            .outputs
            .iter()
            .map(|entry| {
                let current = entry.current.as_ref();
                let mode = current.and_then(|o| o.mode).or_else(|| {
                    entry
                        .modes
                        .iter()
                        .find(|m| m.preferred)
                        .or(entry.modes.first())
                        .copied()
                });
                Monitor {
                    name: entry.name.clone(),
                    label: current
                        .map(|o| format!("{} {}", o.make, o.model))
                        .unwrap_or_else(|| entry.name.clone()),
                    mode: mode
                        .map(|m| {
                            format!(
                                "{}x{} @ {:.3} Hz",
                                m.width,
                                m.height,
                                f64::from(m.refresh_mhz) / 1000.0
                            )
                        })
                        .unwrap_or_default(),
                    rect: current
                        .map(|o| Rect {
                            x: o.logical.x,
                            y: o.logical.y,
                            width: o.logical.width,
                            height: o.logical.height,
                        })
                        .or_else(|| {
                            mode.map(|m| Rect {
                                x: 0,
                                y: 0,
                                width: m.width,
                                height: m.height,
                            })
                        }),
                    scale: current.map(|o| o.scale).unwrap_or(1.0),
                    transform: current
                        .map(|o| o.transform.clone())
                        .unwrap_or_else(|| "normal".into()),
                    enabled: current.is_some(),
                    connected: true,
                    focused: current.is_some_and(|o| o.focused),
                    pointer: snapshot.pointer_output.as_deref() == Some(&entry.name),
                }
            })
            .collect();
        self.live = Some(snapshot);
        self.refresh_monitors();
    }

    pub fn view(&self) -> Element<'_, Message> {
        view::view(self)
    }

    fn refresh_monitors(&mut self) {
        let mut live = self.live_monitors.clone();
        if let Some(snapshot) = &self.live {
            crate::output_editor::project(&self.model, &snapshot.outputs, &mut live);
        }
        let defaults_selected = self.monitors.selected.as_deref() == Some("*");
        self.monitors.reconcile(&self.model.document, live);
        if defaults_selected {
            self.monitors.selected = Some("*".into());
        }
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
            self.model
                .drafts
                .remove(&format!("outputs.{name}.position"));
            self.monitors.move_to(&name, position);
        }
    }
    pub fn theme(&self) -> Theme {
        theme::from_document(&crate::pages::theme_document(self))
    }
    pub fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            Subscription::run_with(self.options.config.clone(), |path| {
                crate::watch::events(path)
            }),
            iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(key) => Some(Message::Key(key)),
                _ => None,
            }),
        ];
        if crate::startup::awaiting_frame() {
            subscriptions.push(iced::window::frames().map(Message::FirstFrame));
        }
        if let Some(connection) = &self.connection {
            subscriptions.push(Subscription::run_with(connection.clone(), |connection| {
                crate::live::events(connection.clone())
            }));
        }
        if let (Some(id), Some(connection)) = (self.hotkeys.capture, &self.connection) {
            subscriptions.push(Subscription::run_with(
                crate::chord_capture::Request {
                    path: connection.path.clone(),
                    id,
                },
                crate::chord_capture::events,
            ));
        }
        if self.hardware_open {
            subscriptions.push(Subscription::run(crate::hardware_client::events));
        }
        if self.trial.is_some() {
            subscriptions.push(Subscription::run(crate::monitor_options::ticks));
        }
        Subscription::batch(subscriptions)
    }
}

pub fn run(options: Options) -> Result<(), String> {
    let app = App::open(options)?;
    crate::startup::step("configuration loaded");
    let font = theme::font(&app.model.document);
    let text_size = theme::text_size(&app.model.document);
    let icon_theme = app.model.field_text(
        schema::fields()
            .iter()
            .find(|f| f.id() == "decorations.icon_theme")
            .unwrap(),
    );
    let mut app = app;
    app.pages.icon_theme = icon_theme.clone();
    let initial = Mutex::new(Some((app, icon_theme)));
    iced::application(
        move || {
            let (app, icons) = initial.lock().unwrap().take().expect("one settings window");
            let connect = if app.options.offline {
                Task::none()
            } else {
                let options = app.options.clone();
                Task::perform(
                    async move { crate::live::connect(&options) },
                    Message::LiveConnect,
                )
            };
            (
                app,
                Task::batch([
                    Task::perform(
                        async move { (icons.clone(), theme::icons(icons)) },
                        |(name, icons)| Message::Icons(name, icons),
                    ),
                    connect,
                ]),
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
