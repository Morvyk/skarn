//! The capture engine against a fake Skarn in the test process (`common/skarn.rs`): sessions on
//! outputs and windows, constraints, the engine's own shm buffers and buffers its owner brings,
//! per-buffer damage checked against the pixels the fake wrote, pacing, restarts, and every way
//! a capture fails or ends. Then `debug capture` as a user runs it, on an output, a window and all
//! outputs.
//!
//! The media side runs on the test's thread without a loop: each roundtrip sends what the
//! engine asked for and handles what the fake answered, and the tests pass the time to
//! [`CaptureEngine::tick`] themselves, so that deadlines and the pace are checked without
//! waiting for them.

mod common;

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::skarn::{self, FakeSkarn, Output, Setup, Window, frame_time, pattern};
use common::{Dirs, PATIENCE, portal};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use wayland_client::Connection;
use wayland_client::protocol::wl_shm::Format;
use wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
use xdg_desktop_portal_skarn::capture::buffers::{BufferSlot, Memory, Rect, SlotKey};
use xdg_desktop_portal_skarn::capture::frame::Frame;
use xdg_desktop_portal_skarn::capture::shm::{self, ShmBuffer};
use xdg_desktop_portal_skarn::capture::{
    Allocation, CaptureEnd, CaptureEngine, CaptureEvent, CaptureId, CaptureOptions, MAX_FAILURES,
    NEW_CONSTRAINTS_TIMEOUT, RETRY_DELAY,
};
use xdg_desktop_portal_skarn::media::Media;
use xdg_desktop_portal_skarn::media::api::{self, CastError, SourceRef};

const MS: Duration = Duration::from_millis(1);

/// Small sources, so that frames are cheap to write and compare: DP-1 64x32 at 60 Hz,
/// HDMI-A-1 48x24 at 144 Hz, one window of 40x30.
fn setup() -> Setup {
    let output = |name: &str, x, mode, refresh_mhz| Output {
        mode,
        logical_size: mode,
        refresh_mhz,
        ..Output::new(name, x, None)
    };
    Setup {
        outputs: vec![
            output("DP-1", 0, (64, 32), 60_000),
            output("HDMI-A-1", 64, (48, 24), 144_000),
        ],
        windows: vec![Window {
            size: (40, 30),
            ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
        }],
        ..Setup::default()
    }
}

/// A fake Skarn with `setup`, and the media side on this thread.
fn connect(setup: Setup) -> (FakeSkarn, Media) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let (_media, _events, end) = api::channels();
    let media = Media::connect(Connection::from_socket(portal_end).unwrap(), end.events).unwrap();
    (skarn, media)
}

/// Own buffers, two of them, at `max_fps`.
fn own(max_fps: u32) -> CaptureOptions {
    CaptureOptions {
        paint_cursors: false,
        max_fps,
        buffers: Allocation::Own { count: 2 },
    }
}

/// No pace to speak of.
const UNPACED: u32 = u32::MAX;

fn output(name: &str) -> SourceRef {
    SourceRef::Output { name: name.into() }
}

fn engine(media: &mut Media) -> &mut CaptureEngine {
    media.state_mut().capture_mut()
}

/// What the engine reported, all of capture `id`.
fn events(media: &mut Media, id: CaptureId) -> Vec<CaptureEvent> {
    engine(media)
        .take_events()
        .into_iter()
        .map(|(event_id, event)| {
            assert_eq!(event_id, id, "{event:?}");
            event
        })
        .collect()
}

/// The one event after a roundtrip, which must be a frame.
fn next_frame(media: &mut Media, id: CaptureId) -> Frame {
    media.roundtrip().unwrap();
    match &events(media, id)[..] {
        [CaptureEvent::Frame(frame)] => frame.clone(),
        other => panic!("expected one frame, got {other:?}"),
    }
}

/// The pixels of buffer `slot`, as `0xRRGGBB` like the fake's images.
fn pixels(media: &Media, id: CaptureId, slot: SlotKey) -> Vec<u32> {
    let slot = media.state().capture().capture(id).unwrap().slot(slot).unwrap();
    let Memory::Shm(buffer) = slot.memory() else {
        panic!("{slot:?} is not in shm");
    };
    let [red, green, blue] = shm::rgb_offsets(buffer.format()).unwrap();
    let data = buffer.read().unwrap();
    data.chunks_exact(4)
        .map(|pixel| u32::from_be_bytes([0, pixel[red], pixel[green], pixel[blue]]))
        .collect()
}

/// What source `name` shows.
fn image(skarn: &FakeSkarn, name: &'static str) -> Vec<u32> {
    skarn.query(move |skarn, _| skarn.image(name))
}

/// The capture requests the fake received.
fn captures(skarn: &FakeSkarn) -> Vec<String> {
    let requests = skarn.requests();
    requests
        .into_iter()
        .filter(|request| request.starts_with("capture "))
        .collect()
}

/// Starts capturing DP-1 into own buffers and takes the constraints.
fn start_dp1(media: &mut Media, max_fps: u32) -> CaptureId {
    let id = media.state_mut().start_capture(&output("DP-1"), own(max_fps)).unwrap();
    media.roundtrip().unwrap();
    match &events(media, id)[..] {
        [CaptureEvent::Constraints(constraints)] => assert_eq!(constraints.size, (64, 32)),
        other => panic!("expected the constraints, got {other:?}"),
    }
    id
}

#[test]
fn constraints_arrive_as_a_batch_and_bring_own_buffers() {
    let (skarn, mut media) = connect(setup());
    let id = media.state_mut().start_capture(&output("DP-1"), own(UNPACED)).unwrap();
    assert_eq!(media.state().capture().capture(id).unwrap().constraints(), None);
    media.roundtrip().unwrap();

    let events = events(&mut media, id);
    let [CaptureEvent::Constraints(constraints)] = &events[..] else {
        panic!("expected the constraints, got {events:?}");
    };
    assert_eq!(constraints.size, (64, 32));
    assert_eq!(constraints.shm_formats, skarn::SHM_FORMATS.map(u32::from));
    assert_eq!(constraints.dmabuf_device, Some(skarn::RENDER_NODE));
    let fourccs: Vec<u32> = constraints.dmabuf_formats.iter().map(|format| format.fourcc).collect();
    assert_eq!(fourccs, skarn::DMABUF_FORMATS.map(|(fourcc, _)| fourcc));
    assert_eq!(constraints.dmabuf_formats[0].modifiers, skarn::DMABUF_FORMATS[0].1);

    let capture = media.state().capture().capture(id).unwrap();
    assert_eq!(capture.constraints(), Some(constraints));
    assert_eq!(capture.slots().len(), 2);
    for (_, slot) in capture.slots().iter() {
        let Memory::Shm(buffer) = slot.memory() else {
            panic!("own buffers are shm buffers");
        };
        assert_eq!(
            (buffer.size(), buffer.format()),
            ((64, 32), Format::Xrgb8888),
            "a monitor is opaque"
        );
    }

    media.roundtrip().unwrap();
    let requests = skarn.requests();
    for line in [
        "create_source output DP-1",
        "create_session DP-1",
        "create_pool 8192",
        "create_buffer 64x32 stride 256 Xrgb8888",
    ] {
        assert!(
            requests.iter().any(|request| request == line),
            "{line:?} missing: {requests:?}"
        );
    }
    assert_eq!(skarn.count("create_buffer 64x32 stride 256 Xrgb8888"), 2);
}

/// The first frame is complete, the pixels are what the source shows, and every later capture
/// names exactly what its buffer missed: all of it on its first use, then the changes of the
/// frames that went into the other buffer. The fake writes only that, so a wrong account shows
/// as wrong pixels.
#[test]
fn frames_carry_per_buffer_damage_and_the_right_pixels() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);

    let first = next_frame(&mut media, id);
    assert_eq!(first.seq, 0);
    assert_eq!(first.size, (64, 32));
    assert_eq!(first.damage, [Rect::new(0, 0, 64, 32)]);
    assert_eq!((first.timestamp, first.presented), (frame_time(0), true));
    assert_eq!(pixels(&media, id, first.slot), pattern((64, 32)));
    assert_eq!(captures(&skarn), ["capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32"]);
    engine(&mut media).release(id, first.slot, Instant::now());

    // The second buffer is captured into at once, with full damage (it was never written);
    // the source is idle, so Skarn holds the frame.
    media.roundtrip().unwrap();
    media.roundtrip().unwrap();
    assert!(events(&mut media, id).is_empty(), "a frame without a change");
    assert_eq!(
        captures(&skarn)[1],
        "capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32"
    );

    // A change: the held frame comes with just that damage.
    skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    let second = next_frame(&mut media, id);
    assert_ne!(second.slot, first.slot);
    assert_eq!(second.seq, 1);
    assert_eq!(second.damage, [Rect::new(0, 0, 8, 8)]);
    assert_eq!(second.timestamp, frame_time(1));
    assert_eq!(pixels(&media, id, second.slot), image(&skarn, "DP-1"));
    engine(&mut media).release(id, second.slot, Instant::now());

    // Back to the first buffer, which missed the second frame's change.
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn)[2], "capture DP-1 into 64x32 Xrgb8888, damage 0,0 8x8");
    skarn.with(|skarn, _| skarn.paint("DP-1", [10, 10, 4, 4], 0x00ff00));
    let third = next_frame(&mut media, id);
    assert_eq!(third.slot, first.slot);
    assert_eq!(third.damage, [Rect::new(10, 10, 4, 4)]);
    assert_eq!(
        pixels(&media, id, third.slot),
        image(&skarn, "DP-1"),
        "the missed change was written"
    );
    engine(&mut media).release(id, third.slot, Instant::now());

    media.roundtrip().unwrap();
    assert_eq!(
        captures(&skarn)[3],
        "capture DP-1 into 64x32 Xrgb8888, damage 10,10 4x4"
    );
    assert_eq!(media.state().capture().capture(id).unwrap().delivered(), 3);
}

/// Skarn holds a capture until the source changes: an idle source gives its first frame and
/// then nothing, however long the portal waits and however often it ticks.
#[test]
fn an_idle_source_sends_nothing_after_the_first_frame() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);
    let first = next_frame(&mut media, id);
    engine(&mut media).release(id, first.slot, Instant::now());
    for later in 1..5 {
        engine(&mut media).tick(Instant::now() + later * 100 * MS);
        media.roundtrip().unwrap();
        assert!(events(&mut media, id).is_empty());
    }
    // One frame is waiting in Skarn, no more.
    assert_eq!(captures(&skarn).len(), 2);
    assert_eq!(engine(&mut media).next_wakeup(), None, "nothing to wake up for");
}

/// A restarted capture gets a frame of an idle source at once: the session goes, with the frame
/// Skarn held, and a new one on the same source with the same options starts. Its constraints
/// are the same, which is no news, and it captures at once into the buffer given up on, whose
/// frame comes whole; the frames go on counting.
#[test]
fn a_restarted_capture_gets_a_frame_of_an_idle_source_at_once() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);
    let first = next_frame(&mut media, id);
    skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    let second = next_frame(&mut media, id);
    engine(&mut media).release(id, first.slot, Instant::now());
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn)[2], "capture DP-1 into 64x32 Xrgb8888, damage 0,0 8x8");
    assert!(events(&mut media, id).is_empty(), "idle: Skarn holds the frame");

    engine(&mut media).restart(id, Instant::now());
    media.roundtrip().unwrap();
    assert!(events(&mut media, id).is_empty(), "the same constraints");
    assert_eq!(skarn.count("ext_image_copy_capture_frame_v1.destroy"), 3);
    assert_eq!(skarn.count("ext_image_copy_capture_session_v1.destroy DP-1"), 1);
    assert_eq!(skarn.count("create_session DP-1"), 2);
    let third = next_frame(&mut media, id);
    assert_eq!(third.slot, first.slot);
    assert_eq!(third.seq, 2);
    assert_eq!(third.damage, [Rect::new(0, 0, 64, 32)]);
    assert_eq!(pixels(&media, id, third.slot), image(&skarn, "DP-1"));
    assert_eq!(captures(&skarn)[3], "capture DP-1 into 64x32 Xrgb8888, damage 0,0 8x8");

    // It goes on as before: the other buffer, given back, lacks what that whole frame showed.
    engine(&mut media).release(id, second.slot, Instant::now());
    media.roundtrip().unwrap();
    assert_eq!(
        captures(&skarn)[4],
        "capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32"
    );
}

/// Frames are asked for no faster than `max_fps`: the next request waits for the interval,
/// counted from the previous request.
#[test]
fn requests_are_paced_to_the_frame_rate() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, 1);
    let first = next_frame(&mut media, id);
    engine(&mut media).release(id, first.slot, Instant::now());
    let due = first.requested_at + Duration::from_secs(1);
    assert_eq!(engine(&mut media).next_wakeup(), Some(due));

    engine(&mut media).tick(due - MS);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 1, "too early");
    engine(&mut media).tick(due);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 2);
    assert_eq!(engine(&mut media).next_wakeup(), None, "in flight");

    // Faster from the next frame on.
    engine(&mut media).set_max_fps(id, 50);
    skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 1, 1], 0));
    let second = next_frame(&mut media, id);
    assert_eq!(second.requested_at, due, "requested by the tick");
    engine(&mut media).release(id, second.slot, Instant::now());
    assert_eq!(engine(&mut media).next_wakeup(), Some(due + 20 * MS));
}

/// New constraints (the output changed its mode): Skarn sends them, then fails the frame
/// whose buffer no longer fits; the capture drops the old buffers, makes new ones and goes on
/// with full damage.
#[test]
fn new_constraints_bring_new_buffers() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);
    let first = next_frame(&mut media, id);
    engine(&mut media).release(id, first.slot, Instant::now());
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 2, "one frame held by Skarn");

    // Skarn sent the constraints and the failure before the roundtrip's sync: the capture asks
    // for the next frame while the roundtrip waits, and Skarn's answer may come with the sync's
    // or after it.
    skarn.with(|skarn, _| skarn.resize_source("DP-1", (32, 16)));
    let mut reported = Vec::new();
    for _ in 0..2 {
        media.roundtrip().unwrap();
        reported.extend(events(&mut media, id));
        if reported.iter().any(|event| matches!(event, CaptureEvent::Frame(_))) {
            break;
        }
    }
    let [CaptureEvent::Constraints(constraints), CaptureEvent::Frame(frame)] = &reported[..] else {
        panic!("expected the new constraints, then a frame, got {reported:?}");
    };
    assert_eq!(constraints.size, (32, 16));
    assert_eq!(frame.size, (32, 16));
    assert_eq!(frame.damage, [Rect::new(0, 0, 32, 16)]);
    assert_eq!(pixels(&media, id, frame.slot), pattern((32, 16)));

    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 2, "{:?}", skarn.requests());
    assert_eq!(skarn.count("create_buffer 32x16 stride 128 Xrgb8888"), 2);
    assert_eq!(
        captures(&skarn)[2],
        "capture DP-1 into 32x16 Xrgb8888, damage 0,0 32x16"
    );
    assert_eq!(media.state().capture().capture(id).unwrap().slots().len(), 2);
}

/// A capture with a size limit (the pointer's image has one) makes no buffers for constraints
/// beyond it and captures nothing, without ending; constraints within it bring buffers and
/// frames again.
#[test]
fn constraints_beyond_the_size_limit_bring_no_buffers() {
    let (skarn, mut media) = connect(setup());
    let id = media.state_mut().start_capture(&output("DP-1"), own(UNPACED)).unwrap();
    engine(&mut media).set_max_size(id, 48);
    media.roundtrip().unwrap();
    let reported = events(&mut media, id);
    assert!(
        matches!(&reported[..], [CaptureEvent::Constraints(constraints)] if constraints.size == (64, 32)),
        "{reported:?}"
    );
    media.roundtrip().unwrap();
    let capture = media.state().capture().capture(id).unwrap();
    assert!(capture.slots().is_empty(), "no buffer of 64x32");
    assert!(!capture.is_ended());
    assert_eq!(skarn.count("create_buffer 64x32 stride 256 Xrgb8888"), 0);
    assert!(captures(&skarn).is_empty());

    skarn.with(|skarn, _| skarn.resize_source("DP-1", (32, 16)));
    let mut reported = Vec::new();
    for _ in 0..2 {
        media.roundtrip().unwrap();
        reported.extend(events(&mut media, id));
        if reported.iter().any(|event| matches!(event, CaptureEvent::Frame(_))) {
            break;
        }
    }
    let [CaptureEvent::Constraints(constraints), CaptureEvent::Frame(frame)] = &reported[..] else {
        panic!("expected the new constraints, then a frame, got {reported:?}");
    };
    assert_eq!((constraints.size, frame.size), ((32, 16), (32, 16)));
    assert_eq!(skarn.count("create_buffer 32x16 stride 128 Xrgb8888"), 2);
}

/// A buffer Skarn refuses although it fits: the capture waits for new constraints; when they
/// come, it goes on.
#[test]
fn a_refused_buffer_waits_for_new_constraints() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.answer_captures = false);
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 1);

    skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::BufferConstraints));
    media.roundtrip().unwrap();
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 1, "waiting");
    let deadline = engine(&mut media).next_wakeup().unwrap();
    assert!(
        deadline > Instant::now() + NEW_CONSTRAINTS_TIMEOUT - 500 * MS,
        "{deadline:?}"
    );

    skarn.with(|skarn, _| skarn.send_constraints("DP-1"));
    media.roundtrip().unwrap();
    assert!(events(&mut media, id).is_empty(), "the same constraints are no news");
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 2, "going on after the constraints");
    skarn.with(|skarn, _| skarn.deliver("DP-1"));
    let frame = next_frame(&mut media, id);
    assert_eq!(frame.damage, [Rect::new(0, 0, 64, 32)]);
}

/// Without new constraints the capture tries once more, in fresh buffers, after a second; a
/// second refusal ends it. Its buffers stay until the owner stops it.
#[test]
fn buffers_refused_twice_end_the_capture() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.answer_captures = false);
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::BufferConstraints));
    media.roundtrip().unwrap();

    let now = Instant::now();
    engine(&mut media).tick(now + NEW_CONSTRAINTS_TIMEOUT - 100 * MS);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 1, "still waiting");
    engine(&mut media).tick(now + NEW_CONSTRAINTS_TIMEOUT + 100 * MS);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 2, "one more try");
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 2, "in fresh buffers");
    assert_eq!(skarn.count("create_buffer 64x32 stride 256 Xrgb8888"), 4);

    skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::BufferConstraints));
    media.roundtrip().unwrap();
    match &events(&mut media, id)[..] {
        [CaptureEvent::Ended(CaptureEnd::Failed(reason))] => assert!(reason.contains("refused"), "{reason}"),
        other => panic!("expected the end, got {other:?}"),
    }
    media.roundtrip().unwrap();
    for line in [
        "ext_image_copy_capture_session_v1.destroy DP-1",
        "ext_image_capture_source_v1.destroy DP-1",
    ] {
        assert_eq!(skarn.count(line), 1, "{line}");
    }
    assert!(media.state().capture().capture(id).unwrap().is_ended());
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 2, "the buffers wait for stop");
    assert_eq!(engine(&mut media).next_wakeup(), None);

    assert!(engine(&mut media).stop(id));
    media.roundtrip().unwrap();
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 4);
    assert!(media.state().capture().capture(id).is_none());
}

/// A frame that fails in Skarn is tried again after a short while, into the same buffer with
/// the same damage; five failures in a row end the capture.
#[test]
fn failures_in_skarn_are_retried_then_end_the_capture() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.answer_captures = false);
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    for attempt in 1..=MAX_FAILURES {
        assert_eq!(captures(&skarn).len(), attempt as usize);
        skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::Unknown));
        let failed = Instant::now();
        media.roundtrip().unwrap();
        if attempt == MAX_FAILURES {
            break;
        }
        let retry = engine(&mut media).next_wakeup().unwrap();
        assert!(retry >= failed + RETRY_DELAY && retry <= Instant::now() + RETRY_DELAY);
        engine(&mut media).tick(retry - MS);
        media.roundtrip().unwrap();
        assert_eq!(captures(&skarn).len(), attempt as usize, "not before the delay");
        engine(&mut media).tick(retry);
        media.roundtrip().unwrap();
    }
    let captures = captures(&skarn);
    assert!(
        captures
            .iter()
            .all(|capture| capture == "capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32"),
        "{captures:?}"
    );
    match &events(&mut media, id)[..] {
        [CaptureEvent::Ended(CaptureEnd::Failed(reason))] => assert!(reason.contains("5 frames"), "{reason}"),
        other => panic!("expected the end, got {other:?}"),
    }
}

/// A success in between starts the count again.
#[test]
fn a_frame_in_between_forgives_failures() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.answer_captures = false);
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    for round in 0..3_u64 {
        for _ in 1..MAX_FAILURES {
            skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::Unknown));
            media.roundtrip().unwrap();
            let retry = engine(&mut media).next_wakeup().unwrap();
            engine(&mut media).tick(retry);
            media.roundtrip().unwrap();
        }
        skarn.with(|skarn, _| skarn.deliver("DP-1"));
        let frame = next_frame(&mut media, id);
        assert_eq!(frame.seq, round);
        engine(&mut media).release(id, frame.slot, Instant::now());
        media.roundtrip().unwrap();
    }
    assert!(!media.state().capture().capture(id).unwrap().is_ended());
}

/// The source goes away: Skarn stops the session and fails the frame; the capture ends once,
/// its objects go, its buffers when the owner stops it.
#[test]
fn a_stopped_session_ends_the_capture() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);
    let first = next_frame(&mut media, id);
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 2);

    skarn.with(|skarn, _| skarn.stop_capture("DP-1"));
    media.roundtrip().unwrap();
    assert_eq!(events(&mut media, id), [CaptureEvent::Ended(CaptureEnd::Stopped)]);
    // The owner still holds the first frame's buffer, which it may read.
    assert_eq!(pixels(&media, id, first.slot), pattern((64, 32)));
    engine(&mut media).release(id, first.slot, Instant::now());
    media.roundtrip().unwrap();
    for line in [
        "ext_image_copy_capture_session_v1.destroy DP-1",
        "ext_image_capture_source_v1.destroy DP-1",
    ] {
        assert_eq!(skarn.count(line), 1, "{line}");
    }
    assert_eq!(skarn.count("ext_image_copy_capture_frame_v1.destroy"), 2);
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 0);

    engine(&mut media).stop(id);
    media.roundtrip().unwrap();
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 2);
}

/// A frame failing with `stopped` ends the capture as well, and so does a session Skarn stops
/// before it sent anything.
#[test]
fn other_ways_to_stop() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.answer_captures = false);
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    skarn.with(|skarn, _| skarn.fail_frame("DP-1", FailureReason::Stopped));
    media.roundtrip().unwrap();
    assert_eq!(events(&mut media, id), [CaptureEvent::Ended(CaptureEnd::Stopped)]);

    // The window closes before Skarn sees the session: it stops the session at once.
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    let id = media.state_mut().start_capture(&window, own(UNPACED)).unwrap();
    skarn.with(|skarn, _| skarn.close_window("f3a9"));
    media.roundtrip().unwrap();
    assert_eq!(events(&mut media, id), [CaptureEvent::Ended(CaptureEnd::Stopped)]);
    assert!(media.state().model().toplevel("f3a9").is_none());
}

/// Skarn never sends constraints: the capture gives up after three seconds.
#[test]
fn constraints_that_never_come_time_out() {
    let (skarn, mut media) = connect(setup());
    skarn.with(|skarn, _| skarn.withhold_constraints = true);
    let started = Instant::now();
    let id = media.state_mut().start_capture(&output("DP-1"), own(UNPACED)).unwrap();
    media.roundtrip().unwrap();
    let deadline = engine(&mut media).next_wakeup().unwrap();
    assert!(deadline >= started + Duration::from_secs(3), "{deadline:?}");
    engine(&mut media).tick(deadline - MS);
    assert!(events(&mut media, id).is_empty());
    engine(&mut media).tick(deadline);
    assert_eq!(events(&mut media, id), [CaptureEvent::Ended(CaptureEnd::Timeout)]);
    media.roundtrip().unwrap();
    assert_eq!(skarn.count("ext_image_copy_capture_session_v1.destroy DP-1"), 1);
}

/// A window is captured with alpha where it can be, with the pointer when asked.
#[test]
fn windows_are_captured_with_alpha_and_the_pointer() {
    let (skarn, mut media) = connect(setup());
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    let options = CaptureOptions {
        paint_cursors: true,
        ..own(UNPACED)
    };
    let id = media.state_mut().start_capture(&window, options).unwrap();
    media.roundtrip().unwrap();
    assert!(matches!(&events(&mut media, id)[..], [CaptureEvent::Constraints(_)]));
    let frame = next_frame(&mut media, id);
    assert_eq!(frame.size, (40, 30));
    assert_eq!(pixels(&media, id, frame.slot), pattern((40, 30)));
    let requests = skarn.requests();
    for line in [
        "create_source toplevel f3a9",
        "create_session f3a9 paint_cursors",
        "create_buffer 40x30 stride 160 Argb8888",
        "capture f3a9 into 40x30 Argb8888, damage 0,0 40x30",
    ] {
        assert!(
            requests.iter().any(|request| request == line),
            "{line:?} missing: {requests:?}"
        );
    }
}

#[test]
fn sources_that_do_not_exist_are_refused() {
    let (skarn, mut media) = connect(setup());
    let state = media.state_mut();
    assert_eq!(
        state.start_capture(&output("DP-9"), own(UNPACED)),
        Err(CastError::SourceGone)
    );
    let window = SourceRef::Toplevel {
        identifier: "gone".into(),
    };
    assert_eq!(state.start_capture(&window, own(UNPACED)), Err(CastError::SourceGone));
    assert_eq!(
        state.start_capture(&SourceRef::AllOutputs, own(UNPACED)),
        Err(CastError::Unsupported),
        "Skarn's all-outputs sources are inert without the all_outputs_source capability"
    );
    media.roundtrip().unwrap();
    assert!(!skarn.requests().iter().any(|request| request.starts_with("create_s")));
    assert_eq!(
        skarn.count("create_all_outputs_source"),
        0,
        "inert sources are not asked for"
    );
}

/// Buffers the owner brings (a PipeWire stream's): nothing is allocated by the engine, frames
/// go into what was added, a held buffer is not captured into, and one taken out while it is
/// captured into gives up that frame.
#[test]
fn external_buffers_come_from_the_owner() {
    let (skarn, mut media) = connect(setup());
    let options = CaptureOptions {
        buffers: Allocation::External,
        ..own(UNPACED)
    };
    let id = media.state_mut().start_capture(&output("HDMI-A-1"), options).unwrap();
    media.roundtrip().unwrap();
    assert!(matches!(&events(&mut media, id)[..], [CaptureEvent::Constraints(_)]));
    media.roundtrip().unwrap();
    assert_eq!(skarn.count("create_pool 4608"), 0, "the engine makes none");

    let add = |media: &mut Media, format| {
        let shm = media.state().wayland().shm.clone().unwrap();
        let buffer = ShmBuffer::new(48, 24, format).unwrap();
        let wl_buffer = buffer.create_wl_buffer(&shm, media.state().capture().queue_handle());
        engine(media)
            .add_buffer(id, BufferSlot::shm(buffer, wl_buffer), Instant::now())
            .unwrap()
    };
    let only = add(&mut media, Format::Abgr8888);
    let frame = next_frame(&mut media, id);
    assert_eq!(frame.slot, only);
    assert_eq!(pixels(&media, id, only), pattern((48, 24)));
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn).len(), 1, "the one buffer is held");

    engine(&mut media).release(id, only, Instant::now());
    media.roundtrip().unwrap();
    assert_eq!(captures(&skarn)[1], "capture HDMI-A-1 into 48x24 Abgr8888, damage none");

    // Taken out while captured into: the frame is given up, the next buffer takes over with
    // full damage.
    assert!(engine(&mut media).remove_buffer(id, only, Instant::now()).is_some());
    let second = add(&mut media, Format::Xrgb8888);
    media.roundtrip().unwrap();
    assert_eq!(skarn.count("wl_buffer.destroy 48x24"), 1);
    assert_eq!(
        captures(&skarn)[2],
        "capture HDMI-A-1 into 48x24 Xrgb8888, damage 0,0 48x24"
    );
    skarn.with(|skarn, _| skarn.paint("HDMI-A-1", [4, 4, 4, 4], 0x123456));
    let frame = next_frame(&mut media, id);
    assert_eq!(frame.slot, second);
    assert_eq!(pixels(&media, id, second), image(&skarn, "HDMI-A-1"));
}

/// The owner stopping a capture takes everything down at once, and nothing it had not taken
/// is reported afterwards.
#[test]
fn stopping_a_capture_takes_it_down() {
    let (skarn, mut media) = connect(setup());
    let id = start_dp1(&mut media, UNPACED);
    media.roundtrip().unwrap();
    // The first frame is reported but not taken.
    media.roundtrip().unwrap();
    assert!(engine(&mut media).stop(id));
    assert!(engine(&mut media).take_events().is_empty());
    media.roundtrip().unwrap();
    for line in [
        "ext_image_copy_capture_session_v1.destroy DP-1",
        "ext_image_capture_source_v1.destroy DP-1",
    ] {
        assert_eq!(skarn.count(line), 1, "{line}");
    }
    assert_eq!(skarn.count("wl_buffer.destroy 64x32"), 2);
    assert!(!engine(&mut media).stop(id), "stopped already");
}

/*
 * debug capture
 */

/// Starts `debug capture ARGS` on the fake's socket.
fn debug_capture(dirs: &Dirs, args: &[&str]) -> (FakeSkarn, Child) {
    debug_capture_with(setup(), dirs, args)
}

/// Starts `debug capture ARGS` on the socket of a fake with `setup`.
fn debug_capture_with(setup: Setup, dirs: &Dirs, args: &[&str]) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let child = portal(dirs)
        .args(["debug", "capture"])
        .args(args)
        .env("WAYLAND_SOCKET", "0")
        .env("SKARN_PORTAL_LOG", "off")
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(portal_end)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn xdg-desktop-portal-skarn");
    (skarn, child)
}

/// Waits for the fake to have received `count` captures.
fn wait_captures(skarn: &FakeSkarn, count: usize) {
    let deadline = Instant::now() + PATIENCE;
    while captures(skarn).len() < count {
        assert!(Instant::now() < deadline, "no capture {count}: {:?}", skarn.requests());
        std::thread::sleep(10 * MS);
    }
}

/// The PPM of `image`.
fn ppm((width, height): (i32, i32), image: &[u32]) -> Vec<u8> {
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in image {
        ppm.extend_from_slice(&pixel.to_be_bytes()[1..]);
    }
    ppm
}

/// `debug capture --frames 2`: the first frame comes at once, the second only once the source
/// changes; the file holds the second.
#[test]
fn debug_capture_writes_the_last_frame() {
    let dirs = Dirs::new();
    let out = dirs.run.join("f.ppm");
    let (skarn, mut child) = debug_capture(
        &dirs,
        &["--output", "DP-1", "--frames", "2", "--out", out.to_str().unwrap()],
    );

    wait_captures(&skarn, 2);
    std::thread::sleep(200 * MS);
    assert!(
        child.try_wait().unwrap().is_none(),
        "the idle source gave a second frame"
    );
    assert!(!out.exists());

    skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    let expected = ppm((64, 32), &image(&skarn, "DP-1"));
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for line in [
        "capturing output DP-1, at most 60 frames a second",
        "constraints: 64x32; shm XR24 AR24 XB24 AB24; dma-buf on 226:128 XR24 (2 modifiers) AR24 (1 modifier)",
        "frame 1/2: full damage, presented at 1000.000000 s",
        "frame 2/2: damage 1 rect: 0,0 8x8, presented at 1000.016667 s (+16.67 ms)",
    ] {
        assert!(
            stdout.lines().any(|printed| printed.starts_with(line)),
            "{line:?} missing from:\n{stdout}"
        );
    }
    assert_eq!(std::fs::read(&out).unwrap(), expected);
}

/// A window by its app id, with the pointer, and a source that does not exist.
#[test]
fn debug_capture_of_a_window_and_of_nothing() {
    let dirs = Dirs::new();
    let out = dirs.run.join("w.ppm");
    let (skarn, child) = debug_capture(
        &dirs,
        &[
            "--window",
            "org.gnome.Nautilus",
            "--cursor",
            "--out",
            out.to_str().unwrap(),
        ],
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(skarn.count("create_session f3a9 paint_cursors"), 1);
    assert_eq!(std::fs::read(&out).unwrap(), ppm((40, 30), &pattern((40, 30))));

    let (_skarn, child) = debug_capture(&dirs, &["--output", "DP-9"]);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no output is named \"DP-9\"; the outputs are DP-1, HDMI-A-1"),
        "{stderr}"
    );
}

/// `--all-outputs`: every output at once, a source Skarn's portal manager makes, at the fastest
/// output's rate; a Skarn whose all-outputs sources are inert is refused with a reason.
#[test]
fn debug_capture_of_all_outputs() {
    let dirs = Dirs::new();
    let out = dirs.run.join("all.ppm");
    let setup = Setup {
        capabilities: Capability::AllOutputsSource,
        ..setup()
    };
    let (skarn, child) = debug_capture_with(setup, &dirs, &["--all-outputs", "--out", out.to_str().unwrap()]);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("capturing all outputs (all monitors), at most 144 frames a second"),
        "{stdout}"
    );
    assert_eq!(skarn.count("create_all_outputs_source"), 1);
    // DP-1 64x32 and HDMI-A-1 48x24 beside it, both at scale 1.
    assert_eq!(std::fs::read(&out).unwrap(), ppm((112, 32), &pattern((112, 32))));

    let (skarn, child) = debug_capture(&dirs, &["--all-outputs"]);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("this Skarn has no all-outputs sources"), "{stderr}");
    assert_eq!(skarn.count("create_all_outputs_source"), 0);
}
