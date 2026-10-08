//! `skarn msg`'s command line (02 §17.2–17.4): the options, the commands, and the action
//! arguments, turned into the same requests the socket takes.
//!
//! Actions written on the command line go through `Action`'s own deserialiser, after
//! `ACTION [ARG] [field=value …]` is turned into the bind syntax's JSON, so the CLI cannot drift
//! from the server or from `[binds]`.

use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::action::{Action, Button, ButtonState, KeyState, ScrollSource, ShotTarget};
use crate::event::{Topic, TopicSet};
use crate::model::{BindOn, ClipboardKind, Rect};
use crate::request::{
    BatchParams, BindsParams, CaptureSessionsParams, ClipboardClearParams, ClipboardCopyParams, ClipboardDeleteParams,
    ClipboardEntryParams, ClipboardHistoryParams, ClipboardSetParams, ConfigGetParams, ConfigParams, CursorParams, FocusParams,
    FocusedOutputParams, FocusedWindowParams, FocusedWorkspaceParams, InputDevicesParams, KeyboardParams, LayersParams,
    OutputParams, OutputsParams, PermissionsParams, PickColorParams, PickWindowParams, RegisterBindParams, Request,
    SaveTo, ScreenshotParams, SessionParams, SyncParams, VersionParams, WindowAtParams, WindowIconParams, WindowParams,
    WindowsParams, WorkspaceParams, WorkspacesParams,
};
use crate::{OutputName, WindowId, WorkspaceId};

/// The options before the command.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// `--socket PATH`.
    pub socket: Option<PathBuf>,
    /// `--json` / `-j`.
    pub json: bool,
    /// `--pretty`: indented JSON.
    pub pretty: bool,
    /// `--timeout MS`: `None` when not given (the command's default applies), `Some(None)` for
    /// `--timeout 0` (wait forever).
    pub timeout: Option<Option<Duration>>,
}

/// What a command line asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// `--help`, `help`.
    Help,
    /// One request and its reply. `fd`: the request's line carries the CLI's stdout
    /// (`screenshot -o -`).
    Call { request: Request, fd: bool },
    /// `request JSON`: sent as given, the reply's `ok` object printed as JSON.
    Raw(Map<String, Value>),
    /// `event-stream`.
    EventStream { topics: Option<TopicSet>, snapshot: bool },
    /// `watch QUERY`.
    Watch(WatchQuery),
    /// `bind CHORD`: register, then one line per trigger.
    Bind(RegisterBindParams),
    /// `schema`, which needs the `schema` feature.
    Schema,
}

/// What `watch` prints: a query's reply, recomputed from a replica of the event stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchQuery {
    Windows,
    /// A window by id, or the focused one.
    Window(Option<WindowId>),
    /// Optionally only those on one output.
    Workspaces(Option<OutputName>),
    /// A workspace by id, or the focused one.
    Workspace(Option<WorkspaceId>),
    Outputs,
    /// An output by name, or the focused one.
    Output(Option<OutputName>),
    Focus,
    Keyboard,
    Layers(Option<OutputName>),
    Binds,
    Session,
    Cursor,
}

/// Splits the options off the front of `args`; the rest is the command.
pub fn options(args: &[String]) -> Result<(Options, &[String]), String> {
    let mut options = Options::default();
    let mut rest = args;
    while let Some(arg) = rest.first() {
        match arg.as_str() {
            "--json" | "-j" => options.json = true,
            "--pretty" => {
                options.json = true;
                options.pretty = true;
            }
            "--socket" | "--timeout" => {
                let Some(value) = rest.get(1) else {
                    return Err(format!("{arg} needs a value"));
                };
                if arg == "--socket" {
                    options.socket = Some(PathBuf::from(value));
                } else {
                    let ms: u64 = value
                        .parse()
                        .map_err(|_| format!("--timeout takes milliseconds, not `{value}`"))?;
                    options.timeout = Some((ms > 0).then(|| Duration::from_millis(ms)));
                }
                rest = &rest[1..];
            }
            "--" => {
                rest = &rest[1..];
                break;
            }
            _ if arg.starts_with("--socket=") => options.socket = Some(PathBuf::from(&arg["--socket=".len()..])),
            _ if arg.starts_with("--timeout=") => {
                let value = &arg["--timeout=".len()..];
                let ms: u64 = value
                    .parse()
                    .map_err(|_| format!("--timeout takes milliseconds, not `{value}`"))?;
                options.timeout = Some((ms > 0).then(|| Duration::from_millis(ms)));
            }
            "--help" | "-h" => break,
            _ if arg.starts_with('-') && arg.len() > 1 => return Err(format!("unknown option `{arg}`")),
            _ => break,
        }
        rest = &rest[1..];
    }
    Ok((options, rest))
}

/// Parses a command. `stdin` is read only by `batch -`.
pub fn command(args: &[String], stdin: &mut dyn BufRead) -> Result<Command, String> {
    let Some((name, rest)) = args.split_first() else {
        return Err("no command given (see skarn msg --help)".into());
    };
    let call = |request: Request| Ok(Command::Call { request, fd: false });
    let call_fd = |request: Request, fd: bool| Ok(Command::Call { request, fd });
    match name.as_str() {
        "--help" | "-h" | "help" => Ok(Command::Help),
        "version" => none(name, rest).and_then(|()| call(Request::Version(VersionParams {}))),
        "permissions" => none(name, rest).and_then(|()| call(Request::Permissions(PermissionsParams {}))),
        "windows" | "clients" => none(name, rest).and_then(|()| call(Request::Windows(WindowsParams {}))),
        "window" => match at_most_one(name, rest)? {
            Some(id) => call(Request::Window(WindowParams { id })),
            None => call(Request::FocusedWindow(FocusedWindowParams {})),
        },
        "window-at" => {
            let [x, y] = exactly(name, rest, "X Y")?;
            call(Request::WindowAt(WindowAtParams {
                x: number(&x, "X")?,
                y: number(&y, "Y")?,
            }))
        }
        "icon" => {
            let mut flags = Flags::new(name, rest);
            let size = flags.value("--size")?;
            let scale = flags.value("--scale")?;
            let [id] = exactly(name, &flags.finish()?, "ID")?;
            let mut params = WindowIconParams {
                id,
                ..WindowIconParams::default()
            };
            if let Some(size) = size {
                params.size = size.parse().map_err(|_| format!("--size takes pixels, not `{size}`"))?;
            }
            if let Some(scale) = scale {
                params.scale = number(&scale, "--scale")?;
            }
            call(Request::WindowIcon(params))
        }
        "workspaces" => {
            let mut flags = Flags::new(name, rest);
            let output = flags.value("--output")?;
            none(name, &flags.finish()?)?;
            call(Request::Workspaces(WorkspacesParams { output }))
        }
        "workspace" => match at_most_one(name, rest)? {
            Some(id) => call(Request::Workspace(WorkspaceParams { id })),
            None => call(Request::FocusedWorkspace(FocusedWorkspaceParams { output: None })),
        },
        "outputs" | "monitors" => none(name, rest).and_then(|()| call(Request::Outputs(OutputsParams {}))),
        "output" => match at_most_one(name, rest)? {
            Some(name) => call(Request::Output(OutputParams { name })),
            None => call(Request::FocusedOutput(FocusedOutputParams {})),
        },
        "focus" => none(name, rest).and_then(|()| call(Request::Focus(FocusParams {}))),
        "layers" => {
            let mut flags = Flags::new(name, rest);
            let output = flags.value("--output")?;
            none(name, &flags.finish()?)?;
            call(Request::Layers(LayersParams { output }))
        }
        "keyboard" => none(name, rest).and_then(|()| call(Request::Keyboard(KeyboardParams {}))),
        "devices" => none(name, rest).and_then(|()| call(Request::InputDevices(InputDevicesParams {}))),
        "cursor" => none(name, rest).and_then(|()| call(Request::Cursor(CursorParams {}))),
        "binds" => none(name, rest).and_then(|()| call(Request::Binds(BindsParams { source: None }))),
        "config" => match at_most_one(name, rest)? {
            Some(key) => call(Request::ConfigGet(ConfigGetParams { key: Some(key) })),
            None => call(Request::Config(ConfigParams {})),
        },
        "captures" => none(name, rest).and_then(|()| call(Request::CaptureSessions(CaptureSessionsParams {}))),
        "session" => none(name, rest).and_then(|()| call(Request::Session(SessionParams {}))),
        "sync" => none(name, rest).and_then(|()| call(Request::Sync(SyncParams {}))),
        "pick-window" => none(name, rest).and_then(|()| call(Request::PickWindow(PickWindowParams {}))),
        "pick-color" => none(name, rest).and_then(|()| call(Request::PickColor(PickColorParams {}))),
        "action" => {
            if rest.is_empty() {
                return Err("action needs an action (skarn msg action focus-workspace 3)".into());
            }
            call(Request::Action(action(rest)?))
        }
        "batch" => {
            let [script] = exactly(name, rest, "'ACTION; ACTION; …' or -")?;
            let actions = if script == "-" {
                let mut actions = Vec::new();
                for line in stdin.lines() {
                    let line = line.map_err(|err| format!("cannot read the actions from stdin: {err}"))?;
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    actions.push(action(&words(line)?)?);
                }
                actions
            } else {
                split_actions(&script)?
                    .iter()
                    .map(|words| action(words))
                    .collect::<Result<_, _>>()?
            };
            if actions.is_empty() {
                return Err("batch needs at least one action".into());
            }
            call(Request::Batch(BatchParams {
                actions,
                stop_on_error: true,
            }))
        }
        "screenshot" => screenshot(rest),
        "clipboard-history" | "clips" => {
            let mut flags = Flags::new(name, rest);
            let limit = flags.value("--limit")?;
            let offset = flags.value("--offset")?;
            let kind = flags.value("--kind")?;
            let words = flags.finish()?;
            let mut params = ClipboardHistoryParams::default();
            if let Some(limit) = limit {
                params.limit = limit.parse().map_err(|_| format!("--limit takes a number, not `{limit}`"))?;
            }
            if let Some(offset) = offset {
                params.offset = offset.parse().map_err(|_| format!("--offset takes a number, not `{offset}`"))?;
            }
            if let Some(kind) = kind {
                params.kind = Some(match kind.as_str() {
                    "text" => ClipboardKind::Text,
                    "image" => ClipboardKind::Image,
                    "files" => ClipboardKind::Files,
                    "link" => ClipboardKind::Link,
                    "colour" | "color" => ClipboardKind::Colour,
                    other => return Err(format!("unknown kind `{other}` (text, image, files, link, colour)")),
                });
            }
            if !words.is_empty() {
                params.text = Some(words.join(" "));
            }
            params.validate().map_err(|err| err.message)?;
            call(Request::ClipboardHistory(params))
        }
        "clipboard-entry" => {
            let mut flags = Flags::new(name, rest);
            let mime = flags.value("--mime")?;
            let out = flags.value_of(&["-o", "--output-file"])?;
            let [id] = exactly(name, &flags.finish()?, "ID")?;
            let fd = match out.as_deref() {
                Some("-") => true,
                Some(file) => {
                    return Err(format!("-o {file}: only -o - (stdout) is supported; redirect it: -o - > {file}"));
                }
                None => false,
            };
            call_fd(Request::ClipboardEntry(ClipboardEntryParams {
                id: clipboard_id(&id)?,
                mime,
                fd,
            }), fd)
        }
        "clipboard-copy" => {
            let [id] = exactly(name, rest, "ID")?;
            call(Request::ClipboardCopy(ClipboardCopyParams { id: clipboard_id(&id)? }))
        }
        "clipboard-delete" => {
            let [id] = exactly(name, rest, "ID")?;
            call(Request::ClipboardDelete(ClipboardDeleteParams { id: clipboard_id(&id)? }))
        }
        "clipboard-clear" => none(name, rest).and_then(|()| call(Request::ClipboardClear(ClipboardClearParams {}))),
        "clipboard-set" => {
            let [text] = exactly(name, rest, "TEXT or -")?;
            let text = if text == "-" {
                let mut text = String::new();
                stdin
                    .take(ClipboardSetParams::MAX_BYTES as u64 + 1)
                    .read_to_string(&mut text)
                    .map_err(|err| format!("cannot read the text from stdin: {err}"))?;
                text
            } else {
                text
            };
            call(Request::ClipboardSet(ClipboardSetParams { text }))
        }
        "type" => {
            let [text] = exactly(name, rest, "TEXT")?;
            call(Request::Action(Action::Type {
                text,
                window: None,
                delay_ms: None,
            }))
        }
        "key" => {
            let mut flags = Flags::new(name, rest);
            let press = flags.switch("--press");
            let release = flags.switch("--release");
            let binds = flags.switch("--binds");
            let [chord] = exactly(name, &flags.finish()?, "CHORD")?;
            let state = match (press, release) {
                (false, false) => KeyState::Tap,
                (true, false) => KeyState::Press,
                (false, true) => KeyState::Release,
                (true, true) => return Err("key takes --press or --release, not both".into()),
            };
            call(Request::Action(Action::Key {
                key: Some(chord),
                code: None,
                state,
                binds,
            }))
        }
        "click" => {
            let button = match at_most_one(name, rest)? {
                Some(button) => button.parse::<Button>()?,
                None => Button::Left,
            };
            call(Request::Action(Action::PointerButton {
                button,
                state: ButtonState::Click,
            }))
        }
        "move" => {
            let [x, y] = exactly(name, rest, "X Y")?;
            call(Request::Action(Action::PointerMove {
                x: number(&x, "X")?,
                y: number(&y, "Y")?,
            }))
        }
        "move-by" => {
            let [dx, dy] = exactly(name, rest, "DX DY")?;
            call(Request::Action(Action::PointerMoveRelative {
                dx: number(&dx, "DX")?,
                dy: number(&dy, "DY")?,
            }))
        }
        "scroll" => {
            let (dy, dx) = match rest {
                [dy] => (number(dy, "DY")?, 0.0),
                [dy, dx] => (number(dy, "DY")?, number(dx, "DX")?),
                _ => return Err("usage: skarn msg scroll DY [DX]".into()),
            };
            call(Request::Action(Action::PointerScroll {
                dx,
                dy,
                discrete: true,
                source: ScrollSource::Wheel,
            }))
        }
        "bind" => {
            let mut flags = Flags::new(name, rest);
            let release = flags.switch("--release");
            let both = flags.switch("--both");
            let [chord] = exactly(name, &flags.finish()?, "CHORD")?;
            let on = match (release, both) {
                (false, false) => BindOn::Press,
                (true, false) => BindOn::Release,
                (false, true) => BindOn::Both,
                (true, true) => return Err("bind takes --release or --both, not both".into()),
            };
            Ok(Command::Bind(RegisterBindParams {
                chord,
                description: Some("skarn msg bind".into()),
                on,
            }))
        }
        "event-stream" => {
            let mut flags = Flags::new(name, rest);
            let no_snapshot = flags.switch("--no-snapshot");
            let names = flags.finish()?;
            let topics = if names.is_empty() {
                None
            } else {
                Some(names.iter().map(|name| topic(name)).collect::<Result<TopicSet, _>>()?)
            };
            Ok(Command::EventStream {
                topics,
                snapshot: !no_snapshot,
            })
        }
        "watch" => watch(rest).map(Command::Watch),
        "request" => {
            let [json] = exactly(name, rest, "JSON")?;
            match serde_json::from_str::<Value>(&json) {
                Ok(Value::Object(object)) => Ok(Command::Raw(object)),
                Ok(other) => Err(format!("a request is a JSON object, not {other}")),
                Err(err) => Err(format!("the request is not JSON: {err}")),
            }
        }
        "schema" => none(name, rest).map(|()| Command::Schema),
        _ if is_action_name(name) => call(Request::Action(action(args)?)),
        _ => Err(format!("unknown command `{name}` (see skarn msg --help)")),
    }
}

/// A clipboard history entry's id.
fn clipboard_id(text: &str) -> Result<u64, String> {
    text.parse().map_err(|_| format!("`{text}` is not a clipboard entry id (a number)"))
}

/// An action name or alias.
fn is_action_name(name: &str) -> bool {
    Action::NAMES.contains(&name) || Action::ALIASES.iter().any(|(alias, _)| *alias == name)
}

/// Parses an action from command-line words (02 §17.4): `ACTION [ARG] [field=value …]`, or one
/// word holding the action as JSON (`'{"focus-window":{"app_id":"firefox"}}'`).
///
/// `ARG` fills the action's primary field. A field's `-` stands for `_` (`app-id=firefox`). A
/// value that reads as JSON (`3`, `true`, `null`, `"quoted"`, `[…]`, `{…}`) is that JSON, anything
/// else a string. When the action refuses a bare word read as JSON (`rename-workspace 2024`),
/// it is tried again as the string it was written as.
pub fn action(words: &[String]) -> Result<Action, String> {
    let Some((name, rest)) = words.split_first() else {
        return Err("an action is missing".into());
    };
    if rest.is_empty() && name.starts_with(['{', '"']) {
        let value: Value = serde_json::from_str(name).map_err(|err| format!("the action is not JSON: {err}"))?;
        return Action::from_value(value);
    }
    let mut positional: Option<&str> = None;
    let mut fields: Vec<(String, &str)> = Vec::new();
    for word in rest {
        match field(word) {
            Some((key, value)) => {
                if fields.iter().any(|(known, _)| *known == key) {
                    return Err(format!("`{key}` is given twice"));
                }
                fields.push((key, value));
            }
            None if positional.is_none() => positional = Some(word),
            None => {
                return Err(format!(
                    "`{name}` takes at most one value before its field=value arguments; `{word}` is a second"
                ));
            }
        }
    }
    let build = |literal: bool| -> Result<Value, String> {
        let value = |text: &str| {
            if literal {
                Value::String(text.to_owned())
            } else {
                json_or_string(text)
            }
        };
        if fields.is_empty() {
            return Ok(match positional {
                Some(arg) => Value::Object(Map::from_iter([(name.clone(), value(arg))])),
                None => Value::String(name.clone()),
            });
        }
        let mut object: Map<String, Value> = fields.iter().map(|(key, text)| (key.clone(), value(text))).collect();
        if let Some(arg) = positional {
            let Some(primary) = Action::primary_field(name) else {
                return Err(format!("`{name}` takes no value before its field=value arguments"));
            };
            if object.contains_key(primary) {
                return Err(format!("`{primary}` is given twice (`{arg}` fills it)"));
            }
            object.insert(primary.to_owned(), value(arg));
        }
        Ok(Value::Object(Map::from_iter([(name.clone(), Value::Object(object))])))
    };
    match Action::from_value(build(false)?) {
        Ok(action) => Ok(action),
        Err(err) => Action::from_value(build(true)?).map_err(|_| err),
    }
}

/// `field=value` with a field name of `a-z`, `0-9`, `_` and `-` (as `_`); anything else is a
/// positional value (`spawn "FOO=1 kitty"`).
fn field(word: &str) -> Option<(String, &str)> {
    let (key, value) = word.split_once('=')?;
    let valid = key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    valid.then(|| (key.replace('-', "_"), value))
}

/// The JSON a word stands for, or the word as a string.
fn json_or_string(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

/// Splits a line into words the way a shell would for simple cases: blanks separate, `'…'` and
/// `"…"` quote (a backslash escapes `"` and `\` inside double quotes and anything outside quotes).
pub fn words(line: &str) -> Result<Vec<String>, String> {
    let mut actions = split(line, false)?;
    Ok(actions.pop().unwrap_or_default())
}

/// A batch's actions: words split as [`words`] does, actions separated by an unquoted `;`.
pub fn split_actions(script: &str) -> Result<Vec<Vec<String>>, String> {
    Ok(split(script, true)?
        .into_iter()
        .filter(|words| !words.is_empty())
        .collect())
}

fn split(text: &str, semicolons: bool) -> Result<Vec<Vec<String>>, String> {
    let mut actions = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    let finish = |word: &mut Option<String>, actions: &mut Vec<Vec<String>>| {
        if let Some(word) = word.take() {
            actions.last_mut().expect("never empty").push(word);
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ';' if semicolons => {
                finish(&mut word, &mut actions);
                actions.push(Vec::new());
            }
            c if c.is_whitespace() => finish(&mut word, &mut actions),
            '\'' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err(format!("unterminated ' in `{text}`")),
                    }
                }
            }
            '"' => {
                let current = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => current.push(c),
                            Some(c) => {
                                current.push('\\');
                                current.push(c);
                            }
                            None => return Err(format!("unterminated \" in `{text}`")),
                        },
                        Some(c) => current.push(c),
                        None => return Err(format!("unterminated \" in `{text}`")),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => word.get_or_insert_with(String::new).push(c),
                None => return Err(format!("a trailing \\ in `{text}`")),
            },
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    finish(&mut word, &mut actions);
    Ok(actions)
}

/// `screenshot [TARGET] [--edit] [--cursor] [-o FILE|-] [--save] [--clipboard] [--notify]
/// [--decorations] [--hide-caller]` (02 §17.6, contract A1, A17, A36).
fn screenshot(args: &[String]) -> Result<Command, String> {
    let mut flags = Flags::new("screenshot", args);
    let edit = flags.switch("--edit");
    let cursor = flags.switch("--cursor");
    let save = flags.switch("--save");
    let clipboard = flags.switch("--clipboard");
    let notify = flags.switch("--notify");
    let decorations = flags.switch("--decorations");
    let hide_caller = flags.switch("--hide-caller");
    let out = flags.value_of(&["-o", "--output-file"])?;
    let target = target(&flags.finish()?)?;
    let (save_to, fd) = match out.as_deref() {
        Some("-") => (save.then_some(SaveTo::Config), true),
        Some(file) if save => {
            return Err(format!("-o {file} and --save both say where to save; give one"));
        }
        Some(file) => {
            let path = std::path::absolute(file).map_err(|err| format!("-o {file}: {err}"))?;
            let file = path
                .into_os_string()
                .into_string()
                .map_err(|path| format!("-o {}: the path is not UTF-8", path.to_string_lossy()))?;
            (Some(SaveTo::File { file, overwrite: false }), false)
        }
        // Neither `-o` nor `--save`: saved by the `[screenshot] path` template, as `--save`.
        None => (Some(SaveTo::Config), false),
    };
    let params = ScreenshotParams {
        target,
        edit,
        cursor: cursor.then_some(true),
        decorations,
        hide_caller,
        save: save_to,
        fd,
        clipboard,
        notify,
        freeze: None,
    };
    params.validate().map_err(|err| err.message)?;
    Ok(Command::Call {
        request: Request::Screenshot(params),
        fd,
    })
}

/// A screenshot target: `interactive` (the default), `focused-output`, `focused-window`,
/// `all-outputs`, `output NAME`, `window ID` or `region X,Y WxH` (grim's `-g` syntax, one word or
/// two).
fn target(words: &[String]) -> Result<ShotTarget, String> {
    let Some((first, rest)) = words.split_first() else {
        return Ok(ShotTarget::Interactive);
    };
    match first.as_str() {
        "output" => {
            let [name] = exactly("screenshot output", rest, "NAME")?;
            Ok(ShotTarget::Output(name))
        }
        "window" => {
            let [id] = exactly("screenshot window", rest, "ID")?;
            Ok(ShotTarget::Window(id))
        }
        "region" => {
            if rest.is_empty() || rest.len() > 2 {
                return Err("usage: skarn msg screenshot region X,Y WxH".into());
            }
            region(&rest.join(" ")).map(ShotTarget::Region)
        }
        keyword => {
            if !rest.is_empty() {
                return Err(format!("screenshot {keyword} takes no further argument"));
            }
            keyword.parse()
        }
    }
}

/// `X,Y WxH` in global logical pixels.
fn region(text: &str) -> Result<Rect, String> {
    let bad = || format!("bad region `{text}`: expected X,Y WxH (as slurp prints it)");
    let (origin, size) = text.trim().split_once(char::is_whitespace).ok_or_else(bad)?;
    let (x, y) = origin.split_once(',').ok_or_else(bad)?;
    let (width, height) = size.trim().split_once('x').ok_or_else(bad)?;
    let int = |s: &str| s.trim().parse::<i32>().map_err(|_| bad());
    Ok(Rect {
        x: int(x)?,
        y: int(y)?,
        width: int(width)?,
        height: int(height)?,
    })
}

/// `watch QUERY [ARGS]`.
fn watch(args: &[String]) -> Result<WatchQuery, String> {
    let Some((query, rest)) = args.split_first() else {
        return Err(
            "watch needs a query: windows, window, workspaces, workspace, outputs, output, focus, \
                    keyboard, layers, binds, session or cursor"
                .into(),
        );
    };
    let name = format!("watch {query}");
    Ok(match query.as_str() {
        "windows" | "clients" => none(&name, rest).map(|()| WatchQuery::Windows)?,
        "window" => WatchQuery::Window(at_most_one(&name, rest)?),
        "workspaces" => {
            let mut flags = Flags::new(&name, rest);
            let output = flags.value("--output")?;
            none(&name, &flags.finish()?)?;
            WatchQuery::Workspaces(output)
        }
        "workspace" => WatchQuery::Workspace(at_most_one(&name, rest)?),
        "outputs" | "monitors" => none(&name, rest).map(|()| WatchQuery::Outputs)?,
        "output" => WatchQuery::Output(at_most_one(&name, rest)?),
        "focus" => none(&name, rest).map(|()| WatchQuery::Focus)?,
        "keyboard" => none(&name, rest).map(|()| WatchQuery::Keyboard)?,
        "layers" => {
            let mut flags = Flags::new(&name, rest);
            let output = flags.value("--output")?;
            none(&name, &flags.finish()?)?;
            WatchQuery::Layers(output)
        }
        "binds" => none(&name, rest).map(|()| WatchQuery::Binds)?,
        "session" => none(&name, rest).map(|()| WatchQuery::Session)?,
        "cursor" => none(&name, rest).map(|()| WatchQuery::Cursor)?,
        other => return Err(format!("watch cannot follow `{other}`")),
    })
}

fn topic(name: &str) -> Result<Topic, String> {
    Topic::ALL
        .into_iter()
        .find(|topic| topic.as_str() == name)
        .ok_or_else(|| {
            let names: Vec<&str> = Topic::ALL.iter().map(|topic| topic.as_str()).collect();
            format!("unknown topic `{name}`, expected one of: {}", names.join(", "))
        })
}

fn number(text: &str, what: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{what} must be a number, not `{text}`"))
}

fn none(name: &str, rest: &[String]) -> Result<(), String> {
    match rest.first() {
        None => Ok(()),
        Some(extra) => Err(format!("{name} takes no argument, but got `{extra}`")),
    }
}

fn at_most_one(name: &str, rest: &[String]) -> Result<Option<String>, String> {
    match rest {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        [_, extra, ..] => Err(format!("{name} takes at most one argument, but got `{extra}` too")),
    }
}

fn exactly<const N: usize>(name: &str, rest: &[String], usage: &str) -> Result<[String; N], String> {
    <[String; N]>::try_from(rest.to_vec()).map_err(|_| format!("usage: skarn msg {name} {usage}"))
}

/// A command's own flags, taken out of its arguments wherever they are.
struct Flags<'a> {
    name: &'a str,
    args: Vec<String>,
}

impl<'a> Flags<'a> {
    fn new(name: &'a str, args: &[String]) -> Flags<'a> {
        Flags {
            name,
            args: args.to_vec(),
        }
    }

    fn switch(&mut self, flag: &str) -> bool {
        let before = self.args.len();
        self.args.retain(|arg| arg != flag);
        self.args.len() != before
    }

    fn value(&mut self, flag: &str) -> Result<Option<String>, String> {
        self.value_of(&[flag])
    }

    fn value_of(&mut self, names: &[&str]) -> Result<Option<String>, String> {
        let Some(at) = self.args.iter().position(|arg| names.contains(&arg.as_str())) else {
            return Ok(None);
        };
        if at + 1 >= self.args.len() {
            return Err(format!("{} {} needs a value", self.name, self.args[at]));
        }
        let value = self.args.remove(at + 1);
        self.args.remove(at);
        Ok(Some(value))
    }

    /// What is left; an unknown `--flag` is an error.
    fn finish(self) -> Result<Vec<String>, String> {
        if let Some(flag) = self.args.iter().find(|arg| arg.starts_with("--")) {
            return Err(format!("{} does not take {flag}", self.name));
        }
        Ok(self.args)
    }
}
