//! Frames: one capture into one buffer, from the request to `ready` or `failed`.
//!
//! A frame object attaches a buffer, names what the buffer is behind by (`damage_buffer`, per
//! buffer, see `buffers.rs`) and asks for the capture. The compositor answers with the frame's
//! metadata, `transform`, `damage` (what changed since the session's previous frame; all of it
//! for the first) and `presentation_time`, then `ready`, sent only once the image is complete;
//! or with `failed` and a reason. Either way the frame is done and destroyed; a session has at
//! most one at a time.
//!
//! Each frame carries its capture and a serial in its user data, so that the engine can tell a
//! late event of a frame it gave up on from one of the frame it waits for.

use std::time::{Duration, Instant};

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_output::Transform;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{
    self, ExtImageCopyCaptureFrameV1, FailureReason,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1;

use super::CaptureId;
use super::buffers::{Rect, SlotKey};
use crate::media::MediaState;

/// A frame object's user data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameData {
    pub capture: CaptureId,
    /// Counts the frames the capture asked for.
    pub serial: u64,
}

/// Why a frame failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The buffer does not match the constraints (any more): new ones are coming, or the
    /// buffer is unusable.
    BufferConstraints,
    /// The session stopped: its source is gone, or capturing is no longer allowed.
    Stopped,
    /// A runtime error in the compositor; trying again may work. Also any reason this portal
    /// does not know.
    Unknown,
}

impl From<WEnum<FailureReason>> for Failure {
    fn from(reason: WEnum<FailureReason>) -> Self {
        match reason {
            WEnum::Value(FailureReason::BufferConstraints) => Failure::BufferConstraints,
            WEnum::Value(FailureReason::Stopped) => Failure::Stopped,
            _ => Failure::Unknown,
        }
    }
}

/// How a frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ready,
    Failed(Failure),
}

/// The metadata of the frame in flight, as it arrives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameEvents {
    pub transform: Option<Transform>,
    pub damage: Vec<Rect>,
    /// `presentation_time`, on CLOCK_MONOTONIC.
    pub presented: Option<Duration>,
}

impl FrameEvents {
    /// Records `event`, and says how the frame ended if it did.
    pub fn record(&mut self, event: ext_image_copy_capture_frame_v1::Event) -> Option<Outcome> {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::Transform { transform } => {
                self.transform = Some(match transform {
                    WEnum::Value(transform) => transform,
                    WEnum::Unknown(code) => {
                        tracing::warn!("a frame has an unknown transform {code}; taking it as normal");
                        Transform::Normal
                    }
                });
            }
            Event::Damage { x, y, width, height } => self.damage.push(Rect::new(x, y, width, height)),
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => match presentation_time(tv_sec_hi, tv_sec_lo, tv_nsec) {
                Some(presented) => self.presented = Some(presented),
                None => tracing::warn!("a frame's presentation_time has tv_nsec {tv_nsec}; ignoring it"),
            },
            Event::Ready => return Some(Outcome::Ready),
            Event::Failed { reason } => return Some(Outcome::Failed(reason.into())),
            _ => {}
        }
        None
    }
}

/// The time of a `presentation_time` event, or `None` when its nanoseconds are out of range.
pub fn presentation_time(sec_hi: u32, sec_lo: u32, nsec: u32) -> Option<Duration> {
    (nsec < 1_000_000_000).then(|| Duration::new((u64::from(sec_hi) << 32) | u64::from(sec_lo), nsec))
}

/// Now on CLOCK_MONOTONIC, the clock of `presentation_time` and of PipeWire's timestamps.
pub fn monotonic_now() -> Duration {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    // CLOCK_MONOTONIC never goes below zero.
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// The frame a capture waits for.
#[derive(Debug)]
pub struct InFlight {
    pub frame: ExtImageCopyCaptureFrameV1,
    pub serial: u64,
    /// The buffer it captures into.
    pub slot: SlotKey,
    pub requested_at: Instant,
    pub events: FrameEvents,
}

impl InFlight {
    /// Asks `session` for a frame into `buffer`, which is behind by `damage`.
    pub fn request(
        session: &ExtImageCopyCaptureSessionV1,
        qh: &QueueHandle<MediaState>,
        data: FrameData,
        slot: SlotKey,
        buffer: &WlBuffer,
        damage: &[Rect],
        now: Instant,
    ) -> Self {
        let frame = session.create_frame(qh, data);
        frame.attach_buffer(buffer);
        for rect in damage {
            frame.damage_buffer(rect.x, rect.y, rect.width, rect.height);
        }
        frame.capture();
        InFlight {
            frame,
            serial: data.serial,
            slot,
            requested_at: now,
            events: FrameEvents::default(),
        }
    }
}

/// A frame the compositor delivered, as the owner of the capture gets it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The buffer it is in. The owner holds it until it releases it.
    pub slot: SlotKey,
    /// Counts the capture's frames from 0.
    pub seq: u64,
    /// The buffer's width and height.
    pub size: (u32, u32),
    /// What changed since the capture's previous frame, inside the buffer; all of it for the
    /// first frame.
    pub damage: Vec<Rect>,
    /// When the frame is shown, on CLOCK_MONOTONIC, as PipeWire wants video timestamps; when it
    /// was ready if the compositor did not say.
    pub timestamp: Duration,
    /// Whether `timestamp` is the compositor's presentation time.
    pub presented: bool,
    /// How the content lies in the buffer; Skarn's is always upright.
    pub transform: Transform,
    pub requested_at: Instant,
    pub ready_at: Instant,
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for MediaState {
    fn event(
        state: &mut MediaState,
        _frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        data: &FrameData,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        state.capture_mut().frame_event(*data, event, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use ext_image_copy_capture_frame_v1::Event;

    use super::*;

    #[test]
    fn events_are_recorded_until_the_outcome() {
        let mut events = FrameEvents::default();
        assert_eq!(
            events.record(Event::Transform {
                transform: WEnum::Value(Transform::Normal)
            }),
            None
        );
        for (x, width) in [(0, 10), (20, 5)] {
            assert_eq!(
                events.record(Event::Damage {
                    x,
                    y: 1,
                    width,
                    height: 2
                }),
                None
            );
        }
        assert_eq!(
            events.record(Event::PresentationTime {
                tv_sec_hi: 1,
                tv_sec_lo: 5,
                tv_nsec: 250
            }),
            None
        );
        assert_eq!(events.record(Event::Ready), Some(Outcome::Ready));
        assert_eq!(
            events,
            FrameEvents {
                transform: Some(Transform::Normal),
                damage: vec![Rect::new(0, 1, 10, 2), Rect::new(20, 1, 5, 2)],
                presented: Some(Duration::new((1 << 32) + 5, 250)),
            }
        );
    }

    #[test]
    fn failures_and_odd_values() {
        let mut events = FrameEvents::default();
        let failed = |reason| Event::Failed { reason };
        assert_eq!(
            events.record(failed(WEnum::Value(FailureReason::BufferConstraints))),
            Some(Outcome::Failed(Failure::BufferConstraints))
        );
        assert_eq!(
            events.record(failed(WEnum::Value(FailureReason::Stopped))),
            Some(Outcome::Failed(Failure::Stopped))
        );
        assert_eq!(
            events.record(failed(WEnum::Value(FailureReason::Unknown))),
            Some(Outcome::Failed(Failure::Unknown))
        );
        assert_eq!(
            events.record(failed(WEnum::Unknown(9))),
            Some(Outcome::Failed(Failure::Unknown))
        );

        events.record(Event::Transform {
            transform: WEnum::Unknown(42),
        });
        assert_eq!(events.transform, Some(Transform::Normal));
        events.record(Event::PresentationTime {
            tv_sec_hi: 0,
            tv_sec_lo: 1,
            tv_nsec: 1_000_000_000,
        });
        assert_eq!(events.presented, None, "out of range");
    }

    #[test]
    fn the_monotonic_clock_moves_forward() {
        let before = monotonic_now();
        let after = monotonic_now();
        assert!(after >= before);
        assert!(before > Duration::ZERO);
        assert_eq!(
            presentation_time(0, 7, 999_999_999),
            Some(Duration::new(7, 999_999_999))
        );
    }
}
