//! The JSON IPC between xdg-desktop-portal-skarn and the file chooser, version 1.
//!
//! The portal runs `skarn-file-chooser` once per FileChooser call, writes one compact
//! [`Request`] and a newline to its stdin and closes it; the chooser answers with exactly one
//! [`Response`] line on stdout. The JSON mirrors D-Bus, so the portal's mapping is mechanical
//! and loses nothing: every option keeps its D-Bus name, D-Bus structs are arrays in field
//! order ([`Filter`], [`Choice`]), `ay` paths are [`FsPath`]s and `response` is the D-Bus `u`.
//!
//! Neither side rejects fields it does not know (there is no `deny_unknown_fields`), so a newer
//! portal keeps working with an older chooser and the other way round; a change that cannot be
//! ignored bumps [`IPC_VERSION`]. Serialising leaves out absent options and results rather
//! than writing `null`, and always writes the request fields the portal always fills.
//!
//! The request's *content* comes from the application that asked, possibly a hostile
//! sandboxed one, through a frontend that validates it only loosely: [`Request::sanitize`]
//! bounds it before the dialog shows or uses any of it.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The IPC version of this schema. A request of another version is refused.
pub const IPC_VERSION: u32 = 1;

/// The largest request the chooser reads, in bytes (4 MiB).
pub const MAX_REQUEST_BYTES: usize = 4 << 20;

/// The bounds [`Request::sanitize`] applies: lengths in bytes, the rest in entries.
pub mod limits {
    /// `title`.
    pub const TITLE: usize = 512;
    /// `options.accept_label`.
    pub const ACCEPT_LABEL: usize = 128;
    /// Entries of `options.filters`.
    pub const FILTERS: usize = 128;
    /// Patterns of one filter.
    pub const PATTERNS: usize = 256;
    /// One pattern; a longer one is dropped.
    pub const PATTERN: usize = 256;
    /// The name of a filter.
    pub const FILTER_NAME: usize = 256;
    /// Entries of `options.choices`.
    pub const CHOICES: usize = 32;
    /// Options of one choice.
    pub const CHOICE_OPTIONS: usize = 256;
    /// The label of a choice or of one of its options.
    pub const LABEL: usize = 256;
    /// `options.current_name`.
    pub const CURRENT_NAME: usize = 1024;
    /// `options.current_folder` and `options.current_file` (`PATH_MAX`); a longer one is
    /// dropped.
    pub const PATH: usize = 4096;
    /// Entries of `options.files`.
    pub const FILES: usize = 10_000;
    /// One name of `options.files` (`NAME_MAX`).
    pub const FILE_NAME: usize = 255;
}

/// D-Bus `(sa(us))`: (user-visible name, [(0 = glob | 1 = MIME type, pattern)]).
pub type Filter = (String, Vec<(u32, String)>);
/// D-Bus `(ssa(ss)s)`: (id, label, [(option id, option label)], initial option id or "").
///
/// An empty option list makes a boolean checkbox, whose initial value is `"true"`, `"false"`
/// or `""`.
pub type Choice = (String, String, Vec<(String, String)>, String);

/// The impl method the request stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    OpenFile,
    SaveFile,
    SaveFiles,
}

impl RequestKind {
    /// The name on the wire, for log lines.
    pub fn as_str(&self) -> &'static str {
        match self {
            RequestKind::OpenFile => "open_file",
            RequestKind::SaveFile => "save_file",
            RequestKind::SaveFiles => "save_files",
        }
    }
}

/// A D-Bus `ay` path or file name without its trailing NUL: a JSON string when the bytes are
/// UTF-8, else a JSON array of byte values. Reads from either form.
///
/// Paths are bytes on Linux, and a file name that is not UTF-8 must still reach the dialog and
/// come back as the same file, so nothing here goes through `String` lossily.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FsPath {
    Utf8(String),
    Bytes(Vec<u8>),
}

impl FsPath {
    /// The value of a D-Bus `ay`: one trailing NUL stripped (the frontend's
    /// `g_variant_new_bytestring` adds it), a string when the rest is UTF-8.
    pub fn from_dbus(mut bytes: Vec<u8>) -> FsPath {
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        FsPath::from_bytes(bytes)
    }

    /// `bytes` as they are: a string when they are UTF-8.
    pub fn from_bytes(bytes: Vec<u8>) -> FsPath {
        match String::from_utf8(bytes) {
            Ok(text) => FsPath::Utf8(text),
            Err(err) => FsPath::Bytes(err.into_bytes()),
        }
    }

    /// The raw bytes, whichever form.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            FsPath::Utf8(text) => text.as_bytes(),
            FsPath::Bytes(bytes) => bytes,
        }
    }

    /// The path, losslessly.
    pub fn to_os_string(&self) -> OsString {
        OsString::from_vec(self.as_bytes().to_vec())
    }

    /// The path, borrowed.
    pub fn as_path(&self) -> &Path {
        Path::new(OsStr::from_bytes(self.as_bytes()))
    }
}

/// The D-Bus options, under their D-Bus names. Every key is optional; which methods use which
/// is in the contract (§4.2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// The accept button's label, GTK mnemonic `_` included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accept_label: Option<String>,
    /// Informational: Skarn makes the dialog modal (absent means `true`, the D-Bus default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modal: Option<bool>,
    /// open_file: several files may be chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiple: Option<bool>,
    /// open_file: choose folders instead of files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<bool>,
    /// open_file, save_file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<Filter>>,
    /// open_file, save_file: with non-empty `filters` one of them, else a filter that applies
    /// unconditionally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_filter: Option<Filter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<Choice>>,
    /// save_file: the suggested name (save_files ignores it, as GTK does).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_name: Option<String>,
    /// The folder to start in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_folder: Option<FsPath>,
    /// save_file: an existing file to save over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_file: Option<FsPath>,
    /// save_files: the names to save, in order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<FsPath>>,
}

/// What the portal adds from its side.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Context {
    /// The app id of the window `parent_window` names, from `skarn_portal_dialog_v1.parent`
    /// (X11: the WM_CLASS class). Keys the per-app memory when `app_id` is empty (host apps).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_app_id: Option<String>,
}

/// One FileChooser call, from the portal's `OpenFile`, `SaveFile` or `SaveFiles` arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Always [`IPC_VERSION`].
    pub version: u32,
    pub kind: RequestKind,
    /// The impl Request object path; for log lines only.
    #[serde(default)]
    pub handle: String,
    /// The requesting app, `""` for host (unsandboxed) apps; keys the per-app memory.
    #[serde(default)]
    pub app_id: String,
    /// For log lines only: Skarn already parents the dialog.
    #[serde(default)]
    pub parent_window: String,
    /// The window title; empty for the method's own ("Open File", "Select Folder", …).
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub options: Options,
    #[serde(default)]
    pub context: Context,
}

impl Request {
    /// A request of `kind` with nothing else set.
    pub fn new(kind: RequestKind) -> Request {
        Request {
            version: IPC_VERSION,
            kind,
            handle: String::new(),
            app_id: String::new(),
            parent_window: String::new(),
            title: String::new(),
            options: Options::default(),
            context: Context::default(),
        }
    }

    /// Reads a request from `reader` to its end, at most [`MAX_REQUEST_BYTES`], and parses it
    /// ([`Request::from_json`]).
    pub fn read_from(reader: impl Read) -> Result<Request, RequestError> {
        let mut json = Vec::new();
        reader
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_to_end(&mut json)
            .map_err(RequestError::Read)?;
        if json.len() > MAX_REQUEST_BYTES {
            return Err(RequestError::TooLarge);
        }
        Request::from_json(&json)
    }

    /// Parses a request, any JSON formatting.
    ///
    /// The version is read first, on its own, so a request of another version is refused as
    /// such rather than with whatever part of its schema this one does not know.
    pub fn from_json(json: &[u8]) -> Result<Request, RequestError> {
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }

        let Version { version } = serde_json::from_slice(json).map_err(RequestError::Json)?;
        if version != IPC_VERSION {
            return Err(RequestError::Version(version));
        }
        serde_json::from_slice(json).map_err(RequestError::Json)
    }

    /// The compact JSON line the portal writes, `\n` included.
    pub fn to_json_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a request always serialises");
        line.push('\n');
        line
    }

    /// Bounds everything that came from the requesting application (contract §4.2). Every
    /// change is reported; the only fatal case is a `files` name that cannot be made plain.
    ///
    /// * Display strings (the title, the accept label, filter names, choice and option
    ///   labels): C0 and C1 controls and the bidi embeddings, overrides and isolates
    ///   (U+202A–202E, U+2066–2069) become U+FFFD, so an application cannot make a label read
    ///   differently from what it says; then they are cut to their limit at a character
    ///   boundary.
    /// * Lists (filters, patterns, choices, options, `files`) lose the entries beyond their
    ///   limits.
    /// * A pattern that is empty, longer than [`limits::PATTERN`] or of an unknown kind is
    ///   dropped: cut, it would match other files. So is a `current_folder` or `current_file`
    ///   longer than [`limits::PATH`] or containing a NUL: no file has such a path.
    /// * Ids, option ids, patterns and names are never rewritten for display. `current_name` is
    ///   cut to [`limits::CURRENT_NAME`]. A `files` name containing `/`, or equal to `.` or
    ///   `..`, becomes its last component; one without a last component, empty or containing a
    ///   NUL fails the whole request ([`RequestError::InvalidFileName`]). Names are cut to
    ///   [`limits::FILE_NAME`].
    ///
    /// Filters and `current_filter` go through the same rules, so a `current_filter` that
    /// equalled one of the filters still does. A filter the rules changed is no longer the
    /// tuple the portal sent, and the portal leaves `current_filter` out of its reply when the
    /// dialog returns it (§4.4).
    pub fn sanitize(mut self) -> Result<(Request, Vec<Warning>), RequestError> {
        let mut warnings = Vec::new();
        let out = &mut warnings;
        display_string(&mut self.title, limits::TITLE, || "title".into(), out);

        let options = &mut self.options;
        if let Some(label) = &mut options.accept_label {
            display_string(label, limits::ACCEPT_LABEL, || "options.accept_label".into(), out);
        }
        if let Some(filters) = &mut options.filters {
            cap_list(filters, limits::FILTERS, || "options.filters".into(), out);
            for (i, filter) in filters.iter_mut().enumerate() {
                sanitize_filter(filter, || format!("options.filters[{i}]"), out);
            }
        }
        if let Some(filter) = &mut options.current_filter {
            sanitize_filter(filter, || "options.current_filter".into(), out);
        }
        if let Some(choices) = &mut options.choices {
            cap_list(choices, limits::CHOICES, || "options.choices".into(), out);
            for (i, (_id, label, choice_options, _initial)) in choices.iter_mut().enumerate() {
                display_string(label, limits::LABEL, || format!("options.choices[{i}] label"), out);
                cap_list(
                    choice_options,
                    limits::CHOICE_OPTIONS,
                    || format!("options.choices[{i}] options"),
                    out,
                );
                for (j, (_id, label)) in choice_options.iter_mut().enumerate() {
                    display_string(
                        label,
                        limits::LABEL,
                        || format!("options.choices[{i}] option {j} label"),
                        out,
                    );
                }
            }
        }
        if let Some(name) = &mut options.current_name {
            if truncate(name, limits::CURRENT_NAME) {
                out.push(Warning::new(
                    "options.current_name",
                    format!("cut to {} bytes", limits::CURRENT_NAME),
                ));
            }
        }
        sanitize_path(&mut options.current_folder, "options.current_folder", out);
        sanitize_path(&mut options.current_file, "options.current_file", out);
        if let Some(files) = &mut options.files {
            cap_list(files, limits::FILES, || "options.files".into(), out);
            for (i, name) in files.iter_mut().enumerate() {
                sanitize_file_name(name, || format!("options.files[{i}]"), out)?;
            }
        }
        Ok((self, warnings))
    }
}

/// The answer, written as one line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Always [`IPC_VERSION`].
    pub version: u32,
    /// The D-Bus `u`: [`Response::SUCCESS`], [`Response::CANCELLED`] or [`Response::OTHER`].
    pub response: u32,
    /// Only for a success.
    #[serde(default, skip_serializing_if = "Results::is_empty")]
    pub results: Results,
    /// Only for [`Response::OTHER`]: what went wrong, for the portal's log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    /// The user chose.
    pub const SUCCESS: u32 = 0;
    /// The user cancelled.
    pub const CANCELLED: u32 = 1;
    /// The interaction ended some other way: an error.
    pub const OTHER: u32 = 2;

    /// A success with `results`.
    pub fn success(results: Results) -> Response {
        Response {
            version: IPC_VERSION,
            response: Response::SUCCESS,
            results,
            error: None,
        }
    }

    /// The user cancelled.
    pub fn cancelled() -> Response {
        Response {
            version: IPC_VERSION,
            response: Response::CANCELLED,
            results: Results::default(),
            error: None,
        }
    }

    /// Anything else, with the reason for the log.
    pub fn error(message: impl Into<String>) -> Response {
        Response {
            version: IPC_VERSION,
            response: Response::OTHER,
            results: Results::default(),
            error: Some(message.into()),
        }
    }

    /// Parses a response line (the `\n` may be there or not).
    pub fn from_json(json: &[u8]) -> Result<Response, serde_json::Error> {
        serde_json::from_slice(json)
    }

    /// The compact JSON line, `\n` included.
    pub fn to_json_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a response always serialises");
        line.push('\n');
        line
    }

    /// Writes the line with one `write_all` and flushes, so a reader never sees half of it
    /// before the rest is on its way.
    pub fn write_line(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(self.to_json_line().as_bytes())?;
        out.flush()
    }
}

/// The results of a success, under their D-Bus names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Results {
    /// `file://` URIs ([`crate::uri::file_uri`]): open_file 1..n (exactly 1 unless `multiple`),
    /// save_file exactly 1, save_files one per `files` name, in order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uris: Option<Vec<String>>,
    /// `[id, value]` for every requested choice, in request order; the value is an option id,
    /// or `"true"`/`"false"` for a checkbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<Vec<(String, String)>>,
    /// The selected filter, as received; present iff the request had `filters` or a
    /// `current_filter`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_filter: Option<Filter>,
    /// open_file only: always `true` (no read-only option, D46).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writable: Option<bool>,
}

impl Results {
    /// Whether no key is set.
    pub fn is_empty(&self) -> bool {
        *self == Results::default()
    }
}

/// Why a request was refused: the chooser answers [`Response::OTHER`] with this text and exits
/// with status 1.
#[derive(Debug)]
pub enum RequestError {
    /// The request could not be read.
    Read(io::Error),
    /// The request is longer than [`MAX_REQUEST_BYTES`].
    TooLarge,
    /// Not JSON, or not this schema.
    Json(serde_json::Error),
    /// A version other than [`IPC_VERSION`].
    Version(u32),
    /// A `files` name without a usable last component ([`Request::sanitize`]).
    InvalidFileName,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestError::Read(err) => write!(f, "cannot read the request: {err}"),
            RequestError::TooLarge => write!(f, "request larger than {} MiB", MAX_REQUEST_BYTES >> 20),
            RequestError::Json(err) => write!(f, "invalid request: {err}"),
            RequestError::Version(version) => {
                write!(
                    f,
                    "unsupported IPC version {version} (this chooser speaks {IPC_VERSION})"
                )
            }
            RequestError::InvalidFileName => write!(f, "invalid file name"),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RequestError::Read(err) => Some(err),
            RequestError::Json(err) => Some(err),
            _ => None,
        }
    }
}

/// Something [`Request::sanitize`] changed, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// Which value, e.g. `options.filters[2] name`.
    pub field: String,
    /// What was done to it.
    pub change: String,
}

impl Warning {
    fn new(field: impl Into<String>, change: impl Into<String>) -> Warning {
        Warning {
            field: field.into(),
            change: change.into(),
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.change)
    }
}

/// Whether `c` must not reach the screen: a C0 or C1 control (DEL included), or a bidi
/// embedding, override or isolate, which would make text display in another order than it
/// reads (U+202E before "fdp.exe" shows "exe.pdf").
fn is_unsafe_for_display(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Cuts `text` to at most `limit` bytes, at a character boundary; whether it was longer.
fn truncate(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Neutralises the controls and bidi characters of a display string, then cuts it to `limit`
/// bytes (after the replacement, which makes one-byte controls three-byte U+FFFDs).
fn display_string(text: &mut String, limit: usize, field: impl Fn() -> String, out: &mut Vec<Warning>) {
    if text.chars().any(is_unsafe_for_display) {
        *text = text.replace(is_unsafe_for_display, "\u{FFFD}");
        out.push(Warning::new(field(), "control or bidi characters replaced"));
    }
    if truncate(text, limit) {
        out.push(Warning::new(field(), format!("cut to {limit} bytes")));
    }
}

/// Drops the entries of `list` beyond the first `limit`.
fn cap_list<T>(list: &mut Vec<T>, limit: usize, field: impl Fn() -> String, out: &mut Vec<Warning>) {
    if list.len() > limit {
        out.push(Warning::new(
            field(),
            format!("{} entries beyond the first {limit} dropped", list.len() - limit),
        ));
        list.truncate(limit);
    }
}

fn sanitize_filter(filter: &mut Filter, field: impl Fn() -> String, out: &mut Vec<Warning>) {
    let (name, patterns) = filter;
    display_string(name, limits::FILTER_NAME, || format!("{} name", field()), out);
    let before = patterns.len();
    patterns.retain(|(kind, pattern)| matches!(kind, 0 | 1) && !pattern.is_empty() && pattern.len() <= limits::PATTERN);
    if patterns.len() < before {
        out.push(Warning::new(
            field(),
            format!(
                "{} empty, over-long or unknown patterns dropped",
                before - patterns.len()
            ),
        ));
    }
    cap_list(patterns, limits::PATTERNS, || format!("{} patterns", field()), out);
}

/// Drops a path that is longer than `PATH_MAX` or contains a NUL: cut, it would name another
/// file, and no file has such a path.
fn sanitize_path(path: &mut Option<FsPath>, field: &str, out: &mut Vec<Warning>) {
    let problem = match path.as_ref().map(FsPath::as_bytes) {
        Some(bytes) if bytes.len() > limits::PATH => format!("dropped: longer than {} bytes", limits::PATH),
        Some(bytes) if bytes.contains(&0) => "dropped: contains a NUL byte".to_owned(),
        _ => return,
    };
    *path = None;
    out.push(Warning::new(field, problem));
}

/// Reduces a `files` entry to a plain name ([`Request::sanitize`]).
fn sanitize_file_name(
    name: &mut FsPath,
    field: impl Fn() -> String,
    out: &mut Vec<Warning>,
) -> Result<(), RequestError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(RequestError::InvalidFileName);
    }
    if bytes.contains(&b'/') || bytes == b"." || bytes == b".." {
        // `Path::file_name` is the last normal component: none for `.`, `..`, `/` or `a/..`.
        let last = name.as_path().file_name().ok_or(RequestError::InvalidFileName)?;
        *name = FsPath::from_bytes(last.as_bytes().to_vec());
        out.push(Warning::new(
            field(),
            "not a plain name, replaced by its last component",
        ));
    }
    if name.as_bytes().len() > limits::FILE_NAME {
        *name = match std::mem::replace(name, FsPath::Bytes(Vec::new())) {
            FsPath::Utf8(mut text) => {
                truncate(&mut text, limits::FILE_NAME);
                FsPath::Utf8(text)
            }
            FsPath::Bytes(mut bytes) => {
                bytes.truncate(limits::FILE_NAME);
                FsPath::from_bytes(bytes)
            }
        };
        out.push(Warning::new(field(), format!("cut to {} bytes", limits::FILE_NAME)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Request {
        Request::from_json(json.as_bytes()).unwrap_or_else(|err| panic!("{json}: {err}"))
    }

    fn sanitized(request: Request) -> (Request, Vec<Warning>) {
        request.sanitize().expect("the request is valid")
    }

    fn fields(warnings: &[Warning]) -> Vec<&str> {
        warnings.iter().map(|warning| warning.field.as_str()).collect()
    }

    #[test]
    fn fs_paths_are_strings_or_bytes() {
        let path: FsPath = serde_json::from_str(r#""/home/u""#).unwrap();
        assert_eq!(path, FsPath::Utf8("/home/u".into()));
        let name: FsPath = serde_json::from_str("[100,97,116,97,255,46,98,105,110]").unwrap();
        assert_eq!(name, FsPath::Bytes(b"data\xff.bin".to_vec()));
        assert_eq!(
            serde_json::to_string(&name).unwrap(),
            "[100,97,116,97,255,46,98,105,110]"
        );
        assert_eq!(serde_json::to_string(&path).unwrap(), r#""/home/u""#);
        assert_eq!(name.to_os_string().as_bytes(), b"data\xff.bin");
        assert_eq!(name.as_path().as_os_str().as_bytes(), b"data\xff.bin");

        assert!(serde_json::from_str::<FsPath>("[256]").is_err());
        assert!(serde_json::from_str::<FsPath>("[-1]").is_err());
        assert!(serde_json::from_str::<FsPath>("7").is_err());
    }

    #[test]
    fn from_dbus_strips_exactly_one_nul() {
        assert_eq!(FsPath::from_dbus(b"/tmp\0".to_vec()), FsPath::Utf8("/tmp".into()));
        assert_eq!(FsPath::from_dbus(b"/tmp".to_vec()), FsPath::Utf8("/tmp".into()));
        assert_eq!(FsPath::from_dbus(b"/tmp\0\0".to_vec()), FsPath::Utf8("/tmp\0".into()));
        assert_eq!(FsPath::from_dbus(b"a\xff\0".to_vec()), FsPath::Bytes(b"a\xff".to_vec()));
        assert_eq!(FsPath::from_dbus(vec![0]), FsPath::Utf8(String::new()));
        assert_eq!(FsPath::from_dbus(Vec::new()), FsPath::Utf8(String::new()));
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let request = parse(
            r#"{"version":1,"kind":"save_file","future":[1,2],"options":{"current_name":"a.txt","sparkle":true},
                "context":{"parent_app_id":"org.example","window_colour":"red"}}"#,
        );
        assert_eq!(request.options.current_name.as_deref(), Some("a.txt"));
        assert_eq!(request.context.parent_app_id.as_deref(), Some("org.example"));

        let response =
            Response::from_json(br#"{"version":1,"response":0,"results":{"uris":["file:///a"],"new":1},"extra":{}}"#)
                .unwrap();
        assert_eq!(response.results.uris, Some(vec!["file:///a".into()]));
    }

    #[test]
    fn the_version_is_checked_first() {
        let err = Request::from_json(br#"{"version":2,"kind":"open_file"}"#).unwrap_err();
        assert!(matches!(err, RequestError::Version(2)), "{err}");
        // A later version's kinds and types are no concern of this one.
        let err = Request::from_json(br#"{"version":2,"kind":"open_uri","title":7}"#).unwrap_err();
        assert!(matches!(err, RequestError::Version(2)), "{err}");
        assert_eq!(err.to_string(), "unsupported IPC version 2 (this chooser speaks 1)");

        let err = Request::from_json(br#"{"kind":"open_file"}"#).unwrap_err();
        assert!(
            err.to_string().starts_with("invalid request: missing field `version`"),
            "{err}"
        );
        let err = Request::from_json(br#"{"version":1}"#).unwrap_err();
        assert!(
            err.to_string().starts_with("invalid request: missing field `kind`"),
            "{err}"
        );
        let err = Request::from_json(br#"{"version":1,"kind":"open_file","options":{"multiple":"yes"}}"#).unwrap_err();
        assert!(matches!(err, RequestError::Json(_)), "{err}");
        let err = Request::from_json(b"\xff\xfe").unwrap_err();
        assert!(matches!(err, RequestError::Json(_)), "{err}");
    }

    #[test]
    fn reading_stops_after_the_limit() {
        // Padding up to exactly the limit still parses.
        let head = br#"{"version":1,"kind":"open_file"}"#;
        let mut json = head.to_vec();
        json.resize(MAX_REQUEST_BYTES, b' ');
        assert_eq!(
            Request::read_from(json.as_slice()).unwrap(),
            Request::new(RequestKind::OpenFile)
        );

        json.push(b' ');
        let err = Request::read_from(json.as_slice()).unwrap_err();
        assert!(matches!(err, RequestError::TooLarge), "{err}");
        // An endless stdin is not read to its end.
        let err = Request::read_from(io::repeat(b' ')).unwrap_err();
        assert!(matches!(err, RequestError::TooLarge), "{err}");
    }

    #[test]
    fn absent_values_are_left_out() {
        let mut request = Request::new(RequestKind::SaveFiles);
        request.options.current_folder = Some(FsPath::Utf8("/tmp".into()));
        assert_eq!(
            request.to_json_line(),
            "{\"version\":1,\"kind\":\"save_files\",\"handle\":\"\",\"app_id\":\"\",\"parent_window\":\"\",\"title\":\"\",\
             \"options\":{\"current_folder\":\"/tmp\"},\"context\":{}}\n"
        );
        assert_eq!(Response::cancelled().to_json_line(), "{\"version\":1,\"response\":1}\n");
        assert_eq!(
            Response::error("no").to_json_line(),
            "{\"version\":1,\"response\":2,\"error\":\"no\"}\n"
        );
        // An empty list is a value, not an absence.
        let results = Results {
            uris: Some(Vec::new()),
            ..Results::default()
        };
        assert!(!results.is_empty());
        assert_eq!(
            Response::success(results).to_json_line(),
            "{\"version\":1,\"response\":0,\"results\":{\"uris\":[]}}\n"
        );
    }

    #[test]
    fn write_line_writes_one_line() {
        let mut out = Vec::new();
        Response::cancelled().write_line(&mut out).unwrap();
        assert_eq!(out, b"{\"version\":1,\"response\":1}\n");
    }

    #[test]
    fn a_clean_request_passes_unchanged() {
        let request = parse(
            r#"{"version":1,"kind":"open_file","title":"Open Images","options":{"accept_label":"_Open",
                "filters":[["Images",[[0,"*.png"],[1,"image/*"]]],["All files",[[0,"*"]]]],
                "current_filter":["Images",[[0,"*.png"],[1,"image/*"]]],
                "choices":[["encoding","Encoding",[["utf8","Unicode (UTF-8)"]],"utf8"],["reencode","Reencode",[],"false"]],
                "current_folder":"/tmp","current_name":"x.png"}}"#,
        );
        let (clean, warnings) = sanitized(request.clone());
        assert_eq!(clean, request);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn the_selected_filter_comes_back_as_received() {
        let json = r#"["Images",[[0,"*.png"],[0,"*.[jJ][pP][gG]"],[1,"image/*"]]]"#;
        let mut request = Request::new(RequestKind::OpenFile);
        let filter: Filter = serde_json::from_str(json).unwrap();
        request.options.filters = Some(vec![filter.clone()]);
        request.options.current_filter = Some(filter);
        let (request, _) = sanitized(request);

        let results = Results {
            current_filter: request.options.current_filter.clone(),
            ..Results::default()
        };
        let line = Response::success(results).to_json_line();
        assert_eq!(
            line,
            format!("{{\"version\":1,\"response\":0,\"results\":{{\"current_filter\":{json}}}}}\n")
        );
        assert_eq!(
            request.options.current_filter.as_ref(),
            request.options.filters.as_ref().unwrap().first()
        );
    }

    #[test]
    fn display_strings_lose_controls_and_bidi_overrides() {
        let mut request = Request::new(RequestKind::SaveFile);
        request.title = "Save\n\u{202E}fdp.exe\u{2069}\u{7f}\u{85}".into();
        request.options.accept_label = Some("_Save\t".into());
        request.options.filters = Some(vec![("Te\u{2066}xt".into(), vec![(0, "*.txt".into())])]);
        request.options.choices = Some(vec![(
            "id\n".into(),
            "La\u{1b}bel".into(),
            vec![("opt\u{202A}".into(), "Op\u{0}tion".into())],
            "opt\u{202A}".into(),
        )]);
        request.options.current_name = Some("new\u{202E}.txt".into());
        let (request, warnings) = sanitized(request);

        assert_eq!(request.title, "Save\u{FFFD}\u{FFFD}fdp.exe\u{FFFD}\u{FFFD}\u{FFFD}");
        assert_eq!(request.options.accept_label.as_deref(), Some("_Save\u{FFFD}"));
        assert_eq!(request.options.filters.unwrap()[0].0, "Te\u{FFFD}xt");
        let choices = request.options.choices.unwrap();
        let (id, label, options, initial) = &choices[0];
        assert_eq!(label, "La\u{FFFD}bel");
        assert_eq!(options[0].1, "Op\u{FFFD}tion");
        // Ids and names are matched and returned, never rewritten.
        assert_eq!(id, "id\n");
        assert_eq!(options[0].0, "opt\u{202A}");
        assert_eq!(initial, "opt\u{202A}");
        assert_eq!(request.options.current_name.as_deref(), Some("new\u{202E}.txt"));
        assert_eq!(
            fields(&warnings),
            [
                "title",
                "options.accept_label",
                "options.filters[0] name",
                "options.choices[0] label",
                "options.choices[0] option 0 label",
            ]
        );
    }

    #[test]
    fn strings_are_cut_at_character_boundaries() {
        let mut request = Request::new(RequestKind::SaveFile);
        // 'é' is two bytes: 513 bytes of title end in the middle of one.
        request.title = format!("a{}", "é".repeat(256));
        request.options.accept_label = Some("x".repeat(200));
        request.options.current_name = Some("€".repeat(400));
        request.options.filters = Some(vec![("n".repeat(300), vec![(0, "*".into())])]);
        let (request, warnings) = sanitized(request);

        assert_eq!(request.title, format!("a{}", "é".repeat(255)));
        assert_eq!(request.title.len(), 511);
        assert_eq!(request.options.accept_label.unwrap().len(), limits::ACCEPT_LABEL);
        // '€' is three bytes: 1024 is not a multiple of three.
        assert_eq!(request.options.current_name.unwrap(), "€".repeat(341));
        assert_eq!(request.options.filters.unwrap()[0].0.len(), limits::FILTER_NAME);
        assert!(
            warnings.iter().all(|warning| warning.change.starts_with("cut to")),
            "{warnings:?}"
        );
        assert_eq!(warnings.len(), 4);
    }

    #[test]
    fn a_label_is_cut_after_its_controls_are_replaced() {
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.accept_label = Some("\u{1}".repeat(100));
        let (request, _) = sanitized(request);
        // 100 controls became 300 bytes of U+FFFD, cut to 42 whole characters.
        assert_eq!(request.options.accept_label.unwrap(), "\u{FFFD}".repeat(42));
    }

    #[test]
    fn lists_are_capped() {
        let pattern = |i: usize| (0, format!("*.{i}"));
        let mut request = Request::new(RequestKind::OpenFile);
        request.options.filters = Some(
            (0..200)
                .map(|i| (format!("F{i}"), (0..300).map(pattern).collect()))
                .collect(),
        );
        request.options.choices = Some(
            (0..40)
                .map(|i| {
                    (
                        format!("c{i}"),
                        "C".into(),
                        (0..300).map(|j| (format!("o{j}"), "O".into())).collect(),
                        "".into(),
                    )
                })
                .collect(),
        );
        let (request, warnings) = sanitized(request);

        let filters = request.options.filters.unwrap();
        assert_eq!(filters.len(), limits::FILTERS);
        assert!(filters.iter().all(|(_, patterns)| patterns.len() == limits::PATTERNS));
        assert_eq!(filters[0].1.last(), Some(&pattern(limits::PATTERNS - 1)));
        let choices = request.options.choices.unwrap();
        assert_eq!(choices.len(), limits::CHOICES);
        assert!(choices.iter().all(|choice| choice.2.len() == limits::CHOICE_OPTIONS));
        assert_eq!(choices.last().unwrap().0, "c31");
        assert_eq!(
            warnings[0],
            Warning::new("options.filters", "72 entries beyond the first 128 dropped")
        );
        assert_eq!(warnings.len(), 1 + limits::FILTERS + 1 + limits::CHOICES);
    }

    #[test]
    fn broken_patterns_are_dropped() {
        let mut request = Request::new(RequestKind::SaveFile);
        let patterns = vec![
            (0, "*.txt".to_owned()),
            (0, String::new()),
            (2, "*.odt".to_owned()),
            (1, "text/*".to_owned()),
            (0, "x".repeat(limits::PATTERN + 1)),
            (0, "y".repeat(limits::PATTERN)),
        ];
        request.options.filters = Some(vec![("Text".into(), patterns.clone())]);
        request.options.current_filter = Some(("Text".into(), patterns));
        let (request, warnings) = sanitized(request);

        let kept = vec![
            (0, "*.txt".to_owned()),
            (1, "text/*".to_owned()),
            (0, "y".repeat(limits::PATTERN)),
        ];
        assert_eq!(request.options.filters.unwrap()[0].1, kept);
        // The same rules keep the current filter equal to its entry of `filters`.
        assert_eq!(request.options.current_filter.unwrap().1, kept);
        assert_eq!(
            warnings,
            [
                Warning::new("options.filters[0]", "3 empty, over-long or unknown patterns dropped"),
                Warning::new(
                    "options.current_filter",
                    "3 empty, over-long or unknown patterns dropped"
                ),
            ]
        );
    }

    #[test]
    fn impossible_paths_are_dropped() {
        let mut request = Request::new(RequestKind::SaveFile);
        request.options.current_folder = Some(FsPath::Utf8(format!("/{}", "d".repeat(limits::PATH))));
        request.options.current_file = Some(FsPath::Bytes(b"/tmp/a\0b".to_vec()));
        let (request, warnings) = sanitized(request);
        assert_eq!(request.options.current_folder, None);
        assert_eq!(request.options.current_file, None);
        assert_eq!(fields(&warnings), ["options.current_folder", "options.current_file"]);

        let mut request = Request::new(RequestKind::SaveFile);
        let longest = FsPath::Utf8(format!("/{}", "d".repeat(limits::PATH - 1)));
        request.options.current_folder = Some(longest.clone());
        let (request, warnings) = sanitized(request);
        assert_eq!(request.options.current_folder, Some(longest));
        assert!(warnings.is_empty());
    }

    #[test]
    fn file_names_become_plain_names() {
        let names = |names: &[&[u8]]| {
            let mut request = Request::new(RequestKind::SaveFiles);
            request.options.files = Some(names.iter().map(|name| FsPath::from_bytes(name.to_vec())).collect());
            request
                .sanitize()
                .map(|(request, warnings)| (request.options.files.unwrap(), warnings.len()))
        };
        let (files, warnings) = names(&[b"report.pdf", b"../../.bashrc", b"a/b\xff", b"dir/", b"a/.", b"\n"]).unwrap();
        assert_eq!(
            files,
            [
                FsPath::Utf8("report.pdf".into()),
                FsPath::Utf8(".bashrc".into()),
                FsPath::Bytes(b"b\xff".to_vec()),
                FsPath::Utf8("dir".into()),
                FsPath::Utf8("a".into()),
                // Names are never rewritten for display.
                FsPath::Utf8("\n".into()),
            ]
        );
        assert_eq!(warnings, 4);

        let bad_names: [&[u8]; 6] = [b".", b"..", b"/", b"a/..", b"", b"a\0b"];
        for bad in bad_names {
            let err = names(&[b"ok", bad]).unwrap_err();
            assert!(
                matches!(err, RequestError::InvalidFileName),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
            assert_eq!(err.to_string(), "invalid file name");
        }
    }

    #[test]
    fn file_names_and_their_number_are_bounded() {
        let mut request = Request::new(RequestKind::SaveFiles);
        let mut files: Vec<FsPath> = (0..limits::FILES + 5)
            .map(|i| FsPath::Utf8(format!("{i}.txt")))
            .collect();
        files[0] = FsPath::Utf8("é".repeat(200));
        let mut long_bytes = vec![b'b'; 300];
        long_bytes[299] = 0xff;
        files[1] = FsPath::Bytes(long_bytes);
        request.options.files = Some(files);
        let (request, warnings) = sanitized(request);

        let files = request.options.files.unwrap();
        assert_eq!(files.len(), limits::FILES);
        assert_eq!(files[0], FsPath::Utf8("é".repeat(127)));
        // Cut before its one invalid byte, the name is UTF-8 again.
        assert_eq!(files[1], FsPath::Utf8("b".repeat(limits::FILE_NAME)));
        assert_eq!(files[2], FsPath::Utf8("2.txt".into()));
        assert_eq!(
            fields(&warnings),
            ["options.files", "options.files[0]", "options.files[1]"]
        );
    }
}
