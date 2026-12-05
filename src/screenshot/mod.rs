//! Skarn's native screenshot tool (03): stills rendered offscreen from the composited scene, an
//! editor in Skarn's UI kit, and a worker that encodes, saves and runs OCR.
//!
//! # One pipeline
//!
//! A bind's `screenshot` action and the IPC both become a [`ScreenshotRequest`] handled by
//! [`Skarn::screenshot`] (SH-3); only the [`Requester`] decides the policy (03 §15). A request is
//! checked and accepted synchronously, and then, in the same loop turn, its stills are rendered
//! ([`freeze`]), cropped or composed onto the export grid ([`compose`]) and the result read back
//! in strips, each strip's fence watched by the event loop. Once the image is in, the worker
//! ([`worker`]) encodes and writes it; its result comes back on a calloop channel and is
//! delivered: [`Skarn::on_screenshot_taken`] for everyone who follows screenshots, then the reply
//! for the one who asked. The compositor loop never waits on the GPU, the disk or a child.
//!
//! ```text
//! accept ──► render ──► readback ──► worker ──► deliver ──► done
//! ```
//!
//! # Limits (SH-30)
//!
//! One interactive screenshot at a time; one screenshot in flight per IPC connection; at most
//! two non-interactive IPC screenshots a second per connection (a token bucket, burst 2); at
//! most [`worker::QUEUE`] jobs waiting for the worker. Beyond any of these the answer is `busy`
//! or `rate-limited`. Every job ends within [`TIMEOUT`].
//!
//! # The editor
//!
//! An interactive request (`"interactive"`, or `edit` with a preselection) opens the editor
//! ([`crate::ui::screenshot`]), a dialog of the modal manager. When it shows, every output is
//! frozen: its still and its display copy are rendered in that loop turn
//! ([`Skarn::screenshot_ui_prepare`]), and `hdr = "auto"` holds its decisions until the editor
//! closes. The user's answer ([`Skarn::screenshot_ui_answered`]) is exported from the stills
//! frozen then (or rendered at that moment without freeze) as a region is, with the annotations
//! drawn by the worker; its timeout starts there. What each way of finishing delivers is
//! [`finish_deliveries`] (contract A19).
//!
//! # The clipboard
//!
//! Skarn itself owns the clipboard selection it sets ([`Skarn::set_compositor_clipboard`], 03
//! §11), so a screenshot on the clipboard does not depend on any client staying alive, and
//! Wayland, data-control (`cliphist`) and X clients all read it. The worker encodes a fast PNG
//! first and sends it before the slower file encode, so the image is on the clipboard as soon as
//! possible; a failed save after that leaves it there (03 §3.5). OCR puts its text there instead
//! of the image, and only when it found some.
//!
//! # Notifications
//!
//! With `notify` on, a delivered or failed screenshot is announced through the portal
//! ([`notify`]); a cancelled one is not.

// A few of the annotation model's helpers are the tests' alone.
#[allow(dead_code)]
pub mod annotate;
pub mod compose;
pub mod config;
pub mod freeze;
pub mod notify;
// `run` and its plan are the worker's; the rest is the tests'.
#[allow(dead_code)]
pub mod ocr;
pub mod png;
pub mod request;
pub mod save;
#[cfg(test)]
pub(crate) mod hdr_tests;
#[cfg(test)]
mod tests;
pub mod worker;

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use skarn_ipc::{action::ScreenshotAction, action::ShotTarget, ActionReply, ErrorCode};
use smithay::{
    backend::allocator::Fourcc,
    output::Output,
    reexports::calloop::{
        generic::Generic,
        timer::{TimeoutAction, Timer},
        Interest, Mode, PostAction, RegistrationToken,
    },
    utils::{Logical, Rectangle},
};
use tracing::{debug, info, warn};

pub use config::ScreenshotConfig;
#[allow(unused_imports)] // Named by the editor (SHOT.7) and the IPC's method (IPC.15).
pub use request::{
    ClipboardContent, Deliveries, FinishAction, InteractiveStart, IpcPeer, Requester, SaveTarget, ScreenshotDone,
    ScreenshotError, ScreenshotId, ScreenshotRequest, ScreenshotTaken, ScreenshotTarget, TakenTarget,
};

use crate::{
    capture::{
        geometry::SourceGeometry,
        policy::{self, CapturePolicy, ClientClass},
        render::fence_fd,
        scene,
        source::CaptureSource,
    },
    color::{ImageDescription, OutputColorState},
    ipc::actions::{ActionOrigin, ActionStart, IpcError},
    selection::CompositorSelection,
    state::Skarn,
    ui::{
        screenshot::{OutputInfo, Prepared, ScreenshotUi, UiConfig},
        Cancel, Modal, ModalOwner, ScreenshotOutcome,
    },
};
use annotate::Annotation;
use compose::{GridOutput, Readback};
use freeze::{output_color, render_failed, render_scene_into, Still};
use png::RgbaImage;
use save::PathEnv;
use worker::{SavePlan, Worker, WorkerEvent, WorkerOutput};

/// The reply to a screenshot: called once, from the main loop, after delivery or when the
/// screenshot failed or was cancelled.
pub type ScreenshotReply = Box<dyn FnOnce(&mut Skarn, Result<ScreenshotDone, ScreenshotError>)>;

/// How long a screenshot may take from its acceptance (`timeout`).
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The longest side an exported image may have, whatever the renderer draws (SH-17).
pub const MAX_EXPORT_SIDE: i32 = 16384;

/// The longest path an IPC peer may name, in bytes.
pub const MAX_PATH: usize = 4096;

/// A connection's allowance of non-interactive screenshots (SH-30): two at once, then one per
/// [`TokenBucket::REFILL`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenBucket {
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    /// Screenshots taken in a burst.
    pub const CAPACITY: f64 = 2.0;
    /// The time one screenshot's token takes to come back.
    pub const REFILL: Duration = Duration::from_millis(500);

    /// A full bucket.
    pub fn new(now: Instant) -> TokenBucket {
        TokenBucket {
            tokens: Self::CAPACITY,
            last: now,
        }
    }

    /// Takes a token at `now`; `false` when there is none.
    pub fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed / Self::REFILL.as_secs_f64()).min(Self::CAPACITY);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Where an accepted screenshot is.
#[derive(Debug)]
enum Stage {
    /// The editor is up, or waiting to be shown.
    Editor(Editor),
    /// Accepted (or confirmed in the editor), its image being rendered in this loop turn.
    Rendering,
    /// Its image is coming back from the GPU.
    Readback(Readback),
    /// The worker has it.
    Worker,
}

/// An interactive screenshot until the user answers the editor.
#[derive(Debug)]
struct Editor {
    /// Draw the pointer into the stills.
    cursor: bool,
    /// Freeze the screen when the editor shows (`[screenshot] freeze`, SH-13).
    freeze: bool,
    /// The IPC's `hide_caller` (contract A36).
    hide_pid: Option<i32>,
    /// The stills frozen with the display copies, every output's (freeze only).
    stills: Vec<Still>,
    /// When they were frozen.
    taken: SystemTime,
    /// Why the editor could not show, reported instead of the cancel that follows.
    failure: Option<ScreenshotError>,
}

/// An accepted screenshot, until it is delivered or fails.
struct Job {
    requester: Requester,
    target: TakenTarget,
    deliveries: Deliveries,
    stage: Stage,
    /// How the user finished (`Done` for everything but the editor).
    action: FinishAction,
    /// What the worker draws on the image (the editor's, and none for OCR).
    annotations: Vec<Annotation>,
    /// Set on cancel; the worker checks it between its steps.
    cancel: Arc<AtomicBool>,
    reply: Option<ScreenshotReply>,
    /// What was captured (global logical) and at how many pixels per logical pixel.
    region: Rectangle<f64, Logical>,
    scale: f64,
    /// The image's size in pixels.
    width: u32,
    height: u32,
    hdr_content: bool,
    /// When it was taken, for the file name.
    taken: SystemTime,
    /// Its [`TIMEOUT`].
    timer: Option<RegistrationToken>,
    /// What it put on the clipboard so far.
    clipboard: Option<ClipboardContent>,
    /// Its HDR picture, read back beside the image (`[screenshot] hdr`).
    hdr: Option<HdrReadback>,
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("requester", &self.requester)
            .field("target", &self.target)
            .field("stage", &self.stage)
            .field("reply", &self.reply.is_some())
            .finish_non_exhaustive()
    }
}

/// What the screenshot tool keeps between screenshots (03 §2.4).
#[derive(Debug)]
pub struct ScreenshotState {
    /// The config the next screenshot uses: replaced on every (re)load, while an open editor keeps
    /// the snapshot it started with (contract §1.3).
    config: ScreenshotConfig,
    /// The directories a path template names, read when the config is (not at every screenshot:
    /// `dirs` reads `user-dirs.dirs` from the disk).
    path_env: PathEnv,
    /// The id the next accepted screenshot gets.
    next_id: u64,
    /// Accepted and not yet finished.
    jobs: BTreeMap<ScreenshotId, Job>,
    /// The one interactive screenshot, up or waiting to be shown (SH-30).
    interactive: Option<ScreenshotId>,
    /// Per IPC connection.
    buckets: HashMap<u64, TokenBucket>,
    /// Started on first use.
    worker: Option<Worker>,
    /// Where notification thumbnails go ([`notify::thumbnail_dir`]); `None` without a runtime
    /// directory, and in unit tests, which must not touch the user's.
    thumbnails: Option<PathBuf>,
    /// The outputs whose colour the editor holds while it shows them frozen (SH-9).
    holds: Vec<String>,
}

impl ScreenshotState {
    /// The state at startup. Thumbnails a previous Skarn left beyond the last
    /// [`notify::KEEP_THUMBNAILS`] are deleted now, before the loop runs (a directory listing in
    /// `$XDG_RUNTIME_DIR`, a tmpfs).
    pub fn new(config: &ScreenshotConfig) -> ScreenshotState {
        let thumbnails = if cfg!(test) { None } else { notify::thumbnail_dir() };
        if let Some(dir) = &thumbnails {
            match notify::prune_thumbnails(dir, notify::KEEP_THUMBNAILS) {
                Ok(0) => {}
                Ok(removed) => debug!(dir = %dir.display(), removed, "old screenshot thumbnails deleted"),
                Err(err) => warn!(dir = %dir.display(), "cannot delete old screenshot thumbnails: {err}"),
            }
        }
        ScreenshotState {
            config: config.clone(),
            path_env: PathEnv::current(),
            next_id: 1,
            jobs: BTreeMap::new(),
            interactive: None,
            buckets: HashMap::new(),
            worker: None,
            thumbnails,
            holds: Vec::new(),
        }
    }

    /// Takes a (re)loaded config; it applies from the next screenshot on.
    pub fn apply_config(&mut self, config: &ScreenshotConfig) {
        if self.config != *config {
            self.config = config.clone();
        }
        self.path_env = PathEnv::current();
    }

    /// The config the next screenshot uses.
    pub fn config(&self) -> &ScreenshotConfig {
        &self.config
    }

    /// A new screenshot's id: from 1, never reused while Skarn runs.
    pub fn next_id(&mut self) -> ScreenshotId {
        let id = ScreenshotId(self.next_id);
        self.next_id += 1;
        id
    }

    /// The limits of SH-30 for a request by `requester` at `now`; takes a token of the
    /// connection's bucket for a non-interactive IPC screenshot that passes.
    fn admit(&mut self, requester: &Requester, interactive: bool, now: Instant) -> Result<(), ScreenshotError> {
        if interactive && self.interactive.is_some() {
            return Err(ScreenshotError::new(
                ErrorCode::Busy,
                "the screenshot editor is already open",
            ));
        }
        if let Some(conn) = requester.connection() {
            if self.jobs.values().any(|job| job.requester.connection() == Some(conn)) {
                return Err(ScreenshotError::new(
                    ErrorCode::Busy,
                    "this connection already has a screenshot in flight",
                ));
            }
        }
        let waiting = self
            .jobs
            .values()
            .filter(|job| matches!(job.stage, Stage::Worker))
            .count();
        if waiting >= worker::QUEUE {
            return Err(ScreenshotError::new(
                ErrorCode::Busy,
                "the screenshot worker has too many screenshots waiting",
            ));
        }
        if let (Some(conn), false) = (requester.connection(), interactive) {
            let bucket = self.buckets.entry(conn).or_insert_with(|| TokenBucket::new(now));
            if !bucket.take(now) {
                return Err(ScreenshotError::new(
                    ErrorCode::RateLimited,
                    "at most 2 screenshots a second per connection",
                ));
            }
        }
        Ok(())
    }
}

/// Whether `requester` may take a screenshot, interactive or not, under `policy` (03 §15): binds
/// always; IPC peers only when they are regular clients, and without the editor's consent only
/// while `[capture] clients = "unsandboxed"`.
pub fn may_screenshot(requester: &Requester, interactive: bool, policy: CapturePolicy) -> Result<(), ScreenshotError> {
    let Requester::Ipc(peer) = requester else {
        return Ok(());
    };
    if peer.class != ClientClass::Regular {
        return Err(ScreenshotError::new(
            ErrorCode::CaptureDenied,
            "only regular clients may take screenshots",
        ));
    }
    if !interactive && !policy::may_capture(peer.class, policy) {
        return Err(ScreenshotError::new(
            ErrorCode::CaptureDenied,
            "[capture] clients = \"portal\": only interactive screenshots",
        ));
    }
    Ok(())
}

/// The deliveries of a request (03 §3.4): the request's own, else a bind's from `[screenshot]`.
pub fn resolve_deliveries(deliveries: Option<Deliveries>, config: &ScreenshotConfig) -> Deliveries {
    deliveries.unwrap_or_else(|| Deliveries {
        save: if config.save {
            SaveTarget::Template
        } else {
            SaveTarget::No
        },
        clipboard: config.clipboard,
        notify: config.notify,
        fd: None,
        memory: false,
    })
}

/// Checks what a request delivers (03 §3.5): something must come of it; an IPC path is absolute,
/// at most [`MAX_PATH`] bytes and without NUL. `memory` delivers nothing else.
pub fn check_deliveries(deliveries: Deliveries) -> Result<Deliveries, ScreenshotError> {
    if deliveries.memory {
        return Ok(Deliveries {
            memory: true,
            ..Deliveries::default()
        });
    }
    check_path(&deliveries)?;
    if deliveries.is_empty() {
        return Err(ScreenshotError::new(
            ErrorCode::InvalidParams,
            "the screenshot has nothing to deliver (no save, clipboard or fd)",
        ));
    }
    Ok(deliveries)
}

/// Checks the path an IPC peer named (03 §3.5): absolute, at most [`MAX_PATH`] bytes, no NUL.
fn check_path(deliveries: &Deliveries) -> Result<(), ScreenshotError> {
    if let SaveTarget::Path { path, .. } = &deliveries.save {
        let bytes = path.as_os_str().as_encoded_bytes();
        if !path.is_absolute() || bytes.len() > MAX_PATH || bytes.contains(&0) {
            return Err(ScreenshotError::new(
                ErrorCode::InvalidParams,
                format!(
                    "the screenshot's path must be absolute, at most {MAX_PATH} bytes and without NUL: {}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// What finishing the editor with `action` delivers, from `done`, the request's deliveries for
/// Done (03 §3.4, contract A19):
///
/// * Done: `done` itself (by default save and copy);
/// * Copy: the clipboard, and Done's save when `copy_saves`;
/// * Save: the template, or `done`'s path when it names one;
/// * OCR: the text on the clipboard (not the image), and the image saved as Save would when
///   `ocr_save` (without annotations, which the editor leaves out);
///
/// each notifying as `done` says, and Done, Copy and Save writing `done`'s fd. A finish that
/// would deliver nothing at all is `invalid-params`; OCR always delivers its text.
pub fn finish_deliveries(
    action: FinishAction,
    done: Deliveries,
    config: &ScreenshotConfig,
) -> Result<Deliveries, ScreenshotError> {
    let Deliveries {
        save,
        clipboard,
        notify,
        fd,
        memory: _,
    } = done;
    let saved = |save: SaveTarget| match save {
        SaveTarget::Path { .. } => save,
        SaveTarget::No | SaveTarget::Template => SaveTarget::Template,
    };
    let (save, clipboard, fd) = match action {
        FinishAction::Done => (save, clipboard, fd),
        FinishAction::Copy => (if config.copy_saves { save } else { SaveTarget::No }, true, fd),
        FinishAction::Save => (saved(save), false, fd),
        FinishAction::Ocr => (if config.ocr_save { saved(save) } else { SaveTarget::No }, false, None),
    };
    let deliveries = Deliveries {
        save,
        clipboard,
        notify,
        fd,
        memory: false,
    };
    if deliveries.is_empty() && action != FinishAction::Ocr {
        return Err(ScreenshotError::new(
            ErrorCode::InvalidParams,
            "the screenshot has nothing to deliver (no save, clipboard or fd)",
        ));
    }
    Ok(deliveries)
}

/// The error of an editor closed without a screenshot for `reason`: the user's cancel, or the
/// outputs changing (the modal manager's `unavailable`: its output went away, or it could not
/// be shown on any).
pub fn cancel_error(reason: Cancel) -> ScreenshotError {
    match reason {
        Cancel::Dismissed | Cancel::ParentClosed => {
            ScreenshotError::new(ErrorCode::Cancelled, "the screenshot was cancelled")
        }
        Cancel::Unavailable => ScreenshotError::new(
            ErrorCode::OutputsChanged,
            "the outputs changed, or the screenshot editor could not be shown",
        ),
    }
}

/// The request a `screenshot` action makes (03 §14.2): the action's target (with `edit`, the
/// editor preselecting it), and a bind's deliveries from `config` overridden key by key.
pub fn request_from_action(
    spec: &ScreenshotAction,
    config: &ScreenshotConfig,
    requester: Requester,
) -> ScreenshotRequest {
    let target = match (&spec.target, spec.edit) {
        (ShotTarget::Interactive, _) => ScreenshotTarget::Interactive(InteractiveStart::Region),
        (ShotTarget::FocusedOutput, true) => ScreenshotTarget::Interactive(InteractiveStart::Output),
        (ShotTarget::FocusedWindow, true) => ScreenshotTarget::Interactive(InteractiveStart::Window),
        (ShotTarget::AllOutputs, true) => ScreenshotTarget::Interactive(InteractiveStart::AllOutputs),
        (ShotTarget::FocusedOutput, false) => ScreenshotTarget::FocusedOutput,
        (ShotTarget::FocusedWindow, false) => ScreenshotTarget::FocusedWindow,
        (ShotTarget::AllOutputs, false) => ScreenshotTarget::AllOutputs,
        (ShotTarget::Output(name), _) => ScreenshotTarget::Output(name.clone()),
        (ShotTarget::Window(id), _) => ScreenshotTarget::Window(id.clone()),
        (ShotTarget::Region(rect), _) => ScreenshotTarget::Region(Rectangle::new(
            (rect.x, rect.y).into(),
            (rect.width, rect.height).into(),
        )),
    };
    let save = spec.save.unwrap_or(config.save);
    ScreenshotRequest {
        target,
        cursor: spec.cursor,
        freeze: spec.freeze,
        deliveries: Some(Deliveries {
            save: if save { SaveTarget::Template } else { SaveTarget::No },
            clipboard: spec.clipboard.unwrap_or(config.clipboard),
            notify: spec.notify.unwrap_or(config.notify),
            fd: None,
            memory: false,
        }),
        requester,
        frame: false,
        hide_pid: None,
    }
}

/// The `action` method's answer to a `screenshot` action once it is delivered or failed:
/// `{"screenshot": ScreenshotInfo}` (contract A17), or the error with its code.
pub fn action_reply(result: Result<ScreenshotDone, ScreenshotError>) -> Result<ActionReply, IpcError> {
    result
        .map(|done| ActionReply {
            screenshot: Some(done.info()),
            ..ActionReply::default()
        })
        .map_err(|err| IpcError::new(err.code, err.message))
}

/// `image` (premultiplied) with straight alpha, for [`Deliveries::memory`].
fn straight_pixels(image: &RgbaImage) -> Vec<u8> {
    let mut pixels = image.pixels.clone();
    if !image.opaque {
        for pixel in pixels.chunks_exact_mut(4) {
            let alpha = pixel[3];
            for value in &mut pixel[..3] {
                *value = png::straight(*value, alpha);
            }
        }
    }
    pixels
}

/// What a request's image is made of, once its stills are rendered.
struct Source {
    /// The texture to read and the rectangle of it.
    texture: crate::render::VulkanTexture,
    rect: Rectangle<i32, smithay::utils::Buffer>,
    opaque: bool,
    target: TakenTarget,
    region: Rectangle<f64, Logical>,
    scale: f64,
    hdr_content: bool,
    taken: SystemTime,
    /// The same picture as the screen in HDR mode showed it, with `[screenshot] hdr` and HDR
    /// content in it.
    hdr: Option<HdrSource>,
}

/// The HDR picture of a [`Source`].
struct HdrSource {
    /// An `Abgr16161616f` texture and the rectangle of it, of the source's size.
    texture: crate::render::VulkanTexture,
    rect: Rectangle<i32, smithay::utils::Buffer>,
    /// The state it is in: the HDR state of the screen it is of.
    state: OutputColorState,
}

/// A screenshot's HDR picture on its way back from the GPU.
struct HdrReadback {
    readback: Readback,
    /// How sRGB becomes the picture's encoding ([`png::HdrImage::sdr`]).
    sdr: crate::color::math::Conversion,
}

fn error(code: ErrorCode, message: impl Into<String>) -> ScreenshotError {
    ScreenshotError::new(code, message)
}

impl Skarn {
    /// Takes a screenshot. Errors found before anything is done come back as `Err` at once, and
    /// `reply` is then dropped without being called. Otherwise `reply` is called exactly once,
    /// from the main loop, after delivery (SH-29) or when the screenshot failed or was cancelled.
    pub fn screenshot(
        &mut self,
        request: ScreenshotRequest,
        reply: Option<ScreenshotReply>,
    ) -> Result<ScreenshotId, ScreenshotError> {
        let ScreenshotRequest {
            target,
            cursor,
            freeze,
            deliveries,
            requester,
            frame,
            hide_pid,
        } = request;
        let interactive = target.is_interactive();
        if frame && !target.is_window() {
            return Err(error(
                ErrorCode::InvalidParams,
                "the frame (`decorations`) goes only with a window target",
            ));
        }
        may_screenshot(&requester, interactive, self.capture.policy())?;
        if self.is_locked() {
            return Err(error(ErrorCode::Locked, "the session is locked"));
        }
        if !self.backend.is_active() {
            return Err(error(
                ErrorCode::SessionInactive,
                "Skarn's session is not the active one (another virtual terminal has the screens)",
            ));
        }
        if self.space.outputs().next().is_none() {
            return Err(error(ErrorCode::NoOutputs, "there is no output"));
        }
        let cursor = cursor.unwrap_or(self.screenshot.config.cursor);
        if let ScreenshotTarget::Interactive(start) = target {
            // The deliveries are Done's; what the other ways of finishing deliver is decided
            // when the user chooses one (`finish_deliveries`).
            let deliveries = resolve_deliveries(deliveries, &self.screenshot.config);
            check_path(&deliveries)?;
            self.screenshot.admit(&requester, true, Instant::now())?;
            let editor = Editor {
                cursor,
                freeze: freeze.unwrap_or(self.screenshot.config.freeze),
                hide_pid,
                stills: Vec::new(),
                taken: SystemTime::now(),
                failure: None,
            };
            let (program, ipc) = match &requester {
                Requester::Bind => (None, false),
                Requester::Ipc(peer) => (Some(peer.program.clone().unwrap_or_default()), true),
            };
            match &requester {
                Requester::Bind => debug!(?start, "screenshot editor"),
                Requester::Ipc(_) => info!(?start, "screenshot editor for {requester}"),
            }
            let id = self.screenshot_new_job(requester, deliveries, reply, Stage::Editor(editor));
            self.screenshot.interactive = Some(id);
            let config = UiConfig::new(&self.screenshot.config, &self.decorations.config().font);
            let dialog = ScreenshotUi::new(id, start, program, ipc, config);
            // Shown now, or after the dialogs before it; its answer comes back through
            // `screenshot_ui_answered`.
            self.ui_open(Modal::new(dialog), ModalOwner::Screenshot(id), None);
            return Ok(id);
        }
        let deliveries = check_deliveries(resolve_deliveries(deliveries, &self.screenshot.config))?;
        self.screenshot.admit(&requester, interactive, Instant::now())?;

        let source = match &target {
            ScreenshotTarget::Window(_) | ScreenshotTarget::FocusedWindow => {
                self.screenshot_window_source(&target, cursor, frame)?
            }
            _ => self.screenshot_output_source(&target, cursor, hide_pid)?,
        };
        let (width, height) = (source.rect.size.w as u32, source.rect.size.h as u32);
        if deliveries.memory && (width > request::MEMORY_SIDE || height > request::MEMORY_SIDE) {
            return Err(error(
                ErrorCode::InvalidRegion,
                format!(
                    "pixels are returned for at most {0} × {0} pixels, not {width} × {height}",
                    request::MEMORY_SIDE
                ),
            ));
        }
        let logged = format!("{deliveries:?}");
        let id = self.screenshot_new_job(requester, deliveries, reply, Stage::Rendering);
        if let Some(job) = self.screenshot.jobs.get(&id) {
            match &job.requester {
                Requester::Bind => debug!(id = id.0, target = ?source.target, "screenshot"),
                requester => {
                    info!(id = id.0, target = ?source.target, deliveries = logged, "screenshot for {requester}")
                }
            }
        }
        if let Err(err) = self.screenshot_readback(id, source) {
            // Refused at accept after all: the reply is dropped without being called.
            self.screenshot_take_job(id);
            return Err(err);
        }
        Ok(id)
    }

    /// Accepts a screenshot by `requester` delivering `deliveries` (and answering `reply`), in
    /// `stage`: its id.
    fn screenshot_new_job(
        &mut self,
        requester: Requester,
        deliveries: Deliveries,
        reply: Option<ScreenshotReply>,
        stage: Stage,
    ) -> ScreenshotId {
        let id = self.screenshot.next_id();
        self.screenshot.jobs.insert(
            id,
            Job {
                requester,
                target: TakenTarget::AllOutputs,
                deliveries,
                stage,
                action: FinishAction::Done,
                annotations: Vec::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                reply,
                region: Rectangle::default(),
                scale: 1.0,
                width: 0,
                height: 0,
                hdr_content: false,
                taken: SystemTime::now(),
                timer: None,
                clipboard: None,
                hdr: None,
            },
        );
        id
    }

    /// Starts reading screenshot `id`'s image back from `source`, timed from now ([`TIMEOUT`]).
    fn screenshot_readback(&mut self, id: ScreenshotId, source: Source) -> Result<(), ScreenshotError> {
        let (width, height) = (source.rect.size.w as u32, source.rect.size.h as u32);
        let Some((renderer, _)) = self.backend.primary_renderer_mut() else {
            return Err(render_failed("there is no GPU to render on"));
        };
        let (readback, fences) =
            Readback::start(renderer, source.texture, source.rect, source.opaque).map_err(render_failed)?;
        // The HDR picture goes next to a saved file and nowhere else: not on the clipboard, not
        // into an fd and not back as pixels. It is an extra, and a screenshot is taken without
        // it when it cannot be read.
        let saves = self
            .screenshot
            .jobs
            .get(&id)
            .is_some_and(|job| !job.deliveries.memory && !matches!(job.deliveries.save, SaveTarget::No));
        let hdr = source.hdr.filter(|_| saves).and_then(|hdr| {
            let sdr = crate::color::math::conversion(&ImageDescription::SDR_SRGB, &hdr.state);
            match Readback::start_hdr(renderer, hdr.texture, hdr.rect, source.opaque) {
                Ok((readback, fences)) => Some((HdrReadback { readback, sdr }, fences)),
                Err(err) => {
                    warn!("cannot read the screenshot's HDR picture back: {err}");
                    None
                }
            }
        });
        let (hdr, hdr_fences) = match hdr {
            Some((hdr, fences)) => (Some(hdr), fences),
            None => (None, Vec::new()),
        };
        let timer = self
            .handle
            .insert_source(Timer::from_duration(TIMEOUT), move |_, _, state| {
                state.screenshot_fail(id, error(ErrorCode::Timeout, "the screenshot took longer than 60 s"));
                TimeoutAction::Drop
            })
            .map_err(|err| warn!("cannot time the screenshot out: {err}"))
            .ok();
        let Some(job) = self.screenshot.jobs.get_mut(&id) else {
            if let Some(timer) = timer {
                self.handle.remove(timer);
            }
            return Ok(());
        };
        job.stage = Stage::Readback(readback);
        job.target = source.target;
        job.region = source.region;
        job.scale = source.scale;
        job.width = width;
        job.height = height;
        job.hdr_content = source.hdr_content;
        job.taken = source.taken;
        job.timer = timer;
        // Before any strip is taken in: the image waits for the HDR picture's strips too.
        job.hdr = hdr;
        let mut ready = Vec::new();
        let strips = fences
            .into_iter()
            .map(|strip| (false, strip))
            .chain(hdr_fences.into_iter().map(|strip| (true, strip)));
        for (hdr, (index, fence)) in strips {
            let Some(fence) = fence else {
                ready.push((hdr, index));
                continue;
            };
            let watched = self.handle.insert_source(
                Generic::new(fence, Interest::READ, Mode::OneShot),
                move |_, _, state| {
                    state.screenshot_strip_ready(id, hdr, index);
                    Ok(PostAction::Remove)
                },
            );
            if let Err(err) = watched {
                // Mapping waits for the copy instead: rare, and bounded by one strip.
                warn!(
                    "cannot watch a screenshot readback fence, waiting for it: {}",
                    err.error
                );
                ready.push((hdr, index));
            }
        }
        for (hdr, index) in ready {
            self.screenshot_strip_ready(id, hdr, index);
        }
        Ok(())
    }

    /// The `screenshot` action (contract A17, 03 §14.2): for a bind (`Requester::Bind`, `reply`
    /// None) and for the IPC `action` method (`Requester::Ipc` from the admitted peer, so the
    /// peer's policy applies; `reply` completes the IPC job). Deliveries come from `[screenshot]`
    /// overridden by the action's booleans. While the editor is up the action cancels it ("Print
    /// again cancels", SH-23); while another dialog is up it does nothing. Errors at accept are
    /// returned; later ones go to `reply`.
    pub fn screenshot_action(
        &mut self,
        spec: &ScreenshotAction,
        requester: Requester,
        reply: Option<ScreenshotReply>,
    ) -> Result<ScreenshotId, ScreenshotError> {
        if let Some(id) = self.screenshot.interactive {
            self.screenshot_fail(id, error(ErrorCode::Cancelled, "the screenshot was cancelled"));
            return Err(error(ErrorCode::Cancelled, "the open screenshot editor was cancelled"));
        }
        if self.ui.is_modal() {
            info!("screenshot requested by {requester} while a dialog is up: nothing is taken");
            return Err(error(ErrorCode::Busy, "a dialog is up"));
        }
        let request = request_from_action(spec, &self.screenshot.config, requester);
        self.screenshot(request, reply)
    }

    /// The `screenshot` arm of `run_action` (contract A17, A22): a bind's errors are logged; an
    /// IPC origin gets a job whose completion is the `{screenshot}` reply.
    pub(crate) fn screenshot_arm(&mut self, spec: &ScreenshotAction, origin: &ActionOrigin) -> ActionStart {
        match origin {
            ActionOrigin::Bind => {
                match self.screenshot_action(spec, Requester::Bind, None) {
                    // The bind pressed again over the editor it opened: that cancels it (SH-23).
                    Err(err) if err.code == ErrorCode::Cancelled => debug!("screenshot: {}", err.message),
                    Err(err) => warn!(code = %err.code, "screenshot: {}", err.message),
                    Ok(_) => {}
                }
                ActionStart::Done(Ok(ActionReply::default()))
            }
            ActionOrigin::Ipc { conn, peer } => {
                let requester = Requester::Ipc(IpcPeer {
                    connection: conn.0,
                    pid: peer.pid.and_then(|pid| i32::try_from(pid).ok()),
                    program: peer.program.clone(),
                    class: ClientClass::Regular,
                });
                let job = self.ipc.new_job(*conn);
                let reply: ScreenshotReply =
                    Box::new(move |state: &mut Skarn, result| state.ipc.complete(job, action_reply(result)));
                match self.screenshot_action(spec, requester, Some(reply)) {
                    Ok(_) => ActionStart::Pending(job),
                    // The server forgets the job the arm did not return.
                    Err(err) => ActionStart::Done(Err(IpcError::new(err.code, err.message))),
                }
            }
            ActionOrigin::SyntheticBind { conn } => {
                let peer = self.ipc.connections.get(conn).map(|connection| &connection.peer);
                let requester = Requester::Ipc(IpcPeer {
                    connection: conn.0,
                    pid: peer.and_then(|peer| peer.pid).and_then(|pid| i32::try_from(pid).ok()),
                    program: peer.and_then(|peer| peer.program.clone()),
                    class: ClientClass::Regular,
                });
                if let Err(err) = self.screenshot_action(spec, requester, None) {
                    warn!(code = %err.code, "screenshot: {}", err.message);
                }
                ActionStart::Done(Ok(ActionReply::default()))
            }
        }
    }

    /// Cancels `id` in any stage: GPU work finishes but is discarded, and the worker drops the job
    /// at its next step, removing its temporary file; `reply` gets `cancelled`. A job whose file
    /// is already in place completes: the worker decides.
    pub fn screenshot_cancel(&mut self, id: ScreenshotId) {
        let Some(job) = self.screenshot.jobs.get(&id) else {
            return;
        };
        job.cancel.store(true, Ordering::Relaxed);
        if matches!(job.stage, Stage::Worker) {
            // Its `Done` says whether the cancel came in time.
            return;
        }
        self.screenshot_fail(id, error(ErrorCode::Cancelled, "the screenshot was cancelled"));
    }

    /// An IPC connection closed: its screenshots are cancelled and its rate limit forgotten.
    pub fn screenshot_connection_closed(&mut self, connection: u64) {
        self.screenshot.buckets.remove(&connection);
        let ids: Vec<ScreenshotId> = self
            .screenshot
            .jobs
            .iter()
            .filter(|(_, job)| job.requester.connection() == Some(connection))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.screenshot_cancel(id);
        }
    }

    /// Whether the interactive tool is up (or waiting to be shown), and for which request.
    #[allow(dead_code)] // The editor and the IPC (SHOT.7, IPC.15).
    pub fn screenshot_interactive(&self) -> Option<ScreenshotId> {
        self.screenshot.interactive
    }

    /// An output was added or removed (`on_output_added`, `on_output_removed`): an open editor
    /// is cancelled with `outputs-changed` (SH-25). Screenshots being read back keep their
    /// stills.
    pub(crate) fn screenshot_outputs_changed(&mut self) {
        if let Some(id) = self.screenshot.interactive {
            self.screenshot_fail(id, error(ErrorCode::OutputsChanged, "the outputs changed"));
        }
    }

    /// The session locked (the body of `on_lock_changed(true)`, contract A11): an open editor is
    /// cancelled with `locked` before the lock surface is shown (SH-25).
    pub(crate) fn screenshot_session_locked(&mut self) {
        if let Some(id) = self.screenshot.interactive {
            self.screenshot_fail(id, error(ErrorCode::Locked, "the session was locked"));
        }
    }

    /// The editor of screenshot `id` is about to show (its [`Dialog::prepare`](crate::ui::Dialog)):
    /// with freeze, every output's still and display copy are rendered now, and their colour is
    /// held until the editor closes (SH-9, SH-10); without, only the windows are listed. `Err`
    /// refuses the editor, which is then answered as cancelled for that reason (a failure is
    /// reported as itself).
    pub(crate) fn screenshot_ui_prepare(&mut self, id: ScreenshotId) -> Result<Prepared, Cancel> {
        let Some(Job {
            stage: Stage::Editor(editor),
            ..
        }) = self.screenshot.jobs.get(&id)
        else {
            return Err(Cancel::Unavailable);
        };
        let (cursor, freeze, hide_pid) = (editor.cursor, editor.freeze, editor.hide_pid);
        let (outputs, _) = self.screenshot_layout().map_err(|_| Cancel::Unavailable)?;
        let infos: Vec<OutputInfo> = outputs
            .iter()
            .filter_map(|output| OutputInfo::of(output, self.space.output_geometry(output)?))
            .collect();
        let (stills, views, windows, taken) = if freeze {
            match self.screenshot_render_stills(&outputs, cursor, true, hide_pid) {
                Ok(frozen) => (frozen.stills, frozen.views, frozen.windows, frozen.taken),
                Err(err) => {
                    if let Some(Job {
                        stage: Stage::Editor(editor),
                        ..
                    }) = self.screenshot.jobs.get_mut(&id)
                    {
                        editor.failure = Some(err);
                    }
                    return Err(Cancel::Unavailable);
                }
            }
        } else {
            (Vec::new(), Vec::new(), self.frozen_windows(), SystemTime::now())
        };
        let held: Vec<String> = views.iter().map(|view| view.name.clone()).collect();
        if !held.is_empty() {
            self.set_color_hold(&held, true);
            self.screenshot.holds = held;
        }
        if let Some(Job {
            stage: Stage::Editor(editor),
            ..
        }) = self.screenshot.jobs.get_mut(&id)
        {
            editor.stills = stills;
            editor.taken = taken;
        }
        Ok(Prepared {
            outputs: infos,
            views,
            windows,
            focused_output: self.focused_output().map(|output| output.name()),
            // The editor finds it: the keyboard focus is the dialogs' now.
            focused_window: None,
            max_side: self.capture_max_side().min(MAX_EXPORT_SIDE),
            clipboard: true,
        })
    }

    /// The editor of screenshot `id` closed, however it ended: the colours it held are released.
    pub(crate) fn screenshot_ui_closed(&mut self, id: ScreenshotId) {
        let holds = std::mem::take(&mut self.screenshot.holds);
        if !holds.is_empty() {
            debug!(id = id.0, "the screenshot editor closed; colour holds released");
            self.set_color_hold(&holds, false);
        }
    }

    /// The editor of screenshot `id` answered `outcome` (`ui_answer`): the selection is exported
    /// with its annotations, delivered as the way it was finished says ([`finish_deliveries`]),
    /// or the screenshot is cancelled.
    pub(crate) fn screenshot_ui_answered(&mut self, id: ScreenshotId, outcome: ScreenshotOutcome) {
        match outcome {
            ScreenshotOutcome::Cancel(reason) => {
                let failure = match self.screenshot.jobs.get_mut(&id) {
                    Some(Job {
                        stage: Stage::Editor(editor),
                        ..
                    }) => editor.failure.take(),
                    _ => None,
                };
                self.screenshot_fail(id, failure.unwrap_or_else(|| cancel_error(reason)));
            }
            ScreenshotOutcome::Finish {
                action,
                selection,
                annotations,
            } => {
                if let Err(err) = self.screenshot_finish(id, action, selection, annotations) {
                    self.screenshot_fail(id, err);
                }
            }
        }
    }

    /// Screenshot `id` was finished with `action` on `selection`: its image is made from the
    /// frozen stills (or stills rendered now) and read back; the editor is gone with the next
    /// frame, and another may open meanwhile.
    fn screenshot_finish(
        &mut self,
        id: ScreenshotId,
        action: FinishAction,
        selection: Rectangle<f64, Logical>,
        annotations: Vec<Annotation>,
    ) -> Result<(), ScreenshotError> {
        let Some(job) = self.screenshot.jobs.get_mut(&id) else {
            // Cancelled meanwhile.
            return Ok(());
        };
        let Stage::Editor(editor) = std::mem::replace(&mut job.stage, Stage::Rendering) else {
            return Ok(());
        };
        job.action = action;
        job.annotations = annotations;
        let done = std::mem::take(&mut job.deliveries);
        job.deliveries = finish_deliveries(action, done, &self.screenshot.config)?;
        if self.screenshot.interactive == Some(id) {
            self.screenshot.interactive = None;
        }
        debug!(id = id.0, ?action, ?selection, "screenshot editor finished");
        let (outputs, grid_outputs) = self.screenshot_layout()?;
        let frozen = editor.freeze.then_some((editor.stills, editor.taken));
        let target = TakenTarget::Region(selection.to_i32_round());
        let source = self.screenshot_region_source(
            selection,
            target,
            &outputs,
            &grid_outputs,
            frozen,
            editor.cursor,
            editor.hide_pid,
        )?;
        self.screenshot_readback(id, source)
    }

    /// The worker channel's callback.
    pub(crate) fn screenshot_worker_event(&mut self, event: WorkerEvent) {
        match event {
            WorkerEvent::ClipboardPng { id, png } => {
                if self
                    .screenshot
                    .jobs
                    .get(&id)
                    .is_some_and(|job| job.deliveries.clipboard)
                {
                    self.screenshot_copy(id, CompositorSelection::Png(png));
                }
            }
            WorkerEvent::Done { id, result } => match result {
                Ok(output) => {
                    let ocr = self
                        .screenshot
                        .jobs
                        .get(&id)
                        .is_some_and(|job| job.action == FinishAction::Ocr);
                    // "No text found" leaves the clipboard as it was (03 §12).
                    match output.text.as_deref() {
                        Some(text) if ocr && !text.trim().is_empty() => {
                            self.screenshot_copy(id, CompositorSelection::Text(text.into()))
                        }
                        _ => {}
                    }
                    self.screenshot_delivered(id, output, None)
                }
                Err(err) => self.screenshot_fail(id, err),
            },
        }
    }

    /// The output-based targets: an output's still whole, or a region or all outputs cropped from
    /// one still or composed from several (03 §4.3, §4.4).
    fn screenshot_output_source(
        &mut self,
        target: &ScreenshotTarget,
        cursor: bool,
        hide_pid: Option<i32>,
    ) -> Result<Source, ScreenshotError> {
        let (outputs, grid_outputs) = self.screenshot_layout()?;
        let single = match target {
            ScreenshotTarget::Output(name) => Some(
                outputs
                    .iter()
                    .find(|output| output.name() == *name)
                    .cloned()
                    .ok_or_else(|| error(ErrorCode::NoSuchOutput, format!("there is no output {name}")))?,
            ),
            ScreenshotTarget::FocusedOutput => Some(
                self.focused_output()
                    .ok_or_else(|| error(ErrorCode::NoOutputs, "there is no output"))?,
            ),
            _ => None,
        };
        if let Some(output) = single {
            let frozen = self.screenshot_render_stills(std::slice::from_ref(&output), cursor, false, hide_pid)?;
            let still = frozen
                .stills
                .into_iter()
                .next()
                .ok_or_else(|| render_failed("the output has no mode"))?;
            let rect = Rectangle::from_size((still.size.w, still.size.h).into());
            return Ok(Source {
                rect,
                opaque: true,
                target: TakenTarget::Output(still.name.clone()),
                region: still.area.to_f64(),
                scale: still.scale,
                hdr_content: still.hdr_content,
                taken: frozen.taken,
                hdr: still.hdr.filter(|_| still.hdr_content).map(|hdr| HdrSource {
                    texture: hdr.texture,
                    rect,
                    state: hdr.state,
                }),
                texture: still.texture,
            });
        }
        let (region, taken_target) = match target {
            ScreenshotTarget::Region(rect) => (rect.to_f64(), TakenTarget::Region(*rect)),
            _ => {
                let bbox = grid_outputs
                    .iter()
                    .map(|output| output.area)
                    .reduce(|a, b| a.merge(b))
                    .ok_or_else(|| error(ErrorCode::NoOutputs, "there is no output"))?;
                (bbox.to_f64(), TakenTarget::AllOutputs)
            }
        };
        self.screenshot_region_source(region, taken_target, &outputs, &grid_outputs, None, cursor, hide_pid)
    }

    /// The outputs in space order, with their areas and scales as the export grid sees them.
    fn screenshot_layout(&self) -> Result<(Vec<Output>, Vec<GridOutput>), ScreenshotError> {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let grid_outputs: Vec<GridOutput> = outputs
            .iter()
            .filter_map(|output| {
                Some(GridOutput {
                    area: self.space.output_geometry(output)?,
                    scale: output.current_scale().fractional_scale(),
                })
            })
            .collect();
        if grid_outputs.len() != outputs.len() {
            return Err(render_failed("an output is not in the layout"));
        }
        Ok((outputs, grid_outputs))
    }

    /// `region` (global logical) on its export grid: cropped from one still, or composed from
    /// the stills of the outputs it overlaps (03 §4.3, §4.4). The stills are `frozen` (every
    /// output's, taken then) or, without, rendered now.
    #[allow(clippy::too_many_arguments)]
    fn screenshot_region_source(
        &mut self,
        region: Rectangle<f64, Logical>,
        taken_target: TakenTarget,
        outputs: &[Output],
        grid_outputs: &[GridOutput],
        frozen: Option<(Vec<Still>, SystemTime)>,
        cursor: bool,
        hide_pid: Option<i32>,
    ) -> Result<Source, ScreenshotError> {
        let max_side = self.capture_max_side().min(MAX_EXPORT_SIDE);
        let grid = compose::export_grid(region, grid_outputs, max_side)
            .map_err(|code| error(code, format!("the region {region:?} is empty or on no output")))?;
        // The outputs the region overlaps, in space order.
        let touched: Vec<usize> = (0..outputs.len())
            .filter(|index| {
                grid_outputs[*index]
                    .area
                    .to_f64()
                    .intersection(region)
                    .is_some_and(|rect| !rect.is_empty())
            })
            .collect();
        let (stills, taken) = match frozen {
            Some(frozen) => frozen,
            None => {
                let chosen: Vec<Output> = touched.iter().map(|index| outputs[*index].clone()).collect();
                let frozen = self.screenshot_render_stills(&chosen, cursor, false, hide_pid)?;
                (frozen.stills, frozen.taken)
            }
        };
        let stills: Vec<(usize, Still)> = stills
            .into_iter()
            .filter_map(|still| {
                let index = outputs.iter().position(|output| output.name() == still.name)?;
                touched.contains(&index).then_some((index, still))
            })
            .collect();
        let hdr_content = stills.iter().any(|(_, still)| still.hdr_content);
        let crop = Rectangle::<i32, smithay::utils::Buffer>::new(
            (grid.left, grid.top).into(),
            (grid.size.w, grid.size.h).into(),
        );
        let single = match stills.as_slice() {
            [(index, still)] if *index == grid.anchor && !grid.lowered => {
                Rectangle::from_size((still.size.w, still.size.h).into())
                    .contains_rect(crop)
                    .then_some(still)
            }
            _ => None,
        };
        // The HDR picture, when a screen in HDR mode with HDR content is in the region: made as
        // the image is, from the pictures of the screens in HDR mode and the stills of the others.
        let wants_hdr = stills.iter().any(|(_, still)| still.hdr_content && still.hdr.is_some());
        let (texture, rect, hdr) = match single {
            // Inside one still: its pixels, nothing rendered (bit-exact).
            Some(still) => {
                let hdr = still.hdr.clone().filter(|_| wants_hdr).map(|hdr| HdrSource {
                    texture: hdr.texture,
                    rect: crop,
                    state: hdr.state,
                });
                (still.texture.clone(), crop, hdr)
            }
            None => {
                let Some((renderer, _)) = self.backend.primary_renderer_mut() else {
                    return Err(render_failed("there is no GPU to render on"));
                };
                let parts: Vec<(usize, &crate::render::VulkanTexture)> =
                    stills.iter().map(|(index, still)| (*index, &still.texture)).collect();
                let (texture, _sync) =
                    compose::compose(renderer, &grid, grid_outputs, &parts).map_err(render_failed)?;
                let rect = Rectangle::from_size((grid.size.w, grid.size.h).into());
                // In the state of the screen the region is anchored at, when that one is in HDR
                // mode, else of the first that is.
                let state = stills
                    .iter()
                    .filter(|(index, _)| *index == grid.anchor)
                    .chain(stills.iter())
                    .find_map(|(_, still)| still.hdr.as_ref().map(|hdr| hdr.state))
                    .filter(|_| wants_hdr);
                let hdr = state.and_then(|state| {
                    let parts: Vec<compose::Part<'_>> = stills
                        .iter()
                        .map(|(index, still)| match &still.hdr {
                            Some(hdr) => (*index, &hdr.texture, hdr.state.description),
                            None => (*index, &still.texture, ImageDescription::SDR_SRGB),
                        })
                        .collect();
                    match compose::compose_hdr(renderer, &grid, grid_outputs, &parts, state) {
                        Ok((texture, _sync)) => Some(HdrSource { texture, rect, state }),
                        Err(err) => {
                            warn!("cannot compose the screenshot's HDR picture: {err}");
                            None
                        }
                    }
                });
                (texture, rect, hdr)
            }
        };
        Ok(Source {
            texture,
            rect,
            opaque: true,
            target: taken_target,
            region: grid.region(grid_outputs),
            scale: grid.scale,
            hdr_content,
            taken,
            hdr,
        })
    }

    /// A window's client area (or with `frame` its frame) as its client drew it, occlusion-free,
    /// also for a minimized window or one on a hidden workspace (03 §4.2), over transparent.
    fn screenshot_window_source(
        &mut self,
        target: &ScreenshotTarget,
        cursor: bool,
        frame: bool,
    ) -> Result<Source, ScreenshotError> {
        let identifier: String = match target {
            ScreenshotTarget::Window(id) => {
                if self.capture.toplevel(id).is_none() {
                    return Err(error(ErrorCode::NoSuchWindow, format!("there is no window {id}")));
                }
                id.clone()
            }
            _ => {
                let focused = self
                    .focused_window()
                    .ok_or_else(|| error(ErrorCode::NoSuchWindow, "no window has the keyboard focus"))?;
                self.capture
                    .toplevels()
                    .find(|info| *info.window == focused)
                    .map(|info| info.identifier.to_string())
                    .ok_or_else(|| error(ErrorCode::NoSuchWindow, "the focused window is not listed yet"))?
            }
        };
        let place = self
            .window_place(&identifier)
            .ok_or_else(|| error(ErrorCode::NoSuchWindow, format!("there is no window {identifier}")))?;
        let client = self
            .capture_geometry(&CaptureSource::Toplevel(identifier.as_str().into()))
            .ok_or_else(|| error(ErrorCode::NoSuchWindow, format!("there is no window {identifier}")))?;
        let framed = if frame && place.on_screen() {
            crate::backend::render_elements::decoration_frame(&self.decorations, &self.space, &place.window)
                .map(|(rect, _)| rect)
        } else {
            if frame {
                debug!("a window off screen is taken without its frame");
            }
            None
        };
        let (area, geometry) = match framed {
            Some(rect) => (
                rect,
                SourceGeometry::toplevel(rect, client.scale.x, self.capture_max_side()),
            ),
            None => (place.area, client),
        };
        // The roll-off's cap is the peak of the display the window is shown on.
        let shown_on = self
            .space
            .outputs_for_element(&place.window)
            .first()
            .and_then(|output| output_color(&self.backend, output));
        let peak = shown_on.map_or(
            crate::backend::hdr::DEFAULT_MAX_LUMINANCE,
            crate::backend::hdr::OutputColor::display_peak,
        );
        // The HDR picture is the window as that display, in HDR mode, shows it.
        let hdr_state = shown_on
            .map(|color| color.state)
            .filter(|state| self.screenshot.config.hdr && state.is_hdr());
        let still = OutputColorState {
            hdr_to_sdr: self.screenshot.config.hdr_to_sdr(peak),
            ..OutputColorState::SDR
        };
        let companions = if place.on_screen() {
            scene::companions(&self.space, &place.window, place.area)
        } else {
            Vec::new()
        };
        let taken = SystemTime::now();
        let pointer = scene::CapturePointer {
            cursor: &self.backend.cursor,
            status: &self.cursor_status,
            location: self.pointer.current_location(),
            // A dragged icon belongs to the screen, not to the window under it.
            dnd_icon: None,
            now: self.clock.now().into(),
        };
        let node = self.backend.primary_node;
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return Err(render_failed("there is no GPU to render on"));
        };
        let renderer = &mut device.renderer;
        let saved = renderer.output_color();
        renderer.set_output_color(still);
        let pointer = (cursor && place.on_screen()).then_some(&pointer);
        let built = match framed {
            Some(rect) => scene::framed_window_scene(
                renderer,
                &place.window,
                rect,
                &self.space,
                &mut self.decorations,
                &companions,
                &geometry,
                pointer,
            ),
            None => scene::window_scene(renderer, &place.window, place.area, &companions, &geometry, pointer),
        };
        let drawn = render_scene_into(
            renderer,
            &built,
            cursor,
            Fourcc::Abgr8888,
            geometry.size,
            geometry.content_scale(),
        );
        let hdr_content = built.hdr_content();
        let rect = Rectangle::from_size((geometry.size.w, geometry.size.h).into());
        let hdr_state = hdr_state
            .filter(|_| hdr_content && drawn.is_ok() && renderer.offscreen_formats().contains(&Fourcc::Abgr16161616f));
        let hdr_drawn = hdr_state.and_then(|state| {
            renderer.set_output_color(state);
            let drawn = render_scene_into(
                renderer,
                &built,
                cursor,
                Fourcc::Abgr16161616f,
                geometry.size,
                geometry.content_scale(),
            );
            match drawn {
                Ok((texture, sync)) => Some((HdrSource { texture, rect, state }, sync)),
                Err(err) => {
                    warn!("cannot render the screenshot's HDR picture: {err}");
                    None
                }
            }
        });
        renderer.set_output_color(saved);
        let (texture, sync) = drawn.map_err(render_failed)?;
        let built = std::rc::Rc::new(built);
        self.capture_keep(fence_fd(&sync), &built);
        let hdr = hdr_drawn.map(|(hdr, sync)| {
            self.capture_keep(fence_fd(&sync), &built);
            hdr
        });
        Ok(Source {
            texture,
            rect,
            opaque: false,
            target: TakenTarget::Window(identifier),
            region: area.to_f64(),
            scale: geometry.scale.x,
            hdr_content,
            taken,
            hdr,
        })
    }

    /// Strip `index` of screenshot `id` (of its HDR picture with `hdr`) is readable: copied in;
    /// once all of both are, the image goes on. The HDR picture is an extra: when a strip of it
    /// cannot be read, the screenshot goes on without it.
    fn screenshot_strip_ready(&mut self, id: ScreenshotId, hdr: bool, index: usize) {
        let Some(Job {
            stage: Stage::Readback(readback),
            hdr: picture,
            ..
        }) = self.screenshot.jobs.get_mut(&id)
        else {
            // Cancelled or failed meanwhile: the copy is dropped with its readback.
            return;
        };
        let node = self.backend.primary_node;
        let Some(device) = self.backend.devices.get_mut(&node) else {
            self.screenshot_fail(id, render_failed("the GPU is gone"));
            return;
        };
        if hdr {
            if let Some(Err(err)) = picture
                .as_mut()
                .map(|picture| picture.readback.strip_ready(&mut device.renderer, index))
            {
                warn!(id = id.0, "cannot read the screenshot's HDR picture back: {err}");
                *picture = None;
            }
        } else if let Err(err) = readback.strip_ready(&mut device.renderer, index) {
            self.screenshot_fail(id, render_failed(err));
            return;
        }
        if readback.is_complete() && picture.as_ref().map_or(true, |picture| picture.readback.is_complete()) {
            self.screenshot_image_ready(id);
        }
    }

    /// Screenshot `id`'s image is in: its pixels are returned, or the worker takes it.
    fn screenshot_image_ready(&mut self, id: ScreenshotId) {
        // What the worker needs of the compositor: OCR runs as a program Skarn started would, and
        // text boxes take `[decorations] font` when `text_font` is empty.
        let ocr = self
            .screenshot
            .jobs
            .get(&id)
            .is_some_and(|job| job.action == FinishAction::Ocr)
            .then(|| (self.child_env(), self.screenshot.path_env.home.clone()));
        let text_font = UiConfig::new(&self.screenshot.config, &self.decorations.config().font).font;
        let Some(job) = self.screenshot.jobs.get_mut(&id) else {
            return;
        };
        let Stage::Readback(readback) = std::mem::replace(&mut job.stage, Stage::Worker) else {
            return;
        };
        let image = readback.into_image();
        let hdr = job.hdr.take().map(|hdr| hdr.readback.into_hdr(hdr.sdr));
        if job.deliveries.memory {
            let pixels = straight_pixels(&image);
            self.screenshot_delivered(id, WorkerOutput::default(), Some(pixels));
            return;
        }
        let config = &self.screenshot.config;
        let save = match &job.deliveries.save {
            SaveTarget::No => None,
            SaveTarget::Template => Some(SavePlan::Template {
                template: config.path.clone(),
                taken: job.taken,
                env: self.screenshot.path_env.clone(),
            }),
            SaveTarget::Path { path, overwrite } => Some(SavePlan::Path {
                path: path.clone(),
                overwrite: *overwrite,
            }),
        };
        // A notification without a file shows the image through a thumbnail.
        let thumbnail = match (&save, &self.screenshot.thumbnails) {
            (None, Some(dir)) if job.deliveries.notify => Some(notify::thumbnail_path(dir, id)),
            _ => None,
        };
        let ocr = ocr.map(|(env, cwd)| ocr::OcrPlan {
            command: config.ocr_command.clone(),
            language: config.ocr_language.as_str().to_owned(),
            dpi: ocr::dpi(job.scale),
            timeout: ocr::TIMEOUT,
            env,
            cwd,
        });
        let work = worker::Job {
            id,
            image,
            hdr,
            // The editor's annotations, drawn at the export's resolution: the region's corner
            // is the image's.
            annotations: std::mem::take(&mut job.annotations),
            map: annotate::ToPixels {
                origin: job.region.loc,
                scale: job.scale,
            },
            text_font,
            clipboard_png: job.deliveries.clipboard,
            save,
            fd: job.deliveries.fd.take(),
            compression: config.png_compression,
            ocr,
            thumbnail,
            cancel: job.cancel.clone(),
        };
        if self.screenshot.worker.is_none() {
            let started = Worker::start(&self.handle, |event, state: &mut Skarn| {
                state.screenshot_worker_event(event)
            });
            match started {
                Ok(worker) => self.screenshot.worker = Some(worker),
                Err(err) => {
                    let message = format!("cannot start the screenshot worker: {err}");
                    self.screenshot_fail(id, error(ErrorCode::EncodeFailed, message));
                    return;
                }
            }
        }
        let submitted = self
            .screenshot
            .worker
            .as_ref()
            .is_some_and(|worker| worker.submit(work).is_ok());
        if !submitted {
            let message = "the screenshot worker has too many screenshots waiting";
            self.screenshot_fail(id, error(ErrorCode::Busy, message));
        }
    }

    /// Screenshot `id` is delivered, as `output` (the worker's) and `pixels` say: everyone who
    /// follows screenshots learns of it ([`Skarn::on_screenshot_taken`]), then the one who asked.
    fn screenshot_delivered(&mut self, id: ScreenshotId, output: WorkerOutput, pixels: Option<Vec<u8>>) {
        let Some(job) = self.screenshot_take_job(id) else {
            return;
        };
        let done = ScreenshotDone {
            id,
            requester: job.requester,
            target: job.target,
            time_ms: Duration::from(self.clock.now()).as_millis() as u64,
            action: job.action,
            width: job.width,
            height: job.height,
            scale: job.scale,
            region: job.region,
            path: output.path,
            hdr_path: output.hdr_path,
            bytes: output.bytes,
            clipboard: job.clipboard,
            text: output.text,
            hdr_content: job.hdr_content,
            pixels,
        };
        if let Some(path) = &done.hdr_path {
            info!(id = id.0, "the screenshot's HDR picture saved as {}", path.display());
        }
        match (&done.requester, &done.path) {
            (Requester::Bind, Some(path)) => info!(id = id.0, "screenshot saved as {}", path.display()),
            (requester, path) => info!(
                id = id.0,
                path = ?path.as_deref().map(Path::display),
                bytes = done.bytes,
                "screenshot for {requester} delivered"
            ),
        }
        if job.deliveries.notify {
            self.screenshot_notify(id, notify::Outcome::delivered(&done, output.thumbnail.as_deref()));
        }
        self.on_screenshot_taken(&done.taken());
        if let Some(reply) = job.reply {
            reply(self, Ok(done));
        }
    }

    /// Screenshot `id` failed with `err` (or was cancelled): the worker drops what it has of it,
    /// a bind's failure is logged, the IPC's goes to its reply.
    pub(crate) fn screenshot_fail(&mut self, id: ScreenshotId, err: ScreenshotError) {
        let Some(job) = self.screenshot_take_job(id) else {
            return;
        };
        job.cancel.store(true, Ordering::Relaxed);
        if matches!(job.stage, Stage::Editor(_)) {
            // Its editor, up or waiting, closes without an answer (it has had its answer, if
            // that is why it fails); the modal manager does it with its next turn.
            self.ui.remove_owner(ModalOwner::Screenshot(id));
        }
        match (&job.requester, err.code) {
            (_, ErrorCode::Cancelled) => debug!(id = id.0, "screenshot cancelled"),
            (Requester::Bind, code) => warn!(id = id.0, %code, "the screenshot failed: {}", err.message),
            (requester, code) => info!(id = id.0, %code, "the screenshot for {requester} failed: {}", err.message),
        }
        if job.deliveries.notify {
            let outcome = match err.code {
                ErrorCode::Cancelled => notify::Outcome::Cancelled,
                _ => notify::Outcome::Failed(&err.message),
            };
            self.screenshot_notify(id, outcome);
        }
        if let Some(reply) = job.reply {
            reply(self, Err(err));
        }
    }

    /// Announces how screenshot `id` ended, through the portal; without one the notification is
    /// dropped (logged).
    fn screenshot_notify(&mut self, id: ScreenshotId, outcome: notify::Outcome<'_>) {
        let Some(notification) = notify::notification(outcome) else {
            return;
        };
        match self.notify(notification) {
            Ok(serial) => debug!(id = id.0, serial, "screenshot notification sent"),
            Err(err) => debug!(id = id.0, "no screenshot notification: {err}"),
        }
    }

    /// Makes `data` the clipboard for screenshot `id` and records it in the job. A selection
    /// Skarn refuses to hold (larger than [`crate::selection::MAX_OWNED_BYTES`]) is logged and
    /// leaves the clipboard as it was: the screenshot is still delivered otherwise, and its
    /// `clipboard` says nothing was copied.
    fn screenshot_copy(&mut self, id: ScreenshotId, data: CompositorSelection) {
        let content = match data {
            CompositorSelection::Png(_) => ClipboardContent::Image,
            CompositorSelection::Text(_) => ClipboardContent::Text,
        };
        if self.set_compositor_clipboard(data) == 0 {
            warn!(id = id.0, "the screenshot is too large for the clipboard; not copied");
            return;
        }
        debug!(id = id.0, ?content, "screenshot copied to the clipboard");
        if let Some(job) = self.screenshot.jobs.get_mut(&id) {
            job.clipboard = Some(content);
        }
    }

    /// Removes screenshot `id` with its timer.
    fn screenshot_take_job(&mut self, id: ScreenshotId) -> Option<Job> {
        let job = self.screenshot.jobs.remove(&id)?;
        if self.screenshot.interactive == Some(id) {
            self.screenshot.interactive = None;
        }
        if let Some(timer) = job.timer {
            self.handle.remove(timer);
        }
        Some(job)
    }
}

#[cfg(test)]
mod finish_tests {
    use super::*;

    fn done(save: SaveTarget, clipboard: bool) -> Deliveries {
        Deliveries {
            save,
            clipboard,
            notify: true,
            fd: None,
            memory: false,
        }
    }

    /// What each way of finishing the editor delivers (03 §3.4, contract A19).
    #[test]
    fn each_way_of_finishing_delivers_what_it_says() {
        let config = ScreenshotConfig::default();
        let bind = || done(SaveTarget::Template, true);
        // Done: the request's (a bind's: save and copy).
        let got = finish_deliveries(FinishAction::Done, bind(), &config).unwrap();
        assert_eq!(got.save, SaveTarget::Template);
        assert!(got.clipboard && got.notify);
        // Copy also saves by default; without `copy_saves` it only copies.
        let got = finish_deliveries(FinishAction::Copy, bind(), &config).unwrap();
        assert_eq!(got.save, SaveTarget::Template);
        assert!(got.clipboard);
        let only_copy = ScreenshotConfig {
            copy_saves: false,
            ..ScreenshotConfig::default()
        };
        let got = finish_deliveries(FinishAction::Copy, bind(), &only_copy).unwrap();
        assert_eq!(got.save, SaveTarget::No);
        assert!(got.clipboard, "the clipboard alone");
        // Copy copies even when Done would not.
        let got = finish_deliveries(FinishAction::Copy, done(SaveTarget::No, false), &only_copy).unwrap();
        assert!(got.clipboard);
        // Save saves whatever Done would do, to a path the request named.
        let got = finish_deliveries(FinishAction::Save, done(SaveTarget::No, true), &config).unwrap();
        assert_eq!(got.save, SaveTarget::Template);
        assert!(!got.clipboard);
        let path = || SaveTarget::Path {
            path: "/tmp/a.png".into(),
            overwrite: false,
        };
        let got = finish_deliveries(FinishAction::Save, done(path(), false), &config).unwrap();
        assert_eq!(got.save, path());
        // OCR saves the image by default, and without `ocr_save` still reads the text.
        // Its text goes to the clipboard in place of the image.
        let got = finish_deliveries(FinishAction::Ocr, bind(), &config).unwrap();
        assert_eq!(got.save, SaveTarget::Template);
        assert!(!got.clipboard);
        let no_save = ScreenshotConfig {
            ocr_save: false,
            ..ScreenshotConfig::default()
        };
        let got = finish_deliveries(FinishAction::Ocr, bind(), &no_save).unwrap();
        assert_eq!(got.save, SaveTarget::No);
        // Done with nothing to deliver.
        let err = finish_deliveries(FinishAction::Done, done(SaveTarget::No, false), &config).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidParams);
    }

    #[test]
    fn an_editor_closed_without_an_answer_is_cancelled_or_outputs_changed() {
        assert_eq!(cancel_error(Cancel::Dismissed).code, ErrorCode::Cancelled);
        assert_eq!(cancel_error(Cancel::ParentClosed).code, ErrorCode::Cancelled);
        assert_eq!(cancel_error(Cancel::Unavailable).code, ErrorCode::OutputsChanged);
    }
}
