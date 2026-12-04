//! Every method (02 §8): its params, its reply, and the class a peer needs to call it.
//!
//! [`Request`] is the server's view: one variant per method holding its params. Rust clients use
//! the [`Method`] trait, which ties a params type to its wire name and reply type. Params types are
//! strict (`deny_unknown_fields`, 02 §5: Skarn rejects unknown request fields); reply types are
//! lenient (`#[serde(default)]`, unknown fields ignored), so an older client reads a newer Skarn.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::action::{Action, ActionReply, ShotTarget};
use crate::class::{Class, ClassSet};
use crate::error::{ErrorBody, ErrorCode};
use crate::event::Topic;
use crate::model::{
    Bind, BindOn, BindSource, CaptureSession, ClipboardEntry, ClipboardKind, Color, ConfigInfo, Cursor, CursorTarget,
    Focus, IconSourceKind, InputDevice, Keyboard, Layer, Output, Permissions, ScreenshotInfo, SessionState, Version, Window, Workspace,
};
use crate::{BindId, OutputName, WindowId, WorkspaceId};

/// A method's params type: its wire name and reply type, for typed clients.
pub trait Method: Serialize {
    /// The wire name (`"windows"`, `"action"`, …).
    const NAME: &'static str;
    /// What `ok` holds.
    type Reply: Serialize + DeserializeOwned;
}

/// Declares the params structs of methods that take none: `{}` (or no `params` at all).
macro_rules! no_params {
    ($($(#[$meta:meta])* $name:ident),+ $(,)?) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
            #[serde(deny_unknown_fields)]
            pub struct $name {}
        )+
    };
}

no_params! {
    /// `clipboard-clear`: forget the whole history.
    ClipboardClearParams,
    /// `version`.
    VersionParams,
    /// `permissions`.
    PermissionsParams,
    /// `sync`: replies after the events of the turn in which it was read.
    SyncParams,
    /// `windows`.
    WindowsParams,
    /// `focused-window`.
    FocusedWindowParams,
    /// `outputs`.
    OutputsParams,
    /// `output-settings`: includes disabled connectors and an optimistic revision.
    OutputSettingsParams,
    /// `identify-outputs`: nonmodal labels for three seconds.
    IdentifyOutputsParams,
    /// `capture-chord`: capture one physical chord, bounded to ten seconds.
    CaptureChordParams,
    /// `focused-output`.
    FocusedOutputParams,
    /// `focus`.
    FocusParams,
    /// `keyboard`.
    KeyboardParams,
    /// `input-devices`.
    InputDevicesParams,
    /// `cursor`.
    CursorParams,
    /// `config`.
    ConfigParams,
    /// `capture-sessions`.
    CaptureSessionsParams,
    /// `session`.
    SessionParams,
    /// `pick-color`: the colour picker; the reply comes when the user picked or pressed Esc.
    PickColorParams,
    /// `pick-window`: a crosshair; a click picks a window, Esc cancels.
    PickWindowParams,
}

/// Result of a chord capture. A cancelled capture has neither chord nor clear.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureChordReply {
    pub chord: Option<String>,
    pub clear: bool,
    pub reason: String,
}

/// A physically connected monitor, including one disabled by configuration. Unknown hardware
/// capabilities are null until a backend can report them; absence never means support.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettings {
    pub name: String,
    pub current: Option<Output>,
    pub modes: Vec<crate::model::Mode>,
    pub hdr_capable: Option<bool>,
    pub vrr_capable: Option<bool>,
    /// Whether the driver has page flips that do not wait for the vertical blank.
    pub tearing_capable: Option<bool>,
    /// The output it shows now instead of being a screen of its own (`[outputs] mirror`): it is
    /// on, and `current` is null because it is in no layout.
    pub mirroring: Option<String>,
    pub edid_max_luminance: Option<f32>,
    pub edid_min_luminance: Option<f32>,
    pub edid_max_fall: Option<f32>,
    /// The resolved OutputConfig, using the config's key names.
    pub configuration: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSettingsReply {
    pub outputs: Vec<OutputSettings>,
    pub revision: String,
    pub config_reloads: u64,
}

/// A complete arrangement to try, bound to the configuration and hardware state the editor saw.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewOutputsParams {
    pub outputs: Vec<crate::action::ConfigureOutput>,
    pub revision: String,
    pub config_reloads: u64,
    pub candidate_sha256: String,
}

macro_rules! preview_params {
    ($($name:ident),+ $(,)?) => { $(
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name { pub lease: u64 }
    )+ };
}
preview_params!(KeepOutputPreviewParams, RevertOutputPreviewParams, OutputPreviewStatusParams);

/// State is applying, previewing, persisting, kept, reverted, superseded or failed. Remaining
/// time is server-monotonic; clients subtract transport time and never extend it locally.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputPreviewReply {
    pub lease: u64,
    pub state: String,
    pub remaining_ms: u64,
    pub message: String,
}

/// `hello`: optional; names the client in the log and checks the protocol major.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloParams {
    /// At most 64 bytes; used in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// With another major than Skarn's, the reply is `unsupported-version` and the connection
    /// is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_major: Option<u32>,
}

/// `subscribe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// `None`: every topic but `cursor` and `custom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<Topic>>,
    /// Send a snapshot of the newly added topics.
    #[serde(default = "yes")]
    pub snapshot: bool,
}

impl Default for SubscribeParams {
    fn default() -> SubscribeParams {
        SubscribeParams {
            topics: None,
            snapshot: true,
        }
    }
}

/// `unsubscribe`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeParams {
    /// `None`: every topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<Topic>>,
}

/// `batch`: actions run back to back in one dispatch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchParams {
    pub actions: Vec<Action>,
    /// Stop at the first error (later actions get no result).
    #[serde(default = "yes")]
    pub stop_on_error: bool,
}

impl Default for BatchParams {
    fn default() -> BatchParams {
        BatchParams {
            actions: Vec::new(),
            stop_on_error: true,
        }
    }
}

/// `window`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowParams {
    pub id: WindowId,
}

/// `window-at`: a hit test with Skarn's own pointer targeting.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowAtParams {
    /// Global logical.
    pub x: f64,
    pub y: f64,
}

/// `window-icon`: a PNG of the window's icon at a size (asynchronous).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowIconParams {
    pub id: WindowId,
    /// 8 … 1024.
    #[serde(default = "icon_size")]
    pub size: u32,
    /// 1 … 4.
    #[serde(default = "one")]
    pub scale: f64,
}

impl Default for WindowIconParams {
    fn default() -> WindowIconParams {
        WindowIconParams {
            id: WindowId::new(),
            size: icon_size(),
            scale: one(),
        }
    }
}

/// `workspaces`: optionally only those on one output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacesParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputName>,
}

/// `layers`: optionally only those on one output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayersParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputName>,
}

/// `workspace`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceParams {
    pub id: WorkspaceId,
}

/// `focused-workspace`: the active workspace of `output` (default: the focused output).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FocusedWorkspaceParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputName>,
}

/// `output`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputParams {
    pub name: OutputName,
}

/// `binds`: optionally only those of one source.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<BindSource>,
}

/// `config-get`: the effective config as JSON, or one dotted key of it
/// (`"general.repeat_rate"`, `"outputs.DP-1.scale"`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// `register-bind`: a runtime bind owned by this connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterBindParams {
    pub chord: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub on: BindOn,
}

/// `unregister-bind`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnregisterBindParams {
    pub id: BindId,
}

/// `clipboard-history`: the entries newest first, a page of those that match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardHistoryParams {
    /// 1 ... 500.
    #[serde(default = "history_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
    /// Only entries of this kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ClipboardKind>,
    /// Only entries whose text, file names and paths or application contain this (without regard
    /// to case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl ClipboardHistoryParams {
    /// The most entries a page holds.
    pub const MAX_LIMIT: u32 = 500;
    /// The longest `text` filter, in bytes.
    pub const MAX_TEXT: usize = 256;

    /// The rules the params' types cannot express, each an `invalid-params`.
    pub fn validate(&self) -> Result<(), ErrorBody> {
        let invalid = |message: &str, field: &str| {
            ErrorBody::new(ErrorCode::InvalidParams, message).with_data(json!({ "field": field }))
        };
        if self.limit == 0 || self.limit > Self::MAX_LIMIT {
            return Err(invalid("`limit` must be 1 ... 500", "params.limit"));
        }
        if self.text.as_ref().is_some_and(|text| text.len() > Self::MAX_TEXT) {
            return Err(invalid("`text` is at most 256 bytes", "params.text"));
        }
        Ok(())
    }
}

impl Default for ClipboardHistoryParams {
    fn default() -> ClipboardHistoryParams {
        ClipboardHistoryParams {
            limit: history_limit(),
            offset: 0,
            kind: None,
            text: None,
        }
    }
}

/// `clipboard-entry`: the content of one entry. Text comes in the reply; anything else (and text
/// too, with `fd`) is written to the file descriptor sent with the request line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardEntryParams {
    pub id: u64,
    /// The form to fetch, one of the reply's `mimes`; default: the entry's own `mime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// Write the content to the file descriptor sent with this request line.
    #[serde(default)]
    pub fd: bool,
}

impl ClipboardEntryParams {
    /// The most text a reply carries inline, in bytes: more needs `fd`.
    pub const INLINE_MAX: usize = 1 << 20;
}

/// `clipboard-copy`: put an entry back on the clipboard (it moves to the top of the history).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardCopyParams {
    pub id: u64,
}

/// `clipboard-delete`: remove one entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardDeleteParams {
    pub id: u64,
}

/// `clipboard-set`: put text on the clipboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardSetParams {
    pub text: String,
}

impl ClipboardSetParams {
    /// The most text `clipboard-set` takes, in bytes (a request line may be 64 KiB).
    pub const MAX_BYTES: usize = 48 << 10;
}

/// Where the `screenshot` method saves: `"none"`, `"config"` (the `[screenshot] path` template)
/// or `{"file": "/abs/path.png", "overwrite": false}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveTo {
    None,
    Config,
    File { file: String, overwrite: bool },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveFile {
    file: String,
    #[serde(default)]
    overwrite: bool,
}

impl Serialize for SaveTo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            SaveTo::None => serializer.serialize_str("none"),
            SaveTo::Config => serializer.serialize_str("config"),
            SaveTo::File { file, overwrite } => SaveFile {
                file: file.clone(),
                overwrite: *overwrite,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SaveTo {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<SaveTo, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(word) => match word.as_str() {
                "none" => Ok(SaveTo::None),
                "config" => Ok(SaveTo::Config),
                _ => Err(de::Error::custom(format!(
                    "unknown save `{word}`: expected \"none\", \"config\" or {{\"file\": …}}"
                ))),
            },
            object @ Value::Object(_) => {
                let SaveFile { file, overwrite } = SaveFile::deserialize(object).map_err(de::Error::custom)?;
                Ok(SaveTo::File { file, overwrite })
            }
            other => Err(de::Error::custom(format!(
                "expected \"none\", \"config\" or {{\"file\": …}}, found {other}"
            ))),
        }
    }
}

/// `screenshot` (02 §15.1, contract A17, A36): a still with explicit deliveries. The reply comes
/// after the image exists (the file renamed into place, the fd written and closed, the clipboard
/// offer in place).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    #[serde(default)]
    pub target: ShotTarget,
    /// With `focused-output`, `focused-window` or `all-outputs`: open the editor with that
    /// preselected.
    #[serde(default)]
    pub edit: bool,
    /// Paint the pointer; `None`: `[screenshot] cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<bool>,
    /// Window targets only: the frame (Skarn's titlebar and border) instead of the client area.
    #[serde(default)]
    pub decorations: bool,
    /// Leave the surfaces of the peer's own Wayland clients (same pid) out of output, region and
    /// all-outputs stills.
    #[serde(default)]
    pub hide_caller: bool,
    /// `None`: `"config"` without `fd`, `"none"` with it ([`ScreenshotParams::save_to`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<SaveTo>,
    /// Write the PNG to the file descriptor sent with this request line.
    #[serde(default)]
    pub fd: bool,
    /// Put the image on the clipboard (never forced).
    #[serde(default)]
    pub clipboard: bool,
    /// Show the screenshot tool's notification.
    #[serde(default)]
    pub notify: bool,
    /// Interactive target only: freeze the screen while selecting; `None`: config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<bool>,
}

impl ScreenshotParams {
    /// Longest `save.file` path, in bytes.
    pub const MAX_PATH: usize = 4096;

    /// The editor opens: the `interactive` target, or `edit` with a preselected target.
    pub fn interactive(&self) -> bool {
        self.target == ShotTarget::Interactive || self.edit
    }

    /// Where the image is saved, after the default.
    pub fn save_to(&self) -> SaveTo {
        match &self.save {
            Some(save) => save.clone(),
            None if self.fd => SaveTo::None,
            None => SaveTo::Config,
        }
    }

    /// The rules the params' types cannot express, each an `invalid-params` (03 §3.5).
    pub fn validate(&self) -> Result<(), ErrorBody> {
        let invalid = |message: &str, field: &str| {
            ErrorBody::new(ErrorCode::InvalidParams, message).with_data(json!({ "field": field }))
        };
        if self.edit && !self.target.editable() {
            return Err(invalid(
                "`edit` goes with the targets focused-output, focused-window and all-outputs only",
                "params.edit",
            ));
        }
        if self.decorations && !self.target.is_window() {
            return Err(invalid(
                "`decorations` goes with window targets only",
                "params.decorations",
            ));
        }
        if let SaveTo::File { file, .. } = self.save_to() {
            if !file.starts_with('/') || file.len() > Self::MAX_PATH || file.contains('\0') {
                return Err(invalid(
                    "`save.file` must be an absolute path of at most 4096 bytes without NUL",
                    "params.save.file",
                ));
            }
        }
        if !self.interactive() && self.save_to() == SaveTo::None && !self.fd && !self.clipboard {
            return Err(invalid(
                "nothing to deliver: save, fd and clipboard are all off",
                "params.save",
            ));
        }
        Ok(())
    }
}

fn yes() -> bool {
    true
}

fn history_limit() -> u32 {
    50
}

fn icon_size() -> u32 {
    48
}

fn one() -> f64 {
    1.0
}

// ---------------------------------------------------------------------------------------------
// Replies

/// An empty `ok` object.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyReply {}

/// `hello`: the version and this connection's permissions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HelloReply {
    #[serde(flatten)]
    pub version: Version,
    pub permissions: Permissions,
}

/// `sync`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncReply {
    pub seq: u64,
    pub time_ms: u64,
}

/// `subscribe`: every topic now subscribed, and the sequence number the snapshot is of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscribeReply {
    pub topics: Vec<Topic>,
    pub seq: u64,
}

/// `unsubscribe`: the topics still subscribed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnsubscribeReply {
    pub topics: Vec<Topic>,
}

/// One action's result in a batch: `{"ok": ActionReply}` or `{"error": ErrorBody}`. Short-lived
/// wire data, so the size of `ActionReply` is not worth a box.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum BatchResult {
    Ok(ActionReply),
    Error(ErrorBody),
}

/// `batch`: one result per action run (fewer than the actions after an error with
/// `stop_on_error`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchReply {
    pub results: Vec<BatchResult>,
}

/// `windows`, in `created_seq` order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowsReply {
    pub windows: Vec<Window>,
}

/// `window`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowReply {
    pub window: Window,
}

/// `focused-window`, `pick-window` (`null` when there is none, or the pick was cancelled).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaybeWindowReply {
    pub window: Option<Window>,
}

/// `window-at`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowAtReply {
    pub window: Option<Window>,
    pub layer: Option<Layer>,
    pub over: CursorTarget,
}

/// `window-icon`: a PNG in the icon cache; `path` is `null` (and the size 0) for a window
/// without an icon (source `none`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowIconReply {
    pub path: Option<String>,
    pub width: u32,
    pub height: u32,
    pub serial: u64,
    pub source: IconSourceKind,
}

/// `workspaces`: numbered by number, then special by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacesReply {
    pub workspaces: Vec<Workspace>,
}

/// `workspace`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceReply {
    pub workspace: Workspace,
}

/// `focused-workspace`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaybeWorkspaceReply {
    pub workspace: Option<Workspace>,
}

/// `outputs`, by position (x, then y).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputsReply {
    pub outputs: Vec<Output>,
}

/// `output`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputReply {
    pub output: Output,
}

/// `focused-output`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaybeOutputReply {
    pub output: Option<Output>,
}

/// `focus`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FocusReply {
    pub focus: Focus,
}

/// `layers`: bottom to top per output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayersReply {
    pub layers: Vec<Layer>,
}

/// `keyboard`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardReply {
    pub keyboard: Keyboard,
}

/// `input-devices`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputDevicesReply {
    pub devices: Vec<InputDevice>,
}

/// `cursor`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CursorReply {
    pub cursor: Cursor,
}

/// `binds`: config binds in match order, then client binds, then portal shortcuts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BindsReply {
    pub binds: Vec<Bind>,
}

/// `config`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigReply {
    pub config: ConfigInfo,
}

/// `config-get`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigGetReply {
    pub value: Value,
}

/// `capture-sessions`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureSessionsReply {
    pub sessions: Vec<CaptureSession>,
}

/// `session`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionReply {
    pub session: SessionState,
}

/// `screenshot`: the same object as `ActionReply.screenshot` (contract A17).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenshotReply {
    pub screenshot: ScreenshotInfo,
}

/// `pick-color`: `color` is `null` when the user pressed Esc.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PickColorReply {
    pub color: Option<Color>,
    pub output: Option<OutputName>,
    /// The picked spot, global logical.
    pub x: Option<f64>,
    pub y: Option<f64>,
}

/// `clipboard-history`: a page of entries, newest first, and how many entries match in all.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardHistoryReply {
    pub entries: Vec<ClipboardEntry>,
    pub total: u32,
    pub offset: u32,
}

/// `clipboard-entry`: the entry, the form fetched and the forms it has. `text` is the content of
/// a text form (not with `fd`); `bytes` is the size of the form.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardEntryReply {
    pub entry: ClipboardEntry,
    pub mime: String,
    pub mimes: Vec<String>,
    pub bytes: u64,
    pub text: Option<String>,
}

/// `register-bind`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BindReply {
    pub bind: Bind,
}

// ---------------------------------------------------------------------------------------------
// The request enum

macro_rules! requests {
    ($($(#[$meta:meta])* $variant:ident($params:ty) => $name:literal, $reply:ty;)+) => {
        /// A request, as the server sees it: the method and its params.
        #[derive(Clone, Debug, PartialEq)]
        pub enum Request {
            $($(#[$meta])* $variant($params),)+
        }

        impl Request {
            /// Every method name, in catalogue order.
            pub const METHODS: &'static [&'static str] = &[$($name),+];

            /// The method's wire name.
            pub fn method(&self) -> &'static str {
                match self {
                    $(Request::$variant(_) => $name,)+
                }
            }

            /// Builds a request from a method name and its params (absent: `{}`). An unknown method
            /// is `unknown-method`; params that do not deserialise are `invalid-params`, with the
            /// field in `data.field` when serde names it.
            pub fn from_parts(method: &str, params: Option<Value>) -> Result<Request, ErrorBody> {
                let params = params.unwrap_or_else(|| Value::Object(Map::new()));
                // Only `action` takes its bind syntax's string form; serde would also build
                // structs from arrays.
                let bind_syntax = method == "action" && params.is_string();
                if !params.is_object() && !bind_syntax && Request::METHODS.contains(&method) {
                    return Err(ErrorBody::new(ErrorCode::InvalidParams, "`params` must be an object"));
                }
                match method {
                    $($name => parse_params::<$params>(params).map(Request::$variant),)+
                    _ => Err(ErrorBody::new(ErrorCode::UnknownMethod, format!("unknown method `{method}`"))
                        .with_data(json!({ "method": method }))),
                }
            }

            /// The params as JSON.
            pub fn params(&self) -> Value {
                match self {
                    $(Request::$variant(params) => serde_json::to_value(params),)+
                }
                .expect("params always serialise")
            }
        }

        $(
            impl Method for $params {
                const NAME: &'static str = $name;
                type Reply = $reply;
            }
        )+
    };
}

requests! {
    Hello(HelloParams) => "hello", HelloReply;
    Version(VersionParams) => "version", Version;
    Permissions(PermissionsParams) => "permissions", Permissions;
    Sync(SyncParams) => "sync", SyncReply;
    Subscribe(SubscribeParams) => "subscribe", SubscribeReply;
    Unsubscribe(UnsubscribeParams) => "unsubscribe", UnsubscribeReply;
    /// The params are the action itself, in bind syntax.
    Action(Action) => "action", ActionReply;
    Batch(BatchParams) => "batch", BatchReply;
    Windows(WindowsParams) => "windows", WindowsReply;
    Window(WindowParams) => "window", WindowReply;
    FocusedWindow(FocusedWindowParams) => "focused-window", MaybeWindowReply;
    WindowAt(WindowAtParams) => "window-at", WindowAtReply;
    WindowIcon(WindowIconParams) => "window-icon", WindowIconReply;
    Workspaces(WorkspacesParams) => "workspaces", WorkspacesReply;
    Workspace(WorkspaceParams) => "workspace", WorkspaceReply;
    FocusedWorkspace(FocusedWorkspaceParams) => "focused-workspace", MaybeWorkspaceReply;
    Outputs(OutputsParams) => "outputs", OutputsReply;
    IdentifyOutputs(IdentifyOutputsParams) => "identify-outputs", EmptyReply;
    CaptureChord(CaptureChordParams) => "capture-chord", CaptureChordReply;
    OutputSettings(OutputSettingsParams) => "output-settings", OutputSettingsReply;
    PreviewOutputs(PreviewOutputsParams) => "preview-outputs", OutputPreviewReply;
    KeepOutputPreview(KeepOutputPreviewParams) => "keep-output-preview", OutputPreviewReply;
    RevertOutputPreview(RevertOutputPreviewParams) => "revert-output-preview", OutputPreviewReply;
    OutputPreviewStatus(OutputPreviewStatusParams) => "output-preview-status", OutputPreviewReply;
    Output(OutputParams) => "output", OutputReply;
    FocusedOutput(FocusedOutputParams) => "focused-output", MaybeOutputReply;
    Focus(FocusParams) => "focus", FocusReply;
    Layers(LayersParams) => "layers", LayersReply;
    Keyboard(KeyboardParams) => "keyboard", KeyboardReply;
    InputDevices(InputDevicesParams) => "input-devices", InputDevicesReply;
    Cursor(CursorParams) => "cursor", CursorReply;
    Binds(BindsParams) => "binds", BindsReply;
    Config(ConfigParams) => "config", ConfigReply;
    ConfigGet(ConfigGetParams) => "config-get", ConfigGetReply;
    CaptureSessions(CaptureSessionsParams) => "capture-sessions", CaptureSessionsReply;
    Session(SessionParams) => "session", SessionReply;
    Screenshot(ScreenshotParams) => "screenshot", ScreenshotReply;
    PickColor(PickColorParams) => "pick-color", PickColorReply;
    PickWindow(PickWindowParams) => "pick-window", MaybeWindowReply;
    RegisterBind(RegisterBindParams) => "register-bind", BindReply;
    UnregisterBind(UnregisterBindParams) => "unregister-bind", EmptyReply;
    ClipboardHistory(ClipboardHistoryParams) => "clipboard-history", ClipboardHistoryReply;
    ClipboardEntry(ClipboardEntryParams) => "clipboard-entry", ClipboardEntryReply;
    ClipboardCopy(ClipboardCopyParams) => "clipboard-copy", EmptyReply;
    ClipboardDelete(ClipboardDeleteParams) => "clipboard-delete", EmptyReply;
    ClipboardClear(ClipboardClearParams) => "clipboard-clear", EmptyReply;
    ClipboardSet(ClipboardSetParams) => "clipboard-set", EmptyReply;
}

impl Request {
    /// The method's own class (02 §8, §12.3): `None` for `hello`, `permissions`, `unsubscribe`
    /// and `sync`, which every admitted peer may use. `action` has its action's class. A `batch`
    /// needs the classes of all its actions and `subscribe` those of its topics: the server checks
    /// [`Request::classes`], which covers every method.
    pub fn class(&self) -> Option<Class> {
        match self {
            Request::Hello(_) | Request::Permissions(_) | Request::Unsubscribe(_) | Request::Sync(_) => None,
            Request::Action(action) => Some(action.class()),
            Request::Batch(_) => None,
            Request::Version(_)
            | Request::Subscribe(_)
            | Request::Windows(_)
            | Request::Window(_)
            | Request::FocusedWindow(_)
            | Request::WindowAt(_)
            | Request::WindowIcon(_)
            | Request::Workspaces(_)
            | Request::Workspace(_)
            | Request::FocusedWorkspace(_)
            | Request::Outputs(_)
            | Request::OutputSettings(_)
            | Request::Output(_)
            | Request::FocusedOutput(_)
            | Request::Focus(_)
            | Request::Layers(_)
            | Request::Keyboard(_)
            | Request::InputDevices(_)
            | Request::Binds(_)
            | Request::Config(_)
            | Request::ConfigGet(_)
            | Request::CaptureSessions(_)
            | Request::Session(_)
            | Request::PickWindow(_) => Some(Class::Read),
            Request::Cursor(_) => Some(Class::Cursor),
            Request::Screenshot(_) | Request::PickColor(_) => Some(Class::Capture),
            Request::CaptureChord(_) | Request::RegisterBind(_) | Request::UnregisterBind(_) => Some(Class::Binds),
            Request::ClipboardHistory(_)
            | Request::ClipboardEntry(_)
            | Request::ClipboardCopy(_)
            | Request::ClipboardDelete(_)
            | Request::ClipboardClear(_)
            | Request::ClipboardSet(_) => Some(Class::Clipboard),
            Request::IdentifyOutputs(_) | Request::PreviewOutputs(_) | Request::KeepOutputPreview(_)
            | Request::RevertOutputPreview(_) | Request::OutputPreviewStatus(_) => Some(Class::Output),
        }
    }

    /// Every class the peer must hold (empty: any admitted peer). A `batch` needs each of its
    /// actions' classes, checked before any runs (02 §9.7); `subscribe` needs `read`, plus
    /// `cursor` for the `cursor` topic.
    pub fn classes(&self) -> ClassSet {
        match self {
            Request::Batch(batch) => batch.actions.iter().map(Action::class).collect(),
            Request::Subscribe(subscribe) => {
                let mut classes = ClassSet::from(Class::Read);
                for topic in subscribe.topics.iter().flatten() {
                    classes.insert(topic.class());
                }
                classes
            }
            other => other.class().map(ClassSet::from).unwrap_or_default(),
        }
    }
}

impl fmt::Display for Request {
    /// `method {params}`, for logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method(), self.params())
    }
}

/// Deserialises a method's params, turning serde's error into `invalid-params`.
fn parse_params<P: DeserializeOwned>(params: Value) -> Result<P, ErrorBody> {
    serde_json::from_value(params).map_err(|err| invalid_params(&err.to_string()))
}

/// `invalid-params` with serde's message, and the field it names in `data.field`.
pub(crate) fn invalid_params(message: &str) -> ErrorBody {
    let body = ErrorBody::new(ErrorCode::InvalidParams, message);
    let field = ["unknown field `", "missing field `"]
        .iter()
        .find_map(|prefix| message.find(prefix).map(|at| &message[at + prefix.len()..]))
        .and_then(|rest| rest.split('`').next());
    match field {
        Some(field) => body.with_data(json!({ "field": format!("params.{field}") })),
        None => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_listed_once_and_parses_from_its_name() {
        let mut seen = std::collections::BTreeSet::new();
        for method in Request::METHODS {
            assert!(seen.insert(*method), "{method} twice");
        }
        // Methods without required params parse from nothing and give their name back.
        for method in Request::METHODS {
            if let Ok(request) = Request::from_parts(method, None) {
                assert_eq!(request.method(), *method);
            }
        }
        let err = Request::from_parts("windowz", None).unwrap_err();
        assert_eq!(err.code, ErrorCode::UnknownMethod);
    }

    #[test]
    fn unknown_and_missing_params_are_invalid_params_naming_the_field() {
        let err = Request::from_parts("windows", Some(json!({"bogus": 1}))).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert_eq!(err.data, Some(json!({"field": "params.bogus"})));
        let err = Request::from_parts("window", Some(json!({}))).unwrap_err();
        assert_eq!(err.data, Some(json!({"field": "params.id"})));
        let err = Request::from_parts("action", Some(json!({"spawn": "kitty", "bogus": 1}))).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        // `action` takes the string form too.
        let request = Request::from_parts("action", Some(json!("close-window"))).unwrap();
        assert_eq!(request, Request::Action(Action::CloseWindow { id: None }));
    }

    #[test]
    fn classes() {
        let subscribe = |topics: Option<Vec<Topic>>| Request::Subscribe(SubscribeParams { topics, snapshot: true });
        assert_eq!(subscribe(None).classes(), Class::Read.into());
        assert_eq!(
            subscribe(Some(vec![Topic::Windows, Topic::Cursor])).classes(),
            [Class::Read, Class::Cursor].into_iter().collect()
        );
        let batch = Request::Batch(BatchParams {
            actions: vec![Action::EXIT, Action::vt(2)],
            stop_on_error: true,
        });
        assert_eq!(batch.classes(), Class::Session.into());
        assert_eq!(batch.class(), None);
        assert!(Request::Sync(SyncParams {}).classes().is_empty());
        assert_eq!(Request::Cursor(CursorParams {}).classes(), Class::Cursor.into());
    }

    #[test]
    fn screenshot_params_validate() {
        let ok = |json: Value| serde_json::from_value::<ScreenshotParams>(json).unwrap().validate();
        assert!(ok(json!({})).is_ok(), "interactive, saved by the template");
        assert!(ok(json!({"target": "focused-output", "edit": true, "save": "none"})).is_ok());
        assert!(ok(json!({"target": {"window": "abc"}, "decorations": true})).is_ok());
        assert!(ok(json!({"target": "focused-output", "fd": true})).is_ok());
        assert!(ok(json!({"target": "focused-output", "save": "none", "clipboard": true})).is_ok());
        let err = |json: Value| ok(json).unwrap_err().data.unwrap()["field"].clone();
        assert_eq!(err(json!({"target": "interactive", "edit": true})), "params.edit");
        assert_eq!(err(json!({"target": {"output": "DP-1"}, "edit": true})), "params.edit");
        assert_eq!(
            err(json!({"target": "all-outputs", "decorations": true})),
            "params.decorations"
        );
        assert_eq!(err(json!({"target": "all-outputs", "save": "none"})), "params.save");
        assert_eq!(
            err(json!({"target": "all-outputs", "save": {"file": "rel.png"}})),
            "params.save.file"
        );
        assert!(serde_json::from_value::<ScreenshotParams>(json!({"target": "region"})).is_err());
        assert!(serde_json::from_value::<ScreenshotParams>(json!({"save": {"file": "/a", "x": 1}})).is_err());
        let fd = serde_json::from_value::<ScreenshotParams>(json!({"fd": true})).unwrap();
        assert_eq!(fd.save_to(), SaveTo::None);
    }
}
