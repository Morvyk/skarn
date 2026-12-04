//! Screenshots over the IPC (02 §15, contract A17, A36): the `screenshot`, `pick-color` and
//! `pick-window` methods, and the `screenshot-taken` event.
//!
//! The IPC takes no screenshot itself. `screenshot` turns its params into a
//! [`ScreenshotRequest`] for [`Skarn::screenshot`], the one pipeline binds use too, with the
//! admitted peer as its [`Requester`]: the screenshot tool decides the policy (`[capture]
//! clients`: a non-interactive screenshot is `capture-denied` under `"portal"`, the editor is
//! allowed, 03 §15), the limits (one screenshot in flight per connection, `busy`; two a second,
//! `rate-limited`) and the errors. The method is a job ([`IpcState::new_job`]): its reply
//! `{screenshot: ScreenshotInfo}` is sent when the screenshot tool calls back, which is after the
//! image exists (the file renamed into place, the fd written and closed), never before. The
//! connection closing cancels the screenshot (the hook `on_ipc_connection_closed` reaches
//! [`Skarn::screenshot_connection_closed`]).
//!
//! `pick-color` opens the colour picker the portal uses ([`crate::ui::color_picker`]) with an
//! IPC owner ([`ModalOwner::Ipc`]); the pixel the user clicks is then read with a still of the
//! one logical pixel around it, delivered in memory ([`Deliveries::memory`]), and the reply is
//! its SDR colour as the screenshot tool produces it. The picker holds the seat until that still
//! is taken, which is at once: the still is rendered when it is accepted. As the colour of any
//! pixel is a capture, `pick-color` follows the capture policy of non-interactive screenshots
//! (02 §12.5). `pick-window` opens the window picker ([`crate::ui::pick_window`]) and replies
//! with the window object of the window clicked. Esc answers `null` for either; a dialog that
//! could not be shown (no output) answers `outputs-changed`. A connection has one pick up or
//! waiting at a time (`busy`), and its dialog goes when it closes.
//!
//! Every delivered screenshot, whoever asked, becomes a `screenshot-taken` event for the
//! subscribers of the `capture` topic ([`Skarn::ipc_screenshot_taken`]), without the OCR text.

use std::os::fd::OwnedFd;

use skarn_ipc::{
    action::ScreenshotAction,
    event::Event,
    model::{Color, Peer},
    request::{MaybeWindowReply, PickColorReply, SaveTo, ScreenshotParams, ScreenshotReply},
    ErrorCode,
};
use skarn_protocols::portal::v1::server::skarn_color_picker_v1::CancelReason as ColorCancelReason;
use smithay::utils::{Logical, Point, Rectangle};
use tracing::{debug, warn};

use super::{actions::IpcError, server::Handled, ConnId, JobId};
use crate::{
    capture::policy::ClientClass,
    screenshot::{
        self, Deliveries, IpcPeer, Requester, SaveTarget, ScreenshotConfig, ScreenshotDone, ScreenshotError,
        ScreenshotReply as ShotReply, ScreenshotRequest, ScreenshotTaken, ScreenshotTarget,
    },
    state::Skarn,
    ui::{
        color_picker::ColorPicker, pick_window::PickWindow, Cancel, ColorOutcome, IpcPick, Modal, ModalOwner, Outcome,
        WindowOutcome,
    },
};

/// The screenshot tool's requester for the admitted peer of connection `conn`. Admitted peers
/// are regular clients; the tool refuses anything else.
pub fn requester(conn: ConnId, peer: &Peer) -> Requester {
    Requester::Ipc(IpcPeer {
        connection: conn.0,
        pid: peer.pid.and_then(|pid| i32::try_from(pid).ok()),
        program: peer.program.clone(),
        class: ClientClass::Regular,
    })
}

/// The screenshot the `screenshot` method's `params` ask for (validated), by `requester`, with
/// `fd` the descriptor that came with the request line (`"fd": true`). The target and `edit` are
/// the `screenshot` action's (the editor with a preselection); the deliveries are the method's
/// own, never `[screenshot]`'s save, clipboard and notify (02 §24.12); `decorations` is the
/// window's frame and `hide_caller` hides the peer's own Wayland clients (A36).
pub fn screenshot_request(
    params: &ScreenshotParams,
    fd: Option<OwnedFd>,
    requester: Requester,
    config: &ScreenshotConfig,
) -> ScreenshotRequest {
    let spec = ScreenshotAction {
        target: params.target.clone(),
        edit: params.edit,
        cursor: params.cursor,
        freeze: params.freeze,
        ..ScreenshotAction::default()
    };
    let hide_pid = match &requester {
        Requester::Ipc(peer) if params.hide_caller => peer.pid,
        _ => None,
    };
    let mut request = screenshot::request_from_action(&spec, config, requester);
    let save = match params.save_to() {
        SaveTo::None => SaveTarget::No,
        SaveTo::Config => SaveTarget::Template,
        SaveTo::File { file, overwrite } => SaveTarget::Path {
            path: file.into(),
            overwrite,
        },
    };
    request.deliveries = Some(Deliveries {
        save,
        clipboard: params.clipboard,
        notify: params.notify,
        fd,
        memory: false,
    });
    request.frame = params.decorations;
    request.hide_pid = hide_pid;
    request
}

/// Where the colour picker's pick is read: the pixel (`x`, `y`) of the captures of the output
/// at `area` (global logical) with `scale` pixels per logical pixel ([`ColorOutcome::Picked`])
/// is the point in the middle of it (global logical), inside the logical pixel returned.
pub fn pick_point(
    area: Rectangle<i32, Logical>,
    scale: f64,
    x: i32,
    y: i32,
) -> (Point<f64, Logical>, Rectangle<i32, Logical>) {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let point = area.loc.to_f64() + Point::from(((f64::from(x) + 0.5) / scale, (f64::from(y) + 0.5) / scale));
    let region = Rectangle::new((point.x.floor() as i32, point.y.floor() as i32).into(), (1, 1).into());
    (point, region)
}

/// The colour at `point` (global logical) of `done`, a still delivered in memory: the pixel of
/// its image under the point, in the SDR encoding the screenshot tool writes, as 0–1 values and
/// `#rrggbb`.
pub fn color_at(done: &ScreenshotDone, point: Point<f64, Logical>) -> Result<Color, IpcError> {
    let pixels = done
        .pixels
        .as_deref()
        .ok_or_else(|| IpcError::new(ErrorCode::InternalError, "the pixels did not come back"))?;
    let (width, height) = (done.width as usize, done.height as usize);
    if width == 0 || height == 0 || pixels.len() < width * height * 4 {
        return Err(IpcError::new(
            ErrorCode::InternalError,
            "the pixels are not the image's",
        ));
    }
    let region = done.region;
    let along = |at: f64, start: f64, length: f64, count: usize| {
        let fraction = if length > 0.0 { (at - start) / length } else { 0.0 };
        ((fraction * count as f64).floor().max(0.0) as usize).min(count - 1)
    };
    let column = along(point.x, region.loc.x, region.size.w, width);
    let row = along(point.y, region.loc.y, region.size.h, height);
    let index = (row * width + column) * 4;
    let [r, g, b] = [pixels[index], pixels[index + 1], pixels[index + 2]];
    Ok(Color {
        r: f64::from(r) / 255.0,
        g: f64::from(g) / 255.0,
        b: f64::from(b) / 255.0,
        hex: format!("#{r:02x}{g:02x}{b:02x}"),
    })
}

fn ipc_error(err: ScreenshotError) -> IpcError {
    IpcError::new(err.code, err.message)
}

/// The error of a pick whose dialog could not be shown (no output, too many dialogs).
fn unavailable() -> IpcError {
    IpcError::new(
        ErrorCode::OutputsChanged,
        "the picker could not be shown (no output, or too many dialogs)",
    )
}

impl Skarn {
    /// The `screenshot` method (02 §15.1): accepted, it answers when the screenshot tool calls
    /// back; refused at once, it answers the tool's error.
    pub(crate) fn ipc_screenshot(
        &mut self,
        conn: ConnId,
        peer: &Peer,
        params: &ScreenshotParams,
        fd: Option<OwnedFd>,
    ) -> Handled {
        if let Err(err) = params.validate() {
            return Handled::Done(Err(err));
        }
        let request = screenshot_request(params, fd, requester(conn, peer), self.screenshot.config());
        let job = self.ipc.new_job(conn);
        let reply: ShotReply = Box::new(move |state: &mut Skarn, result| {
            let reply = result
                .map(|done| ScreenshotReply {
                    screenshot: done.info(),
                })
                .map_err(ipc_error);
            state.ipc.complete(job, reply);
        });
        match self.screenshot(request, Some(reply)) {
            Ok(_) => Handled::Pending(job),
            // The server forgets the job the method did not return.
            Err(err) => Handled::Done(Err(ipc_error(err))),
        }
    }

    /// The `pick-color` method (02 §15.6): the colour picker, for the peer.
    pub(crate) fn ipc_pick_color(&mut self, conn: ConnId, peer: &Peer) -> Handled {
        // What a non-interactive screenshot may do (02 §12.5), checked before the user is asked.
        let policy = self.capture.policy();
        if let Err(err) = screenshot::may_screenshot(&requester(conn, peer), false, policy) {
            return Handled::Done(Err(ipc_error(err)));
        }
        let dialog = ColorPicker::new(peer.program.clone());
        self.ipc_open_pick(conn, Modal::new(dialog), IpcPick::Color)
    }

    /// The `pick-window` method (02 §15.6): the window picker, for the peer.
    pub(crate) fn ipc_pick_window(&mut self, conn: ConnId, peer: &Peer) -> Handled {
        let accent = self.decorations.config().accent.with_alpha(255);
        let dialog = PickWindow::new(peer.program.clone(), accent);
        self.ipc_open_pick(conn, Modal::new(dialog), IpcPick::Window)
    }

    /// Opens `dialog` for connection `conn`'s pick: now, or after the dialogs before it. One
    /// pick per connection; none while the session is locked.
    fn ipc_open_pick(&mut self, conn: ConnId, dialog: Modal, pick: IpcPick) -> Handled {
        if self.is_locked() {
            return Handled::Done(Err(IpcError::new(ErrorCode::Locked, "the session is locked")));
        }
        let pending = self
            .ui
            .modals()
            .any(|(owner, _)| matches!(owner, ModalOwner::Ipc { conn: other, .. } if *other == conn));
        if pending {
            return Handled::Done(Err(IpcError::new(
                ErrorCode::Busy,
                "this connection already has a picker up or waiting",
            )));
        }
        let job = self.ipc.new_job(conn);
        debug!(conn = %conn, ?pick, "IPC picker asked for");
        // Answered through `ipc_pick_answered`, even when it cannot be shown.
        self.ui_open(dialog, ModalOwner::Ipc { conn, job, pick }, None);
        Handled::Pending(job)
    }

    /// The dialog of connection `conn`'s pick answered `outcome` (`ui_answer`): the reply to
    /// job `job`, for a colour after its pixel is read.
    pub(crate) fn ipc_pick_answered(&mut self, conn: ConnId, job: JobId, pick: IpcPick, outcome: Outcome) {
        match (pick, outcome) {
            (IpcPick::Color, Outcome::ColorPicker(ColorOutcome::Picked { output, x, y })) => {
                self.ipc_read_color(conn, job, &output, x, y);
                // The pixel is in the still, which was rendered as it was accepted: the picker
                // lets the seat go.
                self.ui.remove_owner(ModalOwner::Ipc { conn, job, pick });
            }
            (IpcPick::Color, Outcome::ColorPicker(ColorOutcome::Cancel(reason))) => {
                let reply = match reason {
                    ColorCancelReason::Unavailable => Err(unavailable()),
                    _ => Ok(PickColorReply::default()),
                };
                self.ipc.complete(job, reply);
            }
            (IpcPick::Window, Outcome::PickWindow(WindowOutcome::Picked(id))) => {
                // A window that closed since it was clicked is no window.
                let window = self.ipc_window_by_id(&id);
                self.ipc.complete(job, Ok(MaybeWindowReply { window }));
            }
            (IpcPick::Window, Outcome::PickWindow(WindowOutcome::Cancel(reason))) => {
                let reply = match reason {
                    Cancel::Unavailable => Err(unavailable()),
                    Cancel::Dismissed | Cancel::ParentClosed => Ok(MaybeWindowReply { window: None }),
                };
                self.ipc.complete(job, reply);
            }
            (pick, outcome) => warn!(?pick, ?outcome, "an IPC picker answered what it does not take"),
        }
    }

    /// Reads the colour of pixel (`x`, `y`) of output `output`'s captures for job `job`: a still
    /// of the logical pixel around it, without the pointer, delivered in memory.
    fn ipc_read_color(&mut self, conn: ConnId, job: JobId, output: &str, x: i32, y: i32) {
        let found = self
            .space
            .outputs()
            .find(|candidate| candidate.name() == output)
            .and_then(|found| {
                let area = self.space.output_geometry(found)?;
                Some((area, found.current_scale().fractional_scale()))
            });
        let Some((area, scale)) = found else {
            let error = IpcError::new(ErrorCode::OutputsChanged, format!("the output {output} went away"));
            self.ipc.complete::<PickColorReply>(job, Err(error));
            return;
        };
        let (point, region) = pick_point(area, scale, x, y);
        let peer = self
            .ipc
            .connections
            .get(&conn)
            .map(|connection| connection.wire_peer())
            .unwrap_or_default();
        let request = ScreenshotRequest {
            cursor: Some(false),
            deliveries: Some(Deliveries {
                memory: true,
                ..Deliveries::default()
            }),
            ..ScreenshotRequest::new(ScreenshotTarget::Region(region), requester(conn, &peer))
        };
        let name = output.to_owned();
        let reply: ShotReply = Box::new(move |state: &mut Skarn, result| {
            let reply = result.map_err(ipc_error).and_then(|done| {
                Ok(PickColorReply {
                    color: Some(color_at(&done, point)?),
                    output: Some(name),
                    x: Some(point.x),
                    y: Some(point.y),
                })
            });
            state.ipc.complete(job, reply);
        });
        if let Err(err) = self.screenshot(request, Some(reply)) {
            self.ipc.complete::<PickColorReply>(job, Err(ipc_error(err)));
        }
    }

    /// Connection `conn` closed (`on_ipc_connection_closed`): its picker, up or waiting, goes
    /// without an answer.
    pub(crate) fn ipc_pick_connection_closed(&mut self, conn: ConnId) {
        let owners: Vec<ModalOwner> = self
            .ui
            .modals()
            .filter(|(owner, _)| matches!(owner, ModalOwner::Ipc { conn: other, .. } if *other == conn))
            .map(|(owner, _)| owner.clone())
            .collect();
        for owner in owners {
            self.ui.remove_owner(owner);
        }
    }

    /// A screenshot was delivered (`on_screenshot_taken`): `screenshot-taken` for the subscribers
    /// of the `capture` topic, with `text` always `null` (02 §15.5).
    pub(crate) fn ipc_screenshot_taken(&mut self, taken: &ScreenshotTaken) {
        self.ipc.notify(Event::ScreenshotTaken {
            screenshot: taken.info(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::{fs::DirBuilderExt, net::UnixStream},
        path::PathBuf,
        time::{Duration, Instant},
    };

    use serde_json::{json, Value};
    use skarn_ipc::LineBuffer;
    use smithay::backend::input::ButtonState;

    use super::*;
    use crate::{
        backend::device::Device,
        capture::policy::CapturePolicy,
        color::OutputColorState,
        input::{seat_tests::Harness, InputSource},
        ipc::server,
        render::VulkanRenderer,
        screenshot::{FinishAction, InteractiveStart, ScreenshotId, TakenTarget},
        ui::{color_picker, pick_window},
    };

    /*
     * The method's params, the pick's pixel, the colour
     */

    fn peer() -> Requester {
        Requester::Ipc(IpcPeer {
            connection: 5,
            pid: Some(4711),
            program: Some("qs".into()),
            class: ClientClass::Regular,
        })
    }

    fn params(json: Value) -> ScreenshotParams {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn the_params_become_a_request_with_the_methods_own_deliveries() {
        // `[screenshot]` saves, copies and notifies; the method does only what it asks for.
        let config = ScreenshotConfig {
            save: true,
            clipboard: true,
            notify: true,
            ..ScreenshotConfig::default()
        };
        let request = |json: Value| screenshot_request(&params(json), None, peer(), &config);

        let region = request(json!({"target": {"region": {"x": 1, "y": 2, "width": 3, "height": 4}}}));
        assert_eq!(
            region.target,
            ScreenshotTarget::Region(Rectangle::new((1, 2).into(), (3, 4).into()))
        );
        let deliveries = region.deliveries.as_ref().unwrap();
        assert_eq!(deliveries.save, SaveTarget::Template, "save defaults to \"config\"");
        assert!(!deliveries.clipboard && !deliveries.notify && !deliveries.memory);
        assert!(deliveries.fd.is_none());
        assert_eq!((region.frame, region.hide_pid), (false, None));
        assert_eq!(region.requester, peer());

        let file = request(json!({
            "target": {"window": "abc"}, "save": {"file": "/tmp/x.png", "overwrite": true},
            "decorations": true, "hide_caller": true, "clipboard": true, "notify": true,
            "cursor": true,
        }));
        assert_eq!(file.target, ScreenshotTarget::Window("abc".into()));
        let deliveries = file.deliveries.as_ref().unwrap();
        assert_eq!(
            deliveries.save,
            SaveTarget::Path {
                path: "/tmp/x.png".into(),
                overwrite: true
            }
        );
        assert!(deliveries.clipboard && deliveries.notify);
        assert_eq!((file.frame, file.hide_pid, file.cursor), (true, Some(4711), Some(true)));

        // `edit` opens the editor with the target preselected; the editor's deliveries are the
        // method's too.
        let edit = request(json!({"target": "focused-window", "edit": true, "freeze": false}));
        assert_eq!(edit.target, ScreenshotTarget::Interactive(InteractiveStart::Window));
        assert_eq!(edit.freeze, Some(false));
        let default = request(json!({}));
        assert_eq!(default.target, ScreenshotTarget::Interactive(InteractiveStart::Region));
        let all = request(json!({"target": "all-outputs"}));
        assert_eq!(all.target, ScreenshotTarget::AllOutputs);
        let output = request(json!({"target": {"output": "DP-1"}}));
        assert_eq!(output.target, ScreenshotTarget::Output("DP-1".into()));

        // With an fd, nothing is saved unless asked, and the fd is the request's.
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let fd_params = params(json!({"target": "focused-output", "fd": true}));
        let fd = screenshot_request(&fd_params, Some(write), peer(), &config);
        let deliveries = fd.deliveries.as_ref().unwrap();
        assert_eq!(deliveries.save, SaveTarget::No);
        assert!(deliveries.fd.is_some());
        drop(read);

        // A bind's requester hides nothing.
        let bind = screenshot_request(&params(json!({"hide_caller": true})), None, Requester::Bind, &config);
        assert_eq!(bind.hide_pid, None);
        let wire = Peer {
            pid: Some(4711),
            program: Some("qs".into()),
        };
        assert_eq!(requester(ConnId(5), &wire), peer());
    }

    #[test]
    fn a_pick_is_read_in_the_middle_of_its_pixel() {
        // At 1.5, pixel (150, 15) of an output at (1920, 0) is at logical (100.33…, 10.33…).
        let area = Rectangle::new((1920, 0).into(), (1707, 960).into());
        let (point, region) = pick_point(area, 1.5, 150, 15);
        assert!((point.x - (1920.0 + 150.5 / 1.5)).abs() < 1e-9, "{point:?}");
        assert!((point.y - 15.5 / 1.5).abs() < 1e-9, "{point:?}");
        assert_eq!(region, Rectangle::new((2020, 10).into(), (1, 1).into()));
        assert!(region.to_f64().contains(point));
        let (point, region) = pick_point(Rectangle::from_size((800, 600).into()), 1.0, 0, 599);
        assert_eq!((point.x, point.y), (0.5, 599.5));
        assert_eq!(region, Rectangle::new((0, 599).into(), (1, 1).into()));
    }

    /// A delivered still of `region` of `size` pixels, each pixel's red its column and green its
    /// row.
    fn still(region: Rectangle<f64, Logical>, size: (u32, u32)) -> ScreenshotDone {
        let mut pixels = Vec::new();
        for row in 0..size.1 {
            for column in 0..size.0 {
                pixels.extend([column as u8, row as u8, 0x80, 0xff]);
            }
        }
        ScreenshotDone {
            id: ScreenshotId(1),
            requester: peer(),
            target: TakenTarget::Region(region.to_i32_round()),
            time_ms: 0,
            action: FinishAction::Done,
            width: size.0,
            height: size.1,
            scale: 2.0,
            region,
            path: None,
            hdr_path: None,
            bytes: 0,
            clipboard: None,
            text: Some("secret".into()),
            hdr_content: false,
            pixels: Some(pixels),
        }
    }

    #[test]
    fn the_colour_is_the_pixel_under_the_point() {
        let region = Rectangle::new((10.0, 20.0).into(), (1.0, 1.0).into());
        let done = still(region, (2, 2));
        let colour = |x: f64, y: f64| color_at(&done, Point::from((x, y))).unwrap();
        let top_left = colour(10.25, 20.25);
        assert_eq!(top_left.hex, "#000080");
        assert_eq!((top_left.r, top_left.g), (0.0, 0.0));
        assert!((top_left.b - 128.0 / 255.0).abs() < 1e-12);
        assert_eq!(colour(10.75, 20.25).hex, "#010080");
        assert_eq!(colour(10.75, 20.75).hex, "#010180");
        assert_eq!(colour(10.25, 20.75).hex, "#000180");
        // Points on the edge stay inside the image.
        assert_eq!(colour(11.0, 21.0).hex, "#010180");
        assert_eq!(colour(9.0, 19.0).hex, "#000080");
        // Without pixels, or with too few, it is Skarn's error.
        let mut empty = still(region, (2, 2));
        empty.pixels = None;
        let err = color_at(&empty, Point::from((10.5, 20.5))).unwrap_err();
        assert_eq!(err.code, ErrorCode::InternalError);
        let mut short = still(region, (2, 2));
        short.pixels = Some(vec![0; 4]);
        assert!(color_at(&short, Point::from((10.5, 20.5))).is_err());
    }

    /*
     * Through the socket, on a compositor in this process
     */

    /// The seat harness (`src/input/seat_tests.rs`) with the IPC listening in a private
    /// directory and an output `A` of 640 × 480; with `gpu`, a device to render screenshots on.
    /// `None` (and why, printed) without a render node.
    struct Session {
        harness: Harness,
        dir: PathBuf,
        path: PathBuf,
    }

    impl Session {
        fn new(name: &str, gpu: bool) -> Option<Session> {
            let mut harness = Harness::new()?;
            if gpu {
                let node = harness.state.backend.primary_node;
                let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
                renderer.set_output_color(OutputColorState::SDR);
                let device = Device {
                    node,
                    render_node: node,
                    surfaces: Default::default(),
                    kms: None,
                    renderer,
                    dmabuf_formats: Default::default(),
                };
                harness.state.backend.devices.insert(node, device);
            }
            harness.add_output("A", (640, 480), (0, 0));
            let dir = std::env::temp_dir().join(format!("skarn-ipc-shot-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let path = server::start(&mut harness.state, Some(&dir), name).expect("the IPC listens");
            Some(Session { harness, dir, path })
        }

        /// One loop turn, ended as Skarn's main loop ends it.
        fn turn(&mut self) {
            self.harness
                .event_loop
                .dispatch(Some(Duration::from_millis(2)), &mut self.harness.state)
                .expect("the loop dispatches");
            self.harness.state.space.refresh();
            self.harness.state.ipc_refresh();
            let _ = self.harness.state.display_handle.flush_clients();
        }

        /// A client connected and admitted.
        fn connect(&mut self) -> Client {
            let before = self.harness.state.ipc.next_conn;
            let stream = UnixStream::connect(&self.path).unwrap();
            stream.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.harness.state.ipc.next_conn == before {
                assert!(Instant::now() < deadline, "the connection was never admitted");
                self.turn();
            }
            Client {
                stream,
                lines: LineBuffer::new(16 << 20),
                conn: ConnId(before),
            }
        }

        /// Turns the loop until `client` has a line, and returns it.
        fn read(&mut self, client: &mut Client) -> Value {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(line) = client.line() {
                    return line;
                }
                assert!(Instant::now() < deadline, "no line from the server");
                self.turn();
            }
        }

        fn call(&mut self, client: &mut Client, request: Value) -> Value {
            client.send(&request);
            self.read(client)
        }

        /// Turns the loop `turns` times; whether `client` got nothing meanwhile.
        fn quiet(&mut self, client: &mut Client, turns: usize) -> bool {
            for _ in 0..turns {
                self.turn();
            }
            client.line().is_none()
        }

        /// A click of the left button at `at` (global logical), as a person makes it.
        fn click(&mut self, at: Point<f64, Logical>) {
            let state = &mut self.harness.state;
            state.pointer_motion_to(at, 0, InputSource::Physical);
            state.pointer_button(0x110, ButtonState::Pressed, 1, InputSource::Physical);
            state.pointer_button(0x110, ButtonState::Released, 2, InputSource::Physical);
        }

        /// Cancels the visible dialog as Esc does.
        fn dismiss(&mut self) {
            let owner = self.harness.state.ui.modals().next().map(|(owner, _)| owner.clone());
            self.harness
                .state
                .ui
                .cancel(owner.expect("a dialog is up"), Cancel::Dismissed);
            self.harness.state.ui_apply();
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            server::stop(&mut self.harness.state, "test");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The client end of an IPC connection.
    struct Client {
        stream: UnixStream,
        lines: LineBuffer,
        conn: ConnId,
    }

    impl Client {
        fn send(&mut self, request: &Value) {
            self.send_raw(format!("{request}\n").as_bytes());
        }

        fn send_raw(&mut self, bytes: &[u8]) {
            self.stream.set_nonblocking(false).unwrap();
            self.stream.write_all(bytes).unwrap();
            self.stream.set_nonblocking(true).unwrap();
        }

        /// The next whole line that has arrived.
        fn line(&mut self) -> Option<Value> {
            let mut buf = [0u8; 65536];
            loop {
                match self.stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => self.lines.extend(&buf[..read]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("{err}"),
                }
            }
            self.lines
                .next_line()
                .map(|line| serde_json::from_slice(&line.unwrap()).unwrap())
        }
    }

    fn code(reply: &Value) -> &str {
        reply["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("not an error: {reply}"))
    }

    /// A `screenshot` request of a region of the output, with `rest` added to its params.
    fn region_shot(id: u64, rest: Value) -> Value {
        let mut params = json!({"target": {"region": {"x": 10, "y": 10, "width": 32, "height": 16}}});
        params
            .as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        json!({"id": id, "method": "screenshot", "params": params})
    }

    /// Subscribes `client` to the `capture` topic.
    fn follow_captures(session: &mut Session, client: &mut Client) {
        let request = json!({"id": 1, "method": "subscribe", "params": {"topics": ["capture"], "snapshot": false}});
        let reply = session.call(client, request);
        assert!(reply["ok"].is_object(), "{reply}");
    }

    /// Turns the loop until `client` hears `screenshot-taken`.
    fn taken_event(session: &mut Session, client: &mut Client) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no screenshot-taken event");
            session.turn();
            while let Some(event) = client.line() {
                if event["event"] == "screenshot-taken" {
                    return event;
                }
            }
        }
    }

    #[test]
    fn what_is_refused_at_once() {
        let Some(mut session) = Session::new("refused", false) else {
            return;
        };
        let mut client = session.connect();
        // `fd` without a descriptor, and nothing to deliver.
        let reply = session.call(&mut client, region_shot(1, json!({"fd": true})));
        assert_eq!(code(&reply), "invalid-params", "{reply}");
        let reply = session.call(&mut client, region_shot(2, json!({"save": "none"})));
        assert_eq!(code(&reply), "invalid-params", "{reply}");
        let frame = json!({"id": 3, "method": "screenshot", "params": {"target": "all-outputs", "decorations": true}});
        let reply = session.call(&mut client, frame);
        assert_eq!(code(&reply), "invalid-params", "{reply}");
        // Under `[capture] clients = "portal"` a program takes no still and reads no colour.
        session.harness.state.capture.set_policy(CapturePolicy::Portal);
        let reply = session.call(&mut client, region_shot(4, json!({})));
        assert_eq!(code(&reply), "capture-denied", "{reply}");
        assert_eq!(reply["id"], 4);
        let reply = session.call(&mut client, json!({"id": 5, "method": "pick-color"}));
        assert_eq!(code(&reply), "capture-denied", "{reply}");
        assert!(!session.harness.state.ui.is_modal(), "no picker was shown");
        assert!(session.harness.state.ipc.jobs.is_empty(), "no job is left");
    }

    #[test]
    fn screenshot_taken_reaches_capture_subscribers_without_text() {
        let Some(mut session) = Session::new("taken", false) else {
            return;
        };
        let mut watcher = session.connect();
        follow_captures(&mut session, &mut watcher);
        let mut other = session.connect();
        let reply = session.call(
            &mut other,
            json!({"id": 1, "method": "subscribe", "params": {"topics": ["windows"], "snapshot": false}}),
        );
        assert!(reply["ok"].is_object(), "{reply}");
        // A screenshot is delivered, OCR text and all: the event has everything but the text.
        let done = still(Rectangle::new((10.0, 20.0).into(), (1.0, 1.0).into()), (2, 2));
        session.harness.state.on_screenshot_taken(&done.taken());
        let event = taken_event(&mut session, &mut watcher);
        let mut expected = serde_json::to_value(done.info()).unwrap();
        expected["text"] = Value::Null;
        assert_eq!(event["screenshot"], expected, "{event}");
        assert!(session.quiet(&mut other, 3), "only the capture topic hears of it");
    }

    #[test]
    fn pick_window_answers_the_window_clicked() {
        let Some(mut session) = Session::new("pick-window", false) else {
            return;
        };
        let mut app = session.harness.connect();
        let _window = app.window(&mut session.harness, 200, 150);
        session.harness.state.capture_refresh();
        let window = session.harness.state.space.elements().next().unwrap().clone();
        let id = session.harness.state.ipc_window_id(&window).expect("listed");
        let area = session.harness.state.space.element_geometry(&window).unwrap();
        let inside = area.to_f64().loc + Point::from((50.0, 50.0));
        let desktop = Point::from((630.0, 470.0));
        assert!(!area.to_f64().contains(desktop), "{area:?}");

        // What the picker outlines: the window with its frame, by Skarn's targeting.
        let under = session.harness.state.pick_window_under(inside).expect("the window");
        assert_eq!(under.id, id);
        assert!(under.frame.contains_rect(area), "{:?} holds {area:?}", under.frame);
        assert_eq!(session.harness.state.pick_window_under(desktop), None);

        let mut client = session.connect();
        client.send(&json!({"id": 1, "method": "pick-window"}));
        assert!(session.quiet(&mut client, 3), "the reply waits for the user");
        assert!(session.harness.state.ui.is_modal() && session.harness.state.ui.follows_windows());
        // A second one from the same connection is busy.
        let reply = session.call(&mut client, json!({"id": 2, "method": "pick-window"}));
        assert_eq!(code(&reply), "busy", "{reply}");

        // A click on the desktop picks nothing; one on the window picks it.
        std::thread::sleep(pick_window::GUARD + Duration::from_millis(50));
        session.click(desktop);
        assert!(session.quiet(&mut client, 3), "a click on the desktop picks nothing");
        session.click(inside);
        let reply = session.read(&mut client);
        assert_eq!(reply["id"], 1, "{reply}");
        assert_eq!(reply["ok"]["window"]["id"], id.as_str(), "{reply}");
        session.turn();
        assert!(!session.harness.state.ui.is_modal(), "the picker closed");

        // Esc answers null.
        client.send(&json!({"id": 3, "method": "pick-window"}));
        assert!(session.quiet(&mut client, 2));
        session.dismiss();
        let reply = session.read(&mut client);
        assert_eq!(reply, json!({"id": 3, "ok": {"window": null}}));

        // The connection closing takes its picker away.
        client.send(&json!({"id": 4, "method": "pick-window"}));
        assert!(session.quiet(&mut client, 2));
        assert!(session.harness.state.ui.is_modal());
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.harness.state.ui.is_modal() {
            assert!(Instant::now() < deadline, "the picker stayed");
            session.turn();
        }
        assert!(session.harness.state.ui.modals().next().is_none());
    }

    #[test]
    fn a_pick_that_cannot_be_shown_is_an_error() {
        let Some(mut session) = Session::new("pick-unavailable", false) else {
            return;
        };
        let mut client = session.connect();
        client.send(&json!({"id": 1, "method": "pick-window"}));
        assert!(session.quiet(&mut client, 2));
        session.harness.state.ui.cancel_all(Cancel::Unavailable);
        session.harness.state.ui_apply();
        let reply = session.read(&mut client);
        assert_eq!(code(&reply), "outputs-changed", "{reply}");
        let owner = ModalOwner::Ipc {
            conn: client.conn,
            job: JobId(1),
            pick: IpcPick::Color,
        };
        assert_eq!(
            owner.cancelled(Cancel::Unavailable),
            Outcome::ColorPicker(ColorOutcome::Cancel(ColorCancelReason::Unavailable))
        );
    }

    /// Red in `wl_shm` ARGB8888 memory order (B, G, R, A).
    const RED: [u8; 4] = [0, 0, 255, 255];

    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_reply_comes_after_the_file_and_the_event_goes_to_capture() {
        let Some(mut session) = Session::new("file", true) else {
            return;
        };
        let mut watcher = session.connect();
        follow_captures(&mut session, &mut watcher);
        let mut client = session.connect();
        let file = session.dir.join("shot.png");
        let path = file.to_str().unwrap().to_owned();
        client.send(&region_shot(7, json!({"save": {"file": path}})));
        // Every turn until the reply: when it comes, the whole file is in place.
        let reply = session.read(&mut client);
        assert_eq!(reply["id"], 7, "{reply}");
        let info = &reply["ok"]["screenshot"];
        assert_eq!(info["path"], path.as_str(), "{reply}");
        assert_eq!((info["width"].as_u64(), info["height"].as_u64()), (Some(32), Some(16)));
        let written = std::fs::metadata(&file).expect("the file is in place").len();
        assert_eq!(info["bytes"].as_u64(), Some(written), "{reply}");
        assert_eq!(info["requester"]["ipc"]["pid"], std::process::id(), "{reply}");
        assert_eq!(info["action"], "done");
        assert!(info["text"].is_null());
        // The subscriber hears of it: the same object.
        let event = taken_event(&mut session, &mut watcher);
        assert_eq!(&event["screenshot"], info, "{event}");

        // The same file again is `file-exists`; with `overwrite` it goes.
        std::thread::sleep(Duration::from_millis(1100));
        let again = session.call(&mut client, region_shot(8, json!({"save": {"file": path}})));
        assert_eq!(code(&again), "file-exists", "{again}");
        let over = region_shot(9, json!({"save": {"file": path, "overwrite": true}}));
        let over = session.call(&mut client, over);
        assert!(over["ok"]["screenshot"].is_object(), "{over}");
    }

    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_fd_is_written_and_closed_before_the_reply() {
        let Some(mut session) = Session::new("fd", true) else {
            return;
        };
        let mut client = session.connect();
        // Close-on-exec: a program another test starts must not hold the writing end open.
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let line = format!("{}\n", region_shot(3, json!({"fd": true})));
        crate::ipc::tests::send_with_fd(&client.stream, line.as_bytes(), &write);
        drop(write);
        let reply = session.read(&mut client);
        assert_eq!(reply["id"], 3, "{reply}");
        let bytes = reply["ok"]["screenshot"]["bytes"].as_u64().expect("bytes");
        assert!(reply["ok"]["screenshot"]["path"].is_null(), "nothing saved: {reply}");
        // Everything is in the pipe, and every writer's end is closed: reading reaches the end.
        let mut png = Vec::new();
        std::fs::File::from(read).read_to_end(&mut png).unwrap();
        assert_eq!(png.len() as u64, bytes);
        assert!(png.starts_with(b"\x89PNG"));
    }

    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn busy_rate_limited_and_the_editor() {
        let Some(mut session) = Session::new("limits", true) else {
            return;
        };
        let dir = session.dir.clone();
        let save = |name: &str| json!({"save": {"file": dir.join(name).to_str().unwrap()}});
        let mut client = session.connect();
        // Two in one write: the second finds the first in flight.
        let both = format!("{}\n{}\n", region_shot(1, save("a.png")), region_shot(2, save("b.png")));
        client.send_raw(both.as_bytes());
        let (first, second) = (session.read(&mut client), session.read(&mut client));
        let (busy, done) = if first["id"] == 2 {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(code(&busy), "busy", "{busy}");
        assert!(done["ok"]["screenshot"].is_object(), "{done}");
        // Two a second: the third within the second is rate-limited.
        let next = session.call(&mut client, region_shot(3, save("c.png")));
        assert!(next["ok"]["screenshot"].is_object(), "{next}");
        let third = session.call(&mut client, region_shot(4, save("d.png")));
        assert_eq!(code(&third), "rate-limited", "{third}");

        // Under `[capture] clients = "portal"` the editor is allowed: it answers once the user
        // is done, and the connection closing cancels it.
        session.harness.state.capture.set_policy(CapturePolicy::Portal);
        client.send(&json!({"id": 5, "method": "screenshot", "params": {"target": "interactive"}}));
        assert!(session.quiet(&mut client, 3), "the editor waits for the user");
        assert!(session.harness.state.screenshot_interactive().is_some());
        assert!(session.harness.state.ui.is_modal());
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.harness.state.ui.is_modal() || session.harness.state.screenshot_interactive().is_some() {
            assert!(Instant::now() < deadline, "the editor stayed");
            session.turn();
        }
    }

    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn pick_color_reads_the_pixel_clicked() {
        let Some(mut session) = Session::new("pick-color", true) else {
            return;
        };
        let mut app = session.harness.connect();
        let _window = app.window_filled(&mut session.harness, 200, 150, RED);
        let window = session.harness.state.space.elements().next().unwrap().clone();
        let area = session.harness.state.space.element_geometry(&window).unwrap();
        let mut client = session.connect();
        client.send(&json!({"id": 1, "method": "pick-color"}));
        assert!(session.quiet(&mut client, 3), "the reply waits for the user");
        assert!(session.harness.state.ui.is_modal());
        let busy = session.call(&mut client, json!({"id": 2, "method": "pick-window"}));
        assert_eq!(code(&busy), "busy", "{busy}");

        std::thread::sleep(color_picker::GUARD + Duration::from_millis(50));
        let inside = area.to_f64().loc + Point::from((20.0, 30.0));
        session.click(inside);
        let reply = session.read(&mut client);
        assert_eq!(reply["id"], 1, "{reply}");
        let ok = &reply["ok"];
        assert_eq!(ok["color"]["hex"], "#ff0000", "{reply}");
        assert_eq!(ok["color"]["r"].as_f64(), Some(1.0));
        assert_eq!(ok["color"]["g"].as_f64(), Some(0.0));
        assert_eq!(ok["output"], "A");
        // The middle of the pixel clicked (scale 1).
        assert_eq!(ok["x"].as_f64(), Some(inside.x + 0.5), "{reply}");
        assert_eq!(ok["y"].as_f64(), Some(inside.y + 0.5), "{reply}");
        // The picker let the seat go with the answer.
        session.turn();
        assert!(!session.harness.state.ui.is_modal());

        // Esc answers null.
        client.send(&json!({"id": 3, "method": "pick-color"}));
        assert!(session.quiet(&mut client, 2));
        session.dismiss();
        let reply = session.read(&mut client);
        let nothing = json!({"color": null, "output": null, "x": null, "y": null});
        assert_eq!(reply, json!({"id": 3, "ok": nothing}));
    }
}
