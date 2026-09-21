//! Casts end to end: the media thread against a fake Skarn in the test process
//! (`common/skarn.rs`) and a private PipeWire daemon with a consumer of its own
//! (`common/pipewire.rs`). StartCasts answers with the node; the consumer links to it and gets
//! the capture's frames in memfd buffers, with the header, damage and transform metadata; a
//! resized source renegotiates; the source's end, StopCasts and the daemon's end take the cast
//! down. Then `debug stream` as a user runs it.
//!
//! Nothing reaches the desktop's compositor or PipeWire: the fake serves one end of a socket
//! pair, and the daemon's socket lives in a temporary directory. Without a `pipewire` binary
//! the tests that need the daemon skip themselves.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::pipewire::spa::sys;
use common::pipewire::{Consumer, Format, PrivatePipeWire, Seen};
use common::skarn::{FakeSkarn, Output, Setup, Window, frame_time, pattern};
use common::{Dirs, PATIENCE, portal};
use tokio::sync::oneshot;
use wayland_client::Connection;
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

/// The fake Skarn, the media thread streaming to a private daemon, and the daemon.
struct Run {
    skarn: FakeSkarn,
    media: MediaHandle,
    events: MediaEvents,
    thread: Option<JoinHandle<Result<(), Ended>>>,
    pipewire: PrivatePipeWire,
}

impl Run {
    /// Starts everything, or `None` when the daemon cannot run here.
    fn start(setup: Setup) -> Option<Run> {
        let pipewire = PrivatePipeWire::start()?;
        let remote = pipewire.socket().to_str().unwrap().to_owned();
        Some(Run::with_remote(setup, remote, pipewire))
    }

    fn with_remote(setup: Setup, remote: String, pipewire: PrivatePipeWire) -> Run {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, events, end) = api::channels();
        // The media side is not Send: it is made on its thread, as media::spawn makes it.
        let thread = std::thread::Builder::new()
            .name("media".into())
            .spawn(move || {
                let mut loop_side = Media::connect(Connection::from_socket(portal_end).unwrap(), end.events)?;
                loop_side.set_pipewire_remote(Some(remote));
                loop_side.run(end.commands)
            })
            .unwrap();
        Run {
            skarn,
            media,
            events,
            thread: Some(thread),
            pipewire,
        }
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

/// A window streams with alpha first, reported with its logical size when the picker gave one
/// and its buffer size otherwise.
#[test]
fn a_window_streams_with_alpha() {
    let Some(run) = Run::start(setup()) else {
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
    assert_eq!((infos[0].size, infos[1].size), ((20, 15), (40, 30)));

    let consumer = Consumer::start(&run.pipewire, infos[0].node_id, 1000);
    let format = consumer.format();
    assert_eq!((format.video, format.size), (sys::SPA_VIDEO_FORMAT_BGRA, (40, 30)));
    let frame = consumer.frame();
    assert_eq!(frame.pixels, pattern((40, 30)));
    assert!(run.skarn.count("create_buffer 40x30 stride 160 Argb8888") >= 2);
}

/// A Start that cannot finish takes down what it started: a source that does not exist, the
/// workspace (not yet), or no PipeWire.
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
        run.start_casts("/session/2", &[(SourceRef::Workspace, None)], CursorMode::Hidden),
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
    let run = Run::with_remote(setup(), nowhere.to_str().unwrap().to_owned(), pipewire);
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
 * debug stream
 */

/// Starts `debug stream ARGS` on the fake's socket, streaming to `pipewire`.
fn debug_stream(dirs: &Dirs, pipewire: &PrivatePipeWire, args: &[&str], env: &[(&str, &str)]) -> (FakeSkarn, Child) {
    let (skarn, portal_end) = FakeSkarn::start(setup());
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

    let status = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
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
