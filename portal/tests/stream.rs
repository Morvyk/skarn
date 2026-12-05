//! Casts end to end: the media thread against a fake Skarn in the test process
//! (`common/skarn.rs`), a stand-in GPU (`common/gpu.rs`) and a private PipeWire daemon with a
//! consumer of its own (`common/pipewire.rs`). StartCasts answers with the node; the consumer
//! links to it and gets the capture's frames in memfd buffers, or in dma-bufs when it takes
//! modifiers, with the header, damage and transform metadata; a resized source renegotiates;
//! failed dma-bufs fall back to memfds; the source's end, StopCasts and the daemon's end take
//! the cast down. A consumer that comes after another gets a frame of an idle source at once,
//! one that pauses gets what changed meanwhile when it resumes (the source as it is when nothing
//! changed), and one slower than the frame interval still gets the last image of a burst of
//! changes. In the Metadata cursor mode a consumer that asks for the pointer gets it beside the
//! frames, and alone when only the pointer moved. Then `debug stream` as a user runs it, on an
//! output, a window and all outputs, with the pointer beside the frames too.
//!
//! Nothing reaches the desktop's compositor, PipeWire or GPU: the fake serves one end of a
//! socket pair, the daemon's socket lives in a temporary directory, and dma-bufs are the
//! stand-in GPU's memfds. Only the ignored test at the end allocates on this machine's GPU.
//! Without a `pipewire` binary the tests that need the daemon skip themselves.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::pipewire::spa::sys;
use common::gpu::{self, FakeGpu};
use common::pipewire::{Consumer, Format, Pointer, PrivatePipeWire, Seen, Wants};
use common::skarn::{
    self, ALL_OUTPUTS, BLOCK_LINEAR, FakeSkarn, NOT_A_GPU, Output, PointerImage, RENDER_NODE, Setup, Window, XR24,
    frame_time, pattern,
};
use common::{Dirs, PATIENCE, portal};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use tokio::sync::oneshot;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use wayland_client::Connection;
use xdg_desktop_portal_skarn::capture::dmabuf::{Devices, MOD_LINEAR, open_gbm};
use xdg_desktop_portal_skarn::media::api::{
    self, CastError, CastRequest, CursorMode, EndReason, MediaCommand, MediaEvent, MediaEvents, MediaHandle,
    PersistedSource, SourceRef, SourceTypes, StreamInfo,
};
use xdg_desktop_portal_skarn::media::{Ended, Media};

/// DP-1 64x32 at 60 Hz with an identity, HDMI-A-1 48x24 at 144 Hz, one window of 40x30.
fn setup() -> Setup {
    let output = |name: &str, x, mode, refresh_mhz, identity| Output {
        mode,
        logical_size: mode,
        refresh_mhz,
        ..Output::new(name, x, identity)
    };
    Setup {
        outputs: vec![
            output("DP-1", 0, (64, 32), 60_000, Some(["DEL", "DELL U2723QE", "7XK2F83"])),
            output("HDMI-A-1", 64, (48, 24), 144_000, None),
        ],
        windows: vec![Window {
            size: (40, 30),
            ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
        }],
        ..Setup::default()
    }
}

/// The fake Skarn, the media thread streaming to a private daemon with dma-bufs of the
/// stand-in GPU, and the daemon.
struct Run {
    skarn: FakeSkarn,
    gpu: FakeGpu,
    media: MediaHandle,
    events: MediaEvents,
    thread: Option<JoinHandle<Result<(), Ended>>>,
    pipewire: PrivatePipeWire,
    /// The cycles the casts ran again for a buffer that waited in their stream.
    retries: Arc<AtomicU32>,
}

/// Counts the cycles the casts of the media thread run again for a buffer that waits in their
/// stream, which they trace with a `retry` field.
struct Retries(Arc<AtomicU32>);

impl<S: tracing::Subscriber> Layer<S> for Retries {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().fields().field("retry").is_some() {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The stand-in GPU: Skarn's render node, allocating what Skarn renders into.
fn fake_gpu() -> FakeGpu {
    FakeGpu::new(RENDER_NODE, &skarn::DMABUF_FORMATS)
}

impl Run {
    /// Starts everything, or `None` when the daemon cannot run here.
    fn start(setup: Setup) -> Option<Run> {
        Run::start_with(setup, |_| {})
    }

    /// Starts everything with the dma-buf knobs as `configure` sets them.
    fn start_with(setup: Setup, configure: impl FnOnce(&mut Devices) + Send + 'static) -> Option<Run> {
        let pipewire = PrivatePipeWire::start()?;
        let remote = pipewire.socket().to_str().unwrap().to_owned();
        Some(Run::with_remote(setup, remote, pipewire, configure))
    }

    fn with_remote(
        setup: Setup,
        remote: String,
        pipewire: PrivatePipeWire,
        configure: impl FnOnce(&mut Devices) + Send + 'static,
    ) -> Run {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, events, end) = api::channels();
        let gpu = fake_gpu();
        let opener = gpu.clone();
        let retries = Arc::new(AtomicU32::new(0));
        let counter = Retries(retries.clone());
        // The media side is not Send: it is made on its thread, as media::spawn makes it.
        let thread = std::thread::Builder::new()
            .name("media".into())
            .spawn(move || {
                // The casts' trace, heard on this thread alone.
                let casts =
                    Targets::new().with_target("xdg_desktop_portal_skarn::capture::cast", tracing::Level::TRACE);
                let _counting =
                    tracing::subscriber::set_default(tracing_subscriber::registry().with(counter.with_filter(casts)));
                let mut loop_side = Media::connect(Connection::from_socket(portal_end).unwrap(), end.events)?;
                loop_side.set_pipewire_remote(Some(remote));
                let devices = loop_side.state_mut().dmabuf_mut();
                devices.set_opener(move |device| opener.open(device));
                configure(devices);
                loop_side.run(end.commands)
            })
            .unwrap();
        Run {
            skarn,
            gpu,
            media,
            events,
            thread: Some(thread),
            pipewire,
            retries,
        }
    }

    /// How many cycles the casts ran again so far for a buffer that waited in their stream.
    fn retries(&self) -> u32 {
        self.retries.load(Ordering::Relaxed)
    }

    /// StartCasts for `session` and its answer.
    fn start_casts(
        &self,
        session: &str,
        sources: &[(SourceRef, Option<(i32, i32)>)],
        cursor: CursorMode,
    ) -> Result<Vec<StreamInfo>, CastError> {
        let (reply, answer) = oneshot::channel();
        let casts = sources
            .iter()
            .enumerate()
            .map(|(index, (source, logical_size))| CastRequest {
                source: source.clone(),
                stream_id: index.to_string(),
                logical_size: *logical_size,
            })
            .collect();
        self.media
            .send(MediaCommand::StartCasts {
                session: session.into(),
                casts,
                cursor,
                reply,
            })
            .unwrap();
        wait(answer)
    }

    /// The next event of the media thread that is not an environment batch.
    fn event(&mut self) -> MediaEvent {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.events.try_recv() {
                Ok(MediaEvent::Environment(_)) => {}
                Ok(event) => return event,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(err) => panic!("no media event: {err}"),
            }
        }
    }

    /// Whether the media thread sent anything but environment batches within `wait`.
    fn no_event_within(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            match self.events.try_recv() {
                Ok(MediaEvent::Environment(_)) | Err(_) => std::thread::sleep(Duration::from_millis(5)),
                Ok(event) => panic!("unexpected {event:?}"),
            }
        }
        true
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.media.send(MediaCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The answer on `answer`, failing the test after [`PATIENCE`].
fn wait<T>(mut answer: oneshot::Receiver<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match answer.try_recv() {
            Ok(value) => return value,
            Err(oneshot::error::TryRecvError::Empty) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("no answer: {err}"),
        }
    }
}

fn output(name: &str) -> (SourceRef, Option<(i32, i32)>) {
    (SourceRef::Output { name: name.into() }, None)
}

/// What the fake shows on source `name` now.
fn image(skarn: &FakeSkarn, name: &'static str) -> Vec<u32> {
    skarn.query(move |skarn, _| skarn.image(name))
}

/// Waits until the fake has received `line` `count` times.
fn wait_count(skarn: &FakeSkarn, line: &str, count: usize) {
    let deadline = Instant::now() + PATIENCE;
    while skarn.count(line) < count {
        assert!(
            Instant::now() < deadline,
            "{line:?} not {count} times: {:?}",
            skarn.requests()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn nanos(duration: Duration) -> i64 {
    duration.as_nanos() as i64
}

fn bgrx(size: (u32, u32), max_fps: u32) -> Format {
    Format {
        video: sys::SPA_VIDEO_FORMAT_BGRx,
        size,
        framerate: (0, 1),
        max_framerate: (max_fps, 1),
        modifier: None,
    }
}

/// Start answers with the node and the stream's properties; a consumer negotiates the first
/// layout at the capture's size and the source's refresh, and gets the frames in memfds with
/// their timestamps, sequence numbers, damage and transform. An idle source sends nothing
/// after the first frame; a change comes with just its damage. StopCasts takes it all down.
#[test]
fn a_cast_streams_frames_with_their_metadata() {
    let Some(mut run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let [info] = &infos[..] else {
        panic!("one stream expected: {infos:?}");
    };
    assert_ne!(info.node_id, 0);
    assert!(info.serial.is_some(), "object.serial is known");
    assert_eq!(info.source_type, SourceTypes::MONITOR);
    assert_eq!((info.position, info.size), (Some((0, 0)), (64, 32)));
    assert_eq!((info.mapping_id.as_str(), info.stream_id.as_str()), ("DP-1", "0"));
    assert_eq!(
        info.persisted,
        PersistedSource::Output {
            connector: "DP-1".into(),
            make: "DEL".into(),
            model: "DELL U2723QE".into(),
            serial: "7XK2F83".into(),
            unique: true,
        }
    );
    assert_eq!(run.skarn.count("create_session DP-1"), 1, "the pointer is hidden");
    // No consumer yet: the capture has no buffers to write into.
    assert_eq!(run.skarn.count("create_pool 8192"), 0);

    let consumer = Consumer::start(&run.pipewire, info.node_id, 1000);
    assert_eq!(consumer.format(), bgrx((64, 32), 60), "the first layout at the refresh");
    let first = consumer.frame();
    assert_eq!((first.seq, first.pts), (0, nanos(frame_time(0))));
    assert_eq!(first.damage, [(0, 0, 64, 32)]);
    assert_eq!(first.transform, Some(sys::SPA_META_TRANSFORMATION_None));
    assert_eq!((first.data_type, first.stride), (sys::SPA_DATA_MemFd, 256));
    assert_eq!(first.pixels, pattern((64, 32)));
    // Every buffer PipeWire added is one wl_buffer of the capture.
    let buffers = run.skarn.count("create_buffer 64x32 stride 256 Xrgb8888");
    assert!((2..=8).contains(&buffers), "{buffers} buffers");

    // Idle: Skarn holds the next capture.
    assert!(
        consumer
            .seen_within(Duration::from_millis(300))
            .iter()
            .all(|seen| !matches!(seen, Seen::Frame(_)))
    );

    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    let second = consumer.frame();
    assert_eq!((second.seq, second.pts), (1, nanos(frame_time(1))));
    assert_eq!(second.damage, [(0, 0, 8, 8)]);
    assert_eq!(second.pixels, image(&run.skarn, "DP-1"));
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [60, 30, 4, 2], 0x00ff00));
    let third = consumer.frame();
    assert_eq!(third.seq, 2);
    assert_eq!(third.damage, [(60, 30, 4, 2)]);
    assert_eq!(
        third.pixels,
        image(&run.skarn, "DP-1"),
        "every buffer is kept up to date"
    );

    run.media
        .send(MediaCommand::StopCasts {
            session: "/session/1".into(),
        })
        .unwrap();
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    wait_count(&run.skarn, "wl_buffer.destroy 64x32", buffers);
    consumer.state("Paused");
    assert!(run.no_event_within(Duration::from_millis(100)), "stopping is no news");
}

/// A resized source renegotiates: the consumer gets the new size, and full frames in it.
#[test]
fn a_resized_source_renegotiates() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("HDMI-A-1")], CursorMode::Embedded)
        .unwrap();
    assert_eq!(run.skarn.count("create_session HDMI-A-1 paint_cursors"), 1);
    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 30);
    // The consumer asked for 30 frames a second of the 144 offered.
    assert_eq!(consumer.format(), bgrx((48, 24), 30));
    assert_eq!(consumer.frame().pixels, pattern((48, 24)));
    let buffers = run.skarn.count("create_buffer 48x24 stride 192 Xrgb8888");

    run.skarn.with(|skarn, _| skarn.resize_source("HDMI-A-1", (32, 16)));
    assert_eq!(consumer.format().size, (32, 16));
    let frame = consumer.frame();
    assert_eq!(frame.format.size, (32, 16));
    assert_eq!(frame.damage, [(0, 0, 32, 16)]);
    assert_eq!(frame.pixels, pattern((32, 16)));
    wait_count(&run.skarn, "wl_buffer.destroy 48x24", buffers);

    // Two sizes in a burst, within the throttle's gap of the last renegotiation: the stream
    // renegotiates once, to the last one.
    run.skarn.with(|skarn, _| skarn.resize_source("HDMI-A-1", (20, 10)));
    run.skarn.with(|skarn, _| skarn.resize_source("HDMI-A-1", (24, 12)));
    let mut sizes = Vec::new();
    let last = loop {
        match consumer.next() {
            Seen::Format(format) => sizes.push(format.size),
            Seen::Frame(frame) if frame.format.size == (24, 12) => break frame,
            _ => {}
        }
    };
    assert_eq!(sizes, [(24, 12)], "20x10 was never offered");
    assert_eq!(last.damage, [(0, 0, 24, 12)]);
    assert_eq!(last.pixels, pattern((24, 12)));
}

/// The source goes away: the started cast ends, the D-Bus side hears why, and the stream goes.
#[test]
fn the_end_of_the_source_ends_the_cast() {
    let Some(mut run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/7", &[output("DP-1"), output("HDMI-A-1")], CursorMode::Hidden)
        .unwrap();
    assert_eq!(infos.len(), 2);
    assert_ne!(infos[0].node_id, infos[1].node_id);
    assert_eq!(infos[1].stream_id, "1");
    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 1000);
    consumer.frame();

    run.skarn.with(|skarn, _| skarn.stop_capture("DP-1"));
    match run.event() {
        MediaEvent::CastEnded { session, cast, reason } => {
            assert_eq!(&*session, "/session/7");
            assert_eq!(cast, infos[0].cast);
            assert_eq!(reason, EndReason::SourceGone);
        }
        event => panic!("expected the end of the cast, got {event:?}"),
    }
    consumer.state("Paused");
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    // The other cast of the session goes on.
    assert!(run.no_event_within(Duration::from_millis(200)));
    assert_eq!(run.skarn.count("ext_image_copy_capture_session_v1.destroy HDMI-A-1"), 0);
}

/// [`setup`] with the window on an output of scale 2: 20x15 logical, captured at 40x30.
fn scaled_window() -> Setup {
    Setup {
        windows: vec![Window {
            size: (20, 15),
            scale: 2,
            ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
        }],
        ..setup()
    }
}

/// A window streams with alpha first, reported with its logical size: the one the picker gave,
/// or, restored without the picker, the one Skarn tells when asked (`query_toplevel`).
#[test]
fn a_window_streams_with_alpha() {
    let Some(run) = Run::start(scaled_window()) else {
        return;
    };
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    let infos = run
        .start_casts(
            "/session/1",
            &[(window.clone(), Some((20, 15))), (window, None)],
            CursorMode::Hidden,
        )
        .unwrap();
    assert_eq!(
        run.skarn.count("query_toplevel f3a9"),
        1,
        "only for the window without a size"
    );
    for info in &infos {
        assert_eq!(info.source_type, SourceTypes::WINDOW);
        assert_eq!(info.position, None);
        assert_eq!(info.mapping_id, "window:f3a9");
        assert_eq!(
            info.persisted,
            PersistedSource::Window {
                app_id: "org.gnome.Nautilus".into(),
                title: "Home".into(),
                identifier: "f3a9".into(),
            }
        );
    }
    assert_eq!((infos[0].size, infos[1].size), ((20, 15), (20, 15)));

    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 1000);
    let format = consumer.format();
    assert_eq!((format.video, format.size), (sys::SPA_VIDEO_FORMAT_BGRA, (40, 30)));
    let frame = consumer.frame();
    assert_eq!(frame.pixels, pattern((40, 30)));
    assert!(run.skarn.count("create_buffer 40x30 stride 160 Argb8888") >= 2);
}

/// Without Skarn's portal manager nobody tells a window's logical size: a window without one
/// from the picker is reported at the size of its buffers.
#[test]
fn a_window_nobody_tells_the_size_of_has_its_buffer_size() {
    let setup = Setup {
        portal_manager: false,
        ..scaled_window()
    };
    let Some(run) = Run::start(setup) else {
        return;
    };
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    let infos = run
        .start_casts("/session/1", &[(window, None)], CursorMode::Hidden)
        .unwrap();
    assert_eq!(infos[0].size, (40, 30));
}

/// A Start that cannot finish takes down what it started: a source that does not exist, the
/// all outputs of a Skarn without working all-outputs sources, or no PipeWire.
#[test]
fn a_failed_start_takes_its_casts_down() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    assert_eq!(
        run.start_casts("/session/1", &[output("DP-1"), output("DP-9")], CursorMode::Hidden),
        Err(CastError::SourceGone)
    );
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    assert_eq!(
        run.start_casts("/session/2", &[(SourceRef::AllOutputs, None)], CursorMode::Hidden),
        Err(CastError::Unsupported)
    );
    // Skarn stops a session before it sent constraints: the Start fails with the source gone.
    run.skarn.with(|skarn, _| skarn.withhold_constraints = true);
    let (reply, answer) = oneshot::channel();
    run.media
        .send(MediaCommand::StartCasts {
            session: "/session/3".into(),
            casts: vec![CastRequest {
                source: SourceRef::Output { name: "DP-1".into() },
                stream_id: "0".into(),
                logical_size: None,
            }],
            cursor: CursorMode::Hidden,
            reply,
        })
        .unwrap();
    wait_count(&run.skarn, "create_session DP-1", 2);
    run.skarn.with(|skarn, _| skarn.stop_capture("DP-1"));
    assert_eq!(wait(answer), Err(CastError::SourceGone));

    let pipewire = PrivatePipeWire::start().unwrap();
    let nowhere = pipewire.socket().with_file_name("nowhere");
    let run = Run::with_remote(setup(), nowhere.to_str().unwrap().to_owned(), pipewire, |_| {});
    match run.start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden) {
        Err(CastError::NoPipeWire(_)) => {}
        other => panic!("expected no PipeWire, got {other:?}"),
    }
    assert_eq!(run.skarn.count("create_session DP-1"), 0, "nothing was started");
}

/// The daemon goes away (it crashed, or was restarted): every cast ends, and the next Start
/// connects afresh.
#[test]
fn the_end_of_pipewire_ends_every_cast() {
    let Some(mut run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1"), output("HDMI-A-1")], CursorMode::Hidden)
        .unwrap();
    run.pipewire.restart();
    let mut ended = Vec::new();
    for _ in 0..2 {
        match run.event() {
            MediaEvent::CastEnded { cast, reason, .. } => {
                assert_eq!(reason, EndReason::PipeWireGone);
                ended.push(cast);
            }
            event => panic!("expected the end of a cast, got {event:?}"),
        }
    }
    ended.sort();
    assert_eq!(ended, [infos[0].cast, infos[1].cast]);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy HDMI-A-1", 1);

    let infos = run
        .start_casts("/session/2", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
}

/*
 * dma-bufs
 */

/// What Skarn logs for the import of a stand-in GPU's dma-buf of `size` with `modifier`.
fn import(size: (u32, u32), modifier: u64) -> String {
    format!(
        "import {}x{} XR24 {modifier:#x} stride {} offset {}",
        size.0,
        size.1,
        gpu::stride(size.0),
        gpu::OFFSET
    )
}

/// How many requests the fake received that start with `prefix`.
fn count_prefixed(skarn: &FakeSkarn, prefix: &str) -> usize {
    skarn
        .requests()
        .iter()
        .filter(|request| request.starts_with(prefix))
        .count()
}

/// A consumer that takes dma-bufs gets them. The stream offers the layouts Skarn renders into
/// with the modifiers the GPU proved; the consumer takes block-linear and LINEAR, the stream
/// allocates with both and fixes what the GPU chose (block-linear), and the consumer takes that.
/// Every PipeWire buffer is then a dma-buf Skarn imported and writes the frames into, at the
/// GPU's offset and stride, and the consumer reads them from there. A resized source goes
/// through the same round again.
#[test]
fn a_consumer_that_takes_modifiers_gets_dmabufs() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("HDMI-A-1")], CursorMode::Hidden)
        .unwrap();
    // Every layout Skarn offers was proved once, before the stream offered it.
    assert_eq!(run.gpu.opened(), 1);
    assert_eq!(
        run.gpu.allocations(),
        ["XR24 64x64 0x0", "XR24 64x64 0x300000000606014", "AR24 64x64 0x0"]
    );

    let wants = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    let candidates = loop {
        match consumer.next() {
            Seen::Unfixed(candidates) => break candidates,
            Seen::Format(format) => panic!("fixed before the stream chose: {format:?}"),
            _ => {}
        }
    };
    assert!(
        candidates.contains(&BLOCK_LINEAR) && candidates.contains(&MOD_LINEAR),
        "{candidates:x?}"
    );
    let format = consumer.format();
    assert_eq!(
        format,
        Format {
            modifier: Some(BLOCK_LINEAR),
            ..bgrx((48, 24), 144)
        }
    );
    let frame = consumer.frame();
    assert_eq!(
        (frame.data_type, frame.data_flags),
        (sys::SPA_DATA_DmaBuf, sys::SPA_DATA_FLAG_READABLE),
        "readable, never mappable"
    );
    assert_eq!(
        (frame.offset, frame.stride),
        (gpu::OFFSET, gpu::stride(48) as i32),
        "the GPU's layout"
    );
    assert_eq!(frame.damage, [(0, 0, 48, 24)]);
    assert_eq!(frame.pixels, pattern((48, 24)));
    let buffers = run.skarn.count(&import((48, 24), BLOCK_LINEAR));
    assert!((2..=8).contains(&buffers), "{buffers} buffers");
    assert_eq!(count_prefixed(&run.skarn, "create_pool"), 0, "no shm");
    assert_eq!(count_prefixed(&run.skarn, "import"), buffers);
    // The params go once Skarn answered.
    wait_count(&run.skarn, "zwp_linux_buffer_params_v1.destroy", buffers);

    run.skarn
        .with(|skarn, _| skarn.paint("HDMI-A-1", [4, 4, 8, 8], 0xff0000));
    let second = consumer.frame();
    assert_eq!(second.damage, [(4, 4, 8, 8)]);
    assert_eq!(second.pixels, image(&run.skarn, "HDMI-A-1"));

    run.skarn.with(|skarn, _| skarn.resize_source("HDMI-A-1", (32, 16)));
    let format = consumer.format();
    assert_eq!((format.size, format.modifier), ((32, 16), Some(BLOCK_LINEAR)));
    let frame = consumer.frame();
    assert_eq!((frame.data_type, frame.stride), (sys::SPA_DATA_DmaBuf, 256));
    assert_eq!(frame.pixels, pattern((32, 16)));
    wait_count(&run.skarn, "wl_buffer.destroy 48x24", buffers);
    assert!(run.skarn.count(&import((32, 16), BLOCK_LINEAR)) >= 2);
}

/// A consumer that takes LINEAR alone gets LINEAR. The GPU reports INVALID for a buffer asked
/// for as LINEAR alone, as older NVIDIA drivers do: INVALID reaches neither the consumer nor
/// Skarn.
#[test]
fn a_linear_only_consumer_gets_linear() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let wants = Wants::dmabuf(1000, &[MOD_LINEAR], false);
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    assert_eq!(
        consumer.format(),
        Format {
            modifier: Some(MOD_LINEAR),
            ..bgrx((64, 32), 60)
        }
    );
    let frame = consumer.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_DmaBuf);
    assert_eq!(frame.pixels, pattern((64, 32)));
    assert!(run.skarn.count(&import((64, 32), MOD_LINEAR)) >= 2);
    assert_eq!(
        count_prefixed(&run.skarn, "import"),
        run.skarn.count(&import((64, 32), MOD_LINEAR))
    );
}

/// SKARN_PORTAL_FORCE_SHM: no dma-buf is offered, so a consumer that takes both gets memfds,
/// and the GPU is never opened.
#[test]
fn forced_shm_offers_no_dmabufs() {
    let Some(run) = Run::start_with(setup(), |devices| devices.set_force_shm(true)) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let wants = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    assert_eq!(consumer.format(), bgrx((64, 32), 60));
    let frame = consumer.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_MemFd);
    assert_eq!(frame.pixels, pattern((64, 32)));
    assert_eq!(run.gpu.opened(), 0);
    assert_eq!(count_prefixed(&run.skarn, "import"), 0);
}

/// Waits until `consumer` negotiated memfds after dma-bufs, and checks the frames that follow.
fn falls_back_to_memfds(run: &Run, consumer: &Consumer) {
    let format = loop {
        match consumer.next() {
            Seen::Format(format) if format.modifier.is_none() => break format,
            Seen::Frame(frame) if frame.data_type == sys::SPA_DATA_DmaBuf => {
                panic!("a dma-buf frame arrived although dma-bufs failed")
            }
            _ => {}
        }
    };
    assert_eq!(format, bgrx((64, 32), 60));
    let frame = consumer.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_MemFd);
    assert_eq!(frame.pixels, pattern((64, 32)));
    assert!(run.skarn.count("create_buffer 64x32 stride 256 Xrgb8888") >= 2);
    // The connection lives on: no protocol error ended it.
    assert_eq!(run.skarn.count("disconnected"), 0);
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 4, 4], 0x00ff00));
    assert_eq!(consumer.frame().pixels, image(&run.skarn, "DP-1"));
}

/// Skarn refuses to import the dma-bufs (`failed`): the stream falls back to memfds for good,
/// which the consumer negotiates, and the frames come; new constraints keep to memfds.
#[test]
fn a_refused_import_falls_back_to_shm() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    run.skarn.with(|skarn, _| skarn.fail_imports = true);
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let wants = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    assert_eq!(consumer.format().modifier, Some(BLOCK_LINEAR));
    falls_back_to_memfds(&run, &consumer);
    assert!(run.skarn.count(&import((64, 32), BLOCK_LINEAR)) >= 1);

    run.skarn.with(|skarn, _| skarn.resize_source("DP-1", (32, 16)));
    let format = consumer.format();
    assert_eq!((format.size, format.modifier), ((32, 16), None));
}

/// SKARN_PORTAL_TEST_FAIL_IMPORT: every import fails without asking Skarn, and the stream falls
/// back to memfds as it does when Skarn refuses one.
#[test]
fn the_failed_import_knob_falls_back_to_shm() {
    let Some(run) = Run::start_with(setup(), |devices| devices.set_fail_import(true)) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let wants = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    assert_eq!(consumer.format().modifier, Some(BLOCK_LINEAR));
    falls_back_to_memfds(&run, &consumer);
    assert_eq!(count_prefixed(&run.skarn, "import"), 0, "Skarn was asked nothing");
}

/// The GPU no longer allocates what it proved (it ran out of memory), when the stream fixes the
/// modifier or when PipeWire adds the buffers: the stream falls back to memfds either way.
#[test]
fn a_failed_allocation_falls_back_to_shm() {
    // The test allocation that fixes the modifier fails, then the first buffer.
    for allocations in [0, 1] {
        let Some(run) = Run::start(setup()) else {
            return;
        };
        let infos = run
            .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
            .unwrap();
        let probed = run.gpu.allocations().len();
        run.gpu.refuse_after(allocations);
        let wants = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
        let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
        falls_back_to_memfds(&run, &consumer);
        assert_eq!(run.gpu.allocations().len(), probed + allocations);
        assert_eq!(count_prefixed(&run.skarn, "import"), 0);
    }
}

/// On this machine's GPU, with the portal's own GBM: a consumer that takes NVIDIA's
/// block-linear modifiers and LINEAR negotiates the block-linear one GBM picks for a 1080p
/// buffer (on NVIDIA, `0x0300000000606014`), and one that takes LINEAR alone gets LINEAR; both
/// get dma-bufs Skarn imported, which neither the fake Skarn nor the consumer can read. It
/// needs a render node, so it runs only on request:
/// `cargo test -p xdg-desktop-portal-skarn --test stream -- --ignored`.
#[test]
#[ignore = "needs a GPU render node"]
fn consumers_negotiate_modifiers_on_this_gpu() {
    let node = (128..192)
        .map(|minor| std::path::PathBuf::from(format!("/dev/dri/renderD{minor}")))
        .find(|path| path.exists())
        .expect("a render node");
    let device = rustix::fs::stat(&node).unwrap().st_rdev;
    let nvidia = open_gbm(device, Path::new("/sys"))
        .unwrap()
        .describe()
        .starts_with("GBM (nvidia)");
    let mut modifiers: Vec<u64> = (0x10..=0x15).map(|log2| 0x0300_0000_0060_6000 | log2).collect();
    modifiers.push(MOD_LINEAR);
    let mut setup = setup();
    setup.outputs[0].mode = (1920, 1080);
    setup.dmabuf_device = device;
    setup.dmabuf_formats = vec![(XR24, modifiers.clone())];
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let remote = pipewire.socket().to_str().unwrap().to_owned();
    let run = Run::with_remote(setup, remote, pipewire, |devices| {
        devices.set_opener(|device| open_gbm(device, Path::new("/sys")));
    });
    let infos = run
        .start_casts("/session/1", &[output("DP-1"), output("HDMI-A-1")], CursorMode::Hidden)
        .unwrap();

    let tiled = Consumer::start_with(&run.pipewire, infos[0].node_id, Wants::dmabuf(1000, &modifiers, false));
    let format = tiled.format();
    let modifier = format.modifier.expect("dma-bufs");
    println!("1920x1080: {modifier:#018x}");
    if nvidia {
        assert_eq!(modifier, BLOCK_LINEAR);
    } else {
        assert!(modifiers.contains(&modifier));
    }
    let frame = tiled.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_DmaBuf);
    let imported = format!(
        "import 1920x1080 XR24 {modifier:#x} stride {} offset {}",
        frame.stride, frame.offset
    );
    assert!(run.skarn.count(&imported) >= 2, "{:?}", run.skarn.requests());

    let linear = Consumer::start_with(
        &run.pipewire,
        infos[1].node_id,
        Wants::dmabuf(1000, &[MOD_LINEAR], false),
    );
    assert_eq!(linear.format().modifier, Some(MOD_LINEAR));
    let frame = linear.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_DmaBuf);
    assert!(frame.stride >= 48 * 4);
    assert!(count_prefixed(&run.skarn, "import 48x24 XR24 0x0 ") >= 2);
}

/*
 * Consumers that come and go, pause, and fall behind
 */

/// The frames `consumer` sees within `wait`.
fn frames_within(consumer: &Consumer, wait: Duration) -> Vec<common::pipewire::Received> {
    let seen = consumer.seen_within(wait);
    seen.into_iter()
        .filter_map(|seen| match seen {
            Seen::Frame(frame) => Some(frame),
            _ => None,
        })
        .collect()
}

/// A consumer that comes after another one left gets a frame at once, although the source is
/// idle: Skarn draws a session's first frame at once but later ones only once its source
/// changed, and the frame it held went with the old buffers, so the capture starts a new
/// session. The frame is whole, shows what the source shows, and its sequence number goes on.
/// The same for a consumer of dma-bufs after one of memfds and the other way round.
#[test]
fn a_new_consumer_of_an_idle_source_gets_a_frame_at_once() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let node = infos[0].node_id;
    let consumer = Consumer::start(&run.pipewire, node, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    assert_eq!(consumer.frame().seq, 1);
    drop(consumer);

    let dmabufs = Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], true);
    for (round, wants) in [dmabufs, Wants::shm(1000)].into_iter().enumerate() {
        let consumer = Consumer::start_with(&run.pipewire, node, wants);
        let frame = consumer.frame();
        assert_eq!(frame.seq, 2 + round as u64);
        assert_eq!(frame.damage, [(0, 0, 64, 32)]);
        assert_eq!(frame.pixels, image(&run.skarn, "DP-1"));
        assert_ne!(frame.pixels, pattern((64, 32)), "the new session sees the change");
        assert_eq!(run.skarn.count("create_session DP-1"), 2 + round);
        assert_eq!(
            run.skarn.count("ext_image_copy_capture_session_v1.destroy DP-1"),
            1 + round
        );
        drop(consumer);
    }
}

/// A consumer that pauses its stream, as OBS does with the sources of a scene it switches away
/// from, pauses the portal's. What changes meanwhile is still captured and reaches the
/// consumer as soon as it runs the stream again, with the damage of everything it missed.
#[test]
fn what_changed_while_paused_arrives_on_resume() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    // The first frame went, and the next one waits in Skarn for a change.
    wait_count(&run.skarn, "capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32", 2);
    consumer.set_active(false);
    consumer.state("Paused");
    // Time for the portal's stream to pause too.
    std::thread::sleep(Duration::from_millis(300));

    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [60, 30, 4, 2], 0x00ff00));
    // Both were captured, into the two buffers the capture held.
    wait_count(&run.skarn, "capture DP-1 into 64x32 Xrgb8888, damage 0,0 64x32", 3);
    assert!(frames_within(&consumer, Duration::from_millis(200)).is_empty());

    consumer.set_active(true);
    let frame = consumer.frame();
    assert_eq!(frame.seq, 2, "the newest frame");
    assert_eq!(frame.damage, [(0, 0, 8, 8), (60, 30, 4, 2)]);
    assert_eq!(frame.pixels, image(&run.skarn, "DP-1"));
    // And the stream goes on.
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [20, 10, 4, 4], 0x0000ff));
    let frame = consumer.frame();
    assert_eq!((frame.seq, &frame.damage[..]), (3, &[(20, 10, 4, 4)][..]));
    assert_eq!(frame.pixels, image(&run.skarn, "DP-1"));
}

/// A consumer that runs the stream again while the source stayed idle gets a frame at once,
/// whole, and with the pointer's image in the Metadata cursor mode: the stream cannot tell it
/// from a new consumer that PipeWire linked to the format and buffers the last one had, which
/// happens when it comes before the node was paused, and which has neither. The capture starts
/// a new session, whose first frame Skarn draws at once.
#[test]
fn a_consumer_that_runs_the_stream_again_gets_a_frame_at_once() {
    let Some(run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    let consumer = pointer_consumer(&run.pipewire, infos[0].node_id);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((10, 5))));
    assert!(pointer_alone(&consumer, 0).bitmap.is_some());
    consumer.set_active(false);
    consumer.state("Paused");
    // Time for the portal's stream to pause too.
    std::thread::sleep(Duration::from_millis(300));

    consumer.set_active(true);
    let frame = consumer.frame();
    assert_eq!((frame.seq, &frame.damage[..]), (1, &[(0, 0, 64, 32)][..]));
    assert_eq!(frame.pixels, pattern((64, 32)));
    let pointer = frame.pointer.unwrap();
    assert_eq!(pointer.position, (10, 5));
    assert!(pointer.bitmap.is_some(), "the image again");
    assert_eq!(run.skarn.count("create_session DP-1"), 2, "a new session");
}

/// A consumer that takes longer over a frame than the stream's frame interval (OBS waiting for
/// its graphics lock, a browser importing a large frame) gets the last image of a burst of
/// changes, however many frames it skipped, and the frames of later changes too. A frame
/// queued while the consumer still reads the one before waits in PipeWire for another cycle,
/// which nothing but the portal starts.
#[test]
fn a_slow_consumer_gets_the_last_image_of_a_burst() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    // DP-1 refreshes at 60 Hz: 17 ms a frame.
    let consumer = Consumer::start_slow(&run.pipewire, infos[0].node_id, 1000, Duration::from_millis(30));
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    for burst in 0..3 {
        for step in 0..8 {
            let rect = [burst * 16 + step, burst * 8, 4, 4];
            run.skarn
                .with(move |skarn, _| skarn.paint("DP-1", rect, 0x020202 * (step as u32 + 1)));
            std::thread::sleep(Duration::from_millis(4));
        }
        let last = image(&run.skarn, "DP-1");
        let deadline = Instant::now() + PATIENCE;
        let mut newest = None;
        while newest.as_ref() != Some(&last) {
            assert!(
                Instant::now() < deadline,
                "burst {burst}: the consumer never got the last image"
            );
            if let Some(frame) = frames_within(&consumer, Duration::from_millis(100)).pop() {
                newest = Some(frame.pixels);
            }
        }
    }
}

/// A consumer that keeps each frame until the next one comes, as a GStreamer sink showing the
/// last frame does, gives nothing back while the source is idle. The stream tells that it
/// handed the frame over, so the cast runs no cycle for it, however long the source stays idle;
/// and a change of the source still reaches the consumer at once.
#[test]
fn an_idle_source_runs_no_cycles_for_a_consumer_that_keeps_its_frame() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    // DP-1 refreshes at 60 Hz: 17 ms a frame, 120 in the two seconds.
    let consumer = Consumer::start_holding(&run.pipewire, infos[0].node_id, 1000);
    assert_eq!(consumer.frame().pixels, pattern((64, 32)));
    let before = run.retries();
    std::thread::sleep(Duration::from_secs(2));
    let retries = run.retries() - before;
    assert_eq!(retries, 0, "cycles in two seconds of an idle source");

    run.skarn.with(|skarn, _| skarn.paint("DP-1", [8, 4, 4, 4], 0x00ff00));
    let frame = consumer.frame();
    assert_eq!(frame.damage, [(8, 4, 4, 4)]);
    assert_eq!(frame.pixels, image(&run.skarn, "DP-1"));
}

/// Such a consumer gets every change of a source that goes on changing. A buffer it gave back
/// reaches the stream a buffer later than from one that keeps none, in exchange for a buffer
/// the stream sends: after three frames a stream of three buffers has none left to send, and
/// so none coming back. The cast then has them replaced by four, which are enough.
#[test]
fn a_consumer_that_keeps_its_frame_gets_every_change_of_the_source() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Hidden)
        .unwrap();
    let consumer = Consumer::start_holding(&run.pipewire, infos[0].node_id, 1000);
    let first = consumer.frame();
    assert_eq!(first.pixels, pattern((64, 32)));
    wait_count(&run.skarn, "create_buffer 64x32 stride 256 Xrgb8888", 3);
    let mut seq = first.seq;
    for round in 1..=12u32 {
        run.skarn
            .with(move |skarn, _| skarn.paint("DP-1", [8, 4, 4, 4], round * 0x1f));
        let frame = consumer.frame();
        assert!(frame.seq > seq, "frame {round} is a new one");
        seq = frame.seq;
        assert_eq!(frame.pixels, image(&run.skarn, "DP-1"), "frame {round}");
    }
    // Once, for one buffer more: four went on going round.
    assert_eq!(run.skarn.count("create_buffer 64x32 stride 256 Xrgb8888"), 3 + 4);
}

/*
 * The Metadata cursor mode
 */

/// [`setup`] with Skarn's cursor sessions.
fn cursor_setup() -> Setup {
    Setup {
        capabilities: Capability::CursorSessions,
        ..setup()
    }
}

/// A consumer of `node` that asks for the pointer, as OBS does, in memfds.
fn pointer_consumer(pipewire: &PrivatePipeWire, node: u32) -> Consumer {
    let wants = Wants {
        cursor: true,
        ..Wants::shm(1000)
    };
    Consumer::start_with(pipewire, node, wants)
}

/// The next buffer `consumer` gets, which must hold the pointer alone: empty chunks flagged
/// corrupted, and the frame the consumer has, `seq`, repeated in the header.
fn pointer_alone(consumer: &Consumer, seq: u64) -> Pointer {
    let buffer = consumer.frame();
    assert_eq!(
        (buffer.chunk_size, buffer.chunk_flags),
        (0, sys::SPA_CHUNK_FLAG_CORRUPTED as i32),
        "no frame to look at"
    );
    assert!(buffer.pixels.is_empty());
    assert_eq!(buffer.seq, seq, "no new frame");
    assert!(buffer.damage.is_empty());
    buffer.pointer.expect("the buffers carry the pointer")
}

/// A Metadata cast captures its source without the pointer and follows the pointer through a
/// cursor session on the seat's pointer. Every buffer says where the pointer is; when only the
/// pointer changed, a buffer carries it alone, without a frame of the source (which stays
/// idle): where it came in, with its image and hotspot; where it moved, without the image the
/// consumer has; a new image with the next buffer; that it left. A frame of the source carries
/// the pointer too. A consumer that comes later gets the image again.
#[test]
fn a_metadata_cast_sends_the_pointer_beside_the_frames() {
    let Some(run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    assert_eq!(
        run.skarn.count("create_session DP-1"),
        1,
        "the pointer is not painted in"
    );
    run.skarn.wait_for("get_pointer").unwrap();
    run.skarn.wait_for("create_pointer_cursor_session DP-1").unwrap();
    run.skarn.wait_for("get_capture_session DP-1").unwrap();
    // Its image is captured into an shm buffer of the portal's own, in ARGB8888.
    wait_count(&run.skarn, "create_buffer 16x16 stride 64 Argb8888", 1);

    let node = infos[0].node_id;
    let consumer = pointer_consumer(&run.pipewire, node);
    let first = consumer.frame();
    assert_eq!((first.seq, first.pixels.clone()), (0, pattern((64, 32))));
    let pointer = first.pointer.expect("the buffers carry the pointer");
    assert_eq!(pointer.meta_size, 28 + 20 + 256 * 256 * 4, "room for 256 x 256 pixels");
    assert_eq!(pointer.id, 0, "the pointer is not over DP-1");

    // It comes in: where, its hotspot and its image, which Skarn sends at once.
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((10, 5))));
    let pointer = pointer_alone(&consumer, 0);
    assert_eq!((pointer.id, pointer.position, pointer.hotspot), (1, (10, 5), (1, 1)));
    let arrow = PointerImage::arrow((16, 16), (1, 1), 0x202020);
    let bitmap = pointer.bitmap.expect("the image comes with it");
    assert_eq!(
        (bitmap.format, bitmap.size, bitmap.stride),
        (sys::SPA_VIDEO_FORMAT_BGRA, (16, 16), 64)
    );
    assert_eq!(bitmap.pixels, arrow.pixels, "premultiplied, transparency and all");

    // It moves: where it is now, and nothing else.
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((20, 7))));
    let pointer = pointer_alone(&consumer, 0);
    assert_eq!((pointer.id, pointer.position, pointer.hotspot), (1, (20, 7), (1, 1)));
    assert_eq!(pointer.bitmap, None, "the consumer has the image");

    // Another image, of another size: its capture gets buffers of that size, and the next
    // buffer carries it, with its hotspot.
    let hand = PointerImage::arrow((24, 20), (4, 2), 0x00c000);
    let set = hand.clone();
    run.skarn.with(move |skarn, _| skarn.set_pointer_image(set));
    let pointer = pointer_alone(&consumer, 0);
    assert_eq!((pointer.position, pointer.hotspot), ((20, 7), (4, 2)));
    let bitmap = pointer.bitmap.expect("the new image");
    assert_eq!((bitmap.size, bitmap.stride), ((24, 20), 96));
    assert_eq!(bitmap.pixels, hand.pixels);
    wait_count(&run.skarn, "create_buffer 24x20 stride 96 Argb8888", 1);

    // An image larger than the portal takes is not captured (no buffer of its size): the
    // pointer goes on with its position and the image the consumer has. Once it fits again it
    // is captured and sent again.
    let huge = PointerImage::arrow((2048, 8), (0, 0), 0x0000c0);
    run.skarn.with(move |skarn, _| skarn.set_pointer_image(huge));
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((22, 8))));
    let pointer = pointer_alone(&consumer, 0);
    assert_eq!((pointer.id, pointer.position, pointer.hotspot), (1, (22, 8), (4, 2)));
    assert_eq!(pointer.bitmap, None, "nothing of the large image");
    assert_eq!(run.skarn.count("create_buffer 2048x8 stride 8192 Argb8888"), 0);
    let set = hand.clone();
    run.skarn.with(move |skarn, _| skarn.set_pointer_image(set));
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((20, 7))));
    let pointer = pointer_alone(&consumer, 0);
    let pointer = match pointer.bitmap {
        Some(_) => pointer,
        // The move and the image may go in two buffers.
        None => pointer_alone(&consumer, 0),
    };
    assert_eq!((pointer.position, pointer.hotspot), ((20, 7), (4, 2)));
    assert_eq!(pointer.bitmap.expect("the image again").pixels, hand.pixels);
    wait_count(&run.skarn, "create_buffer 24x20 stride 96 Argb8888", 2);

    // DP-1 changes: a frame, which says where the pointer is too.
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    let frame = consumer.frame();
    assert_eq!((frame.seq, frame.chunk_size, frame.chunk_flags), (1, 64 * 32 * 4, 0));
    assert_eq!(frame.pixels, image(&run.skarn, "DP-1"));
    let pointer = frame.pointer.unwrap();
    assert_eq!((pointer.id, pointer.position, pointer.bitmap), (1, (20, 7), None));

    // It leaves: no pointer.
    run.skarn.with(|skarn, _| skarn.point("DP-1", None));
    let pointer = pointer_alone(&consumer, 1);
    assert_eq!((pointer.id, pointer.bitmap), (0, None));
    // Nothing more while nothing changes.
    assert!(frames_within(&consumer, Duration::from_millis(200)).is_empty());

    // A consumer that comes later gets the image with its first frame, once the pointer is
    // back.
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((30, 9))));
    let pointer = pointer_alone(&consumer, 1);
    assert_eq!((pointer.id, pointer.position, pointer.bitmap), (1, (30, 9), None));
    drop(consumer);
    let consumer = pointer_consumer(&run.pipewire, node);
    let frame = consumer.frame();
    assert_eq!(frame.seq, 2, "a new session's first frame");
    let pointer = frame.pointer.unwrap();
    assert_eq!((pointer.id, pointer.position, pointer.hotspot), (1, (30, 9), (4, 2)));
    assert_eq!(pointer.bitmap.expect("the image again").pixels, hand.pixels);

    // StopCasts takes the cursor session down with the rest.
    run.media
        .send(MediaCommand::StopCasts {
            session: "/session/1".into(),
        })
        .unwrap();
    wait_count(&run.skarn, "ext_image_copy_capture_cursor_session_v1.destroy DP-1", 1);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy cursor DP-1", 1);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 2);
}

/// A consumer that takes three buffers and no more still hears of every move of the pointer
/// over an idle source, if not as fast: Skarn holds one buffer for the next frame, and the two
/// that carried the pointer alone come back only for others, which the cast does not have. It
/// has all three replaced, as often as it runs out, and the frame the new ones begin with tells
/// where the pointer is.
#[test]
fn the_pointer_reaches_a_consumer_of_three_buffers() {
    let Some(run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    let wants = Wants {
        cursor: true,
        buffers: Some(3),
        ..Wants::shm(1000)
    };
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    consumer.frame();
    wait_count(&run.skarn, "create_buffer 64x32 stride 256 Xrgb8888", 3);
    for step in 1..=6 {
        run.skarn.with(move |skarn, _| skarn.point("DP-1", Some((step, 2 * step))));
        let deadline = Instant::now() + PATIENCE;
        loop {
            assert!(Instant::now() < deadline, "the pointer at {step} never came");
            let buffer = consumer.frame();
            if buffer.pointer.map(|pointer| pointer.position) == Some((step, 2 * step)) {
                break;
            }
        }
    }
    // The source's frames come as ever.
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [8, 4, 4, 4], 0x00ff00));
    let deadline = Instant::now() + PATIENCE;
    loop {
        assert!(Instant::now() < deadline, "the change of the source never came");
        let frame = consumer.frame();
        if frame.chunk_size > 0 && frame.pixels == image(&run.skarn, "DP-1") {
            assert_eq!(frame.pointer.map(|pointer| pointer.position), Some((6, 12)));
            break;
        }
    }
}

/// A pointer that moves faster than the stream's rate goes at that rate, and its last position
/// arrives: the buffers of the pointer alone are paced like frames, and each waits for the
/// consumer to take the one before.
#[test]
fn the_pointer_alone_goes_at_the_streams_rate() {
    let Some(run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    // A consumer asking for 20 frames a second: 50 ms between two buffers.
    let wants = Wants {
        cursor: true,
        ..Wants::shm(20)
    };
    let consumer = Consumer::start_with(&run.pipewire, infos[0].node_id, wants);
    consumer.frame();
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((0, 0))));
    pointer_alone(&consumer, 0);

    // 60 moves over about 300 ms.
    let start = Instant::now();
    for step in 1..=60 {
        run.skarn
            .with(move |skarn, _| skarn.point("DP-1", Some((step, step / 2))));
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed = start.elapsed();
    let mut positions = Vec::new();
    let deadline = Instant::now() + PATIENCE;
    while positions.last() != Some(&(60, 30)) {
        assert!(Instant::now() < deadline, "the last position never came: {positions:?}");
        for buffer in frames_within(&consumer, Duration::from_millis(100)) {
            assert_eq!(buffer.chunk_size, 0, "the pointer alone");
            positions.push(buffer.pointer.unwrap().position);
        }
    }
    let most = elapsed.as_millis() / 50 + 2;
    assert!(
        positions.len() as u128 <= most,
        "{} buffers in {elapsed:?} at 20 a second: {positions:?}",
        positions.len()
    );
    // The stream's four buffers went round all the while: Skarn's, two on their way back from
    // the consumer, and the one the pointer goes in. None had to be replaced.
    assert_eq!(run.skarn.count("create_buffer 64x32 stride 256 Xrgb8888"), 4);
}

/// A consumer that does not ask for the pointer gets frames, and never a buffer without one.
/// One of dma-bufs gets the pointer alone in them too, flagged so that libwebrtc does not take
/// the dma-buf for a new frame.
#[test]
fn consumers_get_the_pointer_alone_only_when_they_asked_for_it() {
    let Some(run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    let node = infos[0].node_id;
    let consumer = Consumer::start(&run.pipewire, node, 1000);
    let first = consumer.frame();
    assert_eq!((first.pointer, first.pixels.clone()), (None, pattern((64, 32))));
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((3, 4))));
    assert!(frames_within(&consumer, Duration::from_millis(300)).is_empty());
    run.skarn.with(|skarn, _| skarn.paint("DP-1", [0, 0, 8, 8], 0xff0000));
    assert_eq!(consumer.frame().pixels, image(&run.skarn, "DP-1"));
    drop(consumer);

    let wants = Wants {
        cursor: true,
        ..Wants::dmabuf(1000, &[BLOCK_LINEAR, MOD_LINEAR], false)
    };
    let consumer = Consumer::start_with(&run.pipewire, node, wants);
    let frame = consumer.frame();
    assert_eq!(frame.data_type, sys::SPA_DATA_DmaBuf);
    assert_eq!(frame.pointer.unwrap().position, (3, 4));
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((5, 6))));
    let buffer = consumer.frame();
    assert_eq!(buffer.data_type, sys::SPA_DATA_DmaBuf);
    assert_eq!(
        (buffer.chunk_size, buffer.chunk_flags),
        (0, sys::SPA_CHUNK_FLAG_CORRUPTED as i32)
    );
    assert_eq!(buffer.pointer.unwrap().position, (5, 6));
}

/// A Metadata cast whose source goes away ends as any other; what followed the pointer goes
/// with it.
#[test]
fn the_end_of_the_source_ends_a_metadata_cast() {
    let Some(mut run) = Run::start(cursor_setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    let consumer = pointer_consumer(&run.pipewire, infos[0].node_id);
    consumer.frame();
    run.skarn.with(|skarn, _| skarn.point("DP-1", Some((1, 1))));
    pointer_alone(&consumer, 0);

    run.skarn.with(|skarn, _| skarn.stop_capture("DP-1"));
    match run.event() {
        MediaEvent::CastEnded { reason, .. } => assert_eq!(reason, EndReason::SourceGone),
        event => panic!("expected the end of the cast, got {event:?}"),
    }
    wait_count(&run.skarn, "ext_image_copy_capture_cursor_session_v1.destroy DP-1", 1);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy cursor DP-1", 1);
    wait_count(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
    consumer.state("Paused");
}

/// Without Skarn's cursor sessions the Metadata cursor mode is not offered, and a cast asked
/// for it (only a debug tool could) embeds the pointer rather than lose it.
#[test]
fn without_cursor_sessions_the_pointer_is_embedded() {
    let Some(run) = Run::start(setup()) else {
        return;
    };
    let infos = run
        .start_casts("/session/1", &[output("DP-1")], CursorMode::Metadata)
        .unwrap();
    assert_eq!(run.skarn.count("create_session DP-1 paint_cursors"), 1);
    let consumer = pointer_consumer(&run.pipewire, infos[0].node_id);
    assert_eq!(consumer.frame().pointer, None, "no cursor metadata");
    assert_eq!(run.skarn.count("create_pointer_cursor_session DP-1"), 0);
}

/*
 * debug stream
 */

/// Starts `debug stream ARGS` on the fake's socket, streaming to `pipewire`. The portal in its
/// own process has no stand-in GPU: the fake names a device that is none, so that it streams
/// memfds rather than allocate on this machine's GPU.
fn debug_stream(dirs: &Dirs, pipewire: &PrivatePipeWire, args: &[&str], env: &[(&str, &str)]) -> (FakeSkarn, Child) {
    debug_stream_with(setup(), dirs, pipewire, args, env)
}

/// [`debug_stream`] on a fake Skarn with `setup`.
fn debug_stream_with(
    setup: Setup,
    dirs: &Dirs,
    pipewire: &PrivatePipeWire,
    args: &[&str],
    env: &[(&str, &str)],
) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(Setup {
        dmabuf_device: NOT_A_GPU,
        ..setup
    });
    let mut command = portal(dirs);
    command
        .args(["debug", "stream"])
        .args(args)
        .env("WAYLAND_SOCKET", "0")
        .env("SKARN_PORTAL_LOG", "off")
        .envs(env.iter().copied())
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(portal_end)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    pipewire.apply(&mut command);
    let child = command.spawn().expect("spawn xdg-desktop-portal-skarn");
    (skarn, child)
}

/// The node `debug stream` printed, and the lines up to it.
fn printed_node(child: &mut Child) -> (u32, Vec<String>) {
    let stdout = child.stdout.take().unwrap();
    let (lines_tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if lines_tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();
    loop {
        let line = lines.recv_timeout(PATIENCE).expect("debug stream printed no node");
        let node = line
            .split_once("as PipeWire node ")
            .and_then(|(_, rest)| rest.split(' ').next())
            .and_then(|node| node.parse().ok());
        seen.push(line);
        if let Some(node) = node {
            // What follows, for the caller to check later.
            std::thread::spawn(move || while lines.recv().is_ok() {});
            return (node, seen);
        }
    }
}

/// Waits for `child` to exit.
fn exit_code(child: &mut Child) -> Option<i32> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        assert!(Instant::now() < deadline, "debug stream did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `debug stream --output DP-1` prints the node and how to play it, streams to whoever links
/// to it, capped by SKARN_PORTAL_MAX_FPS, and stops cleanly on SIGINT.
#[test]
fn debug_stream_plays_until_interrupted() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let dirs = Dirs::new();
    let (skarn, mut child) = debug_stream(
        &dirs,
        &pipewire,
        &["--output", "DP-1", "--cursor", "embedded"],
        &[("SKARN_PORTAL_MAX_FPS", "25")],
    );
    let (node, lines) = printed_node(&mut child);
    assert!(
        lines
            .last()
            .unwrap()
            .starts_with("streaming output DP-1 (64x32 logical) as PipeWire node"),
        "{lines:?}"
    );
    assert_eq!(skarn.count("create_session DP-1 paint_cursors"), 1);

    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.format(), bgrx((64, 32), 25), "capped by SKARN_PORTAL_MAX_FPS");
    let frame = consumer.frame();
    assert_eq!(frame.pixels, pattern((64, 32)));

    // Ctrl-C.
    rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::INT).unwrap();
    assert_eq!(exit_code(&mut child), Some(0));
    consumer.state("Paused");
    wait_count(&skarn, "ext_image_copy_capture_session_v1.destroy DP-1", 1);
}

/// A source that does not exist, and one that goes away while it streams.
#[test]
fn debug_stream_of_nothing_and_of_what_goes_away() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let dirs = Dirs::new();
    let (_skarn, child) = debug_stream(&dirs, &pipewire, &["--output", "DP-9"], &[]);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no output is named \"DP-9\""), "{stderr}");

    let (_skarn, child) = debug_stream(&dirs, &pipewire, &["--window", "f3a9", "--cursor", "metadata"], &[]);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--cursor metadata"));

    let (skarn, mut child) = debug_stream(&dirs, &pipewire, &["--window", "org.gnome.Nautilus"], &[]);
    let (_node, lines) = printed_node(&mut child);
    assert!(lines.last().unwrap().contains("window f3a9"), "{lines:?}");
    skarn.with(|skarn, _| skarn.close_window("f3a9"));
    skarn.with(|skarn, _| skarn.stop_capture("f3a9"));
    assert_eq!(exit_code(&mut child), Some(1));
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("the stream ended: its source went away"), "{stderr}");
}

/// `debug stream --cursor metadata` streams the pointer beside the frames, as Start does for an
/// application that asked for it; with `SKARN_PORTAL_NO_METADATA=1`, which keeps the mode from
/// being offered, it refuses.
#[test]
fn debug_stream_with_the_pointer_beside_the_frames() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let dirs = Dirs::new();
    let args = ["--output", "DP-1", "--cursor", "metadata"];
    let (skarn, mut child) = debug_stream_with(cursor_setup(), &dirs, &pipewire, &args, &[]);
    let (node, _) = printed_node(&mut child);
    assert_eq!(skarn.count("create_session DP-1"), 1, "the pointer is not painted in");
    skarn.wait_for("create_pointer_cursor_session DP-1").unwrap();
    let consumer = pointer_consumer(&pipewire, node);
    assert_eq!(consumer.frame().pointer.unwrap().id, 0);
    skarn.with(|skarn, _| skarn.point("DP-1", Some((8, 9))));
    let pointer = pointer_alone(&consumer, 0);
    assert_eq!((pointer.id, pointer.position), (1, (8, 9)));
    rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::INT).unwrap();
    assert_eq!(exit_code(&mut child), Some(0));
    wait_count(&skarn, "ext_image_copy_capture_cursor_session_v1.destroy DP-1", 1);

    let env = [("SKARN_PORTAL_NO_METADATA", "1")];
    let (skarn, child) = debug_stream_with(cursor_setup(), &dirs, &pipewire, &args, &env);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--cursor metadata: SKARN_PORTAL_NO_METADATA is set"),
        "{stderr}"
    );
    assert_eq!(skarn.count("create_pointer_cursor_session DP-1"), 0);
}

/// `debug stream --all-outputs`: every output at once, from Skarn's portal manager, reported as
/// their logical bounding box and offered at the fastest output's rate; the node is called
/// "All monitors".
#[test]
fn debug_stream_of_all_outputs() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let dirs = Dirs::new();
    let setup = Setup {
        capabilities: Capability::AllOutputsSource,
        ..setup()
    };
    let (skarn, mut child) = debug_stream_with(setup, &dirs, &pipewire, &["--all-outputs"], &[]);
    let (node, lines) = printed_node(&mut child);
    assert!(
        lines
            .last()
            .unwrap()
            .starts_with("streaming all outputs (all monitors) (112x32 logical) as PipeWire node"),
        "{lines:?}"
    );
    assert_eq!(skarn.count("create_all_outputs_source"), 1);

    let consumer = Consumer::start(&pipewire, node, 1000);
    assert_eq!(consumer.format(), bgrx((112, 32), 144), "HDMI-A-1's rate");
    assert_eq!(consumer.frame().pixels, pattern((112, 32)));

    rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::INT).unwrap();
    assert_eq!(exit_code(&mut child), Some(0));
    wait_count(
        &skarn,
        &format!("ext_image_copy_capture_session_v1.destroy {ALL_OUTPUTS}"),
        1,
    );
}
