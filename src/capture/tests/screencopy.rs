//! wlr-screencopy-unstable-v1 ([`crate::capture::screencopy`]), with the scripted compositor of
//! the capture tests: what a frame is told, which streams it opens, how `copy` and
//! `copy_with_damage` differ, what fails and what is a protocol error, and, on the GPU, what a
//! frame of a part of a turned output holds.

use smithay::utils::Transform;
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::*;
use crate::capture::{
    export::{StreamKey, StreamTarget},
    screencopy::crop_of,
    session::Shape,
};

const SCREENCOPY_MANAGER: &str = "zwlr_screencopy_manager_v1";
const SCREENCOPY_FRAME: &str = "zwlr_screencopy_frame_v1";

impl wayland_client::Dispatch<ZwlrScreencopyFrameV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event as E;
        let event = match event {
            E::Buffer {
                format,
                width,
                height,
                stride,
            } => Event::ExportBuffer(format.into_result().unwrap(), width, height, stride),
            E::LinuxDmabuf { format, width, height } => {
                Event::ExportDmabuf(Fourcc::try_from(format).unwrap(), width, height)
            }
            E::BufferDone => Event::BufferDone,
            E::Flags { flags } => Event::Flags(flags.into_result().unwrap().bits()),
            E::Damage { x, y, width, height } => Event::ExportDamage(x, y, width, height),
            E::Ready { .. } => Event::ExportReady,
            E::Failed => Event::ExportFailed,
            event => panic!("unexpected screencopy frame event {event:?}"),
        };
        seen.events.push((frame.id(), event));
    }
}

wayland_client::delegate_noop!(Seen: ZwlrScreencopyManagerV1);

/// A client with `data` (its role), a screencopy manager of `version` and the `wl_output` of
/// `DP-1`.
fn screencopy_client_with(
    harness: &mut Harness,
    data: impl ClientData + 'static,
    version: u32,
) -> (Peer, ZwlrScreencopyManagerV1, WlOutput) {
    let mut peer = harness.connect(data);
    let manager: ZwlrScreencopyManagerV1 = peer.bind(harness, version);
    let output: WlOutput = peer.bind(harness, 4);
    peer.sync(harness);
    (peer, manager, output)
}

/// [`screencopy_client_with`] for a regular client that speaks version 3.
fn screencopy_client(harness: &mut Harness) -> (Peer, ZwlrScreencopyManagerV1, WlOutput) {
    screencopy_client_with(harness, ClientState::default(), 3)
}

/// What a frame of a `width` × `height` picture is told: XRGB8888, then (version 3) one
/// dma-buf fourcc when `dmabuf`, and `buffer_done`.
fn screencopy_batch(width: u32, height: u32, dmabuf: bool) -> Vec<Event> {
    let mut batch = vec![Event::ExportBuffer(wl_shm::Format::Xrgb8888, width, height, width * 4)];
    if dmabuf {
        batch.push(Event::ExportDmabuf(Fourcc::Xrgb8888, width, height));
    }
    batch.push(Event::BufferDone);
    batch
}

impl Peer {
    /// A frame of the whole output.
    fn screencopy_frame(
        &mut self,
        harness: &mut Harness,
        manager: &ZwlrScreencopyManagerV1,
        output: &WlOutput,
        overlay_cursor: i32,
    ) -> ZwlrScreencopyFrameV1 {
        let frame = manager.capture_output(overlay_cursor, output, &self.qh, ());
        self.sync(harness);
        frame
    }

    /// A frame of `region` of the output, in its logical coordinates.
    fn screencopy_region(
        &mut self,
        harness: &mut Harness,
        manager: &ZwlrScreencopyManagerV1,
        output: &WlOutput,
        region: (i32, i32, i32, i32),
    ) -> ZwlrScreencopyFrameV1 {
        let (x, y, width, height) = region;
        let frame = manager.capture_output_region(0, output, x, y, width, height, &self.qh, ());
        self.sync(harness);
        frame
    }
}

/// The shape of the one frame the compositor has.
fn only_shape(harness: &Harness) -> Option<Shape> {
    let mut frames = harness.state.capture.frames.values();
    let shape = frames.next().expect("a frame").shape;
    assert!(frames.next().is_none(), "one frame");
    shape
}

#[test]
fn a_frame_offers_the_output_in_xrgb_and_one_dmabuf_fourcc() {
    let mut harness = Harness::new();
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 1);
    assert_eq!(peer.take(&frame), screencopy_batch(1920, 1080, true));
    assert_eq!(only_shape(&harness), None, "the whole output, upright");
    let (id, session) =
        harness.state.capture.sessions().next().map(|session| (session.id, session)).expect("a stream was opened");
    assert!(session.is_export());
    assert_eq!(session.kind, SessionKind::Image { paint_cursors: true });
    assert_eq!(session.source, CaptureSource::Output(harness.output.downgrade()));
    assert_eq!(harness.state.capture.active_sessions(), 1, "an output's stream is sharing");
    frame.destroy();

    // Without a renderer: shm only. The stream is the same.
    harness.state.render_device = None;
    let shm_only = peer.screencopy_frame(&mut harness, &manager, &output, 1);
    assert_eq!(peer.take(&shm_only), screencopy_batch(1920, 1080, false));
    assert_eq!(harness.state.capture.sessions().map(|session| session.id).collect::<Vec<_>>(), [id]);

    // Without the pointer: another stream.
    let bare = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    peer.take(&bare);
    assert_eq!(harness.state.capture.sessions().count(), 2);
}

#[test]
fn clients_of_older_versions_hear_of_the_shm_buffer_only() {
    for version in [1, 2] {
        let mut harness = Harness::new();
        let (mut peer, manager, output) = screencopy_client_with(&mut harness, ClientState::default(), version);
        let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
        let buffer = [Event::ExportBuffer(wl_shm::Format::Xrgb8888, 1920, 1080, 7680)];
        assert_eq!(peer.take(&frame), buffer, "version {version}");

        // A dma-buf the frame never spoke of is the client's mistake.
        let flags = zwp_linux_buffer_params_v1::Flags::empty();
        let dmabuf = peer.dmabuf_buffer(&mut harness, (1920, 1080), Fourcc::Xrgb8888, Modifier::Linear, flags);
        frame.copy(&dmabuf);
        assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 1);
    }
}

#[test]
fn a_region_is_cut_out_in_pixels_and_offered_in_shm_only() {
    let mut harness = Harness::new();
    harness.output.change_current_state(None, None, Some(OutputScale::Fractional(1.5)), None);
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let source = (1920, 1080).into();

    // Logical coordinates, at scale 1.5.
    let frame = peer.screencopy_region(&mut harness, &manager, &output, (100, 50, 200, 100));
    assert_eq!(peer.take(&frame), screencopy_batch(300, 150, false));
    let shape = only_shape(&harness).expect("a part of the output");
    assert_eq!(shape, Shape { source, crop: rect(150, 75, 300, 150), transform: Transform::Normal });
    // The stream captures the whole output; the frame has its own buffer.
    let stream = harness.state.capture.sessions().next().unwrap();
    assert_eq!(stream.constraints.as_ref().map(|constraints| constraints.size), Some(source));
    let buffer = peer.shm_buffer(&mut harness, 300, 150, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer);
    peer.sync(&mut harness);
    let (stream, urgent) = harness.last_pending();
    assert!(urgent);
    let pending = harness.state.capture.pending_frame(stream).unwrap();
    assert_eq!((pending.size, pending.shape), ((300, 150).into(), Some(shape)));
    assert!(pending.fits(source));
    assert!(!pending.fits((2560, 1440).into()), "made for the size the output had");
    frame.destroy();

    // What lies outside the output is cut off.
    let clipped = peer.screencopy_region(&mut harness, &manager, &output, (1200, 700, 200, 100));
    assert_eq!(peer.take(&clipped), screencopy_batch(120, 30, false));
    clipped.destroy();

    // The whole output as a region is the whole output.
    let whole = peer.screencopy_region(&mut harness, &manager, &output, (0, 0, 1280, 720));
    assert_eq!(peer.take(&whole), screencopy_batch(1920, 1080, true));
    whole.destroy();
    peer.sync(&mut harness);
    assert_eq!(harness.state.capture.frames.len(), 0);

    // Nothing of it on the output, or nothing at all: the frame fails at once.
    for region in [(1280, 0, 100, 100), (-200, -200, 100, 100), (10, 10, 0, 40), (10, 10, 40, -3)] {
        let outside = peer.screencopy_region(&mut harness, &manager, &output, region);
        assert_eq!(peer.take(&outside), [Event::ExportFailed], "{region:?}");
    }
    // Each region is a stream of its own, beside the whole output's.
    assert_eq!(harness.state.capture.sessions().count(), 3);
}

#[test]
fn a_turned_output_is_delivered_as_the_monitor_is_wired() {
    let mut harness = Harness::new();
    harness.output.change_current_state(None, Some(Transform::_90), None, None);
    let (mut peer, manager, output) = screencopy_client(&mut harness);

    // Captures are upright, 1080 × 1920; the client is given the picture as the monitor has
    // it, 1920 × 1080, and turns it by the output's transform itself. Turned on the CPU: shm.
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&frame), screencopy_batch(1920, 1080, false));
    let upright = (1080, 1920).into();
    let shape = only_shape(&harness).expect("a turned picture");
    assert_eq!(shape, Shape { source: upright, crop: rect(0, 0, 1080, 1920), transform: Transform::_90 });
    let stream = harness.state.capture.sessions().next().unwrap();
    assert_eq!(stream.constraints.as_ref().map(|constraints| constraints.size), Some(upright));
    frame.destroy();

    // A region is given upright (logical coordinates), and turned as well.
    let part = peer.screencopy_region(&mut harness, &manager, &output, (100, 200, 300, 500));
    assert_eq!(peer.take(&part), screencopy_batch(500, 300, false));
}

#[test]
fn copy_is_drawn_whole_at_once_and_copy_with_damage_waits_for_a_change() {
    let mut harness = Harness::new();
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);

    let first = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    peer.take(&first);
    first.copy(&buffer);
    peer.sync(&mut harness);
    let (stream, urgent) = harness.last_pending();
    assert!(urgent);
    harness.render(stream, &[rect(0, 0, 8, 8)], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&first), [Event::Flags(0), Event::ExportReady], "`copy` is told no damage");
    first.destroy();

    // With damage: the frame waits until the output shows something new, and says what.
    let next = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&next), screencopy_batch(1920, 1080, true), "each frame is told its buffer");
    next.copy_with_damage(&buffer);
    peer.sync(&mut harness);
    assert_eq!(harness.last_pending(), (stream, false), "the same stream, waiting for a change");
    harness.render(stream, &[rect(8, 4, 16, 8)], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&next), [Event::Flags(0), Event::ExportDamage(8, 4, 16, 8), Event::ExportReady]);
    // Not destroyed: the stream takes the next frame all the same.

    // `copy` again: at once, though the output has not changed. What the renderer kept for the
    // stream stays (its staging texture), only its damage tracking starts over.
    let render = SessionRender::new((1920, 1080).into(), Scale::from(1.0));
    harness.state.capture.renders.insert(stream, render);
    let again = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    again.copy(&buffer);
    peer.sync(&mut harness);
    assert_eq!(harness.last_pending(), (stream, true));
    assert!(harness.state.capture.renders.contains_key(&stream));
}

#[test]
fn screencopy_buffers_the_frame_did_not_ask_for_are_protocol_errors() {
    let mut harness = Harness::new();
    let flags = zwp_linux_buffer_params_v1::Flags::empty();

    // The wrong size.
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let small = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&small);
    assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 1);

    // An shm format other than the one named.
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let abgr = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Abgr8888);
    frame.copy_with_damage(&abgr);
    assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 1);

    // A dma-buf of another fourcc than the one named.
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let argb = peer.dmabuf_buffer(&mut harness, (1920, 1080), Fourcc::Argb8888, Modifier::Linear, flags);
    frame.copy(&argb);
    assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 1);

    // A dma-buf for a region, which is offered in shm only.
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_region(&mut harness, &manager, &output, (0, 0, 64, 32));
    let dmabuf = peer.dmabuf_buffer(&mut harness, (64, 32), Fourcc::Xrgb8888, Modifier::Linear, flags);
    frame.copy(&dmabuf);
    assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 1);

    // The named fourcc with a modifier the renderer does not render into: the protocol names
    // no modifiers, so the frame fails instead.
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    peer.take(&frame);
    let implicit = peer.dmabuf_buffer(&mut harness, (1920, 1080), Fourcc::Xrgb8888, Modifier::Invalid, flags);
    frame.copy(&implicit);
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);

    // A second copy.
    let again = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    again.copy(&buffer);
    peer.sync(&mut harness);
    again.copy(&buffer);
    assert_error(peer.roundtrip(&mut harness), SCREENCOPY_FRAME, 0);
}

#[test]
fn screencopy_frames_of_gone_outputs_and_of_clients_that_may_not_capture_fail() {
    let mut harness = Harness::new();
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    frame.copy_with_damage(&buffer);
    peer.sync(&mut harness);
    peer.take(&frame);

    // The output is no longer shown: the capture pass stops its stream, the waiting frame
    // fails, and so does the next one.
    harness.state.shown.clear();
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);
    let gone = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&gone), [Event::ExportFailed]);
    // Copying into a failed frame does nothing.
    gone.copy(&buffer);
    peer.sync(&mut harness);
    assert!(peer.take(&gone).is_empty());

    // A reload to `clients = "portal"`: the pending frame fails, and so does the next one.
    let mut harness = Harness::new();
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer);
    peer.sync(&mut harness);
    peer.take(&frame);
    harness.state.capture.set_policy(CapturePolicy::Portal);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);
    let next = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&next), [Event::ExportFailed]);
}

#[test]
fn the_screencopy_manager_is_shown_per_role_and_policy() {
    let mut harness = Harness::new();
    let creator = harness.connect(ClientState::default());
    for policy in [CapturePolicy::Unsandboxed, CapturePolicy::Portal] {
        harness.state.capture.set_policy(policy);
        let peers = [
            ("regular", harness.connect(ClientState::default()), policy == CapturePolicy::Unsandboxed),
            ("portal", harness.connect(ClientState::with_role(ClientRole::Portal)), true),
            (
                "portal dialog",
                harness.connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 })),
                false,
            ),
            ("sandboxed", harness.connect(sandboxed(&creator.client)), false),
            ("xwayland", harness.connect(ForeignClientData), false),
        ];
        for (role, mut peer, sees) in peers {
            peer.sync(&mut harness);
            let listed = peer.seen.globals.iter().find(|(_, name, _)| name == SCREENCOPY_MANAGER);
            assert_eq!(listed.is_some(), sees, "{role} under {policy:?}");
            if let Some((_, _, version)) = listed {
                assert_eq!(*version, 3);
            }
        }
    }
}

/// A stream of an output is sharing whatever `[capture] indicator_previews` says (that key is
/// about window previews), and "stop sharing" ends it for good.
#[test]
fn a_screencopy_stream_is_sharing_until_the_user_stops_it() {
    let mut harness = Harness::new();
    assert!(!harness.state.previews_count);
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 1);
    assert_eq!(harness.state.changes.last(), Some(&1), "the indicator heard of it");
    harness.state.previews_count = true;
    harness.capture_pass();
    harness.state.previews_count = false;
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 1);

    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    frame.copy_with_damage(&buffer);
    peer.sync(&mut harness);
    peer.take(&frame);
    harness.state.capture.stop_all();
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);
    assert_eq!(harness.state.capture.active_sessions(), 0);
    let next = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&next), [Event::ExportFailed], "a stopped stream never captures again");

    // Another manager object (the tool, started again) captures anew.
    let (mut other, manager, output) = screencopy_client(&mut harness);
    let frame = other.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(other.take(&frame), screencopy_batch(1920, 1080, true));
}

#[test]
fn destroying_the_screencopy_manager_removes_its_streams_and_an_idle_one_goes_by_itself() {
    let mut harness = Harness::new();
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();
    harness.render(stream, &[], Duration::ZERO);
    frame.destroy();
    peer.sync(&mut harness);

    // Idle for five seconds: the stream goes, and with it what the renderer kept for it.
    export::refresh(&mut harness.state, Instant::now());
    assert!(harness.state.capture.session(stream).is_some(), "not idle for long yet");
    export::refresh(&mut harness.state, Instant::now() + IDLE_STREAM * 3);
    assert!(harness.state.capture.session(stream).is_none());

    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    frame.copy(&buffer);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();
    let in_flight = harness.state.capture.pending_frame(stream).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);
    peer.take(&frame);
    manager.destroy();
    peer.sync(&mut harness);
    assert!(harness.state.capture.sessions().next().is_none(), "the stream is gone");
    // The frame the GPU draws is still delivered.
    harness.state.capture.frame_ready(in_flight, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Flags(0), Event::ExportReady]);
}

/// A stream is named by its output's name. An output that was unplugged and came back is
/// another output under the same name: its stream replaces the old one, which had stopped
/// when the output went, and would otherwise fail every frame for good.
#[test]
fn an_output_that_came_back_under_its_name_gets_a_new_stream() {
    use smithay::reexports::wayland_server::backend::ObjectId;

    let mut harness = Harness::new();
    let peer = harness.connect(ClientState::default());
    let key = StreamKey {
        manager: ObjectId::null(),
        target: StreamTarget::Output { name: "DP-1".into(), crop: None },
        paint_cursors: false,
    };
    let constraints = Constraints::image((1920, 1080).into(), None);
    let old = CaptureSource::Output(harness.output.downgrade());
    let capture = &mut harness.state.capture;
    let first = capture.export_session_for(key.clone(), &old, &peer.client, &constraints, true).unwrap();
    assert_eq!(capture.export_session_for(key.clone(), &old, &peer.client, &constraints, true), Some(first));
    capture.stop_session(first);
    assert_eq!(capture.export_session_for(key.clone(), &old, &peer.client, &constraints, true), None);

    let back = harness.plug("DP-1", (1920, 1080), (0, 0), 1.0);
    let new = CaptureSource::Output(back.downgrade());
    let capture = &mut harness.state.capture;
    let second = capture.export_session_for(key, &new, &peer.client, &constraints, true).expect("a new stream");
    assert_ne!(second, first);
    assert!(capture.session(first).is_none(), "the old stream is gone");
    assert_eq!(capture.session(second).map(|session| session.source.clone()), Some(new));
}

#[test]
fn regions_are_scaled_rounded_and_clipped_to_the_output() {
    let region = |x, y, w, h| (x, y, w, h);
    let source = (1920, 1080).into();
    assert_eq!(crop_of(region(0, 0, 1920, 1080), 1.0, source), Some(rect(0, 0, 1920, 1080)));
    assert_eq!(crop_of(region(10, 20, 30, 40), 2.0, source), Some(rect(20, 40, 60, 80)));
    // Edges are rounded, not sizes: adjoining regions adjoin in pixels too.
    assert_eq!(crop_of(region(0, 0, 33, 33), 1.25, source), Some(rect(0, 0, 41, 41)));
    assert_eq!(crop_of(region(33, 33, 33, 33), 1.25, source), Some(rect(41, 41, 42, 42)));
    assert_eq!(crop_of(region(-50, -50, 100, 100), 1.0, source), Some(rect(0, 0, 50, 50)));
    assert_eq!(crop_of(region(1900, 1000, 500, 500), 1.0, source), Some(rect(1900, 1000, 20, 80)));
    assert_eq!(crop_of(region(1920, 0, 10, 10), 1.0, source), None);
    assert_eq!(crop_of(region(0, 0, 0, 10), 1.0, source), None);
    assert_eq!(crop_of(region(5, 5, -10, 10), 1.0, source), None);
    assert_eq!(crop_of(region(i32::MAX, i32::MAX, i32::MAX, i32::MAX), 3.0, source), None);
    assert_eq!(crop_of(region(i32::MIN, i32::MIN, i32::MAX, i32::MAX), 3.0, source), None);
    assert_eq!(crop_of(region(-5, -5, i32::MAX, i32::MAX), 3.0, source), Some(rect(0, 0, 1920, 1080)));
}

#[test]
fn a_shape_places_damage_in_the_frames_buffer() {
    let source = (100, 60).into();
    assert_eq!(Shape::new(source, rect(0, 0, 100, 60), Transform::Normal), None);

    // A part of the output: damage is cut to it and counted from its corner.
    let part = Shape::new(source, rect(20, 10, 40, 30), Transform::Normal).unwrap();
    assert_eq!(part.buffer_size(), (40, 30).into());
    assert_eq!(part.place(rect(25, 15, 5, 5)), Some(rect(5, 5, 5, 5)));
    assert_eq!(part.place(rect(0, 0, 30, 20)), Some(rect(0, 0, 10, 10)));
    assert_eq!(part.place(rect(0, 0, 100, 60)), Some(rect(0, 0, 40, 30)));
    assert_eq!(part.place(rect(70, 10, 10, 10)), None);

    // A turned output: the buffer is as the monitor is wired, and so is its damage.
    let turned = Shape::new(source, rect(0, 0, 100, 60), Transform::_90).unwrap();
    assert_eq!(turned.buffer_size(), (60, 100).into());
    assert_eq!(turned.place(rect(0, 0, 10, 20)), Some(rect(40, 0, 20, 10)));
    let upside_down = Shape::new(source, rect(0, 0, 100, 60), Transform::_180).unwrap();
    assert_eq!(upside_down.buffer_size(), (100, 60).into());
    assert_eq!(upside_down.place(rect(0, 0, 10, 20)), Some(rect(90, 40, 10, 20)));

    // Both.
    let both = Shape::new(source, rect(20, 10, 40, 30), Transform::_270).unwrap();
    assert_eq!(both.buffer_size(), (30, 40).into());
    assert_eq!(both.place(rect(20, 10, 4, 6)), Some(rect(0, 36, 6, 4)));
}

/// A scripted 64 × 48 picture, a red square on blue, of an output turned by 90 degrees (its
/// monitor is 48 × 64), taken through the protocol on the GPU: the whole output and a region of
/// it both come out as the monitor is wired, pixel for pixel.
#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn screencopy_frames_of_a_turned_output_and_of_a_region_match_the_reference_on_the_gpu() {
    let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
    renderer.set_output_color(OutputColorState::SDR);
    let mut harness = Harness::new();
    let mode = Mode { size: (48, 64).into(), refresh: 60_000 };
    harness.output.change_current_state(Some(mode), Some(Transform::_90), None, None);
    let (mut peer, manager, output) = screencopy_client(&mut harness);
    let (sx, sy, side) = EXPORT_SQUARE;
    let square = solid(Rectangle::new((sx, sy).into(), (side, side).into()), Color32F::new(1.0, 0.0, 0.0, 1.0));
    let scene = Rc::new(CaptureScene::for_test(vec![square], Color32F::new(0.0, 0.0, 1.0, 1.0)));
    let size = (64, 48).into();
    let red = |x: i32, y: i32| (sx..sx + side).contains(&x) && (sy..sy + side).contains(&y);

    // What the frame `frame` holds once it was copied into a `width` × `height` buffer.
    let mut copied = |peer: &mut Peer, harness: &mut Harness, frame: &ZwlrScreencopyFrameV1, width: i32, height: i32| {
        let (buffer, file) = readable_shm_buffer(peer, harness, width, height);
        frame.copy(&buffer);
        peer.sync(harness);
        let (stream, _) = harness.last_pending();
        let pending = harness.state.capture.pending_frame(stream).unwrap();
        let drawn = capture_render::draw_test_frame(&mut harness.state.capture, &mut renderer, &scene, size, pending)
            .expect("the frame is drawn");
        let id = drawn.0;
        wait_for([Some(drawn)]);
        capture_render::finish_test_frame(&mut harness.state.capture, &mut renderer, id);
        harness.display.flush_clients().unwrap();
        peer.receive();
        assert_eq!(peer.take(frame), [Event::Flags(0), Event::ExportReady]);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        rustix::io::pread(&file, &mut pixels, 0).unwrap();
        pixels
    };
    let check = |pixels: &[u8], width: i32, height: i32, upright: &dyn Fn(i32, i32) -> (i32, i32), what: &str| {
        for y in 0..height {
            for x in 0..width {
                let at = ((y * width + x) * 4) as usize;
                let (ux, uy) = upright(x, y);
                let expected: [u8; 3] = if red(ux, uy) { [0, 0, 255] } else { [255, 0, 0] };
                let pixel = &pixels[at..at + 3];
                let close = pixel.iter().zip(expected).all(|(got, want)| got.abs_diff(want) <= 1);
                assert!(close, "{what}: pixel ({x}, {y}) is {pixel:?}, expected {expected:?}");
            }
        }
    };

    // The whole output: 64 × 48 upright, 48 × 64 on the monitor. Turned by 90 degrees, the
    // upright pixel (x, y) is the monitor's (47 - y, x).
    let frame = peer.screencopy_frame(&mut harness, &manager, &output, 0);
    assert_eq!(peer.take(&frame), screencopy_batch(48, 64, false));
    let pixels = copied(&mut peer, &mut harness, &frame, 48, 64);
    check(&pixels, 48, 64, &|x, y| (y, 47 - x), "the whole output");
    frame.destroy();

    // The region at (16, 8), 32 × 24, which holds a part of the square: 24 × 32 as the monitor
    // has it, and its pixel (x, y) is the region's (y, 23 - x).
    let frame = peer.screencopy_region(&mut harness, &manager, &output, (16, 8, 32, 24));
    assert_eq!(peer.take(&frame), screencopy_batch(24, 32, false));
    let pixels = copied(&mut peer, &mut harness, &frame, 24, 32);
    check(&pixels, 24, 32, &|x, y| (16 + y, 8 + 23 - x), "the region");
    let inside = (0..32).flat_map(|y| (0..24).map(move |x| (16 + y, 8 + 23 - x))).filter(|(x, y)| red(*x, *y)).count();
    assert!(inside > 0 && inside < 24 * 32, "the region shows the square's edge");
}
