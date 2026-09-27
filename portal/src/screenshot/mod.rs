//! Screenshot: `org.freedesktop.impl.portal.Screenshot` (version 3), which xdg-desktop-portal
//! calls for an application's `org.freedesktop.portal.Screenshot`: a screenshot (Screenshot) or
//! the colour of one pixel (PickColor).
//!
//! # Screenshot
//!
//! The user chooses what a screenshot shows in Skarn's picker, as it is drawn for a screenshot
//! (`MediaCommand::PickScreenshot`): one monitor, all of them ("All monitors", with Skarn's
//! all-outputs sources) or one window, as `target` asks (1: the screen, 2: a window, none: either),
//! with the "Show cursor" switch, off at first. Only a request that is not `interactive`, for
//! the screen, and that the frontend checked against the permission store
//! (`permission_store_checked`) is taken without asking: the whole screen, every monitor as laid
//! out (the only one when there is one), without the pointer. xdg-desktop-portal 1.22 asks the
//! user itself before it passes on such a request, once for each application (its Access
//! dialog, host applications included), and remembers the answer; without the hint the request
//! is handled as an interactive one, so that the picker is the user's consent.
//! `AvailableTargets` offers the screen and a window (3); an area and the active window are
//! not offered.
//!
//! The media thread takes one frame of the source (`MediaCommand::Screenshot`, see
//! `capture/still.rs`), which is written as a PNG ([`png`]) to `Screenshots` in the user's
//! pictures directory, named after the local time. The results carry its `file://` URI, which
//! the frontend hands a sandboxed application through the document portal.
//!
//! # PickColor
//!
//! The user points at a pixel with Skarn's colour picker (`MediaCommand::PickColor`), which
//! answers with the output and the pixel of that output's captures. The media thread takes one
//! frame of that output, without the pointer, and the colour of the pixel there is the result:
//! red, green and blue from 0 to 1, as the capture has them (sRGB; an HDR output clipped at its
//! reference white). Skarn holds the seat after the pick until the picker is closed, so that
//! no window reacts to the pointer before that frame is drawn: the picker is closed once the
//! frame came or failed, not before.
//!
//! # Responses
//!
//! The user cancelled the picker: 1. The requesting window went away, Skarn cannot show a
//! picker, the capture failed, or the file could not be written: 2. Either method runs inside
//! its request ([`RequestGuard::run`]): closing the request drops it, closes the picker or
//! stops the capture, and answers 1.
//!
//! Both pickers are system-modal, and Skarn shows the next dialog as soon as one ends: an
//! application that asked again after every Esc would leave the user nothing but VT switching
//! and the exit binding. So once the user dismissed an application's screenshot picker, its
//! Screenshots that would show it are cancelled (1) without asking for a while, longer when the
//! dismissals go on ([`crate::dismissals`]); a screenshot taken without asking is not held
//! back, and a choice in the picker forgets the dismissals. The colour picker keeps its own:
//! a dismissed one holds back the application's PickColor alone, a pixel picked forgets them.
//! Closing the request is no dismissal.
//!
//! [`RequestGuard::run`]: crate::dbus::request::RequestGuard::run

pub mod png;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use zbus::message::Header;
use zbus::zvariant::OwnedObjectPath;
use zbus::{fdo, interface};

use crate::dbus::PortalCore;
use crate::dbus::options::{self, Options, Reply, Response, Results};
use crate::dismissals::{self, Dismissals, Refusal};
use crate::media::api::{
    self, Capabilities, ColorPick, Image, MediaCommand, MediaGone, MediaHandle, OpId, PersistMode, PickOutcome,
    PickRequest, PickerCancel, PickerTypes, ScreenshotSource, SourceRef, SourceTypes, Undo,
};

/// The D-Bus name of the interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.Screenshot";

/// The version of the interface: 2 brought `permission_store_checked`, 3 `target` and
/// `AvailableTargets`.
pub const VERSION: u32 = 3;

/// How long a screenshot's frame may take once the user chose (or nobody had to): Skarn draws a
/// new capture's first frame at once, so this is only ever reached when something is wrong.
pub const STILL_PATIENCE: Duration = Duration::from_secs(10);

/// The numbers of the stills and of the colour pickers, which stop or close them again.
static NEXT_STILL: AtomicU64 = AtomicU64::new(1);
static NEXT_COLOR_PICKER: AtomicU64 = AtomicU64::new(1);

bitflags::bitflags! {
    /// Screenshot targets as D-Bus spells them (`target`, `AvailableTargets`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Targets: u32 {
        /// The entire screen.
        const SCREEN = 1;
        /// A window the user chooses.
        const WINDOW = 2;
        /// An area the user draws: not offered.
        const AREA = 4;
        /// The active window: not offered.
        const ACTIVE_WINDOW = 8;
    }
}

impl Targets {
    /// What the compositor lets screenshots show: the screen with output captures, a window with
    /// window captures as well.
    pub fn available(capabilities: &Capabilities) -> Targets {
        let mut targets = Targets::empty();
        if capabilities.source_types.contains(SourceTypes::MONITOR) {
            targets |= Targets::SCREEN;
        }
        if capabilities.source_types.contains(SourceTypes::WINDOW) {
            targets |= Targets::WINDOW;
        }
        targets
    }
}

/// The options of a Screenshot call, read leniently ([`options::get`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenshotOpts {
    /// The application would like to choose (`interactive`).
    pub interactive: bool,
    /// What the screenshot is to show (`target`); `None`: either.
    pub target: Option<Targets>,
    /// The frontend asked the user, or the permission store, already
    /// (`permission_store_checked`).
    pub permission_checked: bool,
}

impl ScreenshotOpts {
    /// The options as the frontend passes them. A target that is not one of the offered ones
    /// counts as none (the frontend lets none through), with a warning.
    pub fn parse(options: &Options) -> ScreenshotOpts {
        let target = options::get::<u32>(options, "target").and_then(|target| match target {
            1 => Some(Targets::SCREEN),
            2 => Some(Targets::WINDOW),
            target => {
                tracing::warn!("screenshot target {target} is not offered: either the screen or a window");
                None
            }
        });
        ScreenshotOpts {
            interactive: options::get(options, "interactive").unwrap_or(false),
            target,
            permission_checked: options::get(options, "permission_store_checked").unwrap_or(false),
        }
    }
}

/// How a screenshot is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// The whole screen, without asking.
    Screen,
    /// What the user chooses among these in the picker.
    Ask(PickerTypes),
}

/// How a screenshot with `opts` is taken where the compositor offers `capabilities` (see the
/// module documentation).
pub fn plan(opts: &ScreenshotOpts, capabilities: &Capabilities) -> Plan {
    let screens = PickerTypes::for_request(SourceTypes::MONITOR, capabilities.all_outputs_source);
    let types = match opts.target {
        Some(Targets::WINDOW) => PickerTypes::WINDOW,
        Some(_) => screens,
        None => screens | PickerTypes::WINDOW,
    };
    let asks = opts.interactive || opts.target == Some(Targets::WINDOW) || !opts.permission_checked;
    if asks { Plan::Ask(types) } else { Plan::Screen }
}

/// The Screenshot interface at the portal's path.
pub struct Screenshot {
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
    capabilities: Capabilities,
    /// Where screenshots go; `None`: `Screenshots` in the user's pictures directory, looked up
    /// for each ([`png::screenshots_dir`]).
    dir: Option<PathBuf>,
    /// The applications whose user dismissed their screenshot picker lately, which are not
    /// asked again for a while.
    pickers: Dismissals,
    /// The same for the colour picker.
    color_pickers: Dismissals,
}

impl Screenshot {
    /// The interface of `core`, offering what the compositor does.
    pub fn new(core: &Arc<PortalCore>) -> Self {
        Screenshot {
            core: Arc::downgrade(core),
            capabilities: *core.capabilities(),
            dir: core.screenshot_dir().map(PathBuf::from),
            pickers: Dismissals::new(core.dismissal_cooldown()),
            color_pickers: Dismissals::new(core.dismissal_cooldown()),
        }
    }

    /// The core, while the portal runs.
    fn core(&self) -> fdo::Result<Arc<PortalCore>> {
        self.core
            .upgrade()
            .ok_or_else(|| fdo::Error::Failed("the portal is shutting down".into()))
    }

    /// Takes a screenshot for `app_id` above `parent_window` as `opts` asks, writes it and
    /// returns its URI, or the response the call fails with. The picker is not shown while
    /// `requester` ([`dismissals::requester`]) is held back after a dismissal.
    async fn take(
        &self,
        media: &MediaHandle,
        app_id: &str,
        requester: &str,
        parent_window: &str,
        opts: &ScreenshotOpts,
    ) -> Result<String, Response> {
        let (source, paint_cursors) = match plan(opts, &self.capabilities) {
            Plan::Screen => {
                tracing::info!(app_id, "taking a screenshot of the screen without asking");
                (ScreenshotSource::Screen, false)
            }
            Plan::Ask(types) => {
                if held_back(&self.pickers, requester, app_id, "screenshot picker") {
                    return Err(Response::Cancelled);
                }
                let asked = ask(media, app_id, parent_window, types).await;
                picker_ended(&self.pickers, requester, &asked);
                let (source, cursor_visible) = asked?;
                (ScreenshotSource::Source(source), cursor_visible)
            }
        };
        let image = still(media, source, paint_cursors).await?;
        let Some(dir) = self.dir.clone().or_else(png::screenshots_dir) else {
            tracing::warn!("no home directory to put the screenshot in");
            return Err(Response::Other);
        };
        let time = chrono::Local::now();
        // Encoding a screen takes a while: not on the runtime's only thread.
        let saved = tokio::task::spawn_blocking(move || png::save(&image, &dir, &time)).await;
        let path = match saved {
            Ok(Ok(path)) => path,
            Ok(Err(err)) => {
                tracing::warn!("cannot save the screenshot: {err}");
                return Err(Response::Other);
            }
            Err(err) => {
                tracing::error!("saving the screenshot failed: {err}");
                return Err(Response::Other);
            }
        };
        let uri = skarn_file_chooser::uri::file_uri(&path).ok_or(Response::Other)?;
        tracing::info!(app_id, "screenshot saved as {}", path.display());
        Ok(uri)
    }

    /// Lets the user point at a pixel for `app_id` above `parent_window` and returns its
    /// colour, unless `requester` is held back after a dismissal of its colour picker.
    async fn pick_pixel_color(
        &self,
        media: &MediaHandle,
        app_id: &str,
        requester: &str,
        parent_window: &str,
    ) -> Result<(f64, f64, f64), Response> {
        if held_back(&self.color_pickers, requester, app_id, "colour picker") {
            return Err(Response::Cancelled);
        }
        let picked = pick_pixel(media, parent_window).await;
        picker_ended(&self.color_pickers, requester, &picked);
        let (output, x, y, release) = picked?;
        let color = color_at(media, output, x, y).await;
        // The frame came or failed: Skarn may give the seat back.
        release.now();
        color
    }
}

/// Whether a picker of `requester` is held back: its user dismissed one a moment ago
/// ([`Dismissals`]). Says so once per dismissal at info level, then at debug level.
fn held_back(dismissals: &Dismissals, requester: &str, app_id: &str, picker: &str) -> bool {
    let Some(Refusal { left, first }) = dismissals.refused(requester, Instant::now()) else {
        return false;
    };
    if first {
        tracing::info!(
            app_id,
            "the user dismissed this application's {picker} a moment ago: cancelling without asking for {left:.1?}"
        );
    } else {
        tracing::debug!(app_id, "cancelling without the {picker} for {left:.1?}");
    }
    true
}

/// Remembers how a picker of `requester` ended: dismissed (response 1), it holds the next ones
/// back for a while; answered, the earlier dismissals are forgotten. The other failures are no
/// answer of the user's.
fn picker_ended<T>(dismissals: &Dismissals, requester: &str, outcome: &Result<T, Response>) {
    match outcome {
        Ok(_) => dismissals.accepted(requester),
        Err(Response::Cancelled) => dismissals.dismissed(requester, Instant::now()),
        Err(_) => {}
    }
}

#[interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    /// Takes a screenshot; the results carry its `uri`.
    #[zbus(out_args("response", "results"))]
    async fn screenshot(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, None).await?;
        let opts = ScreenshotOpts::parse(&options);
        tracing::debug!(app_id, "Screenshot: {opts:?}");
        let requester = dismissals::requester(&app_id, handle.as_str());
        let taken = request
            .run(self.take(core.media(), &app_id, &requester, &parent_window, &opts))
            .await;
        let reply = match taken {
            Some(Ok(uri)) => {
                let mut results = Results::new();
                options::insert(&mut results, "uri", uri);
                options::success(results)
            }
            Some(Err(response)) => response.reply(),
            None => {
                tracing::info!(app_id, "the Screenshot was closed");
                Response::Cancelled.reply()
            }
        };
        request.finish().await;
        Ok(reply)
    }

    /// Lets the user point at a pixel; the results carry its `color`.
    #[zbus(out_args("response", "results"))]
    async fn pick_color(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        _options: Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(&hdr)?;
        let request = core.export_request(&handle, None).await?;
        let requester = dismissals::requester(&app_id, handle.as_str());
        let picked = request
            .run(self.pick_pixel_color(core.media(), &app_id, &requester, &parent_window))
            .await;
        let reply = match picked {
            Some(Ok(color)) => {
                tracing::info!(app_id, "picked the colour {color:?}");
                let mut results = Results::new();
                options::insert(&mut results, "color", color);
                options::success(results)
            }
            Some(Err(response)) => response.reply(),
            None => {
                tracing::info!(app_id, "the PickColor was closed");
                Response::Cancelled.reply()
            }
        };
        request.finish().await;
        Ok(reply)
    }

    /// The targets Skarn offers: the screen (1) and a window (2).
    #[zbus(property(emits_changed_signal = "const"))]
    fn available_targets(&self) -> u32 {
        Targets::available(&self.capabilities).bits()
    }

    /// [`VERSION`]; lower-case, as the frontend reads it.
    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// Asks the user with Skarn's picker what the screenshot of `types` shows. Returns the source
/// and the Show cursor switch; fails with [`Response::Cancelled`] only when the user dismissed
/// the picker.
async fn ask(
    media: &MediaHandle,
    app_id: &str,
    parent_window: &str,
    types: PickerTypes,
) -> Result<(SourceRef, bool), Response> {
    let request = PickRequest {
        app_id: app_id.to_owned(),
        app_name: String::new(),
        parent_window: options::parent_window(parent_window).to_owned(),
        types,
        multiple: false,
        persist_mode: PersistMode::None,
        // Screenshots leave the pointer out unless the user wants it.
        cursor_default_visible: false,
        remember_default: false,
        preselect: Vec::new(),
    };
    let id = api::next_picker();
    let (reply, answer) = oneshot::channel();
    media
        .send(MediaCommand::PickScreenshot {
            id,
            req: request,
            reply,
        })
        .map_err(|MediaGone| Response::Other)?;
    let undo = Undo::new(media, MediaCommand::CancelPick { id });
    let outcome = answer.await;
    undo.disarm();
    match outcome {
        Ok(PickOutcome::Selected {
            sources,
            cursor_visible,
            ..
        }) => {
            // Skarn's picker gives one source of the types it offered; anything else goes no
            // further than the log.
            let offered = sources.into_iter().map(|(source, _)| source).find(|source| {
                let kind = match source {
                    SourceRef::Output { .. } => PickerTypes::MONITOR,
                    SourceRef::Toplevel { .. } => PickerTypes::WINDOW,
                    SourceRef::AllOutputs => PickerTypes::ALL_OUTPUTS,
                };
                types.contains(kind)
            });
            match offered {
                Some(source) => {
                    tracing::info!(app_id, "the user chose {source:?} for the screenshot");
                    Ok((source, cursor_visible))
                }
                None => {
                    tracing::warn!("the picker chose nothing the screenshot may show");
                    Err(Response::Other)
                }
            }
        }
        Ok(PickOutcome::Cancelled {
            reason: PickerCancel::Dismissed,
        }) => {
            tracing::info!(app_id, "the user cancelled the screenshot");
            Err(Response::Cancelled)
        }
        Ok(PickOutcome::Cancelled {
            reason: PickerCancel::ParentClosed,
        }) => {
            tracing::info!(app_id, "the requesting window went away while the picker was up");
            Err(Response::Other)
        }
        Ok(PickOutcome::Unavailable) => {
            tracing::warn!("Skarn cannot show a screenshot picker");
            Err(Response::Other)
        }
        Err(_) => {
            tracing::warn!("no answer from the picker: {MediaGone}");
            Err(Response::Other)
        }
    }
}

/// Takes one frame of `source`, with the pointer when `paint_cursors`, and waits for it, up to
/// [`STILL_PATIENCE`]. Dropped before, it stops the capture.
async fn still(media: &MediaHandle, source: ScreenshotSource, paint_cursors: bool) -> Result<Image, Response> {
    let id: OpId = NEXT_STILL.fetch_add(1, Ordering::Relaxed);
    let (reply, answer) = oneshot::channel();
    let command = MediaCommand::Screenshot {
        id,
        source,
        paint_cursors,
        reply,
    };
    media.send(command).map_err(|MediaGone| Response::Other)?;
    let undo = Undo::new(media, MediaCommand::CancelScreenshot { id });
    let Ok(taken) = tokio::time::timeout(STILL_PATIENCE, answer).await else {
        // The capture goes with the undo.
        tracing::warn!("the screenshot was not taken within {STILL_PATIENCE:?}");
        return Err(Response::Other);
    };
    undo.disarm();
    match taken {
        Ok(Ok(image)) => Ok(image),
        Ok(Err(err)) => {
            tracing::warn!("cannot take the screenshot: {err}");
            Err(Response::Other)
        }
        Err(_) => {
            tracing::warn!("the screenshot was not taken: {MediaGone}");
            Err(Response::Other)
        }
    }
}

/// Lets the user point at a pixel with Skarn's colour picker above `parent_window`: the output
/// and the pixel of its captures, and what closes the picker, which holds Skarn's seat after the
/// pick until then (on drop as well). Fails with [`Response::Cancelled`] only when the user
/// dismissed the picker.
async fn pick_pixel<'a>(media: &'a MediaHandle, parent_window: &str) -> Result<(String, i32, i32, Undo<'a>), Response> {
    let id: OpId = NEXT_COLOR_PICKER.fetch_add(1, Ordering::Relaxed);
    let (reply, answer) = oneshot::channel();
    let command = MediaCommand::PickColor {
        id,
        parent_window: options::parent_window(parent_window).to_owned(),
        reply,
    };
    media.send(command).map_err(|MediaGone| Response::Other)?;
    let undo = Undo::new(media, MediaCommand::CancelPickColor { id });
    let failure = match answer.await {
        // Kept until the pixel is captured.
        Ok(ColorPick::Picked { output, x, y }) => return Ok((output, x, y, undo)),
        Ok(ColorPick::Cancelled) => {
            tracing::info!("the user cancelled the colour picker");
            Response::Cancelled
        }
        Ok(ColorPick::Unavailable) => {
            tracing::warn!("Skarn cannot show a colour picker");
            Response::Other
        }
        Err(_) => {
            tracing::warn!("no answer from the colour picker: {MediaGone}");
            Response::Other
        }
    };
    // Answered otherwise, the picker is gone already.
    undo.disarm();
    Err(failure)
}

/// The colour of pixel (`x`, `y`) of a frame of `output`, taken without the pointer: red, green
/// and blue from 0 to 1.
async fn color_at(media: &MediaHandle, output: String, x: i32, y: i32) -> Result<(f64, f64, f64), Response> {
    let source = ScreenshotSource::Source(SourceRef::Output { name: output.clone() });
    let image = still(media, source, false).await?;
    let pixel = u32::try_from(x)
        .ok()
        .zip(u32::try_from(y).ok())
        .and_then(|(x, y)| image.pixel(x, y));
    let Some([red, green, blue, _]) = pixel else {
        // The output changed its mode in between.
        tracing::warn!(
            output,
            x,
            y,
            "the pixel is outside the {}x{} capture",
            image.width,
            image.height
        );
        return Err(Response::Other);
    };
    Ok(color(red, green, blue))
}

/// A colour as PickColor answers it: each channel from 0 to 1.
pub fn color(red: u8, green: u8, blue: u8) -> (f64, f64, f64) {
    let channel = |value: u8| f64::from(value) / 255.0;
    (channel(red), channel(green), channel(blue))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::zvariant::{OwnedValue, Value};

    use super::*;

    fn options(entries: Vec<(&str, Value<'static>)>) -> Options {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect::<HashMap<_, _>>()
    }

    fn skarn(all_outputs_source: bool) -> Capabilities {
        Capabilities {
            source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            all_outputs_source,
            screenshots: true,
            ..Capabilities::default()
        }
    }

    #[test]
    fn options_are_read_as_the_frontend_passes_them() {
        let opts = ScreenshotOpts::parse(&options(vec![
            ("modal", Value::from(true)),
            ("interactive", Value::from(true)),
            ("target", Value::from(2u32)),
            ("permission_store_checked", Value::from(true)),
        ]));
        assert_eq!(
            opts,
            ScreenshotOpts {
                interactive: true,
                target: Some(Targets::WINDOW),
                permission_checked: true,
            }
        );
        assert_eq!(ScreenshotOpts::parse(&options(Vec::new())), ScreenshotOpts::default());
        // Targets that are not offered, and a wrong type, count as none.
        for target in [
            Value::from(4u32),
            Value::from(8u32),
            Value::from(3u32),
            Value::from("1"),
        ] {
            let opts = ScreenshotOpts::parse(&options(vec![("target", target)]));
            assert_eq!(opts.target, None);
        }
    }

    #[test]
    fn only_a_checked_request_for_the_screen_is_taken_without_asking() {
        let screens = PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS;
        let opts = |interactive, target, permission_checked| ScreenshotOpts {
            interactive,
            target,
            permission_checked,
        };
        let skarn = skarn(true);
        assert_eq!(plan(&opts(false, None, true), &skarn), Plan::Screen);
        assert_eq!(plan(&opts(false, Some(Targets::SCREEN), true), &skarn), Plan::Screen);
        // Interactive, a window, or not checked: the picker, for what the target allows.
        assert_eq!(
            plan(&opts(true, Some(Targets::SCREEN), true), &skarn),
            Plan::Ask(screens)
        );
        assert_eq!(
            plan(&opts(false, Some(Targets::WINDOW), true), &skarn),
            Plan::Ask(PickerTypes::WINDOW)
        );
        assert_eq!(
            plan(&opts(false, None, false), &skarn),
            Plan::Ask(screens | PickerTypes::WINDOW)
        );
        assert_eq!(
            plan(&opts(true, None, true), &skarn),
            Plan::Ask(screens | PickerTypes::WINDOW)
        );
        // Without all-outputs sources the picker offers no "All monitors".
        assert_eq!(
            plan(&opts(false, Some(Targets::SCREEN), false), &self::skarn(false)),
            Plan::Ask(PickerTypes::MONITOR)
        );
    }

    #[test]
    fn the_targets_are_what_skarn_captures() {
        assert_eq!(Targets::available(&skarn(true)).bits(), 3);
        let monitors = Capabilities {
            source_types: SourceTypes::MONITOR,
            ..Capabilities::default()
        };
        assert_eq!(Targets::available(&monitors), Targets::SCREEN);
        assert_eq!(Targets::available(&Capabilities::default()), Targets::empty());
    }

    #[test]
    fn colours_are_fractions() {
        assert_eq!(color(0, 255, 51), (0.0, 1.0, 0.2));
    }
}
