//! The debug tools: what the media side sees and does, without D-Bus in between.
//!
//! `debug model` prints Skarn's outputs and windows as the media thread keeps them. `debug
//! capture` runs the capture engine on one source as a ScreenCast stream would, into shm
//! buffers of its own, prints a line per frame and writes the last one as a PPM image: with an
//! idle source only the first frame comes, and further ones only while something changes.
//! `debug stream` publishes one source as a PipeWire stream exactly as Start does, prints the
//! node to play and streams until SIGINT (Ctrl-C) or SIGTERM.
//!
//! `debug model` and `debug capture` run on the main thread without the media thread's loop:
//! [`Media::connect`] for the startup, then [`Media::dispatch`] between the capture engine's
//! ticks. `debug stream` runs that loop on the main thread, with PipeWire inside it, and sends
//! it the D-Bus side's commands from a second thread, which waits for the signals. From a
//! terminal the tools are ordinary clients (see [`cli::DebugTool`] for what Skarn shows them).

use std::fmt::Write as _;
use std::path::Path;
use std::pin::pin;
use std::time::{Duration, Instant};

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use wayland_client::Connection;
use wayland_client::protocol::wl_shm::Format;

use crate::capture::buffers::{Memory, Rect};
use crate::capture::cursor;
use crate::capture::frame::Frame;
use crate::capture::pacing::{self, MAX_FPS};
use crate::capture::shm::{self, ShmBuffer};
use crate::capture::{Allocation, CaptureEnd, CaptureEvent, CaptureId, CaptureOptions};
use crate::media::api::{
    self, CastError, CastRequest, CursorMode, CursorModes, EndReason, MediaCommand, MediaEnd, MediaEvent, MediaEvents,
    MediaHandle, SourceRef, SourceTypes, StreamInfo,
};
use crate::media::model::{Model, ToplevelInfo};
use crate::media::{Media, MediaState};
use crate::{Exit, cli};

/// How many buffers `debug capture` rotates through.
const BUFFERS: usize = 2;

/// How long `debug capture` waits for a frame before it says that none came, and again.
const IDLE_NOTE: Duration = Duration::from_secs(5);

/// Runs `tool` on `connection`.
pub fn run(connection: Connection, tool: cli::DebugTool) -> Exit {
    match tool {
        cli::DebugTool::Model => model(connection),
        cli::DebugTool::Capture {
            source,
            frames,
            out,
            cursor,
        } => match capture(connection, &source, frames, out.as_deref(), cursor) {
            Ok(()) => Exit::Normal,
            Err(err) => {
                eprintln!("xdg-desktop-portal-skarn: debug capture: {err}");
                Exit::Fatal
            }
        },
        cli::DebugTool::Stream { source, cursor } => match stream(connection, &source, cursor) {
            Ok(()) => Exit::Normal,
            Err(err) => {
                eprintln!("xdg-desktop-portal-skarn: debug stream: {err}");
                Exit::Fatal
            }
        },
    }
}

/// `debug model`: what the media side sees of Skarn, printed after the startup roundtrips.
fn model(connection: Connection) -> Exit {
    // The environment batch goes nowhere: nobody applies it here.
    let (_media, _unread, media_end) = api::channels();
    match Media::connect(connection, media_end.events) {
        Ok(media) => {
            print!("{}", media.state());
            Exit::Normal
        }
        Err(err) => {
            tracing::error!("debug model: {err}");
            Exit::Fatal
        }
    }
}

/// `debug capture`: `frames` frames of `source`, the last one written to `out`.
fn capture(
    connection: Connection,
    source: &cli::Source,
    frames: u32,
    out: Option<&Path>,
    cursor: bool,
) -> Result<(), String> {
    let (_media, _unread, media_end) = api::channels();
    let mut media = Media::connect(connection, media_end.events).map_err(|err| err.to_string())?;
    let (source, label, max_fps) = resolve(media.state(), source)?;
    let options = CaptureOptions {
        paint_cursors: cursor,
        max_fps,
        buffers: Allocation::Own { count: BUFFERS },
    };
    let id = media
        .state_mut()
        .start_capture(&source, options)
        .map_err(|err| format!("cannot capture {label}: {err}"))?;
    let pointer = if cursor { " with the pointer" } else { "" };
    println!("capturing {label}{pointer}, at most {max_fps} frames a second");

    let mut run = Run::new(frames, out.is_some());
    let result = loop {
        let now = Instant::now();
        media.state_mut().capture_mut().tick(now);
        if let Err(err) = run.handle_events(media.state_mut(), id) {
            break Err(err);
        }
        if run.delivered >= frames {
            break Ok(());
        }
        let note_at = run.note_at();
        if now >= note_at {
            run.notes += 1;
            println!(
                "  … no frame for {} s: nothing changed on the source (Skarn sends a frame only when it does)",
                run.waiting_since.elapsed().as_secs()
            );
            continue;
        }
        let wake = media
            .state()
            .capture()
            .next_wakeup()
            .map_or(note_at, |at| at.min(note_at));
        if let Err(ended) = media.dispatch(Some(wake.saturating_duration_since(Instant::now()))) {
            break Err(ended.to_string());
        }
    };
    media.state_mut().capture_mut().stop(id);
    result?;

    if let (Some(path), Some(image)) = (out, &run.image) {
        std::fs::write(path, image.ppm()).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
        println!("wrote frame {} to {}", run.delivered, path.display());
    }
    Ok(())
}

/// The session `debug stream`'s cast belongs to.
const STREAM_SESSION: &str = "debug stream";

/// `debug stream`: publishes `source` as a PipeWire stream with the pointer as `cursor` says,
/// until SIGINT or SIGTERM (then `Ok`), or until the stream or the connection ends.
fn stream(connection: Connection, source: &cli::Source, cursor: cli::CursorMode) -> Result<(), String> {
    let cursor = match cursor {
        cli::CursorMode::Hidden => CursorMode::Hidden,
        cli::CursorMode::Embedded => CursorMode::Embedded,
        cli::CursorMode::Metadata => CursorMode::Metadata,
    };
    let (
        media,
        events,
        MediaEnd {
            commands,
            events: sender,
        },
    ) = api::channels();
    let loop_side = Media::connect(connection, sender).map_err(|err| err.to_string())?;
    let (source, label, _) = resolve(loop_side.state(), source)?;
    if cursor == CursorMode::Metadata {
        metadata_offered(loop_side.state())?;
    }

    // The signals are caught from here on: Ctrl-C stops the stream, not the process.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start a runtime for the signals: {err}"))?;
    let stop = {
        let _entered = runtime.enter();
        terminated().map_err(|err| format!("cannot handle SIGINT and SIGTERM: {err}"))?
    };
    let (reply, started) = oneshot::channel();
    let request = CastRequest {
        source,
        stream_id: "0".into(),
        logical_size: None,
    };
    media
        .send(MediaCommand::StartCasts {
            session: STREAM_SESSION.into(),
            casts: vec![request],
            cursor,
            reply,
        })
        .map_err(|err| err.to_string())?;
    let watcher = std::thread::Builder::new()
        .name("debug-stream".into())
        .spawn(move || runtime.block_on(watch(media, events, started, stop, label)))
        .map_err(|err| format!("cannot start a thread: {err}"))?;

    let ran = loop_side.run(commands);
    // The loop ends on the watcher's Shutdown, or with the connection, which ends the watcher.
    let watched = watcher
        .join()
        .unwrap_or_else(|_| Err("the signal thread panicked".into()));
    ran.map_err(|ended| ended.to_string())?;
    watched
}

/// Resolves on SIGINT or SIGTERM, whose handlers are installed when this is called. Must run
/// inside a runtime.
fn terminated() -> std::io::Result<impl Future<Output = ()> + Send> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = term.recv() => {}
        }
    })
}

/// Waits for `debug stream`'s cast to start and prints how to play it, then until `stop` or the
/// cast's end; then stops the cast and the media side's loop.
async fn watch(
    media: MediaHandle,
    mut events: MediaEvents,
    started: oneshot::Receiver<Result<Vec<StreamInfo>, CastError>>,
    stop: impl Future<Output = ()>,
    label: String,
) -> Result<(), String> {
    let mut stop = pin!(stop);
    let outcome = async {
        let infos = tokio::select! {
            answer = started => match answer {
                Ok(Ok(infos)) => infos,
                Ok(Err(err)) => return Err(format!("cannot stream {label}: {err}")),
                Err(_) => return Err("the media side ended before the stream started".into()),
            },
            () = &mut stop => return Ok(()),
        };
        for info in &infos {
            let serial = info.serial.map_or("unknown".into(), |serial| serial.to_string());
            let (width, height) = info.size;
            println!(
                "streaming {label} ({width}x{height} logical) as PipeWire node {} (object.serial {serial})",
                info.node_id
            );
            println!(
                "play it with: gst-launch-1.0 pipewiresrc path={} ! videoconvert ! autovideosink",
                info.node_id
            );
        }
        println!("Ctrl-C stops the stream");
        loop {
            tokio::select! {
                () = &mut stop => return Ok(()),
                event = events.recv() => match event {
                    Some(MediaEvent::CastEnded { reason, .. }) => {
                        return Err(format!("the stream ended: {}", end_reason(reason)));
                    }
                    Some(MediaEvent::Fatal(reason)) => return Err(reason),
                    Some(MediaEvent::Disconnected) | None => return Err("Skarn closed the connection".into()),
                    // Environment batches and the like are for the D-Bus side.
                    Some(_) => {}
                },
            }
        }
    }
    .await;
    if outcome.is_ok() {
        println!("stopped");
    }
    // Gone already if the loop ended first.
    let _ = media.send(MediaCommand::StopCasts {
        session: STREAM_SESSION.into(),
    });
    let _ = media.send(MediaCommand::Shutdown);
    outcome
}

/// Why a stream ended, for people.
fn end_reason(reason: EndReason) -> &'static str {
    match reason {
        EndReason::SourceGone => "its source went away (an output unplugged, a window closed)",
        EndReason::CaptureFailed => "capturing it kept failing (the log says why)",
        EndReason::StreamFailed => "the PipeWire stream failed (the log says why)",
        EndReason::PipeWireGone => "the PipeWire daemon went away",
    }
}

/// The source `source` names, how to call it, and the most frames a second to ask for: the
/// output's refresh, or the fastest output's for a window or all outputs.
fn resolve(state: &MediaState, source: &cli::Source) -> Result<(SourceRef, String, u32), String> {
    let model = state.model();
    let capabilities = state.capabilities();
    let types = capabilities.source_types;
    let hidden = "Skarn does not offer this client the capture globals (it shows them to ordinary clients only with \
                  [capture] clients = \"unsandboxed\")";
    let fastest = || {
        model
            .outputs()
            .map(|output| pacing::refresh_fps(output.info.refresh_mhz))
            .max()
            .unwrap_or(MAX_FPS)
    };
    match source {
        cli::Source::Output(name) => {
            if !types.contains(SourceTypes::MONITOR) {
                return Err(hidden.into());
            }
            let Some(output) = model.output(name) else {
                let names: Vec<&str> = model.outputs().map(|output| output.info.name.as_str()).collect();
                return Err(format!(
                    "no output is named {name:?}; the outputs are {}",
                    list_or_none(&names)
                ));
            };
            let max_fps = pacing::refresh_fps(output.info.refresh_mhz);
            Ok((
                SourceRef::Output { name: name.clone() },
                format!("output {name}"),
                max_fps,
            ))
        }
        cli::Source::Window(query) => {
            if !types.contains(SourceTypes::WINDOW) {
                return Err(hidden.into());
            }
            let window = find_window(model, query)?;
            let label = format!("window {} ({:?}, {:?})", window.identifier, window.app_id, window.title);
            let source = SourceRef::Toplevel {
                identifier: window.identifier.clone(),
            };
            Ok((source, label, fastest()))
        }
        cli::Source::AllOutputs => {
            if !types.contains(SourceTypes::MONITOR) {
                return Err(hidden.into());
            }
            let unbound = "--all-outputs needs skarn_portal_manager_v1, which Skarn shows a client it did not \
                           start only with SKARN_ALLOW_UNPRIVILEGED_PORTAL=1";
            if !state.portal().is_bound() {
                return Err(unbound.into());
            }
            if !capabilities.all_outputs_source {
                return Err("this Skarn has no all-outputs sources (no all_outputs_source capability)".into());
            }
            if model.outputs().next().is_none() {
                return Err("there is no output".into());
            }
            Ok((SourceRef::AllOutputs, "all outputs (all monitors)".into(), fastest()))
        }
    }
}

/// Whether streams may show the pointer beside the frames (`--cursor metadata`), as Start offers
/// it, and why not.
fn metadata_offered(state: &MediaState) -> Result<(), String> {
    if state.capabilities().cursor_modes.contains(CursorModes::METADATA) {
        return Ok(());
    }
    Err(if !cursor::metadata_allowed() {
        format!("--cursor metadata: {} is set", cursor::NO_METADATA_ENV)
    } else if !state.portal().is_bound() {
        "--cursor metadata needs skarn_portal_manager_v1, which Skarn shows a client it did not start only with \
         SKARN_ALLOW_UNPRIVILEGED_PORTAL=1"
            .into()
    } else if !state.capabilities().cursor_sessions {
        "--cursor metadata needs Skarn's cursor sessions, which this Skarn does not offer (no cursor_sessions \
         capability)"
            .into()
    } else {
        "--cursor metadata needs a seat with a pointer, which Skarn does not offer".into()
    })
}

/// The window `query` names: by its identifier, or by an app id only one window has.
fn find_window<'a>(model: &'a Model, query: &str) -> Result<&'a ToplevelInfo, String> {
    if let Some(window) = model.toplevel(query) {
        return Ok(window);
    }
    let matching: Vec<&ToplevelInfo> = model.toplevels().filter(|window| window.app_id == query).collect();
    match matching[..] {
        [window] => Ok(window),
        [] => {
            let windows: Vec<String> = model
                .toplevels()
                .map(|window| format!("{} ({})", window.identifier, window.app_id))
                .collect();
            Err(format!(
                "no window has the identifier or app id {query:?}; the windows are {}",
                list_or_none(&windows)
            ))
        }
        _ => {
            let identifiers: Vec<&str> = matching.iter().map(|window| window.identifier.as_str()).collect();
            Err(format!(
                "{} windows have the app id {query:?}; name one by its identifier: {}",
                matching.len(),
                identifiers.join(", ")
            ))
        }
    }
}

fn list_or_none<T: AsRef<str>>(items: &[T]) -> String {
    if items.is_empty() {
        "(none)".into()
    } else {
        items.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(", ")
    }
}

/// Where `debug capture` stands.
struct Run {
    frames: u32,
    /// Whether the last frame is kept for the file.
    keep: bool,
    delivered: u32,
    /// The previous frame's timestamp.
    last_timestamp: Option<Duration>,
    /// Since when a frame is awaited, and how many notes said that none came.
    waiting_since: Instant,
    notes: u32,
    /// The last frame, when it is written out.
    image: Option<Image>,
}

impl Run {
    fn new(frames: u32, keep: bool) -> Self {
        Run {
            frames,
            keep,
            delivered: 0,
            last_timestamp: None,
            waiting_since: Instant::now(),
            notes: 0,
            image: None,
        }
    }

    /// When the next note is due that no frame came.
    fn note_at(&self) -> Instant {
        self.waiting_since + IDLE_NOTE * (self.notes + 1)
    }

    /// Prints what capture `id` did, keeps the last frame, and hands every buffer back.
    fn handle_events(&mut self, state: &mut MediaState, id: CaptureId) -> Result<(), String> {
        for (_, event) in state.capture_mut().take_events() {
            match event {
                CaptureEvent::Constraints(constraints) => println!("constraints: {constraints}"),
                CaptureEvent::Frame(frame) => {
                    self.delivered += 1;
                    println!("{}", self.describe(&frame));
                    self.last_timestamp = Some(frame.timestamp);
                    self.waiting_since = Instant::now();
                    self.notes = 0;
                    if self.keep && self.delivered == self.frames {
                        self.image = Some(Image::read(state, id, &frame)?);
                    }
                    state.capture_mut().release(id, frame.slot, Instant::now());
                }
                // Only buffers a stream brings are imported.
                CaptureEvent::ImportFailed(key) => return Err(format!("Skarn refused to import {key}")),
                CaptureEvent::Ended(CaptureEnd::Stopped) => {
                    return Err(
                        "Skarn stopped the capture: the source went away (an output unplugged, a window closed), or \
                         this client may no longer capture"
                            .into(),
                    );
                }
                CaptureEvent::Ended(end) => return Err(end.to_string()),
            }
        }
        Ok(())
    }

    /// The line printed for `frame`.
    fn describe(&self, frame: &Frame) -> String {
        let mut line = format!(
            "frame {}/{}: {}",
            self.delivered,
            self.frames,
            describe_damage(&frame.damage, frame.size)
        );
        let seconds = frame.timestamp.as_secs_f64();
        if frame.presented {
            let _ = write!(line, ", presented at {seconds:.6} s");
        } else {
            let _ = write!(line, ", ready at {seconds:.6} s (no presentation time)");
        }
        if let Some(last) = self.last_timestamp {
            let interval = frame.timestamp.as_secs_f64() - last.as_secs_f64();
            let _ = write!(line, " ({:+.2} ms)", interval * 1000.0);
        }
        let wait = frame.ready_at.saturating_duration_since(frame.requested_at);
        let _ = write!(line, ", ready {:.2} ms after the request", wait.as_secs_f64() * 1000.0);
        line
    }
}

/// A frame's damage for people: all, none, or the rectangles.
fn describe_damage(damage: &[Rect], size: (u32, u32)) -> String {
    match damage {
        [] => "no damage".into(),
        [rect] if *rect == Rect::of_size(size) => "full damage".into(),
        rects => {
            let shown: Vec<String> = rects.iter().take(4).map(Rect::to_string).collect();
            let more = if rects.len() > 4 { ", …" } else { "" };
            let plural = if rects.len() == 1 { "" } else { "s" };
            format!("damage {} rect{plural}: {}{more}", rects.len(), shown.join(", "))
        }
    }
}

/// A frame's pixels as the compositor wrote them.
struct Image {
    width: u32,
    height: u32,
    format: Format,
    stride: usize,
    data: Vec<u8>,
}

impl Image {
    /// Copies `frame` out of its buffer of capture `id`.
    fn read(state: &MediaState, id: CaptureId, frame: &Frame) -> Result<Image, String> {
        let slot = state
            .capture()
            .capture(id)
            .and_then(|capture| capture.slot(frame.slot))
            .ok_or("the frame's buffer is gone")?;
        match slot.memory() {
            Memory::Shm(buffer) => Image::from_shm(buffer).map_err(|err| format!("cannot read the frame: {err}")),
            // `debug capture` captures into shm buffers of its own: the portal never reads a
            // dma-buf.
            Memory::Dmabuf(_) => Err("the frame is in a dma-buf, which the portal never reads".into()),
        }
    }

    fn from_shm(buffer: &ShmBuffer) -> std::io::Result<Image> {
        let (width, height) = buffer.size();
        Ok(Image {
            width,
            height,
            format: buffer.format(),
            stride: buffer.stride() as usize,
            data: buffer.read()?,
        })
    }

    /// The image as a binary PPM (P6): RGB, 8 bits each, alpha and padding dropped.
    fn ppm(&self) -> Vec<u8> {
        let [red, green, blue] = shm::rgb_offsets(self.format).expect("captured in a layout with RGB offsets");
        let (width, height) = (self.width as usize, self.height as usize);
        let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
        ppm.reserve(width * height * 3);
        for row in self.data.chunks(self.stride).take(height) {
            for pixel in row[..width * 4].chunks_exact(4) {
                ppm.extend_from_slice(&[pixel[red], pixel[green], pixel[blue]]);
            }
        }
        ppm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_puts_the_channels_in_rgb_order() {
        // Two pixels a row, a padded stride, two rows: B G R X in memory for XRGB8888.
        let data = vec![
            1, 2, 3, 255, 4, 5, 6, 255, 0, 0, 0, 0, //
            7, 8, 9, 255, 10, 11, 12, 255, 0, 0, 0, 0,
        ];
        let mut image = Image {
            width: 2,
            height: 2,
            format: Format::Xrgb8888,
            stride: 12,
            data,
        };
        let header = b"P6\n2 2\n255\n";
        let ppm = image.ppm();
        assert_eq!(ppm[..header.len()], header[..]);
        assert_eq!(ppm[header.len()..], [3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);

        // R G B A in memory for ABGR8888.
        image.format = Format::Abgr8888;
        assert_eq!(image.ppm()[header.len()..], [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn damage_is_described_for_people() {
        let size = (64, 32);
        assert_eq!(describe_damage(&[Rect::of_size(size)], size), "full damage");
        assert_eq!(describe_damage(&[], size), "no damage");
        assert_eq!(
            describe_damage(&[Rect::new(1, 2, 3, 4)], size),
            "damage 1 rect: 1,2 3x4"
        );
        let many: Vec<Rect> = (0..6).map(|i| Rect::new(i, 0, 1, 1)).collect();
        assert_eq!(
            describe_damage(&many, size),
            "damage 6 rects: 0,0 1x1, 1,0 1x1, 2,0 1x1, 3,0 1x1, …"
        );
    }

    fn window(model: &mut Model, key: u32, identifier: &str, app_id: &str) {
        model.add_toplevel(key);
        let info = model.toplevel_pending(key).unwrap();
        info.identifier = identifier.into();
        info.app_id = app_id.into();
        model.toplevel_done(key);
    }

    #[test]
    fn windows_are_found_by_identifier_or_a_unique_app_id() {
        let mut model = Model::default();
        assert!(find_window(&model, "x").unwrap_err().contains("(none)"));
        window(&mut model, 1, "aa11", "org.gnome.Nautilus");
        window(&mut model, 2, "bb22", "org.mozilla.firefox");
        window(&mut model, 3, "cc33", "org.mozilla.firefox");
        assert_eq!(find_window(&model, "bb22").unwrap().identifier, "bb22");
        assert_eq!(find_window(&model, "org.gnome.Nautilus").unwrap().identifier, "aa11");
        let err = find_window(&model, "org.mozilla.firefox").unwrap_err();
        assert!(err.contains("2 windows") && err.contains("bb22, cc33"), "{err}");
        let err = find_window(&model, "org.kde.dolphin").unwrap_err();
        assert!(err.contains("aa11 (org.gnome.Nautilus)"), "{err}");
    }
}
