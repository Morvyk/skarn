//! Error codes (02 §4.5, with the workspace and screenshot codes of contract A21).

use std::fmt;

use serde::{Deserialize, Serialize};

/// The body of an error reply: `{"code":"…","message":"…","data":{…}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    /// For people; its wording is not part of the protocol.
    pub message: String,
    /// Machine-readable details: `{"class":"input"}` for `permission-denied`, `{"field":"params.id"}`
    /// for `invalid-params`, `{"reason":"locked"}` for `input-blocked`, `{"feature":"workspaces"}`
    /// for `unsupported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl ErrorBody {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> ErrorBody {
        ErrorBody {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: serde_json::Value) -> ErrorBody {
        self.data = Some(data);
        self
    }
}

impl fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ErrorBody {}

/// Why a request failed. A client treats a code it does not know (`Unknown`) as a generic failure.
///
/// This is also the screenshot tool's error enum (`ScreenshotError.code`, contract A17): there is
/// one list of codes for the whole IPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// The line is not UTF-8 or not a JSON object.
    ParseError,
    /// An unexpected top-level key, or `method` missing or not a string.
    InvalidRequest,
    /// A line over the server's limit; the connection is closed afterwards.
    RequestTooLarge,
    UnknownMethod,
    /// The params do not deserialise (the path is in `data.field` when known).
    InvalidParams,
    /// `hello` with another `ipc_major`; the connection is closed after the reply.
    UnsupportedVersion,
    /// The peer's classes lack the method's or action's (`data.class`).
    PermissionDenied,
    /// Admission refused a sandboxed or unidentifiable peer.
    Sandboxed,
    TooManyConnections,
    /// A request or synthetic-input bucket is empty (`data.retry_ms`).
    RateLimited,
    /// The connection already runs the job this needs, or has too many in flight.
    Busy,
    NotBatchable,
    BatchTooLarge,
    NoSuchWindow,
    NoSuchWorkspace,
    NoSuchOutput,
    NoSuchLayer,
    NoSuchBind,
    NoSuchSession,
    NoFocusedWindow,
    NoFocusedOutput,
    /// The feature is not available in this build or session (`data.feature`).
    Unsupported,
    /// The synthetic-input gate is closed (`data.reason`: `locked` | `dialog`).
    InputBlocked,
    PointerLocked,
    UnmappedKey,
    InvalidChord,
    UnsafeChord,
    BindConflict,
    /// `[capture] clients = "portal"` refuses a non-interactive capture.
    CaptureDenied,
    Cancelled,
    Timeout,
    IoError,
    TooLarge,
    NoPid,
    /// `reload-config` failed; the previous config stays.
    ConfigError,
    ShuttingDown,
    /// A bug in Skarn.
    InternalError,
    // Workspaces (01 §4.2, contract A21).
    NoOutputs,
    InvalidName,
    NameTaken,
    /// For example renaming a special workspace.
    WrongWorkspaceKind,
    InvalidReference,
    // Screenshots (03 §3.5, contract A21).
    Locked,
    SessionInactive,
    InvalidRegion,
    OutputsChanged,
    RenderFailed,
    EncodeFailed,
    WriteFailed,
    FileExists,
    FdWriteFailed,
    OcrUnavailable,
    OcrFailed,
    /// A clipboard history entry that does not exist (any more).
    NoSuchClipboardEntry,
    /// A code this version of the crate does not know.
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// Every code but `Unknown`, for tests and documentation.
    pub const ALL: &'static [ErrorCode] = &[
        ErrorCode::ParseError,
        ErrorCode::InvalidRequest,
        ErrorCode::RequestTooLarge,
        ErrorCode::UnknownMethod,
        ErrorCode::InvalidParams,
        ErrorCode::UnsupportedVersion,
        ErrorCode::PermissionDenied,
        ErrorCode::Sandboxed,
        ErrorCode::TooManyConnections,
        ErrorCode::RateLimited,
        ErrorCode::Busy,
        ErrorCode::NotBatchable,
        ErrorCode::BatchTooLarge,
        ErrorCode::NoSuchWindow,
        ErrorCode::NoSuchWorkspace,
        ErrorCode::NoSuchOutput,
        ErrorCode::NoSuchLayer,
        ErrorCode::NoSuchBind,
        ErrorCode::NoSuchSession,
        ErrorCode::NoFocusedWindow,
        ErrorCode::NoFocusedOutput,
        ErrorCode::Unsupported,
        ErrorCode::InputBlocked,
        ErrorCode::PointerLocked,
        ErrorCode::UnmappedKey,
        ErrorCode::InvalidChord,
        ErrorCode::UnsafeChord,
        ErrorCode::BindConflict,
        ErrorCode::CaptureDenied,
        ErrorCode::Cancelled,
        ErrorCode::Timeout,
        ErrorCode::IoError,
        ErrorCode::TooLarge,
        ErrorCode::NoPid,
        ErrorCode::ConfigError,
        ErrorCode::ShuttingDown,
        ErrorCode::InternalError,
        ErrorCode::NoOutputs,
        ErrorCode::InvalidName,
        ErrorCode::NameTaken,
        ErrorCode::WrongWorkspaceKind,
        ErrorCode::InvalidReference,
        ErrorCode::Locked,
        ErrorCode::SessionInactive,
        ErrorCode::InvalidRegion,
        ErrorCode::OutputsChanged,
        ErrorCode::RenderFailed,
        ErrorCode::EncodeFailed,
        ErrorCode::WriteFailed,
        ErrorCode::FileExists,
        ErrorCode::FdWriteFailed,
        ErrorCode::OcrUnavailable,
        ErrorCode::OcrFailed,
        ErrorCode::NoSuchClipboardEntry,
    ];

    /// The wire name (`"no-such-window"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::ParseError => "parse-error",
            ErrorCode::InvalidRequest => "invalid-request",
            ErrorCode::RequestTooLarge => "request-too-large",
            ErrorCode::UnknownMethod => "unknown-method",
            ErrorCode::InvalidParams => "invalid-params",
            ErrorCode::UnsupportedVersion => "unsupported-version",
            ErrorCode::PermissionDenied => "permission-denied",
            ErrorCode::Sandboxed => "sandboxed",
            ErrorCode::TooManyConnections => "too-many-connections",
            ErrorCode::RateLimited => "rate-limited",
            ErrorCode::Busy => "busy",
            ErrorCode::NotBatchable => "not-batchable",
            ErrorCode::BatchTooLarge => "batch-too-large",
            ErrorCode::NoSuchWindow => "no-such-window",
            ErrorCode::NoSuchWorkspace => "no-such-workspace",
            ErrorCode::NoSuchOutput => "no-such-output",
            ErrorCode::NoSuchLayer => "no-such-layer",
            ErrorCode::NoSuchBind => "no-such-bind",
            ErrorCode::NoSuchSession => "no-such-session",
            ErrorCode::NoFocusedWindow => "no-focused-window",
            ErrorCode::NoFocusedOutput => "no-focused-output",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::InputBlocked => "input-blocked",
            ErrorCode::PointerLocked => "pointer-locked",
            ErrorCode::UnmappedKey => "unmapped-key",
            ErrorCode::InvalidChord => "invalid-chord",
            ErrorCode::UnsafeChord => "unsafe-chord",
            ErrorCode::BindConflict => "bind-conflict",
            ErrorCode::CaptureDenied => "capture-denied",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Timeout => "timeout",
            ErrorCode::IoError => "io-error",
            ErrorCode::TooLarge => "too-large",
            ErrorCode::NoPid => "no-pid",
            ErrorCode::ConfigError => "config-error",
            ErrorCode::ShuttingDown => "shutting-down",
            ErrorCode::InternalError => "internal-error",
            ErrorCode::NoOutputs => "no-outputs",
            ErrorCode::InvalidName => "invalid-name",
            ErrorCode::NameTaken => "name-taken",
            ErrorCode::WrongWorkspaceKind => "wrong-workspace-kind",
            ErrorCode::InvalidReference => "invalid-reference",
            ErrorCode::Locked => "locked",
            ErrorCode::SessionInactive => "session-inactive",
            ErrorCode::InvalidRegion => "invalid-region",
            ErrorCode::OutputsChanged => "outputs-changed",
            ErrorCode::RenderFailed => "render-failed",
            ErrorCode::EncodeFailed => "encode-failed",
            ErrorCode::WriteFailed => "write-failed",
            ErrorCode::FileExists => "file-exists",
            ErrorCode::FdWriteFailed => "fd-write-failed",
            ErrorCode::OcrUnavailable => "ocr-unavailable",
            ErrorCode::OcrFailed => "ocr-failed",
            ErrorCode::NoSuchClipboardEntry => "no-such-clipboard-entry",
            ErrorCode::Unknown => "unknown",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_serde_and_unknown_codes_are_accepted() {
        for code in ErrorCode::ALL {
            let json = serde_json::to_value(code).unwrap();
            assert_eq!(json, code.as_str(), "{code:?}");
            assert_eq!(serde_json::from_value::<ErrorCode>(json).unwrap(), *code);
        }
        // The A21 codes are there.
        for name in [
            "wrong-workspace-kind",
            "ocr-failed",
            "fd-write-failed",
            "no-outputs",
            "locked",
        ] {
            assert_ne!(
                serde_json::from_value::<ErrorCode>(name.into()).unwrap(),
                ErrorCode::Unknown
            );
        }
        // A client reads a code it does not know, and keeps the body's other fields.
        let future: ErrorBody =
            serde_json::from_str(r#"{"code":"out-of-cheese","message":"m","data":{"x":1},"extra":true}"#).unwrap();
        assert_eq!(future.code, ErrorCode::Unknown);
        let body = ErrorBody::new(ErrorCode::NoSuchWindow, "gone");
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"code":"no-such-window","message":"gone"}"#
        );
    }
}
