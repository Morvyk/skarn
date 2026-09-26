//! Stills: one frame of a source, for a screenshot or for the colour of a pixel.
//!
//! A still is a capture of its own ([`CaptureEngine`](super::CaptureEngine)) into one shm buffer
//! the engine makes, with the pointer painted in or not. Skarn draws a new session's first frame
//! at once and whole, so the first frame is the picture: it is copied out of the buffer and
//! handed to the D-Bus side as an [`Image`] (upright and sRGB, as Skarn captures everything,
//! HDR outputs clipped at reference white), and the capture goes. A capture that ends first
//! fails the screenshot, and so does one to which Skarn sends no constraints in time (the
//! engine's timeout). The D-Bus side giving up (its request was closed) stops the capture, when
//! it says so ([`MediaCommand::CancelScreenshot`]) or when the still finds its answer unwanted.
//!
//! "The screen" is the only output when there is one, else every output as laid out (all
//! outputs), which only Skarn's portal manager makes: without its all-outputs sources, several
//! outputs make no single screenshot.
//!
//! [`MediaCommand::CancelScreenshot`]: crate::media::api::MediaCommand::CancelScreenshot

use std::collections::HashMap;

use tokio::sync::oneshot;
use wayland_client::protocol::wl_output::Transform;
use wayland_client::protocol::wl_shm::Format;

use super::buffers::Memory;
use super::frame::Frame;
use super::pacing::MAX_FPS;
use super::shm;
use super::{Allocation, CaptureEnd, CaptureEvent, CaptureId, CaptureOptions};
use crate::media::MediaState;
use crate::media::api::{CastError, Image, OpId, PixelOrder, ScreenshotSource, SourceRef};

/// Where a still's picture goes.
pub type StillReply = oneshot::Sender<Result<Image, CastError>>;

/// A still waiting for its frame.
#[derive(Debug)]
struct Still {
    capture: CaptureId,
    reply: StillReply,
}

/// The stills being taken, by the D-Bus side's number.
#[derive(Debug, Default)]
pub struct Stills {
    stills: HashMap<OpId, Still>,
}

impl Stills {
    /// Whether no still is being taken.
    pub fn is_empty(&self) -> bool {
        self.stills.is_empty()
    }

    /// Takes still `id` with `capture`, answering `reply`; returns the capture of a still that
    /// had the number before, which is stopped.
    fn insert(&mut self, id: OpId, capture: CaptureId, reply: StillReply) -> Option<CaptureId> {
        let old = self.stills.insert(id, Still { capture, reply });
        old.map(|old| old.capture)
    }

    /// Forgets still `id`.
    fn remove(&mut self, id: OpId) -> Option<Still> {
        self.stills.remove(&id)
    }

    /// The stills whose answer nobody waits for any more.
    fn unwanted(&self) -> Vec<OpId> {
        let unwanted = self.stills.iter().filter(|(_, still)| still.reply.is_closed());
        unwanted.map(|(id, _)| *id).collect()
    }

    /// The captures of the stills.
    fn captures(&self) -> Vec<CaptureId> {
        self.stills.values().map(|still| still.capture).collect()
    }

    /// The still that `capture` takes.
    fn of(&self, capture: CaptureId) -> Option<OpId> {
        let mut stills = self.stills.iter();
        stills.find(|(_, still)| still.capture == capture).map(|(id, _)| *id)
    }
}

/// Why a still's capture ended before its frame, for the D-Bus side.
fn still_error(end: CaptureEnd) -> CastError {
    match end {
        CaptureEnd::Stopped => CastError::SourceGone,
        CaptureEnd::Timeout => CastError::Timeout("buffer constraints"),
        CaptureEnd::Failed(reason) => CastError::Wayland(reason),
    }
}

impl MediaState {
    /// Takes one frame of `source` with the pointer when `paint_cursors`
    /// (`MediaCommand::Screenshot`) and answers `reply` with it, or at once with why it cannot.
    pub fn screenshot(&mut self, id: OpId, source: ScreenshotSource, paint_cursors: bool, reply: StillReply) {
        let source = match source {
            ScreenshotSource::Screen => match self.screen() {
                Ok(source) => source,
                Err(err) => {
                    tracing::warn!(still = id, "no screenshot of the screen: {err}");
                    // The D-Bus side may have given up waiting.
                    let _ = reply.send(Err(err));
                    return;
                }
            },
            ScreenshotSource::Source(source) => source,
        };
        let options = CaptureOptions {
            paint_cursors,
            // One frame, as soon as Skarn has drawn it.
            max_fps: MAX_FPS,
            buffers: Allocation::Own { count: 1 },
        };
        match self.start_capture(&source, options) {
            Ok(capture) => {
                tracing::debug!(still = id, capture, "taking a still of {source:?}");
                if let Some(old) = self.stills_mut().insert(id, capture, reply) {
                    tracing::warn!(still = id, "a still under a number still in use");
                    self.capture_mut().stop(old);
                }
            }
            Err(err) => {
                tracing::warn!(still = id, "cannot take a still of {source:?}: {err}");
                let _ = reply.send(Err(err));
            }
        }
    }

    /// Stops still `id` without an answer (`MediaCommand::CancelScreenshot`).
    pub fn cancel_screenshot(&mut self, id: OpId) {
        if let Some(still) = self.stills_mut().remove(id) {
            tracing::debug!(still = id, "still stopped: nobody waits for it");
            self.capture_mut().stop(still.capture);
        }
    }

    /// The source of "the screen" (see the module documentation).
    fn screen(&self) -> Result<SourceRef, CastError> {
        let mut outputs = self.model().outputs();
        match (outputs.next(), outputs.next()) {
            (None, _) => Err(CastError::SourceGone),
            (Some(only), None) => Ok(SourceRef::Output {
                name: only.info.name.clone(),
            }),
            (Some(_), Some(_)) if self.capabilities().all_outputs_source => Ok(SourceRef::AllOutputs),
            (Some(_), Some(_)) => Err(CastError::Unsupported),
        }
    }

    /// Hands every still whose frame came its picture, and every still whose capture ended its
    /// error; drops the stills nobody waits for any more. Runs after the casts' service, which
    /// leaves the stills' events to them.
    pub fn service_stills(&mut self) {
        for id in self.stills().unwanted() {
            self.cancel_screenshot(id);
        }
        let captures = self.stills().captures();
        if captures.is_empty() {
            return;
        }
        for (capture, event) in self.capture_mut().take_events_of(|capture| captures.contains(&capture)) {
            let outcome = match event {
                CaptureEvent::Frame(frame) => self.picture(capture, &frame),
                CaptureEvent::Ended(end) => Err(still_error(end)),
                // The engine's own buffers fit the constraints, and are never imported.
                CaptureEvent::Constraints(_) | CaptureEvent::ImportFailed(_) => continue,
            };
            let Some(id) = self.stills().of(capture) else {
                continue;
            };
            let Some(still) = self.stills_mut().remove(id) else {
                continue;
            };
            self.capture_mut().stop(capture);
            match &outcome {
                Ok(image) => tracing::info!(still = id, "took a still of {}x{}", image.width, image.height),
                Err(err) => tracing::warn!(still = id, "the still failed: {err}"),
            }
            // The D-Bus side may have given up waiting.
            let _ = still.reply.send(outcome);
        }
    }

    /// A copy of `frame`, captured by `capture` into a buffer of its own.
    fn picture(&self, capture: CaptureId, frame: &Frame) -> Result<Image, CastError> {
        let slot = self
            .capture()
            .capture(capture)
            .and_then(|capture| capture.slot(frame.slot))
            .ok_or_else(|| CastError::Wayland("the frame's buffer is gone".into()))?;
        // A still captures into shm buffers of its own: the portal never reads a dma-buf.
        let Memory::Shm(buffer) = slot.memory() else {
            return Err(CastError::Wayland("the frame is not in shared memory".into()));
        };
        let format = buffer.format();
        let order = match shm::rgb_offsets(format) {
            Some([2, 1, 0]) => PixelOrder::Bgra,
            Some(_) => PixelOrder::Rgba,
            None => return Err(CastError::Wayland(format!("a frame in {format:?}"))),
        };
        if frame.transform != Transform::Normal {
            // Skarn's captures are upright; a transform would be news.
            tracing::warn!(capture, "a still turned {:?}: kept as it is", frame.transform);
        }
        let data = buffer
            .read()
            .map_err(|err| CastError::Wayland(format!("cannot read the frame: {err}")))?;
        let (width, height) = buffer.size();
        Ok(Image {
            width,
            height,
            stride: buffer.stride() as usize,
            order,
            alpha: matches!(format, Format::Argb8888 | Format::Abgr8888),
            data,
        })
    }
}
