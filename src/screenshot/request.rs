//! The screenshot's request and result types (03 §3.2, contract A17, A36): what a bind or the
//! IPC asks for ([`ScreenshotRequest`]), who asked ([`Requester`]), and what comes back
//! ([`ScreenshotDone`] to the one who asked, [`ScreenshotTaken`] to the hook every finished
//! screenshot reaches). Both results turn into the IPC's one wire object with `info()`, so the
//! action's reply, the method's reply and the `screenshot-taken` event never drift apart.

use std::{fmt, os::fd::OwnedFd, path::PathBuf};

use skarn_ipc::{
    model::{self, CaptureTarget, Peer, Rect, RectF, ScreenshotInfo},
    ErrorCode,
};
use smithay::utils::{Logical, Rectangle};

use crate::capture::policy::ClientClass;

/// A screenshot, from its acceptance to its reply: counted from 1 and never reused while Skarn
/// runs, so a late cancel or worker result cannot reach a newer screenshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScreenshotId(pub u64);

impl fmt::Display for ScreenshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What a screenshot takes (03 §3.3).
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenshotTarget {
    /// Skarn's interactive tool; `start` chooses what is preselected.
    Interactive(InteractiveStart),
    /// A rectangle of the global logical layout (the IPC's `region`); must intersect an output.
    Region(Rectangle<i32, Logical>),
    /// An output by connector name.
    Output(String),
    /// [`Skarn::focused_output`](crate::state::Skarn::focused_output).
    FocusedOutput,
    /// A window by its ext-foreign-toplevel identifier (= the IPC window id).
    Window(String),
    /// The window holding the keyboard focus, a popup counting for its window.
    FocusedWindow,
    /// Every output in the global layout, black between them.
    AllOutputs,
}

impl ScreenshotTarget {
    /// The editor, rather than a still taken at once.
    pub fn is_interactive(&self) -> bool {
        matches!(self, ScreenshotTarget::Interactive(_))
    }

    /// A window, the only kind of target `frame` goes with.
    pub fn is_window(&self) -> bool {
        matches!(self, ScreenshotTarget::Window(_) | ScreenshotTarget::FocusedWindow)
    }
}

/// What the editor starts with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InteractiveStart {
    /// Nothing selected; drag to select.
    #[default]
    Region,
    /// The focused output selected.
    Output,
    /// Window snap on; the focused window's rectangle preselected when there is one.
    Window,
    /// Everything selected.
    AllOutputs,
}

/// Where the PNG is saved.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum SaveTarget {
    #[default]
    No,
    /// `[screenshot] path`, formatted with the time of the capture, never overwriting.
    Template,
    /// An absolute path the caller chose (IPC). Overwrites only with `overwrite`.
    Path { path: PathBuf, overwrite: bool },
}

/// What a screenshot delivers (03 §3.4).
#[derive(Debug, Default)]
pub struct Deliveries {
    pub save: SaveTarget,
    pub clipboard: bool,
    pub notify: bool,
    /// The PNG is written here and the fd closed (IPC, received through SCM_RIGHTS). A pipe, a
    /// socket or a regular file; written with `O_NONBLOCK` and poll, 10 s per stall.
    pub fd: Option<OwnedFd>,
    /// Contract A17: return the pixels (RGBA8, straight alpha) in [`ScreenshotDone::pixels`] and
    /// deliver nothing else; regions of at most [`MEMORY_SIDE`] × [`MEMORY_SIDE`] pixels only (the
    /// IPC's `pick-color`), else `invalid-region`.
    pub memory: bool,
}

/// The largest side of a screenshot delivered in memory, in pixels.
pub const MEMORY_SIDE: u32 = 64;

impl Deliveries {
    /// Whether anything would come of the screenshot: a file, an fd, the clipboard or the pixels.
    /// A notification alone is nothing.
    pub fn is_empty(&self) -> bool {
        self.save == SaveTarget::No && !self.clipboard && self.fd.is_none() && !self.memory
    }
}

/// A screenshot as a bind or the IPC asks for it (03 §3.2).
#[derive(Debug)]
pub struct ScreenshotRequest {
    pub target: ScreenshotTarget,
    /// Draw the pointer. `None`: `[screenshot] cursor`.
    pub cursor: Option<bool>,
    /// Interactive only: freeze the screen. `None`: `[screenshot] freeze`.
    pub freeze: Option<bool>,
    /// `None`: as a bind would, from `[screenshot] save/clipboard/notify`.
    pub deliveries: Option<Deliveries>,
    pub requester: Requester,
    /// Window targets only (the IPC's `decorations`, contract A36): the frame, Skarn's titlebar
    /// and border included, instead of the client area; `invalid-params` with any other target.
    pub frame: bool,
    /// The IPC's `hide_caller` (A36): surfaces of Wayland clients whose credentials pid is this
    /// are left out of output, region and all-outputs stills (XWayland clients are not matched).
    pub hide_pid: Option<i32>,
}

impl ScreenshotRequest {
    /// A request for `target` by `requester`, everything else as a bind has it.
    pub fn new(target: ScreenshotTarget, requester: Requester) -> ScreenshotRequest {
        ScreenshotRequest {
            target,
            cursor: None,
            freeze: None,
            deliveries: None,
            requester,
            frame: false,
            hide_pid: None,
        }
    }
}

/// Who asked for a screenshot: only this decides the policy (03 §15).
#[derive(Clone, Debug, PartialEq)]
pub enum Requester {
    /// The user's own key press (`[binds]`).
    Bind,
    /// An IPC peer, filled in by the IPC after admission.
    Ipc(IpcPeer),
}

impl Requester {
    /// The IPC connection that asked, if one did.
    pub fn connection(&self) -> Option<u64> {
        match self {
            Requester::Bind => None,
            Requester::Ipc(peer) => Some(peer.connection),
        }
    }

    /// The wire form: `"bind"` or `{"ipc": {pid, program}}`.
    pub fn to_wire(&self) -> model::Requester {
        match self {
            Requester::Bind => model::Requester::Bind,
            Requester::Ipc(peer) => model::Requester::Ipc(Peer {
                pid: peer.pid.and_then(|pid| u32::try_from(pid).ok()),
                program: peer.program.clone(),
            }),
        }
    }
}

impl fmt::Display for Requester {
    /// For log lines: "a key binding", "IPC connection 3 (pid 4711, qs)".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Requester::Bind => f.write_str("a key binding"),
            Requester::Ipc(peer) => {
                write!(f, "IPC connection {}", peer.connection)?;
                match (peer.pid, peer.program.as_deref()) {
                    (Some(pid), Some(program)) => write!(f, " (pid {pid}, {program})"),
                    (Some(pid), None) => write!(f, " (pid {pid})"),
                    (None, Some(program)) => write!(f, " ({program})"),
                    (None, None) => Ok(()),
                }
            }
        }
    }
}

/// An admitted IPC peer.
#[derive(Clone, Debug, PartialEq)]
pub struct IpcPeer {
    pub connection: u64,
    pub pid: Option<i32>,
    /// `/proc/<pid>/comm`, shown in the editor's toolbar and logged.
    pub program: Option<String>,
    /// Always [`ClientClass::Regular`] for admitted peers; anything else is refused (§15).
    pub class: ClientClass,
}

/// How a screenshot was finished: `Done` for every non-interactive one; in the editor, what the
/// user chose (03 §3.4, contract A19: Done saves and copies, Copy copies and with `copy_saves`
/// saves, Save saves, OCR copies the text and with `ocr_save` saves the image).
#[allow(dead_code)] // `Copy`, `Save` and `Ocr` come from the editor (SHOT.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishAction {
    Done,
    Copy,
    Save,
    Ocr,
}

impl FinishAction {
    /// The wire spelling (`ScreenshotInfo.action`, contract A17).
    pub fn as_str(self) -> &'static str {
        match self {
            FinishAction::Done => "done",
            FinishAction::Copy => "copy",
            FinishAction::Save => "save",
            FinishAction::Ocr => "ocr",
        }
    }

    fn to_wire(self) -> model::FinishAction {
        match self {
            FinishAction::Done => model::FinishAction::Done,
            FinishAction::Copy => model::FinishAction::Copy,
            FinishAction::Save => model::FinishAction::Save,
            FinishAction::Ocr => model::FinishAction::Ocr,
        }
    }
}

/// What a screenshot put on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardContent {
    Image,
    Text,
}

impl ClipboardContent {
    fn to_wire(self) -> model::ClipboardContent {
        match self {
            ClipboardContent::Image => model::ClipboardContent::Image,
            ClipboardContent::Text => model::ClipboardContent::Text,
        }
    }
}

/// What was captured, resolved: a `focused-window` target names the window, `focused-output`
/// the output.
#[derive(Clone, Debug, PartialEq)]
pub enum TakenTarget {
    Region(Rectangle<i32, Logical>),
    Output(String),
    Window(String),
    AllOutputs,
}

impl TakenTarget {
    fn to_wire(&self) -> CaptureTarget {
        match self {
            TakenTarget::Region(rect) => CaptureTarget::Region(Rect {
                x: rect.loc.x,
                y: rect.loc.y,
                width: rect.size.w,
                height: rect.size.h,
            }),
            TakenTarget::Output(name) => CaptureTarget::Output(name.clone()),
            TakenTarget::Window(id) => CaptureTarget::Window(id.clone()),
            TakenTarget::AllOutputs => CaptureTarget::AllOutputs,
        }
    }
}

/// A delivered screenshot, for the one who asked (03 §3.2, contract A17).
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenshotDone {
    pub id: ScreenshotId,
    /// Who asked (the event names the IPC peer).
    pub requester: Requester,
    /// What was captured, resolved.
    pub target: TakenTarget,
    /// When it finished, on the IPC's clock (02's `time_ms`).
    pub time_ms: u64,
    /// `Done` for non-interactive requests; what the user chose otherwise.
    pub action: FinishAction,
    /// The PNG's pixel size, and the pixels per logical pixel it was taken at.
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    /// What was captured, in the global logical layout (a window: its geometry then).
    pub region: Rectangle<f64, Logical>,
    pub path: Option<PathBuf>,
    /// The HDR picture saved next to the file (`[screenshot] hdr`).
    pub hdr_path: Option<PathBuf>,
    /// The size of the PNG written to the file or the fd (0 for OCR without saving).
    pub bytes: u64,
    pub clipboard: Option<ClipboardContent>,
    /// The OCR text (also on the clipboard), tidied.
    pub text: Option<String>,
    /// Some pixel came from an HDR source (rolled off, or clipped with `tone_mapping = "clip"`).
    pub hdr_content: bool,
    /// The pixels, RGBA8 with straight alpha, rows packed, for [`Deliveries::memory`].
    pub pixels: Option<Vec<u8>>,
}

/// What [`Skarn::on_screenshot_taken`](crate::state::Skarn::on_screenshot_taken) gets: a
/// [`ScreenshotDone`] without its OCR text and pixels, so the `screenshot-taken` event carries no
/// more than every subscriber of the `capture` topic may see.
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenshotTaken {
    pub id: ScreenshotId,
    pub requester: Requester,
    pub action: FinishAction,
    pub target: TakenTarget,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub region: Rectangle<f64, Logical>,
    pub path: Option<PathBuf>,
    pub hdr_path: Option<PathBuf>,
    pub bytes: u64,
    pub clipboard: Option<ClipboardContent>,
    pub hdr_content: bool,
    pub time_ms: u64,
}

impl ScreenshotDone {
    /// The hook's payload: everything but the text and the pixels.
    pub fn taken(&self) -> ScreenshotTaken {
        ScreenshotTaken {
            id: self.id,
            requester: self.requester.clone(),
            action: self.action,
            target: self.target.clone(),
            width: self.width,
            height: self.height,
            scale: self.scale,
            region: self.region,
            path: self.path.clone(),
            hdr_path: self.hdr_path.clone(),
            bytes: self.bytes,
            clipboard: self.clipboard,
            hdr_content: self.hdr_content,
            time_ms: self.time_ms,
        }
    }

    /// The wire object (02 §15.2 as merged by A17), the OCR text included.
    pub fn info(&self) -> ScreenshotInfo {
        ScreenshotInfo {
            text: self.text.clone(),
            ..self.taken().info()
        }
    }
}

impl ScreenshotTaken {
    /// The wire object with `text: null`, for the event.
    pub fn info(&self) -> ScreenshotInfo {
        ScreenshotInfo {
            id: self.id.0,
            action: self.action.to_wire(),
            width: self.width,
            height: self.height,
            scale: self.scale,
            target: self.target.to_wire(),
            region: RectF {
                x: self.region.loc.x,
                y: self.region.loc.y,
                width: self.region.size.w,
                height: self.region.size.h,
            },
            path: self.path.as_ref().map(|path| path.to_string_lossy().into_owned()),
            hdr_path: self.hdr_path.as_ref().map(|path| path.to_string_lossy().into_owned()),
            bytes: self.bytes,
            clipboard: self.clipboard.map(ClipboardContent::to_wire),
            text: None,
            hdr_content: self.hdr_content,
            requester: self.requester.to_wire(),
            time_ms: self.time_ms,
        }
    }
}

/// Why a screenshot failed (03 §3.5; contract A17, A21): the IPC's own error code (kebab-case on
/// the wire) and a message for people (it names the path and the OS error of a failed write).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenshotError {
    pub code: ErrorCode,
    pub message: String,
}

impl ScreenshotError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> ScreenshotError {
        ScreenshotError {
            code,
            message: message.into(),
        }
    }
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

    fn done() -> ScreenshotDone {
        ScreenshotDone {
            id: ScreenshotId(12),
            requester: Requester::Ipc(IpcPeer {
                connection: 3,
                pid: Some(4711),
                program: Some("skarn".into()),
                class: ClientClass::Regular,
            }),
            target: TakenTarget::Region(Rectangle::new((100, 100).into(), (801, 601).into())),
            time_ms: 81_234_950,
            action: FinishAction::Ocr,
            width: 1202,
            height: 902,
            scale: 1.5,
            region: Rectangle::new((100.0, 100.0).into(), (801.333, 601.333).into()),
            path: Some("/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png".into()),
            hdr_path: Some("/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503-hdr.png".into()),
            bytes: 812_345,
            clipboard: Some(ClipboardContent::Text),
            text: Some("åäö test".into()),
            hdr_content: true,
            pixels: Some(vec![1, 2, 3, 4]),
        }
    }

    #[test]
    fn info_is_complete_and_the_event_differs_only_in_text() {
        let done = done();
        let info = done.info();
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": 12, "action": "ocr", "width": 1202, "height": 902, "scale": 1.5,
                "target": {"region": {"x": 100, "y": 100, "width": 801, "height": 601}},
                "region": {"x": 100.0, "y": 100.0, "width": 801.333, "height": 601.333},
                "path": "/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png",
                "hdr_path": "/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503-hdr.png",
                "bytes": 812345, "clipboard": "text", "text": "åäö test", "hdr_content": true,
                "requester": {"ipc": {"pid": 4711, "program": "skarn"}}, "time_ms": 81234950u64,
            })
        );
        let event = done.taken().info();
        assert_eq!(event.text, None);
        assert_eq!(ScreenshotInfo { text: None, ..info }, event);
    }

    #[test]
    fn targets_and_requesters_on_the_wire() {
        let wire = |target: TakenTarget| serde_json::to_value(target.to_wire()).unwrap();
        assert_eq!(
            wire(TakenTarget::Output("DP-1".into())),
            serde_json::json!({"output": "DP-1"})
        );
        assert_eq!(
            wire(TakenTarget::Window("abc".into())),
            serde_json::json!({"window": "abc"})
        );
        assert_eq!(wire(TakenTarget::AllOutputs), serde_json::json!("all-outputs"));
        assert_eq!(
            serde_json::to_value(Requester::Bind.to_wire()).unwrap(),
            serde_json::json!("bind")
        );
        assert_eq!(Requester::Bind.to_string(), "a key binding");
        assert_eq!(done().requester.to_string(), "IPC connection 3 (pid 4711, skarn)");
        assert_eq!(done().requester.connection(), Some(3));
    }

    #[test]
    fn deliveries_with_nothing_to_deliver() {
        assert!(Deliveries::default().is_empty());
        let notify = Deliveries {
            notify: true,
            ..Deliveries::default()
        };
        assert!(notify.is_empty(), "a notification alone delivers nothing");
        for deliveries in [
            Deliveries {
                save: SaveTarget::Template,
                ..Deliveries::default()
            },
            Deliveries {
                clipboard: true,
                ..Deliveries::default()
            },
            Deliveries {
                memory: true,
                ..Deliveries::default()
            },
        ] {
            assert!(!deliveries.is_empty(), "{deliveries:?}");
        }
    }
}
