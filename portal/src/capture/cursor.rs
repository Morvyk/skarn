//! The pointer beside the frames: ScreenCast's Metadata cursor mode.
//!
//! In that mode the frames show no pointer (the capture session is made without
//! `paint_cursors`); consumers draw it themselves from every buffer's cursor metadata
//! (`pipewire/meta.rs`). Skarn tells where it is through a cursor session on the cast's source
//! (`ext_image_copy_capture_manager_v1.create_pointer_cursor_session`, on the seat's pointer):
//!
//! * `enter` once the pointer's image reaches into the source, `leave` once it is out, hidden,
//!   or over a minimized window;
//! * `position` while it is inside: where its hotspot lands in the frames (the source's buffer
//!   coordinates, letterboxing of a resized window included), outside them when only part of
//!   the image reaches in;
//! * `hotspot`, where the hotspot is in the image, right before the frame of an image whose
//!   hotspot the portal does not know yet, or with the next `enter` when that frame came while
//!   the pointer was out.
//!
//! The image comes through the one capture session the cursor session hands out: premultiplied
//! ARGB8888 at the source's scale, a frame only while the pointer is inside and only when the
//! image changed, new constraints when its size changed. The engine captures it like a source of
//! its own, into one shm buffer ([`CURSOR_FORMATS`]), and the cast copies each frame out
//! ([`read_image`]). An image larger than [`MAX_IMAGE_SIZE`] a side is not captured (Skarn never
//! sends one; another compositor might): the buffers carry the pointer's position and the last
//! image that fitted, until the image fits again. What goes into the cursor metadata is scaled
//! down to its room besides (`pipewire/meta.rs`).
//!
//! A [`Pointer`] keeps what the cursor session told and what the consumer has not heard yet.
//! Every buffer the cast queues says where the pointer is, or that it is not over the source;
//! the first one after a new image or hotspot carries the image too. When only the pointer
//! changed, the cast sends it in a buffer of its own (`cast.rs`).
//!
//! The portal offers the mode when Skarn has cursor sessions (the `cursor_sessions` capability)
//! and the seat a pointer, unless `SKARN_PORTAL_NO_METADATA=1` ([`metadata_allowed`]).

use std::sync::OnceLock;
use std::time::Instant;

use wayland_client::protocol::wl_shm::Format;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_cursor_session_v1::{
    self, ExtImageCopyCaptureCursorSessionV1,
};

use super::buffers::Memory;
use super::frame::Frame;
use super::{Allocation, CaptureEngine, CaptureId, CaptureOptions};
use crate::media::MediaState;
use crate::pipewire::meta::{Bitmap, CursorMeta};

/// The variable that keeps the portal from offering the Metadata cursor mode
/// (`SKARN_PORTAL_NO_METADATA=1`), should a consumer misbehave with it.
pub const NO_METADATA_ENV: &str = "SKARN_PORTAL_NO_METADATA";

/// The layout the pointer's image is captured in: the only one Skarn offers for it, which is
/// SPA's `BGRA` as the cursor metadata wants it.
pub const CURSOR_FORMATS: &[Format] = &[Format::Argb8888];

/// The buffers the pointer's image is captured into: each frame is copied out at once.
const CURSOR_BUFFERS: usize = 1;

/// The largest side of a pointer image the portal captures: Skarn's own limit, 256 logical
/// pixels, at scale 4. A larger one would cost its size in memory twice (the buffer and the
/// copy) for an image the cursor metadata scales down to 256 × 256 pixels anyway.
pub const MAX_IMAGE_SIZE: u32 = 1024;

/// Whether the Metadata cursor mode may be offered: [`NO_METADATA_ENV`] is not set. Read once.
pub fn metadata_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        let allowed = !crate::env_flag(NO_METADATA_ENV);
        if !allowed {
            tracing::info!("{NO_METADATA_ENV} is set: the Metadata cursor mode is not offered");
        }
        allowed
    })
}

/// What a cursor session told about the pointer over a source, and what the consumer has not
/// heard yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pointer {
    /// Between `enter` and `leave`.
    inside: bool,
    /// Where its hotspot is in the frames, as last told.
    position: (i32, i32),
    /// Where the hotspot is in the image.
    hotspot: (i32, i32),
    /// The last image, once there is one.
    image: Option<Bitmap>,
    /// The consumer does not have the image, or its hotspot.
    new_image: bool,
    /// The pointer changed since the consumer was last told.
    changed: bool,
}

impl Pointer {
    /// Takes in an event of the cursor session.
    pub fn event(&mut self, event: ext_image_copy_capture_cursor_session_v1::Event) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        match event {
            Event::Enter => self.inside = true,
            Event::Leave => self.inside = false,
            Event::Position { x, y } if self.position != (x, y) => self.position = (x, y),
            // A new hotspot goes with the image: consumers read it only there.
            Event::Hotspot { x, y } if self.hotspot != (x, y) => {
                self.hotspot = (x, y);
                self.new_image = true;
            }
            _ => return,
        }
        self.changed = true;
    }

    /// A new image of the pointer arrived.
    pub fn set_image(&mut self, image: Bitmap) {
        self.image = Some(image);
        self.new_image = true;
        self.changed = true;
    }

    /// Whether the consumer is still to hear of a change.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// What the next buffer says about the pointer: where it is while it is over the source,
    /// and the image when the consumer does not have it.
    pub fn meta(&self) -> CursorMeta<'_> {
        CursorMeta {
            position: self.inside.then_some(self.position),
            hotspot: self.hotspot,
            image: self.image.as_ref(),
            new_image: self.new_image,
        }
    }

    /// A buffer told the consumer what [`Pointer::meta`] says. The image went with it only while
    /// the pointer is inside: a buffer without the pointer carries none.
    pub fn told(&mut self) {
        self.changed = false;
        if self.inside && self.image.is_some() {
            self.new_image = false;
        }
    }

    /// The consumer knows nothing yet (new buffers: a consumer came, or chose a format again).
    pub fn tell_again(&mut self) {
        self.changed = true;
        self.new_image = true;
    }
}

/// A cast's cursor session, the capture of the pointer's image, and what they told.
#[derive(Debug)]
pub struct Cursor {
    session: ExtImageCopyCaptureCursorSessionV1,
    /// The capture of the pointer's image.
    capture: CaptureId,
    pub pointer: Pointer,
}

impl Cursor {
    /// The capture of the pointer's image.
    pub fn capture(&self) -> CaptureId {
        self.capture
    }

    /// Stops following the pointer: the capture of its image, then the cursor session.
    pub fn stop(self, engine: &mut CaptureEngine) {
        engine.stop(self.capture);
        self.session.destroy();
    }
}

/// Copies the pointer's image out of `frame` of capture `capture`, whose buffer the owner still
/// holds.
pub fn read_image(engine: &CaptureEngine, capture: CaptureId, frame: &Frame) -> Result<Bitmap, String> {
    let slot = engine
        .capture(capture)
        .and_then(|capture| capture.slot(frame.slot))
        .ok_or("the frame's buffer is gone")?;
    match slot.memory() {
        Memory::Shm(buffer) if buffer.format() == Format::Argb8888 => Ok(Bitmap {
            size: buffer.size(),
            pixels: buffer
                .read()
                .map_err(|err| format!("cannot read the pointer's image: {err}"))?,
        }),
        Memory::Shm(buffer) => Err(format!("the pointer's image came in {:?}", buffer.format())),
        Memory::Dmabuf(_) => Err("the pointer's image came in a dma-buf".into()),
    }
}

impl MediaState {
    /// Follows the pointer over the source of capture `capture` (the Metadata cursor mode): a
    /// cursor session on the seat's pointer, and the capture of the pointer's image at up to
    /// `max_fps` frames a second. `None` when the capture ended or there is no pointer.
    pub(crate) fn follow_pointer(&mut self, capture: CaptureId, max_fps: u32, now: Instant) -> Option<Cursor> {
        let pointer = self.seat_pointer()?;
        let wayland = self.wayland();
        let manager = wayland.copy_capture.clone()?;
        let shm = wayland.shm.clone();
        let engine = self.capture_mut();
        let source = engine.capture(capture)?.source()?.clone();
        let session = manager.create_pointer_cursor_session(&source, &pointer, engine.queue_handle(), capture);
        let options = CaptureOptions {
            paint_cursors: false,
            max_fps,
            buffers: Allocation::Own { count: CURSOR_BUFFERS },
        };
        let image = engine.start_cursor(&session, shm, CURSOR_FORMATS, options, now);
        tracing::debug!(capture, "following the pointer, its image in capture {image}");
        Some(Cursor {
            session,
            capture: image,
            pointer: Pointer::default(),
        })
    }
}

/// The user data is the id of the capture of the source whose pointer it reports.
impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CaptureId> for MediaState {
    fn event(
        state: &mut MediaState,
        _session: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        capture: &CaptureId,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        state.pointer_event(*capture, event);
    }
}

#[cfg(test)]
mod tests {
    use ext_image_copy_capture_cursor_session_v1::Event;

    use super::*;

    fn arrow() -> Bitmap {
        Bitmap {
            size: (2, 1),
            pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
        }
    }

    #[test]
    fn the_pointer_is_told_where_it_is_and_what_it_looks_like() {
        let mut pointer = Pointer::default();
        assert!(!pointer.changed());
        assert_eq!(pointer.meta().position, None, "not over the source before enter");

        // Skarn's order: enter, position, then the hotspot right before the first image.
        pointer.event(Event::Enter);
        pointer.event(Event::Position { x: 10, y: 20 });
        pointer.event(Event::Hotspot { x: 1, y: 0 });
        pointer.set_image(arrow());
        assert!(pointer.changed());
        let meta = pointer.meta();
        assert_eq!((meta.position, meta.hotspot), (Some((10, 20)), (1, 0)));
        assert_eq!((meta.image, meta.new_image), (Some(&arrow()), true));
        pointer.told();
        assert!(!pointer.changed());
        assert!(!pointer.meta().new_image, "the consumer has the image");

        // It moves: the position alone.
        pointer.event(Event::Position { x: 11, y: 20 });
        assert!(pointer.changed());
        assert_eq!(pointer.meta().position, Some((11, 20)));
        assert!(!pointer.meta().new_image);
        pointer.told();
        // The same position again is no news.
        pointer.event(Event::Position { x: 11, y: 20 });
        assert!(!pointer.changed());

        // It leaves: no pointer, and the image it has stays the consumer's.
        pointer.event(Event::Leave);
        assert!(pointer.changed());
        assert_eq!(pointer.meta().position, None);
        pointer.told();
        pointer.event(Event::Enter);
        pointer.event(Event::Position { x: 0, y: 0 });
        assert_eq!(pointer.meta().position, Some((0, 0)));
        assert!(!pointer.meta().new_image);
    }

    #[test]
    fn a_new_image_or_hotspot_waits_for_a_buffer_with_the_pointer() {
        let mut pointer = Pointer::default();
        pointer.event(Event::Enter);
        pointer.event(Event::Hotspot { x: 1, y: 1 });
        pointer.set_image(arrow());
        pointer.told();

        // A new hotspot is sent with the image, which consumers read it with.
        pointer.event(Event::Hotspot { x: 0, y: 0 });
        assert!(pointer.changed() && pointer.meta().new_image);
        pointer.told();
        assert!(!pointer.meta().new_image);

        // An image that arrives while the pointer is out goes with the first buffer that shows
        // the pointer again.
        pointer.event(Event::Leave);
        let hand = Bitmap {
            size: (1, 1),
            pixels: vec![9; 4],
        };
        pointer.set_image(hand.clone());
        pointer.told();
        assert!(
            pointer.meta().new_image,
            "a buffer without the pointer carries no image"
        );
        pointer.event(Event::Enter);
        let meta = pointer.meta();
        assert_eq!((meta.image, meta.new_image), (Some(&hand), true));
        pointer.told();
        assert!(!pointer.meta().new_image);

        // New buffers know nothing.
        pointer.tell_again();
        assert!(pointer.changed() && pointer.meta().new_image);
    }
}
