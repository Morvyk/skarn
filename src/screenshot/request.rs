//! The screenshot's request and result types (03 §3.2). This package defines the ones every
//! later stage names; the request, target, delivery, result and error types come with the capture
//! engine (SHOT.4).

use std::fmt;

/// A screenshot, from its acceptance to its reply: counted from 1 and never reused while Skarn
/// runs, so a late cancel or worker result cannot reach a newer screenshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScreenshotId(pub u64);

impl fmt::Display for ScreenshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// How a screenshot was finished: `Done` for every non-interactive one; in the editor, what the
/// user chose (03 §3.4, contract A19: Done saves and copies, Copy copies and with `copy_saves`
/// saves, Save saves, OCR copies the text and with `ocr_save` saves the image).
#[allow(dead_code)] // Built by the editor and the capture engine (SHOT.4, SHOT.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishAction {
    Done,
    Copy,
    Save,
    Ocr,
}

impl FinishAction {
    /// The wire spelling (`ScreenshotInfo.action`, contract A17).
    #[allow(dead_code)] // Used by `ScreenshotDone::info` (SHOT.4).
    pub fn as_str(self) -> &'static str {
        match self {
            FinishAction::Done => "done",
            FinishAction::Copy => "copy",
            FinishAction::Save => "save",
            FinishAction::Ocr => "ocr",
        }
    }
}

/// Why a screenshot failed (03 §3.5; contract A17, A21): the IPC's own error code (kebab-case on
/// the wire) and a message for people (it names the path and the OS error of a failed write).
/// Defined here for the worker (SHOT.3); the capture engine (SHOT.4) builds the rest of its uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenshotError {
    pub code: skarn_ipc::ErrorCode,
    pub message: String,
}

impl fmt::Display for ScreenshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_spellings() {
        let all = [
            FinishAction::Done,
            FinishAction::Copy,
            FinishAction::Save,
            FinishAction::Ocr,
        ];
        let names: Vec<&str> = all.iter().map(|action| action.as_str()).collect();
        assert_eq!(names, ["done", "copy", "save", "ocr"]);
        assert_eq!(ScreenshotId(7).to_string(), "7");
        assert!(ScreenshotId(1) < ScreenshotId(2));
    }
}
