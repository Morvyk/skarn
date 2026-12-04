//! The capture protocols as a client sees them, in one process.
//!
//! [`TestState`] is a small compositor with what captures are made of (an output, `wl_shm`,
//! linux-dmabuf, a seat with a pointer, a toplevel list) and a fake [`CaptureHandler`]: its
//! sources have scripted constraints, it records the frames that became pending and counts
//! [`CaptureHandler::capture_sessions_changed`]. The tests play the renderer themselves through
//! the render-side API of [`CaptureState`]. Clients are wayland-client connections over socket
//! pairs, inserted with the [`ClientState`] (and so the role) a real client would have; both
//! ends run on the test thread and take turns until the answer to a `wl_display.sync` arrives.
//!
//! What is covered: the constraints batch and its order, every protocol error of the protocol,
//! sessions that stop (at once, when their source goes away, when their client loses access,
//! on request), buffers that do not match, who sees the manager, frames that complete (and the
//! damage of one destroyed while it was rendered), when the handler hears that the set of
//! sessions changed, that the toplevel list keeps its clients however long a window's title is,
//! all-outputs sessions (their source made through the portal protocol, as the portal makes it)
//! whose constraints follow the outputs, and cursor sessions: when they report the pointer
//! entering and leaving, where they place it in the buffers of an output, a window and all
//! outputs, the hotspot that comes with their frames, and how they end. The fake places the
//! pointer and picks its image; the mapping into the source is Skarn's own
//! ([`CursorView::new`]).
//!
//! hyprland-toplevel-export (the panels' window previews) is served here as well, with frames
//! addressed by the handles of a wlr-foreign-toplevel manager the tests fill with views of their
//! own: the constraints of a frame, the frames that fail at once, the protocol errors, damage,
//! concurrent frames, streams that end with their manager or when idle, resizes that never
//! fail a frame, and, on the GPU, what export frames contain. Its session machinery is also
//! driven directly, with fake frame objects: whether previews count as sharing, and what
//! their frames are sent.

use std::{
    cell::RefCell,
    collections::HashMap,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::event::{poll, PollFd, PollFlags};

use skarn_protocols::hyprland::toplevel_export::v1::client::{
    hyprland_toplevel_export_frame_v1::{self, HyprlandToplevelExportFrameV1},
    hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};
use skarn_protocols::portal::v1::{
    client::skarn_portal_manager_v1::SkarnPortalManagerV1,
    server::skarn_portal_manager_v1::{self as server_portal_manager, SkarnPortalManagerV1 as ServerPortalManager},
};
use smithay::{
    backend::{
        allocator::{dmabuf::Dmabuf, Format, Fourcc, Modifier},
        renderer::{
            element::{solid::SolidColorRenderElement, Id, Kind},
            utils::CommitCounter,
            Color32F,
        },
    },
    input::{Seat, SeatHandler, SeatState},
    output::{Mode, Output, PhysicalProperties, Scale as OutputScale, Subpixel},
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::{
            ext_image_copy_capture_frame_v1::FailureReason as ServerFailure,
            ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1 as ServerSession,
        },
        wayland_server::{
            backend::{ClientData, ObjectId as ServerObjectId},
            protocol::{wl_buffer, wl_shm as server_shm, wl_surface::WlSurface},
            Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        foreign_toplevel_list::{ForeignToplevelListHandler, ForeignToplevelListState},
        output::OutputHandler,
        security_context::SecurityContext,
        shm::{ShmHandler, ShmState},
    },
};
use wayland_client::{
    backend::{protocol::ProtocolError, ObjectId},
    protocol::{
        wl_buffer::WlBuffer, wl_callback::WlCallback, wl_output, wl_output::WlOutput, wl_pointer::WlPointer,
        wl_registry::WlRegistry, wl_seat::WlSeat, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool,
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
            ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use super::{
    cursor::{refresh_cursors, CursorImage, CursorKey, CursorView},
    export::{self, ExportHandler, IDLE_STREAM},
    geometry::SourceGeometry,
    policy::CapturePolicy,
    protocol::{self, CaptureHandler},
    render::{self as capture_render, InFlightId, SessionRender},
    scene::CaptureScene,
    session::{
        Constraints, DmabufConstraints, ExportFrame, FrameId, FrameRecord, FrameState, Session, SessionId, SessionKind,
    },
    source::{self as capture_source, CaptureSource},
    toplevels::{Listing, ToplevelId, ToplevelTracker, ToplevelWindow, MAX_TEXT},
    CaptureState,
};
use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    client::{test_client, ClientRole, ClientState, ForeignClientData},
    color::{ImageDescription, OutputColorState},
    render::VulkanRenderer,
    state::Skarn,
    toplevel_management::{ForeignToplevelManagementHandler, ForeignToplevelManagementState, FtmRequest, ToplevelView},
};

mod screencopy;

const MANAGER: &str = "ext_image_copy_capture_manager_v1";
/// The `dmabuf_device` the fake renderer offers.
const DEVICE: libc::dev_t = 0xe280;
/// A block-linear NVIDIA modifier, as the renderer lists them.
const NV_BLOCK: Modifier = Modifier::Unrecognized(0x0300_0000_0060_6014);

/*
 * The compositor
 */

/// A compositor whose sources are scripted.
struct TestState {
    capture: CaptureState,
    shm: ShmState,
    dmabuf: DmabufState,
    seat_state: SeatState<TestState>,
    _seat: Seat<TestState>,
    /// The toplevel list, which the tests fill through [`ToplevelTracker::sync`] or directly
    /// through its protocol state.
    toplevels: ToplevelTracker<TestWindow, TestState>,
    /// The outputs the compositor shows; an output source of any other output is gone.
    shown: Vec<Output>,
    /// The listed windows by identifier, as they are captured: their buffer size, and where
    /// they are for cursor sessions.
    windows: HashMap<String, SourceGeometry>,
    /// Where the pointer is in the global layout.
    pointer: Point<f64, Logical>,
    /// What it shows at every source's scale; `None` when it is hidden.
    cursor: Option<CursorImage>,
    /// What the fake renderer offers for dma-bufs (`None`: shm only).
    render_device: Option<Arc<DmabufConstraints>>,
    /// Every `capture_frame_pending` call: the session and whether it was urgent.
    pending: Vec<(SessionId, bool)>,
    /// How many image sessions captured each time `capture_sessions_changed` was called.
    changes: Vec<usize>,
    /// wlr-foreign-toplevel management, whose handles address export frames; the tests list the
    /// windows of [`TestState::windows`] in it ([`Harness::list_windows`]).
    ftm: ForeignToplevelManagementState,
    /// `[capture] indicator_previews`.
    previews_count: bool,
}

impl CaptureHandler for TestState {
    fn capture_state(&mut self) -> &mut CaptureState {
        &mut self.capture
    }

    fn capture_constraints(&mut self, source: &CaptureSource, kind: &SessionKind) -> Option<Constraints> {
        let size = self.geometry(source)?.buffer_size();
        match kind {
            SessionKind::Image { .. } => Some(Constraints::image(size, self.render_device.clone())),
            // As Skarn sizes them: the pointer's image; a hidden pointer keeps the size.
            SessionKind::Cursor(cursor) => {
                let size = self.cursor.as_ref().map(|image| image.size);
                let size = size.or_else(|| self.capture.cursor_buffer_size(*cursor)).unwrap_or(ARROW_SIZE.into());
                let dmabuf = self.render_device.as_deref().and_then(DmabufConstraints::with_alpha);
                Some(Constraints::cursor(size, dmabuf.map(Arc::new)))
            }
        }
    }

    fn capture_cursor(&mut self, source: &CaptureSource) -> Option<CursorView> {
        let geometry = self.geometry(source)?;
        Some(CursorView::new(&geometry, self.pointer, self.cursor.clone()))
    }

    fn capture_frame_pending(&mut self, session: SessionId, urgent: bool) {
        self.pending.push((session, urgent));
    }

    fn capture_sessions_changed(&mut self) {
        let sessions = self.capture.active_sessions();
        self.changes.push(sessions);
    }
}
crate::delegate_capture!(TestState);

impl ExportHandler for TestState {
    fn export_counts_as_sharing(&self) -> bool {
        self.previews_count
    }
}
crate::delegate_hyprland_export!(TestState);

impl super::screencopy::ScreencopyHandler for TestState {}
crate::delegate_screencopy!(TestState);

impl ForeignToplevelManagementHandler for TestState {
    fn ftm_state(&mut self) -> &mut ForeignToplevelManagementState {
        &mut self.ftm
    }

    fn ftm_request(&mut self, _identifier: &ToplevelId, _request: FtmRequest) {}
}
crate::delegate_ftm!(TestState);

impl TestState {
    /// How `source` is captured; `None` when it is gone.
    fn geometry(&self, source: &CaptureSource) -> Option<SourceGeometry> {
        match source {
            CaptureSource::Output(output) => {
                let output = output.upgrade().filter(|output| self.shown.contains(output))?;
                let mode = output.current_mode()?;
                let scale = output.current_scale().fractional_scale();
                let location = output.current_location();
                Some(SourceGeometry::output(location, mode.size, output.current_transform(), scale))
            }
            CaptureSource::Toplevel(identifier) => self.windows.get(&**identifier).copied(),
            // As Skarn places its outputs: each at its location, as large as its mode at its
            // scale, upright (as `Space::output_geometry` computes it).
            CaptureSource::AllOutputs => SourceGeometry::all_outputs(self.shown.iter().filter_map(|output| {
                let scale = output.current_scale().fractional_scale();
                let mode = output.current_transform().transform_size(output.current_mode()?.size);
                let area = Rectangle::new(output.current_location(), mode.to_f64().to_logical(scale).to_i32_ceil());
                Some((area, scale))
            })),
            CaptureSource::Invalid => None,
        }
    }
}

impl ShmHandler for TestState {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
crate::dispatch::delegate_shm!(TestState);

impl BufferHandler for TestState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl DmabufHandler for TestState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }

    /// Any dma-buf is fine: nothing imports it.
    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, _dmabuf: Dmabuf, notifier: ImportNotifier) {
        let _ = notifier.successful::<TestState>();
    }
}
crate::dispatch::delegate_dmabuf!(TestState);

impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for TestState {}

impl SeatHandler for TestState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}
crate::dispatch::delegate_seat!(TestState);

impl OutputHandler for TestState {}
crate::dispatch::delegate_output!(TestState);

/// Binding a `wl_output` reads the client's scale from its compositor state; nothing else of
/// the compositor is used.
impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        unreachable!("these tests have no surfaces")
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().expect("a client with a ClientState").compositor_state
    }

    fn commit(&mut self, _surface: &WlSurface) {}
}

impl ForeignToplevelListHandler for TestState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        self.toplevels.list_state()
    }
}
crate::dispatch::delegate_foreign_toplevel_list!(TestState);

/// The portal manager, for the one request that makes a capture source: the all-outputs source's.
impl GlobalDispatch<ServerPortalManager, ()> for TestState {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ServerPortalManager>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ServerPortalManager, ()> for TestState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _manager: &ServerPortalManager,
        request: server_portal_manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // Exactly what the portal protocol does with the request.
            server_portal_manager::Request::CreateAllOutputsSource { source } => {
                capture_source::init_source(data_init, source, CaptureSource::AllOutputs);
            }
            request => panic!("not used by these tests: {request:?}"),
        }
    }
}

/// A managed X11 window of the toplevel list: its title and app id can change while the list
/// holds a clone.
#[derive(Clone, Debug)]
struct TestWindow(Rc<RefCell<(String, String)>>);

impl TestWindow {
    fn new(title: &str, app_id: &str) -> Self {
        TestWindow(Rc::new(RefCell::new((title.into(), app_id.into()))))
    }

    fn set_title(&self, title: &str) {
        self.0.borrow_mut().0 = title.into();
    }
}

impl PartialEq for TestWindow {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl ToplevelWindow for TestWindow {
    fn listing(&self) -> Listing {
        Listing::X11 { override_redirect: false }
    }

    fn title(&self) -> String {
        self.0.borrow().0.clone()
    }

    fn app_id(&self) -> String {
        self.0.borrow().1.clone()
    }
}

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
    /// `DP-1`, 1920 × 1080, shown.
    output: Output,
    /// Where [`CaptureState::new`] put the globals it creates for Skarn. No client connects to
    /// it: the globals under test are created for [`TestState`] on `display`.
    _skarn: Display<Skarn>,
}

impl Harness {
    fn new() -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let skarn = Display::<Skarn>::new().unwrap();
        let capture = CaptureState::new(&skarn.handle(), CapturePolicy::default());
        capture_source::create_globals::<TestState>(&dh, &capture.policy);
        protocol::create_global::<TestState>(&dh, &capture.policy);
        export::create_global::<TestState>(&dh, &capture.policy);
        super::screencopy::create_global::<TestState>(&dh, &capture.policy);
        let ftm = ForeignToplevelManagementState::new::<TestState>(&dh, |_| true);

        // An extra format no session offers, for buffers that do not match.
        let shm = ShmState::new::<TestState>(
            &dh,
            [server_shm::Format::Abgr8888, server_shm::Format::Xbgr8888, server_shm::Format::Rgb565],
        );
        let mut dmabuf = DmabufState::new();
        let importable = [Fourcc::Xrgb8888, Fourcc::Argb8888, Fourcc::Abgr8888].into_iter().flat_map(|code| {
            [Modifier::Linear, Modifier::Invalid, NV_BLOCK]
                .into_iter()
                .map(move |modifier| Format { code, modifier })
        });
        dmabuf.create_global::<TestState>(&dh, importable);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_pointer();

        let output = Output::new(
            "DP-1".into(),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: "Skarn".into(),
                model: "Test".into(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);
        output.create_global::<TestState>(&dh);

        let render_formats = [
            (Fourcc::Xrgb8888, Modifier::Linear),
            (Fourcc::Xrgb8888, NV_BLOCK),
            (Fourcc::Argb8888, Modifier::Linear),
            (Fourcc::Argb8888, Modifier::Invalid),
        ]
        .into_iter()
        .map(|(code, modifier)| Format { code, modifier })
        .collect();
        let state = TestState {
            capture,
            shm,
            dmabuf,
            seat_state,
            _seat: seat,
            toplevels: ToplevelTracker::new(&dh),
            shown: vec![output.clone()],
            windows: HashMap::new(),
            pointer: (100.0, 100.0).into(),
            cursor: Some(arrow()),
            render_device: DmabufConstraints::new(DEVICE, &render_formats).map(Arc::new),
            pending: Vec::new(),
            changes: Vec::new(),
            ftm,
            previews_count: false,
        };
        Harness {
            display,
            state,
            output,
            _skarn: skarn,
        }
    }

    /// A client with `data` (its role).
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        Peer::new(client, stream)
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// What Skarn's capture pass does for sessions: constraints follow the sources, and the
    /// handler hears of the sessions that were created, stopped or destroyed since.
    fn capture_pass(&mut self) {
        if self.state.capture.has_live_sessions() || self.state.capture.has_cursor_sessions() {
            protocol::refresh_constraints(&mut self.state);
        }
        if self.state.capture.has_cursor_sessions() {
            refresh_cursors(&mut self.state);
        }
        export::refresh(&mut self.state, Instant::now());
        protocol::report_session_changes(&mut self.state);
        self.display.flush_clients().unwrap();
    }

    /// Plays the renderer: takes the pending frame of `session` and finishes it with `damage`
    /// at `presented`.
    fn render(&mut self, session: SessionId, damage: &[Rectangle<i32, smithay::utils::Buffer>], presented: Duration) {
        let frame = self.state.capture.pending_frame(session).expect("a pending frame").frame;
        self.state.capture.frame_in_flight(frame);
        self.state.capture.frame_ready(frame, damage, presented);
        self.display.flush_clients().unwrap();
    }

    /// The session the last `capture_frame_pending` was for, and whether it was urgent.
    fn last_pending(&self) -> (SessionId, bool) {
        *self.state.pending.last().expect("a frame became pending")
    }

    /// Plugs in the output `name`, whose mode is `mode` pixels, at `location` in the global
    /// layout and at `scale`; the compositor shows it from now on.
    fn plug(&mut self, name: &str, mode: (i32, i32), location: (i32, i32), scale: f64) -> Output {
        let output = Output::new(
            name.into(),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: "Skarn".into(),
                model: "Test".into(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: mode.into(),
            refresh: 60_000,
        };
        let location: Point<i32, Logical> = location.into();
        output.change_current_state(Some(mode), None, Some(OutputScale::Fractional(scale)), Some(location));
        self.state.shown.push(output.clone());
        output
    }
}

/*
 * The client
 */

/// What a client received, in order.
#[derive(Clone, Debug, PartialEq)]
enum Event {
    BufferSize(u32, u32),
    ShmFormat(wl_shm::Format),
    DmabufDevice(libc::dev_t),
    DmabufFormat(Fourcc, Vec<Modifier>),
    Done,
    Stopped,
    Transform(wl_output::Transform),
    Damage(i32, i32, i32, i32),
    PresentationTime(u32, u32, u32),
    Ready,
    Failed(FailureReason),
    Enter,
    Leave,
    Position(i32, i32),
    Hotspot(i32, i32),
    /// Export frames: `buffer`, `linux_dmabuf`, `buffer_done`, `flags`, `damage`, `ready`,
    /// `failed`.
    ExportBuffer(wl_shm::Format, u32, u32, u32),
    ExportDmabuf(Fourcc, u32, u32),
    BufferDone,
    Flags(u32),
    ExportDamage(u32, u32, u32, u32),
    ExportReady,
    ExportFailed,
}

/// The client's state: the globals it was told about and every capture event, with the object
/// it was for.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    toplevels: Vec<ExtForeignToplevelHandleV1>,
    /// Every title and app id the toplevel handles received.
    toplevel_texts: Vec<(ObjectId, String, String)>,
    /// The handles the wlr-foreign-toplevel manager announced, in order.
    wlr_toplevels: Vec<ZwlrForeignToplevelHandleV1>,
    events: Vec<(ObjectId, Event)>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global { name, interface, version } = event {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<ExtForeignToplevelListV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            seen.toplevels.push(toplevel);
        }
    }

    wayland_client::event_created_child!(Seen, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl wayland_client::Dispatch<ExtForeignToplevelHandleV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_foreign_toplevel_handle_v1::Event as E;
        match event {
            E::Title { title } => seen.toplevel_texts.push((handle.id(), "title".into(), title)),
            E::AppId { app_id } => seen.toplevel_texts.push((handle.id(), "app_id".into(), app_id)),
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ExtImageCopyCaptureSessionV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event as E;
        let event = match event {
            E::BufferSize { width, height } => Event::BufferSize(width, height),
            E::ShmFormat { format } => Event::ShmFormat(format.into_result().unwrap()),
            E::DmabufDevice { device } => Event::DmabufDevice(libc::dev_t::from_ne_bytes(device.try_into().unwrap())),
            E::DmabufFormat { format, modifiers } => Event::DmabufFormat(
                Fourcc::try_from(format).unwrap(),
                modifiers
                    .chunks_exact(8)
                    .map(|bytes| Modifier::from(u64::from_ne_bytes(bytes.try_into().unwrap())))
                    .collect(),
            ),
            E::Done => Event::Done,
            E::Stopped => Event::Stopped,
            event => panic!("unexpected session event {event:?}"),
        };
        seen.events.push((session.id(), event));
    }
}

impl wayland_client::Dispatch<ExtImageCopyCaptureFrameV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event as E;
        let event = match event {
            E::Transform { transform } => Event::Transform(transform.into_result().unwrap()),
            E::Damage { x, y, width, height } => Event::Damage(x, y, width, height),
            E::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => Event::PresentationTime(tv_sec_hi, tv_sec_lo, tv_nsec),
            E::Ready => Event::Ready,
            E::Failed { reason } => Event::Failed(reason.into_result().unwrap()),
            event => panic!("unexpected frame event {event:?}"),
        };
        seen.events.push((frame.id(), event));
    }
}

impl wayland_client::Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        cursor: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event as E;
        let event = match event {
            E::Enter => Event::Enter,
            E::Leave => Event::Leave,
            E::Position { x, y } => Event::Position(x, y),
            E::Hotspot { x, y } => Event::Hotspot(x, y),
            event => panic!("unexpected cursor session event {event:?}"),
        };
        seen.events.push((cursor.id(), event));
    }
}

impl wayland_client::Dispatch<ZwlrForeignToplevelManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            seen.wlr_toplevels.push(toplevel);
        }
    }

    wayland_client::event_created_child!(Seen, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl wayland_client::Dispatch<HyprlandToplevelExportFrameV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        frame: &HyprlandToplevelExportFrameV1,
        event: hyprland_toplevel_export_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use hyprland_toplevel_export_frame_v1::Event as E;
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
            event => panic!("unexpected export frame event {event:?}"),
        };
        seen.events.push((frame.id(), event));
    }
}

wayland_client::delegate_noop!(Seen: ignore ZwlrForeignToplevelHandleV1);
wayland_client::delegate_noop!(Seen: HyprlandToplevelExportManagerV1);
wayland_client::delegate_noop!(Seen: ignore WlShm);
wayland_client::delegate_noop!(Seen: WlShmPool);
wayland_client::delegate_noop!(Seen: ignore WlBuffer);
wayland_client::delegate_noop!(Seen: ignore WlOutput);
wayland_client::delegate_noop!(Seen: ignore WlSeat);
wayland_client::delegate_noop!(Seen: ignore WlPointer);
wayland_client::delegate_noop!(Seen: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_noop!(Seen: ignore ZwpLinuxBufferParamsV1);
wayland_client::delegate_noop!(Seen: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(Seen: ExtForeignToplevelImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(Seen: ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(Seen: ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(Seen: ignore SkarnPortalManagerV1);

/// One client connection.
struct Peer {
    client: Client,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
}

impl Peer {
    fn new(client: Client, stream: UnixStream) -> Self {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            client,
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched; the protocol error that killed the client, if one did.
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), ProtocolError> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => {
                    return Err(self.conn.protocol_error().expect("the client was killed by a protocol error"));
                }
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A roundtrip that must not kill the client.
    fn sync(&mut self, harness: &mut Harness) {
        if let Err(err) = self.roundtrip(harness) {
            panic!("unexpected protocol error: {err:?}");
        }
    }

    /// Reads what the compositor sent without sending anything (it sent it on its own, from
    /// the capture pass or the renderer).
    fn receive(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is fine.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.seen).unwrap();
    }

    /// Disconnects the client: the compositor sees it gone at its next dispatch. The socket is
    /// shut down, not only closed: a child another test forks holds a copy of it until it
    /// executes its program (close-on-exec closes it only then), and while it does, a closed
    /// socket is still open to the compositor.
    fn disconnect(self) {
        let backend = self.conn.backend();
        rustix::net::shutdown(backend.poll_fd(), rustix::net::Shutdown::Both).expect("shut the socket down");
    }

    /// Whether the compositor still serves this client: a client it disconnected is gone once
    /// the display dispatched.
    fn connected(&self, harness: &mut Harness) -> bool {
        harness.dispatch();
        let handle = harness.display.handle().backend_handle();
        handle.get_client_data(self.client.id()).is_ok()
    }

    /// The texts (`title` or `app_id`) the toplevel handles received, in order.
    fn toplevel_texts(&self, what: &str) -> Vec<&str> {
        self.seen
            .toplevel_texts
            .iter()
            .filter(|(_, kind, _)| kind == what)
            .map(|(_, _, text)| text.as_str())
            .collect()
    }

    /// Whether the registry announced the manager.
    fn sees_manager(&mut self, harness: &mut Harness) -> bool {
        self.sync(harness);
        self.seen.globals.iter().any(|(_, interface, _)| interface == MANAGER)
    }

    /// Binds the global `interface`.
    fn bind<I: Proxy + 'static>(&mut self, harness: &mut Harness, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let name = I::interface().name;
        let (global, _, _) = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == name)
            .unwrap_or_else(|| panic!("{name} is not listed"));
        self.registry.bind(*global, version, &self.qh, ())
    }

    /// The events `object` received since they were last taken.
    fn take(&mut self, object: &impl Proxy) -> Vec<Event> {
        let id = object.id();
        let (taken, rest) = std::mem::take(&mut self.seen.events)
            .into_iter()
            .partition(|(object, _)| *object == id);
        self.seen.events = rest;
        taken.into_iter().map(|(_, event)| event).collect()
    }

    /// A source for the output `DP-1`.
    fn output_source(&mut self, harness: &mut Harness) -> ExtImageCaptureSourceV1 {
        let output: WlOutput = self.bind(harness, 4);
        let manager: ExtOutputImageCaptureSourceManagerV1 = self.bind(harness, 1);
        manager.create_source(&output, &self.qh, ())
    }

    /// A session on `source` with `options`.
    fn session(
        &mut self,
        manager: &ExtImageCopyCaptureManagerV1,
        source: &ExtImageCaptureSourceV1,
        options: Options,
    ) -> ExtImageCopyCaptureSessionV1 {
        manager.create_session(source, options, &self.qh, ())
    }

    /// An shm buffer of `width` × `height` in `format`.
    fn shm_buffer(&mut self, harness: &mut Harness, width: i32, height: i32, format: wl_shm::Format) -> WlBuffer {
        let shm: WlShm = self.bind(harness, 1);
        let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let size = width * height * 4;
        rustix::fs::ftruncate(&fd, size as u64).unwrap();
        let pool = shm.create_pool(fd.as_fd(), size, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &self.qh, ());
        pool.destroy();
        buffer
    }

    /// A single-plane dma-buf (over a memfd, nothing reads it) of `width` × `height`.
    fn dmabuf_buffer(
        &mut self,
        harness: &mut Harness,
        size: (i32, i32),
        fourcc: Fourcc,
        modifier: Modifier,
        flags: zwp_linux_buffer_params_v1::Flags,
    ) -> WlBuffer {
        let linux_dmabuf: ZwpLinuxDmabufV1 = self.bind(harness, 3);
        let (width, height) = size;
        let fd = rustix::fs::memfd_create("skarn-test-dmabuf", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&fd, (width * height * 4) as u64).unwrap();
        let params = linux_dmabuf.create_params(&self.qh, ());
        let modifier = u64::from(modifier);
        params.add(fd.as_fd(), 0, 0, width as u32 * 4, (modifier >> 32) as u32, modifier as u32);
        params.create_immed(width, height, fourcc as u32, flags, &self.qh, ())
    }
}

/// The session id the compositor gave `session`.
fn session_id(harness: &Harness, peer: &Peer, session: &ExtImageCopyCaptureSessionV1) -> SessionId {
    let resource = peer
        .client
        .object_from_protocol_id::<ServerSession>(&harness.display.handle(), session.id().protocol_id())
        .expect("the session exists");
    resource.data::<protocol::SessionData>().unwrap().id
}

/// Asserts that `result` is the protocol error `code` of `interface`.
fn assert_error(result: Result<(), ProtocolError>, interface: &str, code: u32) {
    let err = result.expect_err("a protocol error");
    assert_eq!((err.object_interface.as_str(), err.code), (interface, code), "{}", err.message);
}

/// The constraints batch of a 1920 × 1080 image session with the fake renderer's dma-bufs.
fn full_batch(width: u32, height: u32) -> Vec<Event> {
    vec![
        Event::BufferSize(width, height),
        Event::ShmFormat(wl_shm::Format::Xrgb8888),
        Event::ShmFormat(wl_shm::Format::Argb8888),
        Event::ShmFormat(wl_shm::Format::Xbgr8888),
        Event::ShmFormat(wl_shm::Format::Abgr8888),
        Event::DmabufDevice(DEVICE),
        Event::DmabufFormat(Fourcc::Xrgb8888, vec![Modifier::Linear, NV_BLOCK]),
        Event::DmabufFormat(Fourcc::Argb8888, vec![Modifier::Linear]),
        Event::Done,
    ]
}

/// A regular client with the manager bound and a live session on `DP-1`.
fn live_session(
    harness: &mut Harness,
    options: Options,
) -> (Peer, ExtImageCopyCaptureManagerV1, ExtImageCopyCaptureSessionV1) {
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(harness, 1);
    let source = peer.output_source(harness);
    let session = peer.session(&manager, &source, options);
    peer.sync(harness);
    assert_eq!(peer.take(&session).first(), Some(&Event::BufferSize(1920, 1080)));
    (peer, manager, session)
}

/// A frame of `session` captured into a fitting shm buffer.
fn captured_frame(
    harness: &mut Harness,
    peer: &mut Peer,
    session: &ExtImageCopyCaptureSessionV1,
) -> ExtImageCopyCaptureFrameV1 {
    let buffer = peer.shm_buffer(harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    let frame = session.create_frame(&peer.qh, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, 1920, 1080);
    frame.capture();
    peer.sync(harness);
    frame
}

fn sandboxed(creator: &Client) -> ClientState {
    ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: creator.id(),
    }))
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, smithay::utils::Buffer> {
    Rectangle::new((x, y).into(), (w, h).into())
}

/*
 * Constraints
 */

#[test]
fn constraints_are_one_batch_in_order() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    // buffer_size, the shm formats, dmabuf_device, the dma-buf formats (Invalid is never
    // offered, a fourcc with nothing else is left out), done.
    assert_eq!(peer.take(&session), full_batch(1920, 1080));

    // Without a renderer: shm only.
    harness.state.render_device = None;
    let shm_only = peer.session(&manager, &source, Options::PaintCursors);
    peer.sync(&mut harness);
    assert_eq!(
        peer.take(&shm_only),
        [
            Event::BufferSize(1920, 1080),
            Event::ShmFormat(wl_shm::Format::Xrgb8888),
            Event::ShmFormat(wl_shm::Format::Argb8888),
            Event::ShmFormat(wl_shm::Format::Xbgr8888),
            Event::ShmFormat(wl_shm::Format::Abgr8888),
            Event::Done,
        ]
    );
    let id = session_id(&harness, &peer, &shm_only);
    assert_eq!(
        harness.state.capture.session(id).unwrap().kind,
        SessionKind::Image { paint_cursors: true },
        "paint_cursors is recorded for the renderer"
    );
}

#[test]
fn constraints_follow_the_source() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());

    // Nothing changed: nothing is sent.
    harness.capture_pass();
    peer.sync(&mut harness);
    assert!(peer.take(&session).is_empty());

    // A pending frame into a 1920 × 1080 buffer, then the output's mode changes.
    let pending = captured_frame(&mut harness, &mut peer, &session);
    let mode = Mode {
        size: (2560, 1440).into(),
        refresh: 60_000,
    };
    harness.output.change_current_state(Some(mode), None, None, None);
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&session), full_batch(2560, 1440));
    assert_eq!(peer.take(&pending), [Event::Failed(FailureReason::BufferConstraints)]);
    pending.destroy();

    // A frame being rendered when the output is rotated is still delivered: its buffer matched
    // when it was drawn.
    let buffer = peer.shm_buffer(&mut harness, 2560, 1440, wl_shm::Format::Argb8888);
    let frame = session.create_frame(&peer.qh, ());
    frame.attach_buffer(&buffer);
    frame.capture();
    peer.sync(&mut harness);
    let (id, _) = harness.last_pending();
    let taken = harness.state.capture.pending_frame(id).unwrap();
    harness.state.capture.frame_in_flight(taken.frame);
    harness
        .output
        .change_current_state(None, Some(Transform::_90), None, None);
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&session)[0], Event::BufferSize(1440, 2560), "the buffer is upright");
    assert!(peer.take(&frame).is_empty(), "the frame in flight did not fail");
    harness.state.capture.frame_ready(taken.frame, &[], Duration::from_millis(16));
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame).last(), Some(&Event::Ready));
}

/// An all-outputs source made through the portal protocol, as the portal makes it, is captured like
/// any other; its buffer size follows the outputs: plugged in, rotated, unplugged. Without any
/// output there is nothing to capture, and its sessions stop.
#[test]
fn all_outputs_constraints_follow_the_outputs() {
    let mut harness = Harness::new();
    harness
        .display
        .handle()
        .create_global::<TestState, ServerPortalManager, _>(1, ());
    let mut portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let manager: ExtImageCopyCaptureManagerV1 = portal.bind(&mut harness, 1);
    let portal_manager: SkarnPortalManagerV1 = portal.bind(&mut harness, 1);
    let source = portal_manager.create_all_outputs_source(&portal.qh, ());
    let session = portal.session(&manager, &source, Options::PaintCursors);
    portal.sync(&mut harness);
    // DP-1 alone (1920 × 1080 at scale 1): the all-outputs source is that output.
    assert_eq!(portal.take(&session), full_batch(1920, 1080));
    let id = session_id(&harness, &portal, &session);
    assert!(harness.state.capture.is_capturing(&CaptureSource::AllOutputs));

    // A frame is pending when a 2560 × 1440 output at scale 2 (logical 1280 × 720) is plugged
    // in right of DP-1: the bounding box 3200 × 1080 at the largest scale.
    let pending = captured_frame(&mut harness, &mut portal, &session);
    assert_eq!(harness.last_pending(), (id, true), "the first frame is urgent");
    let dp2 = harness.plug("DP-2", (2560, 1440), (1920, 0), 2.0);
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&session), full_batch(6400, 2160));
    assert_eq!(portal.take(&pending), [Event::Failed(FailureReason::BufferConstraints)]);
    pending.destroy();

    // Rotated: logical 720 × 1280, upright in the all-outputs source.
    dp2.change_current_state(None, Some(Transform::_90), None, None);
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&session)[0], Event::BufferSize(5280, 2560));

    // Unplugged: DP-1 alone again.
    harness.state.shown.retain(|output| *output != dp2);
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&session)[0], Event::BufferSize(1920, 1080));
    let frame = captured_frame(&mut harness, &mut portal, &session);
    assert_eq!(harness.last_pending(), (id, true), "still the session's first frame");
    harness.render(id, &[rect(0, 0, 10, 10)], Duration::from_millis(16));
    portal.receive();
    assert_eq!(portal.take(&frame).last(), Some(&Event::Ready));

    // No output at all: stopped.
    harness.state.shown.clear();
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&session), [Event::Stopped]);
    assert!(!harness.state.capture.is_capturing(&CaptureSource::AllOutputs));
}

/*
 * Protocol errors
 */

#[test]
fn unknown_options_are_a_protocol_error() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    peer.session(&manager, &source, Options::from_bits_retain(0b10));
    let invalid_option = ext_image_copy_capture_manager_v1::Error::InvalidOption as u32;
    assert_error(peer.roundtrip(&mut harness), MANAGER, invalid_option);
    assert_eq!(harness.state.capture.sessions().count(), 0, "the session was never opened");
}

#[test]
fn a_second_frame_is_a_protocol_error() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let first = session.create_frame(&peer.qh, ());
    peer.sync(&mut harness);
    // After the first one was destroyed, a new one is fine ...
    first.destroy();
    session.create_frame(&peer.qh, ());
    peer.sync(&mut harness);
    // ... while it lives, not.
    session.create_frame(&peer.qh, ());
    let duplicate = ext_image_copy_capture_session_v1::Error::DuplicateFrame as u32;
    assert_error(peer.roundtrip(&mut harness), "ext_image_copy_capture_session_v1", duplicate);
}

#[test]
fn frame_requests_after_capture_are_protocol_errors() {
    let already_captured = ext_image_copy_capture_frame_v1::Error::AlreadyCaptured as u32;
    type Misuse = fn(&ExtImageCopyCaptureFrameV1, &WlBuffer);
    let misuses: [(&str, Misuse); 3] = [
        ("attach_buffer", |frame, buffer| frame.attach_buffer(buffer)),
        ("damage_buffer", |frame, _| frame.damage_buffer(0, 0, 1, 1)),
        ("capture", |frame, _| frame.capture()),
    ];
    for (request, misuse) in misuses {
        let mut harness = Harness::new();
        let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
        let frame = captured_frame(&mut harness, &mut peer, &session);
        let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
        misuse(&frame, &buffer);
        let result = peer.roundtrip(&mut harness);
        assert!(result.is_err(), "{request} after capture");
        assert_error(result, "ext_image_copy_capture_frame_v1", already_captured);
    }

    // Also when the capture failed at once (on a stopped session).
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    harness.state.capture.stop_all();
    let frame = captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Stopped)]);
    frame.capture();
    assert_error(peer.roundtrip(&mut harness), "ext_image_copy_capture_frame_v1", already_captured);
}

#[test]
fn invalid_damage_is_a_protocol_error() {
    let invalid_damage = ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage as u32;
    for (x, y, width, height) in [(-1, 0, 10, 10), (0, -1, 10, 10), (0, 0, 0, 10), (0, 0, 10, -5)] {
        let mut harness = Harness::new();
        let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
        let frame = session.create_frame(&peer.qh, ());
        // Damage beyond the buffer is fine (it is clipped).
        frame.damage_buffer(1000, 1000, 5000, 5000);
        peer.sync(&mut harness);
        frame.damage_buffer(x, y, width, height);
        assert_error(peer.roundtrip(&mut harness), "ext_image_copy_capture_frame_v1", invalid_damage);
    }
}

#[test]
fn capture_without_a_buffer_is_a_protocol_error() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let frame = session.create_frame(&peer.qh, ());
    frame.damage_buffer(0, 0, 10, 10);
    frame.capture();
    let no_buffer = ext_image_copy_capture_frame_v1::Error::NoBuffer as u32;
    assert_error(peer.roundtrip(&mut harness), "ext_image_copy_capture_frame_v1", no_buffer);
}

/*
 * Stopped sessions
 */

#[test]
fn a_session_on_a_gone_source_is_stopped_at_once() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);

    // An output the compositor no longer shows (it may still be alive elsewhere).
    let source = peer.output_source(&mut harness);
    harness.state.shown.clear();
    let session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&session), [Event::Stopped], "stopped, and never constraints");

    // Frames can still be created on it; their capture fails.
    let frame = captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Stopped)]);
    assert!(harness.state.pending.is_empty());
    assert_eq!(harness.state.capture.active_sessions(), 0);
}

#[test]
fn a_session_on_an_invalid_source_is_stopped_at_once() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let toplevel_manager: ExtForeignToplevelImageCaptureSourceManagerV1 = peer.bind(&mut harness, 1);
    let _list: ExtForeignToplevelListV1 = peer.bind(&mut harness, 1);
    let handle = harness.state.toplevels.list_state().new_toplevel::<TestState>("Editor", "org.example.Editor");
    peer.sync(&mut harness);
    let listed = peer.seen.toplevels.pop().expect("the list announced the window");

    // The window closed before the source was made: the source is invalid.
    harness.state.toplevels.list_state().remove_toplevel(&handle);
    peer.sync(&mut harness);
    let source = toplevel_manager.create_source(&listed, &peer.qh, ());
    let session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&session), [Event::Stopped]);
}

#[test]
fn sessions_stop_when_their_source_goes_away() {
    let mut harness = Harness::new();
    let (mut peer, manager, session) = live_session(&mut harness, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);

    // A window session, too.
    let toplevel_manager: ExtForeignToplevelImageCaptureSourceManagerV1 = peer.bind(&mut harness, 1);
    let _list: ExtForeignToplevelListV1 = peer.bind(&mut harness, 1);
    let handle = harness.state.toplevels.list_state().new_toplevel::<TestState>("Editor", "org.example.Editor");
    harness.state.windows.insert(handle.identifier(), window((0, 0, 1280, 800), 1.0));
    peer.sync(&mut harness);
    let listed = peer.seen.toplevels.pop().unwrap();
    let source = toplevel_manager.create_source(&listed, &peer.qh, ());
    let window_session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&window_session)[0], Event::BufferSize(1280, 800));
    assert_eq!(harness.state.capture.active_sessions(), 2);

    // The output is unplugged: stopped, then the pending frame fails.
    harness.state.shown.clear();
    harness.capture_pass();
    peer.receive();
    let events: Vec<Event> = peer.seen.events.iter().map(|(_, event)| event.clone()).collect();
    assert_eq!(events, [Event::Stopped, Event::Failed(FailureReason::Stopped)]);
    peer.seen.events.clear();
    frame.destroy();

    // The window closes.
    harness.state.windows.clear();
    harness.state.toplevels.list_state().remove_toplevel(&handle);
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&window_session), [Event::Stopped]);
    assert_eq!(harness.state.capture.active_sessions(), 0);

    // Stopped for good, even if the output comes back.
    harness.state.shown.push(harness.output.clone());
    harness.capture_pass();
    peer.receive();
    assert!(peer.take(&session).is_empty());
}

#[test]
fn a_frame_outlives_its_session_and_fails_when_captured() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let frame = session.create_frame(&peer.qh, ());
    session.destroy();
    peer.sync(&mut harness);
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    frame.attach_buffer(&buffer);
    frame.capture();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Stopped)]);
}

#[test]
fn a_pending_frame_fails_when_its_session_is_destroyed() {
    let mut harness = Harness::new();
    let (mut peer, manager, session) = live_session(&mut harness, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    // The client destroys the session and waits for the frame before it frees the buffer.
    session.destroy();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Stopped)]);
    assert!(harness.state.capture.pending_frame(id).is_none());

    // One being rendered is delivered.
    let source = peer.output_source(&mut harness);
    let session = peer.session(&manager, &source, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    let in_flight = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);
    session.destroy();
    peer.sync(&mut harness);
    assert!(peer.take(&frame).is_empty());
    harness.state.capture.frame_ready(in_flight, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame).last(), Some(&Event::Ready));
}

#[test]
fn stop_all_stops_every_image_session() {
    let mut harness = Harness::new();
    let (mut peer, manager, first) = live_session(&mut harness, Options::empty());
    let source = peer.output_source(&mut harness);
    let second = peer.session(&manager, &source, Options::PaintCursors);
    peer.sync(&mut harness);
    peer.take(&second);
    assert_eq!(harness.state.capture.active_sessions(), 2);
    let output = CaptureSource::Output(harness.output.downgrade());
    assert!(harness.state.capture.is_capturing(&output));

    harness.state.capture.stop_all();
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&first), [Event::Stopped]);
    assert_eq!(peer.take(&second), [Event::Stopped]);
    assert_eq!(harness.state.capture.active_sessions(), 0);
    assert!(!harness.state.capture.is_capturing(&output));
}

/// An output's blur (contract §5.7) lives exactly as long as something draws its scene: a live
/// session, the mirror's users; no leak across sessions.
#[test]
fn the_blur_of_an_output_ends_with_its_last_session() {
    let mut harness = Harness::new();
    let output = harness.output.clone();
    let blur = || capture_render::OutputBlur::default();

    // Nothing captures the output: a context left over is dropped.
    harness.state.capture.blurs.insert(output.downgrade(), blur());
    harness.state.capture.prune_blurs();
    assert!(harness.state.capture.blurs.is_empty());

    let (_peer, _manager, session) = live_session(&mut harness, Options::empty());
    let id = session_id(&harness, &_peer, &session);
    harness.state.capture.blurs.insert(output.downgrade(), blur());
    harness.state.capture.prune_blurs();
    assert_eq!(harness.state.capture.blurs.len(), 1, "a live session keeps it");

    harness.state.capture.stop_session(id);
    harness.state.capture.prune_blurs();
    assert!(harness.state.capture.blurs.is_empty(), "the stopped session took it along");

    // An output that is gone takes its context too.
    harness.state.capture.blurs.insert(output.downgrade(), blur());
    drop(output);
    harness.state.capture.prune_blurs();
    assert!(harness.state.capture.blurs.is_empty());
}

/// Stopping all sharing holds: a replacement the client had on its way (the portal restarting a
/// capture destroys the session and creates another on the same source object in one flush)
/// opens stopped, and so does a cursor session on that object. A new share, on a new source
/// object, captures.
#[test]
fn stop_all_holds_for_sessions_opened_on_the_same_source_later() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&session).first(), Some(&Event::BufferSize(1920, 1080)));

    harness.state.capture.stop_all();
    // The restart went out before the client heard `stopped`.
    session.destroy();
    let replacement = peer.session(&manager, &source, Options::empty());
    let cursor = peer.cursor_session(&mut harness, &manager, &source);
    let cursor_capture = cursor.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&replacement), [Event::Stopped]);
    assert_eq!(peer.take(&cursor_capture), [Event::Stopped]);
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 0);
    assert_eq!(pointer_at(&mut harness, &mut peer, &cursor, (300.0, 300.0)), []);

    // A new share makes a new source object.
    let fresh = peer.output_source(&mut harness);
    let shared = peer.session(&manager, &fresh, Options::empty());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&shared).first(), Some(&Event::BufferSize(1920, 1080)));
    assert_eq!(harness.state.capture.active_sessions(), 1);
}

/*
 * Buffers that do not match
 */

#[test]
fn shm_buffers_must_match_the_constraints() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let buffers = [
        peer.shm_buffer(&mut harness, 1280, 720, wl_shm::Format::Xrgb8888),
        peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Rgb565),
    ];
    for buffer in buffers {
        let frame = session.create_frame(&peer.qh, ());
        frame.attach_buffer(&buffer);
        frame.capture();
        peer.sync(&mut harness);
        assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::BufferConstraints)]);
        frame.destroy();
    }
    // Every offered format fits.
    let offered = [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888, wl_shm::Format::Xbgr8888, wl_shm::Format::Abgr8888];
    for format in offered {
        let buffer = peer.shm_buffer(&mut harness, 1920, 1080, format);
        let frame = session.create_frame(&peer.qh, ());
        frame.attach_buffer(&buffer);
        frame.capture();
        peer.sync(&mut harness);
        assert!(peer.take(&frame).is_empty(), "{format:?} is pending");
        let (id, _) = harness.last_pending();
        assert!(harness.state.capture.pending_frame(id).is_some());
        frame.destroy();
        peer.sync(&mut harness);
    }
    assert!(harness.state.capture.frames.is_empty(), "destroyed frames are gone");
}

#[test]
fn dmabufs_must_match_the_constraints() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let none = zwp_linux_buffer_params_v1::Flags::empty();
    let cases = [
        // Implicit modifiers are never offered, even for a fourcc and size that fit.
        ((1920, 1080), Fourcc::Argb8888, Modifier::Invalid, none, false),
        ((1920, 1080), Fourcc::Argb8888, NV_BLOCK, none, false),
        ((1920, 1080), Fourcc::Abgr8888, Modifier::Linear, none, false),
        ((1920, 1088), Fourcc::Xrgb8888, NV_BLOCK, none, false),
        ((1920, 1080), Fourcc::Xrgb8888, Modifier::Linear, zwp_linux_buffer_params_v1::Flags::YInvert, false),
        ((1920, 1080), Fourcc::Xrgb8888, NV_BLOCK, none, true),
        ((1920, 1080), Fourcc::Argb8888, Modifier::Linear, none, true),
    ];
    for (size, fourcc, modifier, flags, fits) in cases {
        let buffer = peer.dmabuf_buffer(&mut harness, size, fourcc, modifier, flags);
        let frame = session.create_frame(&peer.qh, ());
        frame.attach_buffer(&buffer);
        frame.capture();
        peer.sync(&mut harness);
        let expected = if fits {
            vec![]
        } else {
            vec![Event::Failed(FailureReason::BufferConstraints)]
        };
        assert_eq!(peer.take(&frame), expected, "{size:?} {fourcc:?} {modifier:?} {flags:?}");
        frame.destroy();
    }

    // A session that offers shm only takes no dma-buf.
    harness.state.render_device = None;
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let shm_only = peer.session(&manager, &source, Options::empty());
    let buffer = peer.dmabuf_buffer(&mut harness, (1920, 1080), Fourcc::Xrgb8888, Modifier::Linear, none);
    let frame = shm_only.create_frame(&peer.qh, ());
    frame.attach_buffer(&buffer);
    frame.capture();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::BufferConstraints)]);
}

#[test]
fn a_destroyed_buffer_is_a_runtime_error() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let buffer = peer.shm_buffer(&mut harness, 1920, 1080, wl_shm::Format::Xrgb8888);
    let frame = session.create_frame(&peer.qh, ());
    frame.attach_buffer(&buffer);
    buffer.destroy();
    frame.capture();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Unknown)]);
}

/*
 * Who sees the manager
 */

#[test]
fn the_manager_is_shown_per_role_and_policy() {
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
            assert_eq!(peer.sees_manager(&mut harness), sees, "{role} under {policy:?}");
        }
    }
}

#[test]
fn clients_that_lose_access_stop_capturing() {
    let mut harness = Harness::new();
    let (mut regular, regular_manager, regular_session) = live_session(&mut harness, Options::empty());
    let mut portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let portal_manager: ExtImageCopyCaptureManagerV1 = portal.bind(&mut harness, 1);
    let source = portal.output_source(&mut harness);
    let portal_session = portal.session(&portal_manager, &source, Options::empty());
    portal.sync(&mut harness);
    portal.take(&portal_session);
    // Made while the regular client still saw the source manager.
    let late_source = regular.output_source(&mut harness);
    regular.sync(&mut harness);
    let changes = harness.state.changes.len();

    // A reload to `clients = "portal"`.
    harness.state.capture.set_policy(CapturePolicy::Portal);
    harness.capture_pass();
    regular.receive();
    portal.receive();
    assert_eq!(regular.take(&regular_session), [Event::Stopped]);
    assert!(portal.take(&portal_session).is_empty(), "the portal captures on");
    assert_eq!(harness.state.changes.len(), changes + 1, "the capture pass reported it");
    assert_eq!(harness.state.capture.active_sessions(), 1);

    // The regular client still has the manager, but a new session stops at once.
    let late = regular.session(&regular_manager, &late_source, Options::empty());
    regular.sync(&mut harness);
    assert_eq!(regular.take(&late), [Event::Stopped]);
}

/*
 * Frames
 */

#[test]
fn a_ready_frame_reports_transform_damage_and_time() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::PaintCursors);
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, urgent) = harness.last_pending();
    assert!(urgent, "the first frame is produced at once");
    let pending = harness.state.capture.pending_frame(id).unwrap();
    assert!(pending.paint_cursors);
    assert_eq!(pending.damage, [rect(0, 0, 1920, 1080)], "the client's damage");

    // The renderer reports little damage, but the first frame always carries all of it.
    let presented = Duration::new((1 << 32) + 5, 123);
    harness.render(id, &[rect(10, 10, 5, 5)], presented);
    peer.receive();
    assert_eq!(
        peer.take(&frame),
        [
            Event::Transform(wl_output::Transform::Normal),
            Event::Damage(0, 0, 1920, 1080),
            Event::PresentationTime(1, 5, 123),
            Event::Ready,
        ]
    );
    frame.destroy();

    // The next one waits for a change, and reports what changed.
    let frame = captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(harness.last_pending(), (id, false));
    harness.render(id, &[rect(10, 10, 5, 5), rect(-5, 1070, 20, 20)], presented);
    peer.receive();
    let events = peer.take(&frame);
    assert_eq!(events[1..3], [Event::Damage(10, 10, 5, 5), Event::Damage(0, 1070, 15, 10)]);
    frame.destroy();

    // The source changed while no frame was pending: the next capture is urgent again.
    harness.state.capture.mark_stale(id);
    captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(harness.last_pending(), (id, true));
}

#[test]
fn damage_of_a_frame_destroyed_in_flight_is_carried_over() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let first = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    harness.render(id, &[], Duration::ZERO);
    first.destroy();

    // The client gives up on a frame while the GPU draws it.
    let cancelled = captured_frame(&mut harness, &mut peer, &session);
    let in_flight = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);
    cancelled.destroy();
    peer.sync(&mut harness);
    // A new frame is allowed although the old one is still being drawn.
    let next = captured_frame(&mut harness, &mut peer, &session);
    harness.state.capture.frame_ready(in_flight, &[rect(0, 0, 100, 100)], Duration::ZERO);
    assert!(!harness.state.capture.frames.contains_key(&in_flight), "dropped once the renderer is done");

    // Its damage is reported with the next frame.
    harness.render(id, &[rect(500, 500, 10, 10), rect(20, 20, 10, 10)], Duration::ZERO);
    peer.receive();
    assert!(peer.take(&cancelled).is_empty());
    assert_eq!(
        peer.take(&next)[1..3],
        [Event::Damage(0, 0, 100, 100), Event::Damage(500, 500, 10, 10)],
        "the carried damage, and the new damage it does not cover"
    );
}

#[test]
fn a_frame_destroyed_in_flight_makes_its_session_start_over() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let first = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    harness.render(id, &[], Duration::ZERO);
    first.destroy();

    // The renderer draws the next frame, which found something new, and keeps its damage
    // tracking for the session.
    let cancelled = captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(harness.last_pending(), (id, false), "waits for a change");
    let in_flight = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);
    let render = SessionRender::new((1920, 1080).into(), Scale::from(1.0));
    harness.state.capture.renders.insert(id, render);
    assert!(harness.state.capture.delivers(in_flight));

    // The client gives up on it while the GPU draws it: the tracking, which took the change as
    // delivered, goes, and the next frame does not wait for another change.
    cancelled.destroy();
    peer.sync(&mut harness);
    assert!(!harness.state.capture.renders.contains_key(&id), "the next frame is drawn whole");
    assert!(!harness.state.capture.delivers(in_flight), "nothing is written into its buffer");
    captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(harness.last_pending(), (id, true), "the next frame is urgent");
}

/// A solid element, `color` over `rect`, as a scene holds one.
fn solid(rect: Rectangle<i32, Physical>, color: Color32F) -> SkarnRenderElement {
    let element = SolidColorRenderElement::new(Id::new(), rect, CommitCounter::default(), color, Kind::Unspecified);
    SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, &OutputColorState::SDR))
}

/// Waits until the GPU is done with the captures `drawn` holds.
fn wait_for(drawn: impl IntoIterator<Item = Option<(InFlightId, Option<OwnedFd>)>>) {
    for fence in drawn.into_iter().flatten().filter_map(|(_, fence)| fence) {
        let mut fds = [PollFd::new(&fence, PollFlags::IN)];
        poll(&mut fds, None).unwrap();
    }
}

/// On a scene that never changes, a session's first frame is drawn, and destroyed by its client
/// while the GPU draws it. The next frame is still the session's first one to be delivered: it
/// is drawn at once, not when the scene changes.
#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn the_frame_after_one_destroyed_in_flight_is_drawn_on_an_unchanged_scene() {
    let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
    renderer.set_output_color(OutputColorState::SDR);
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let square = solid(Rectangle::new((100, 100).into(), (64, 64).into()), Color32F::new(1.0, 0.0, 0.0, 1.0));
    let scene = Rc::new(CaptureScene::for_test(vec![square], Color32F::new(0.0, 0.0, 1.0, 1.0)));
    let size = (1920, 1080).into();

    let first = captured_frame(&mut harness, &mut peer, &session);
    let (id, urgent) = harness.last_pending();
    assert!(urgent, "the first frame");
    let pending = harness.state.capture.pending_frame(id).unwrap();
    let drawn = capture_render::draw_test_frame(&mut harness.state.capture, &mut renderer, &scene, size, pending);
    assert!(drawn.is_some(), "the first frame is drawn");
    first.destroy();
    peer.sync(&mut harness);

    let next = captured_frame(&mut harness, &mut peer, &session);
    assert_eq!(harness.last_pending(), (id, true));
    let pending = harness.state.capture.pending_frame(id).unwrap();
    let frame = pending.frame;
    let redrawn = capture_render::draw_test_frame(&mut harness.state.capture, &mut renderer, &scene, size, pending);
    assert!(redrawn.is_some(), "drawn although the scene did not change");
    assert!(harness.state.capture.delivers(frame));
    assert!(peer.take(&next).is_empty(), "in flight");
    wait_for([drawn, redrawn]);
}

#[test]
fn only_frames_still_delivered_are_written_into() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    let pending = harness.state.capture.pending_frame(id).unwrap().frame;
    assert!(!harness.state.capture.delivers(pending), "not drawn yet");
    harness.state.capture.frame_in_flight(pending);
    assert!(harness.state.capture.delivers(pending), "being drawn");

    // The output goes away while the GPU draws: the frame failed, and its buffer is the
    // client's again.
    let output = harness.output.clone();
    harness.state.capture.output_removed(&output);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Stopped)]);
    assert!(!harness.state.capture.delivers(pending));
    // The renderer finishing it sends nothing more.
    harness.state.capture.frame_ready(pending, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert!(peer.take(&frame).is_empty());
}

#[test]
fn failures_reach_the_client() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    let pending = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_failed(pending, ServerFailure::Unknown);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::Unknown)]);
    assert!(harness.state.capture.pending_frame(id).is_none());
    // Ending it twice sends nothing more.
    harness.state.capture.frame_ready(pending, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert!(peer.take(&frame).is_empty());
}

#[test]
fn frames_in_flight_end_with_their_session() {
    let mut harness = Harness::new();
    let (mut peer, _manager, session) = live_session(&mut harness, Options::empty());
    let frame = captured_frame(&mut harness, &mut peer, &session);
    let (id, _) = harness.last_pending();
    let in_flight = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);

    // The session stops while the GPU draws: stopped, then the frame fails.
    harness.state.capture.stop_session(id);
    harness.display.flush_clients().unwrap();
    peer.receive();
    let events: Vec<Event> = peer.seen.events.drain(..).map(|(_, event)| event).collect();
    assert_eq!(events, [Event::Stopped, Event::Failed(FailureReason::Stopped)]);

    // The renderer finishing it later sends nothing, and forgets the frame once the client
    // destroyed it.
    harness.state.capture.frame_ready(in_flight, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert!(peer.take(&frame).is_empty());
    frame.destroy();
    peer.sync(&mut harness);
    assert!(harness.state.capture.frames.is_empty());
}

/*
 * Cursor sessions
 */

/// The size of the fake pointer's arrow.
const ARROW_SIZE: (i32, i32) = (24, 24);

/// The fake pointer's arrow: 24 × 24 with its hotspot at (4, 6).
fn arrow() -> CursorImage {
    cursor_image(ARROW_SIZE, (4, 6), 0)
}

/// Image `index` of the compositor's cursor: `size` with its hotspot at `hotspot`.
fn cursor_image(size: (i32, i32), hotspot: (i32, i32), index: usize) -> CursorImage {
    CursorImage {
        size: size.into(),
        hotspot: hotspot.into(),
        key: CursorKey::Named {
            generation: 1,
            index,
            size: size.into(),
        },
    }
}

/// A window whose client area is `area` (x, y, width, height) in the global layout, captured
/// at `scale`.
fn window(area: (i32, i32, i32, i32), scale: f64) -> SourceGeometry {
    let (x, y, width, height) = area;
    let area = Rectangle::new((x, y).into(), (width, height).into());
    SourceGeometry::toplevel(area, scale, super::geometry::MAX_SIDE)
}

/// The constraints batch of a cursor session's capture session whose image is `width` ×
/// `height`: ARGB8888 alone, in shm and in the fake renderer's dma-bufs.
fn cursor_batch(width: u32, height: u32) -> Vec<Event> {
    vec![
        Event::BufferSize(width, height),
        Event::ShmFormat(wl_shm::Format::Argb8888),
        Event::DmabufDevice(DEVICE),
        Event::DmabufFormat(Fourcc::Argb8888, vec![Modifier::Linear]),
        Event::Done,
    ]
}

impl Peer {
    /// A cursor session of the seat's pointer on `source`.
    fn cursor_session(
        &mut self,
        harness: &mut Harness,
        manager: &ExtImageCopyCaptureManagerV1,
        source: &ExtImageCaptureSourceV1,
    ) -> ExtImageCopyCaptureCursorSessionV1 {
        let seat: WlSeat = self.bind(harness, 5);
        let pointer = seat.get_pointer(&self.qh, ());
        manager.create_pointer_cursor_session(source, &pointer, &self.qh, ())
    }

    /// A source for the window `title`, which the fake captures as `geometry`.
    fn window_source(
        &mut self,
        harness: &mut Harness,
        title: &str,
        geometry: SourceGeometry,
    ) -> ExtImageCaptureSourceV1 {
        let toplevel_manager: ExtForeignToplevelImageCaptureSourceManagerV1 = self.bind(harness, 1);
        let _list: ExtForeignToplevelListV1 = self.bind(harness, 1);
        let handle = harness.state.toplevels.list_state().new_toplevel::<TestState>(title, "org.example.App");
        harness.state.windows.insert(handle.identifier(), geometry);
        self.sync(harness);
        let listed = self.seen.toplevels.pop().expect("the list announced the window");
        toplevel_manager.create_source(&listed, &self.qh, ())
    }
}

/// Moves the pointer to `location`, runs the capture pass and returns what `cursor` got.
fn pointer_at(
    harness: &mut Harness,
    peer: &mut Peer,
    cursor: &ExtImageCopyCaptureCursorSessionV1,
    location: (f64, f64),
) -> Vec<Event> {
    harness.state.pointer = location.into();
    harness.capture_pass();
    peer.receive();
    peer.take(cursor)
}

/// A frame of the cursor capture session `session` captured into an ARGB8888 shm buffer of
/// `size`.
fn cursor_frame(
    harness: &mut Harness,
    peer: &mut Peer,
    session: &ExtImageCopyCaptureSessionV1,
    size: (i32, i32),
) -> ExtImageCopyCaptureFrameV1 {
    let buffer = peer.shm_buffer(harness, size.0, size.1, wl_shm::Format::Argb8888);
    let frame = session.create_frame(&peer.qh, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, size.0, size.1);
    frame.capture();
    peer.sync(harness);
    frame
}

/// The pointer over an output: `enter` then `position` when its image comes over the output
/// (from beside it too), a `position` whenever it lands on another pixel while inside, `leave`
/// once no part of the image is over the output, and nothing at all while it is outside.
#[test]
fn a_cursor_session_reports_the_pointer_entering_and_leaving() {
    let mut harness = Harness::new();
    harness.state.pointer = (2500.0, 500.0).into();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let cursor = peer.cursor_session(&mut harness, &manager, &source);
    peer.sync(&mut harness);
    assert!(peer.take(&cursor).is_empty(), "nothing before the capture pass");
    assert_eq!(pointer_at(&mut harness, &mut peer, &cursor, (2500.0, 500.0)), [], "outside");

    let at = |harness: &mut Harness, peer: &mut Peer, x, y| pointer_at(harness, peer, &cursor, (x, y));
    assert_eq!(at(&mut harness, &mut peer, 100.0, 200.0), [Event::Enter, Event::Position(100, 200)]);
    assert_eq!(at(&mut harness, &mut peer, 100.0, 200.0), [], "it did not move");
    assert_eq!(at(&mut harness, &mut peer, 100.4, 199.8), [], "the same pixel");
    assert_eq!(at(&mut harness, &mut peer, 101.0, 200.0), [Event::Position(101, 200)]);
    // The arrow starts 4 pixels left of its hotspot: right of the output it is inside up to
    // x = 1923, where it still covers the output's last column.
    assert_eq!(at(&mut harness, &mut peer, 1923.0, 500.0), [Event::Position(1923, 500)]);
    assert_eq!(at(&mut harness, &mut peer, 1924.0, 500.0), [Event::Leave]);
    assert_eq!(at(&mut harness, &mut peer, 1950.0, 700.0), [], "no position while outside");
    // Back from beside it, with the image reaching in: the position is outside the buffer.
    assert_eq!(at(&mut harness, &mut peer, 1921.0, 500.0), [Event::Enter, Event::Position(1921, 500)]);
    // Above it, 6 pixels of the image hang down into it.
    assert_eq!(at(&mut harness, &mut peer, 500.0, -17.0), [Event::Position(500, -17)]);
    assert_eq!(at(&mut harness, &mut peer, 500.0, -18.0), [Event::Leave]);

    // Cursor sessions are not screen sharing.
    assert!(harness.state.changes.is_empty());
    assert_eq!(harness.state.capture.active_sessions(), 0);
}

/// A hidden pointer is outside every source: `leave`, and nothing while it stays hidden,
/// wherever it moves. Shown again, it enters where it is then.
#[test]
fn a_hidden_pointer_leaves() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let cursor = peer.cursor_session(&mut harness, &manager, &source);
    peer.sync(&mut harness);
    let entered = pointer_at(&mut harness, &mut peer, &cursor, (300.0, 400.0));
    assert_eq!(entered, [Event::Enter, Event::Position(300, 400)]);

    harness.state.cursor = None;
    assert_eq!(pointer_at(&mut harness, &mut peer, &cursor, (300.0, 400.0)), [Event::Leave]);
    assert_eq!(pointer_at(&mut harness, &mut peer, &cursor, (500.0, 500.0)), []);

    harness.state.cursor = Some(arrow());
    let shown = pointer_at(&mut harness, &mut peer, &cursor, (500.0, 500.0));
    assert_eq!(shown, [Event::Enter, Event::Position(500, 500)]);
}

/// Positions are the buffer coordinates of the source, as its image sessions' buffers show it:
/// an output's native pixels at its fractional scale, a window letterboxed into the buffers its
/// sessions have, the all-outputs source at the largest output scale. Each session enters and leaves on
/// its own.
#[test]
fn cursor_positions_are_in_the_buffer_coordinates_of_the_source() {
    let mut harness = Harness::new();
    harness
        .display
        .handle()
        .create_global::<TestState, ServerPortalManager, _>(1, ());
    // DP-1 right of a 1920 × 1080 output at scale 1: 2880 × 1620 pixels at scale 1.5, so also
    // logical 1920 × 1080. The all-outputs source is 3840 × 1080 at scale 1.5.
    let mode = Mode {
        size: (2880, 1620).into(),
        refresh: 60_000,
    };
    let location = Some((1920, 0).into());
    harness
        .output
        .change_current_state(Some(mode), None, Some(OutputScale::Fractional(1.5)), location);
    harness.plug("DP-2", (1920, 1080), (0, 0), 1.0);
    harness.state.pointer = (5000.0, 5000.0).into();

    let mut portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let manager: ExtImageCopyCaptureManagerV1 = portal.bind(&mut harness, 1);
    let portal_manager: SkarnPortalManagerV1 = portal.bind(&mut harness, 1);
    let output_source = portal.output_source(&mut harness);
    // A window at (100, 100), 1000 × 500 at scale 1, still in the 800 × 800 buffers its
    // sessions had before it was resized.
    let boxed = window((100, 100, 1000, 500), 1.0).letterboxed((800, 800).into());
    let window_source = portal.window_source(&mut harness, "Editor", boxed);
    let all_outputs_source = portal_manager.create_all_outputs_source(&portal.qh, ());
    let on_output = portal.cursor_session(&mut harness, &manager, &output_source);
    let on_window = portal.cursor_session(&mut harness, &manager, &window_source);
    let on_all_outputs = portal.cursor_session(&mut harness, &manager, &all_outputs_source);
    portal.sync(&mut harness);
    harness.capture_pass();
    portal.receive();
    assert!(portal.seen.events.is_empty(), "the pointer is over none of them");

    // On DP-1, 100 × 100 logical pixels in: 150 × 150 buffer pixels. Not over the window.
    harness.state.pointer = (2020.0, 100.0).into();
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&on_output), [Event::Enter, Event::Position(150, 150)]);
    assert_eq!(portal.take(&on_all_outputs), [Event::Enter, Event::Position(3030, 150)]);
    assert!(portal.take(&on_window).is_empty());

    // Over the window, halfway across and down: the middle of its fitted content, which is
    // scaled by 0.8 and centred with 200 pixels above and below.
    harness.state.pointer = (600.0, 350.0).into();
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&on_output), [Event::Leave]);
    assert_eq!(portal.take(&on_window), [Event::Enter, Event::Position(400, 400)]);
    assert_eq!(portal.take(&on_all_outputs), [Event::Position(900, 525)]);
    // Its top-left corner is at the top of the fitted content.
    harness.state.pointer = (100.0, 100.0).into();
    harness.capture_pass();
    portal.receive();
    assert_eq!(portal.take(&on_window), [Event::Position(0, 200)]);
}

/// A capture session hands out the pointer's image at its size, in ARGB8888 only. Its frames
/// come with the hotspot, sent right before `ready` whenever the client does not know it yet;
/// one that became ready while the pointer was outside has it sent with the next `enter`. A new
/// image size is a new constraints batch; a hidden pointer keeps the size.
#[test]
fn cursor_frames_come_with_their_hotspot() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let cursor = peer.cursor_session(&mut harness, &manager, &source);
    let session = cursor.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&session), cursor_batch(24, 24));
    let id = session_id(&harness, &peer, &session);
    assert_eq!(
        pointer_at(&mut harness, &mut peer, &cursor, (100.0, 100.0)),
        [Event::Enter, Event::Position(100, 100)]
    );
    let events = |peer: &mut Peer| -> Vec<Event> { peer.seen.events.drain(..).map(|(_, event)| event).collect() };

    // The first frame is urgent; its hotspot comes right before `ready`.
    let frame = cursor_frame(&mut harness, &mut peer, &session, ARROW_SIZE);
    assert_eq!(harness.last_pending(), (id, true));
    harness.render(id, &[], Duration::from_millis(16));
    peer.receive();
    assert_eq!(
        events(&mut peer),
        [
            Event::Hotspot(4, 6),
            Event::Transform(wl_output::Transform::Normal),
            Event::Damage(0, 0, 24, 24),
            Event::PresentationTime(0, 0, 16_000_000),
            Event::Ready,
        ]
    );
    frame.destroy();

    // The same image again (it moved back after a change): no hotspot.
    let frame = cursor_frame(&mut harness, &mut peer, &session, ARROW_SIZE);
    assert_eq!(harness.last_pending(), (id, false), "the next one waits for a new image");
    harness.render(id, &[rect(0, 0, 24, 24)], Duration::from_millis(32));
    peer.receive();
    assert_eq!(events(&mut peer).last(), Some(&Event::Ready));
    frame.destroy();

    // An animation step with the hotspot elsewhere.
    harness.state.cursor = Some(cursor_image(ARROW_SIZE, (12, 12), 1));
    harness.capture_pass();
    let frame = cursor_frame(&mut harness, &mut peer, &session, ARROW_SIZE);
    harness.render(id, &[rect(0, 0, 24, 24)], Duration::from_millis(48));
    peer.receive();
    let got = events(&mut peer);
    assert_eq!((got.first(), got.last()), (Some(&Event::Hotspot(12, 12)), Some(&Event::Ready)));
    frame.destroy();

    // The arrow again, drawn while the pointer is inside, ready once it left: the hotspot
    // waits for the next `enter`.
    harness.state.cursor = Some(arrow());
    harness.capture_pass();
    let frame = cursor_frame(&mut harness, &mut peer, &session, ARROW_SIZE);
    let in_flight = harness.state.capture.pending_frame(id).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);
    assert_eq!(pointer_at(&mut harness, &mut peer, &cursor, (3000.0, 100.0)), [Event::Leave]);
    harness.state.capture.frame_ready(in_flight, &[rect(0, 0, 24, 24)], Duration::from_millis(64));
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert!(peer.take(&cursor).is_empty(), "no hotspot while outside");
    assert_eq!(peer.take(&frame).last(), Some(&Event::Ready));
    frame.destroy();
    assert_eq!(
        pointer_at(&mut harness, &mut peer, &cursor, (100.0, 100.0)),
        [Event::Enter, Event::Position(100, 100), Event::Hotspot(4, 6)]
    );

    // A larger image: new constraints, and the frame waiting in a buffer of the old size fails.
    let frame = cursor_frame(&mut harness, &mut peer, &session, ARROW_SIZE);
    harness.state.cursor = Some(cursor_image((32, 32), (0, 0), 2));
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&session), cursor_batch(32, 32));
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::BufferConstraints)]);
    frame.destroy();

    // Hidden: the size stays. A buffer without alpha never fits.
    harness.state.cursor = None;
    harness.capture_pass();
    peer.receive();
    assert!(peer.take(&session).is_empty());
    assert_eq!(peer.take(&cursor), [Event::Leave]);
    let opaque = peer.shm_buffer(&mut harness, 32, 32, wl_shm::Format::Xrgb8888);
    let frame = session.create_frame(&peer.qh, ());
    frame.attach_buffer(&opaque);
    frame.capture();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::Failed(FailureReason::BufferConstraints)]);
}

/// A cursor session ends for good, with `leave`, when its source goes away and when its client
/// may no longer capture, and its capture session stops with it; so does every one when all
/// sharing stops. One on an invalid source never reports, and its capture session stops at
/// once. Destroying a cursor session stops its capture session. A second capture session is a
/// protocol error.
#[test]
fn cursor_sessions_end_for_good() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);

    // The output goes away, and comes back.
    let unplugged = peer.cursor_session(&mut harness, &manager, &source);
    let unplugged_session = unplugged.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&unplugged_session), cursor_batch(24, 24));
    assert_eq!(
        pointer_at(&mut harness, &mut peer, &unplugged, (100.0, 100.0)),
        [Event::Enter, Event::Position(100, 100)]
    );
    harness.state.shown.clear();
    assert_eq!(pointer_at(&mut harness, &mut peer, &unplugged, (100.0, 100.0)), [Event::Leave]);
    assert_eq!(peer.take(&unplugged_session), [Event::Stopped]);
    harness.state.shown.push(harness.output.clone());
    assert_eq!(pointer_at(&mut harness, &mut peer, &unplugged, (200.0, 100.0)), []);
    assert!(peer.take(&unplugged_session).is_empty());

    // An invalid source: a window that closed before its source was made.
    let toplevel_manager: ExtForeignToplevelImageCaptureSourceManagerV1 = peer.bind(&mut harness, 1);
    let _list: ExtForeignToplevelListV1 = peer.bind(&mut harness, 1);
    let handle = harness.state.toplevels.list_state().new_toplevel::<TestState>("Editor", "org.example.Editor");
    peer.sync(&mut harness);
    let listed = peer.seen.toplevels.pop().unwrap();
    harness.state.toplevels.list_state().remove_toplevel(&handle);
    peer.sync(&mut harness);
    let invalid_source = toplevel_manager.create_source(&listed, &peer.qh, ());
    let invalid = peer.cursor_session(&mut harness, &manager, &invalid_source);
    let invalid_session = invalid.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&invalid_session), [Event::Stopped]);
    assert_eq!(pointer_at(&mut harness, &mut peer, &invalid, (100.0, 100.0)), []);

    // Destroying a cursor session stops its capture session.
    let destroyed = peer.cursor_session(&mut harness, &manager, &source);
    let orphan = destroyed.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&orphan), cursor_batch(24, 24));
    destroyed.destroy();
    peer.sync(&mut harness);
    assert_eq!(peer.take(&orphan), [Event::Stopped]);

    // A reload to `clients = "portal"`: the regular client's cursor sessions end, the portal's
    // report on.
    let revoked = peer.cursor_session(&mut harness, &manager, &source);
    let revoked_session = revoked.get_capture_session(&peer.qh, ());
    peer.sync(&mut harness);
    peer.take(&revoked_session);
    let mut portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let portal_manager: ExtImageCopyCaptureManagerV1 = portal.bind(&mut harness, 1);
    let portal_source = portal.output_source(&mut harness);
    let kept = portal.cursor_session(&mut harness, &portal_manager, &portal_source);
    let kept_session = kept.get_capture_session(&portal.qh, ());
    portal.sync(&mut harness);
    portal.take(&kept_session);
    assert_eq!(
        pointer_at(&mut harness, &mut peer, &revoked, (300.0, 300.0)),
        [Event::Enter, Event::Position(300, 300)]
    );
    portal.receive();
    assert_eq!(portal.take(&kept), [Event::Enter, Event::Position(300, 300)]);
    harness.state.capture.set_policy(CapturePolicy::Portal);
    assert_eq!(pointer_at(&mut harness, &mut peer, &revoked, (310.0, 300.0)), [Event::Leave]);
    assert_eq!(peer.take(&revoked_session), [Event::Stopped]);
    portal.receive();
    assert_eq!(portal.take(&kept), [Event::Position(310, 300)]);
    // A cursor session made now never reports.
    let late = peer.cursor_session(&mut harness, &manager, &source);
    assert_eq!(pointer_at(&mut harness, &mut peer, &late, (320.0, 300.0)), []);
    portal.receive();
    assert_eq!(portal.take(&kept), [Event::Position(320, 300)]);

    // All sharing stops: the portal's ends too.
    harness.state.capture.stop_all();
    harness.display.flush_clients().unwrap();
    portal.receive();
    assert_eq!(portal.take(&kept_session), [Event::Stopped]);
    assert_eq!(portal.take(&kept), [Event::Leave]);
    harness.state.pointer = (330.0, 300.0).into();
    harness.capture_pass();
    portal.receive();
    assert!(portal.take(&kept).is_empty(), "for good");

    // A second capture session.
    unplugged.get_capture_session(&peer.qh, ());
    let duplicate = ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession as u32;
    assert_error(peer.roundtrip(&mut harness), "ext_image_copy_capture_cursor_session_v1", duplicate);
}

/*
 * The handler hears of session changes
 */

/// The capture pass tells the handler, once per turn, whatever changed since it last did:
/// sessions created, stopped (at once, or later) and destroyed, a disconnect's all at once.
#[test]
fn the_handler_hears_of_created_stopped_and_destroyed_sessions() {
    let mut harness = Harness::new();
    let (mut peer, manager, session) = live_session(&mut harness, Options::empty());
    assert!(harness.state.changes.is_empty(), "not inside the request");
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1], "created");

    let id = session_id(&harness, &peer, &session);
    harness.state.capture.update_constraints(id, None);
    assert_eq!(harness.state.changes, [1], "stops wait for the capture pass");
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1, 0], "stopped");
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1, 0], "once");

    session.destroy();
    peer.sync(&mut harness);
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1, 0, 0], "destroyed");

    // A session stopped at once is created all the same.
    harness.state.shown.clear();
    let source = peer.output_source(&mut harness);
    peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1, 0, 0, 0]);

    // A disconnect destroys what the client had.
    harness.state.shown.push(harness.output.clone());
    let source = peer.output_source(&mut harness);
    peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1, 0, 0, 0, 1]);
    peer.disconnect();
    harness.dispatch();
    harness.capture_pass();
    assert_eq!(harness.state.capture.sessions().count(), 0);
    assert_eq!(harness.state.changes, [1, 0, 0, 0, 1, 0], "once for both");
}

/// A client that replaces a session, destroying it and creating another on the same source in
/// one flush as the portal does when it restarts a capture (for every size a shared window
/// takes while it is resized), shares the screen throughout: the handler never hears of a
/// moment without a session, which would take the sharing indicator down and make it wait its
/// delay again.
#[test]
fn a_session_replaced_in_one_flush_is_no_break() {
    let mut harness = Harness::new();
    let mut peer = harness.connect(ClientState::default());
    let manager: ExtImageCopyCaptureManagerV1 = peer.bind(&mut harness, 1);
    let source = peer.output_source(&mut harness);
    let session = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    harness.capture_pass();
    assert_eq!(harness.state.changes, [1]);

    session.destroy();
    let replacement = peer.session(&manager, &source, Options::empty());
    peer.sync(&mut harness);
    harness.capture_pass();
    assert_eq!(peer.take(&replacement).first(), Some(&Event::BufferSize(1920, 1080)));
    assert_eq!(harness.state.changes, [1, 1], "never none");
}

/*
 * The toplevel list
 */

/// An event carries at most 4096 bytes; a title of 4084 is the first one past that. A list
/// client the compositor sent a longer one to would be disconnected, and so would every client
/// binding the list later, which gets every title again.
#[test]
fn long_titles_and_app_ids_disconnect_no_list_client() {
    let mut harness = Harness::new();
    let mut bound = harness.connect(ClientState::default());
    let _list: ExtForeignToplevelListV1 = bound.bind(&mut harness, 1);
    bound.sync(&mut harness);

    // X11 windows, whose title and class have no such limit: one just past it, one far past it
    // in three-byte characters (clipped where the last whole one ends).
    let near = TestWindow::new(&"t".repeat(4084), &"c".repeat(4084));
    let euros = format!("xy{}", "€".repeat(1666));
    assert_eq!(euros.len(), 5000);
    let far = TestWindow::new(&euros, &"c".repeat(5000));
    harness.state.toplevels.sync([&near, &far]);
    bound.sync(&mut harness);
    assert!(bound.connected(&mut harness), "the bound client stays connected");
    assert_eq!(bound.seen.toplevels.len(), 2);
    let lengths = |peer: &Peer, what| peer.toplevel_texts(what).iter().map(|text| text.len()).collect::<Vec<_>>();
    assert_eq!(lengths(&bound, "title"), [MAX_TEXT, 1022]);
    assert_eq!(lengths(&bound, "app_id"), [MAX_TEXT, MAX_TEXT]);
    assert!(euros.starts_with(bound.toplevel_texts("title")[1]));

    // A window retitled past the limit.
    bound.seen.toplevel_texts.clear();
    let retitled = "r".repeat(4084);
    near.set_title(&retitled);
    harness.state.toplevels.sync([&near, &far]);
    bound.sync(&mut harness);
    assert!(bound.connected(&mut harness));
    assert_eq!(bound.toplevel_texts("title"), [&retitled[..MAX_TEXT]]);

    // A client that binds later gets every title and app id again.
    let mut later = harness.connect(ClientState::default());
    let _list: ExtForeignToplevelListV1 = later.bind(&mut harness, 1);
    later.sync(&mut harness);
    assert!(later.connected(&mut harness), "the later client stays connected");
    assert_eq!(later.seen.toplevels.len(), 2);
    assert_eq!(lengths(&later, "title"), [MAX_TEXT, 1022]);
    assert_eq!(lengths(&later, "app_id"), [MAX_TEXT, MAX_TEXT]);
    bound.sync(&mut harness);
    assert!(bound.connected(&mut harness));
}

/*
 * Export sessions
 */

// The session machinery first, with sessions and frames made as the protocol module makes them
// and a fake frame object that records what it is sent; the protocol itself after that.

/// An event sent to a hyprland export frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportEvent {
    Flags(u32),
    Damage(u32, u32, u32, u32),
    Ready(u32, u32, u32),
    Failed,
}

/// A hyprland export frame that records its events.
#[derive(Clone, Debug, Default)]
struct FakeExportFrame {
    events: Rc<RefCell<Vec<ExportEvent>>>,
}

impl FakeExportFrame {
    fn events(&self) -> Vec<ExportEvent> {
        self.events.borrow().clone()
    }
}

impl ExportFrame for FakeExportFrame {
    fn is_alive(&self) -> bool {
        true
    }

    fn flags(&self, flags: u32) {
        self.events.borrow_mut().push(ExportEvent::Flags(flags));
    }

    fn damage(&self, x: u32, y: u32, width: u32, height: u32) {
        self.events.borrow_mut().push(ExportEvent::Damage(x, y, width, height));
    }

    fn ready(&self, tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) {
        self.events.borrow_mut().push(ExportEvent::Ready(tv_sec_hi, tv_sec_lo, tv_nsec));
    }

    fn failed(&self) {
        self.events.borrow_mut().push(ExportEvent::Failed);
    }
}

/// Adds an export session of `client` on a window, with buffer constraints of `size`, that
/// lights the sharing indicator when `counts_as_sharing`.
fn add_export_session(
    capture: &mut CaptureState,
    client: &Client,
    counts_as_sharing: bool,
    size: (i32, i32),
) -> SessionId {
    let id = SessionId(capture.next_id());
    let source = CaptureSource::Toplevel("0123456789abcdefghijABCDEFGHIJ01".into());
    let kind = SessionKind::Image { paint_cursors: false };
    let session = Session::export(id, ServerObjectId::null(), client.clone(), source, kind, counts_as_sharing);
    capture.add_session(session, Some(Constraints::image(size.into(), None)));
    id
}

/// Adds an export frame to `session`, captured with its session's constraints and waiting for
/// the renderer.
fn add_pending_export_frame(capture: &mut CaptureState, session: SessionId) -> (FrameId, FakeExportFrame) {
    let fake = FakeExportFrame::default();
    let constraints = capture.sessions[&session].constraints.clone().unwrap();
    let mut record = FrameRecord::export(Box::new(fake.clone()), session, constraints.clone());
    // What `capture` does with a buffer that matches (the fake has no client to make one).
    record.size = constraints.size;
    record.state = FrameState::Pending;
    let frame = FrameId(capture.next_id());
    assert!(capture.add_frame(frame, record));
    (frame, fake)
}

#[test]
fn previews_do_not_count_as_sharing() {
    let mut harness = Harness::new();
    let client = harness.connect(ClientState::default()).client;
    let capture = &mut harness.state.capture;
    let preview = add_export_session(capture, &client, false, (64, 32));
    assert!(capture.has_live_sessions(), "the capture pass draws it");
    assert_eq!(capture.active_sessions(), 0);
    assert!(!capture.take_sessions_changed(), "a preview is no news to the indicator");

    // Stopping and removing it is no news either.
    capture.stop_session(preview);
    assert_eq!(capture.active_sessions(), 0);
    assert!(!capture.take_sessions_changed());
    capture.remove_session(preview);
    assert!(!capture.take_sessions_changed());

    // Previews that count (`[capture] indicator_previews`) are sharing like any image session.
    let counted = add_export_session(capture, &client, true, (64, 32));
    assert_eq!(capture.active_sessions(), 1);
    assert!(capture.take_sessions_changed());

    // Stopping all sharing stops what the indicator showed, and leaves the other previews be.
    let preview = add_export_session(capture, &client, false, (64, 32));
    assert!(!capture.take_sessions_changed());
    capture.stop_all();
    assert!(capture.sessions[&counted].stopped);
    assert!(!capture.sessions[&preview].stopped, "a preview the indicator does not show goes on");
    assert_eq!(capture.active_sessions(), 0);
    assert!(capture.take_sessions_changed());
}

#[test]
fn new_constraints_neither_reach_nor_fail_an_export_frame() {
    let mut harness = Harness::new();
    let client = harness.connect(ClientState::default()).client;
    let capture = &mut harness.state.capture;
    let session = add_export_session(capture, &client, false, (64, 32));
    let (frame, fake) = add_pending_export_frame(capture, session);

    // The window was resized: the frame is still drawn, letterboxed into its buffer.
    let resized = Constraints::image((80, 40).into(), None);
    capture.update_constraints(session, Some(resized.clone()));
    assert_eq!(fake.events(), [], "an export session sends nothing, and fails nothing");
    assert_eq!(capture.frames[&frame].state, FrameState::Pending);
    assert_eq!(capture.frames[&frame].size, (64, 32).into(), "the frame keeps its buffer's size");
    assert_eq!(capture.sessions[&session].constraints, Some(resized), "kept for the next frame");
    assert!(!capture.sessions[&session].stopped);
}

#[test]
fn a_stopped_export_session_fails_its_frames() {
    let mut harness = Harness::new();
    let client = harness.connect(ClientState::default()).client;
    let capture = &mut harness.state.capture;
    let session = add_export_session(capture, &client, false, (64, 32));
    let (frame, fake) = add_pending_export_frame(capture, session);

    // Its window closed (no constraints any more): there is no `stopped` to send.
    capture.update_constraints(session, None);
    assert_eq!(fake.events(), [ExportEvent::Failed]);
    assert_eq!(capture.frames[&frame].state, FrameState::Finished);
    assert!(capture.sessions[&session].stopped);
    assert!(!capture.take_sessions_changed(), "the preview did not count");
    // Once only.
    capture.stop_session(session);
    assert_eq!(fake.events(), [ExportEvent::Failed]);
}

#[test]
fn export_frames_are_ready_with_their_damage_unless_they_ignore_it() {
    let mut harness = Harness::new();
    let client = harness.connect(ClientState::default()).client;
    let capture = &mut harness.state.capture;
    let session = add_export_session(capture, &client, true, (64, 32));
    let presented = Duration::new((7 << 32) | 5, 250);
    let ready = ExportEvent::Ready(7, 5, 250);

    // The first frame of a session is damaged whole.
    let (frame, fake) = add_pending_export_frame(capture, session);
    capture.frame_in_flight(frame);
    capture.frame_ready(frame, &[rect(0, 0, 8, 8)], presented);
    assert_eq!(fake.events(), [ExportEvent::Flags(0), ExportEvent::Damage(0, 0, 64, 32), ready]);
    capture.remove_frame(frame);

    let (frame, fake) = add_pending_export_frame(capture, session);
    capture.frame_in_flight(frame);
    capture.frame_ready(frame, &[rect(8, 4, 16, 8)], presented);
    assert_eq!(fake.events(), [ExportEvent::Flags(0), ExportEvent::Damage(8, 4, 16, 8), ready]);
    capture.remove_frame(frame);

    // `ignore_damage`: no damage before `ready`.
    let (frame, fake) = add_pending_export_frame(capture, session);
    capture.frames.get_mut(&frame).unwrap().ignore_damage = true;
    capture.frame_in_flight(frame);
    capture.frame_ready(frame, &[rect(8, 4, 16, 8)], presented);
    assert_eq!(fake.events(), [ExportEvent::Flags(0), ready]);
    assert_eq!(capture.sessions[&session].delivered, 3);
}

#[test]
fn export_sessions_of_clients_that_lose_access_stop() {
    let mut harness = Harness::new();
    let regular = harness.connect(ClientState::default()).client;
    let portal = harness.connect(ClientState::with_role(ClientRole::Portal)).client;
    let capture = &mut harness.state.capture;
    let revoked = add_export_session(capture, &regular, false, (64, 32));
    let (_, fake) = add_pending_export_frame(capture, revoked);
    let kept = add_export_session(capture, &portal, false, (64, 32));

    capture.set_policy(CapturePolicy::Portal);
    assert!(capture.sessions[&revoked].stopped);
    assert_eq!(fake.events(), [ExportEvent::Failed]);
    assert!(!capture.sessions[&kept].stopped, "the portal captures on");
}

/*
 * hyprland-toplevel-export-v1
 */

/// The window the export tests capture, by its identifier.
const EXPORTED: &str = "0123456789abcdefghijABCDEFGHIJ01";

const EXPORT_MANAGER: &str = "hyprland_toplevel_export_manager_v1";
const EXPORT_FRAME: &str = "hyprland_toplevel_export_frame_v1";

impl Harness {
    /// Lists the windows of [`TestState::windows`] in wlr-foreign-toplevel management: new ones
    /// get handles, the handles of gone ones `closed`.
    fn list_windows(&mut self) {
        let mut identifiers: Vec<String> = self.state.windows.keys().cloned().collect();
        identifiers.sort();
        let views: Vec<ToplevelView> = identifiers
            .into_iter()
            .enumerate()
            .map(|(serial, identifier)| ToplevelView {
                identifier: ToplevelId::from(identifier.as_str()),
                listing_serial: serial as u64,
                title: identifier,
                app_id: "org.example.App".into(),
                maximized: false,
                minimized: false,
                activated: false,
                fullscreen: false,
                outputs: Vec::new(),
                parent: None,
            })
            .collect();
        self.state.ftm.update::<TestState>(&views, |_, _| Vec::new());
        self.display.flush_clients().unwrap();
    }
}

/// A client with `data` (its role), an export manager and the wlr handle of the window
/// [`EXPORTED`], which the fake captures as `geometry`.
fn export_client_with(
    harness: &mut Harness,
    data: impl ClientData + 'static,
    geometry: SourceGeometry,
) -> (Peer, HyprlandToplevelExportManagerV1, ZwlrForeignToplevelHandleV1) {
    harness.state.windows.insert(EXPORTED.into(), geometry);
    let mut peer = harness.connect(data);
    let _wlr: ZwlrForeignToplevelManagerV1 = peer.bind(harness, 3);
    let manager: HyprlandToplevelExportManagerV1 = peer.bind(harness, 2);
    peer.sync(harness);
    harness.list_windows();
    peer.sync(harness);
    let handle = peer.seen.wlr_toplevels.last().cloned().expect("the window has a handle");
    (peer, manager, handle)
}

/// [`export_client_with`] for a regular client.
fn export_client(
    harness: &mut Harness,
    geometry: SourceGeometry,
) -> (Peer, HyprlandToplevelExportManagerV1, ZwlrForeignToplevelHandleV1) {
    export_client_with(harness, ClientState::default(), geometry)
}

/// The constraints of an export frame of a `width` × `height` window: the four shm formats,
/// then the fake renderer's dma-buf fourccs (`dmabuf`), then `buffer_done`.
fn export_batch(width: u32, height: u32, dmabuf: bool) -> Vec<Event> {
    let mut batch: Vec<Event> =
        [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888, wl_shm::Format::Xbgr8888, wl_shm::Format::Abgr8888]
            .into_iter()
            .map(|format| Event::ExportBuffer(format, width, height, width * 4))
            .collect();
    if dmabuf {
        batch.push(Event::ExportDmabuf(Fourcc::Xrgb8888, width, height));
        batch.push(Event::ExportDmabuf(Fourcc::Argb8888, width, height));
    }
    batch.push(Event::BufferDone);
    batch
}

impl Peer {
    /// A frame of the window `handle` names, with the pointer when `overlay_cursor` is 1.
    fn export_frame(
        &mut self,
        harness: &mut Harness,
        manager: &HyprlandToplevelExportManagerV1,
        handle: &ZwlrForeignToplevelHandleV1,
        overlay_cursor: i32,
    ) -> HyprlandToplevelExportFrameV1 {
        let frame = manager.capture_toplevel_with_wlr_toplevel_handle(overlay_cursor, handle, &self.qh, ());
        self.sync(harness);
        frame
    }
}

#[test]
fn an_export_frame_offers_the_window_in_shm_and_dmabuf() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 1);
    assert_eq!(peer.take(&frame), export_batch(64, 32, true));
    let (id, session) =
        harness.state.capture.sessions().next().map(|session| (session.id, session)).expect("a stream was opened");
    assert!(session.is_export());
    assert_eq!(session.kind, SessionKind::Image { paint_cursors: true });
    assert_eq!(session.source, CaptureSource::Toplevel(EXPORTED.into()));
    assert_eq!(harness.state.capture.active_sessions(), 0, "a preview is not sharing");
    assert!(!harness.state.capture.is_captured(EXPORTED));

    // Without a renderer: shm only.
    harness.state.render_device = None;
    let shm_only = peer.export_frame(&mut harness, &manager, &handle, 1);
    assert_eq!(peer.take(&shm_only), export_batch(64, 32, false));
    assert!(harness.state.capture.session(id).is_some());
}

#[test]
fn export_frames_of_gone_windows_and_hyprland_addresses_fail_at_once() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));

    // Version 1's request names a Hyprland window address, which Skarn has none of.
    let legacy = manager.capture_toplevel(0, 0xd161_e7b0, &peer.qh, ());
    peer.sync(&mut harness);
    assert_eq!(peer.take(&legacy), [Event::ExportFailed]);

    // The window is no longer listed, and its handle not told yet.
    harness.state.windows.clear();
    let unlisted = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&unlisted), [Event::ExportFailed]);

    // The handle was told `closed`: it is inert.
    harness.list_windows();
    let closed = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&closed), [Event::ExportFailed]);
    assert!(harness.state.capture.sessions().next().is_none(), "no stream was opened");

    // Copying into a failed frame does nothing.
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    closed.copy(&buffer, 1);
    peer.sync(&mut harness);
    assert!(peer.take(&closed).is_empty());
}

#[test]
fn a_client_that_may_not_capture_gets_failed_frames() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer, 1);
    peer.sync(&mut harness);
    peer.take(&frame);

    // A reload to `clients = "portal"`: the pending frame fails, and so does the next one.
    harness.state.capture.set_policy(CapturePolicy::Portal);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);
    let next = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&next), [Event::ExportFailed]);
}

#[test]
fn the_export_manager_is_shown_per_role_and_policy() {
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
            let listed = peer.seen.globals.iter().find(|(_, name, _)| name == EXPORT_MANAGER);
            assert_eq!(listed.is_some(), sees, "{role} under {policy:?}");
            if let Some((_, _, version)) = listed {
                assert_eq!(*version, 2);
            }
        }
    }
}

#[test]
fn copies_into_buffers_the_frame_did_not_offer_are_protocol_errors() {
    let mut harness = Harness::new();

    // The wrong size.
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    let small = peer.shm_buffer(&mut harness, 32, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&small, 0);
    assert_error(peer.roundtrip(&mut harness), EXPORT_FRAME, 1);

    // A dma-buf fourcc the frame did not offer.
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    let flags = zwp_linux_buffer_params_v1::Flags::empty();
    let abgr = peer.dmabuf_buffer(&mut harness, (64, 32), Fourcc::Abgr8888, Modifier::Linear, flags);
    frame.copy(&abgr, 0);
    assert_error(peer.roundtrip(&mut harness), EXPORT_FRAME, 1);

    // An offered fourcc with a modifier the renderer does not render into: the protocol names
    // no modifiers, so the frame fails instead.
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&frame);
    let implicit = peer.dmabuf_buffer(&mut harness, (64, 32), Fourcc::Xrgb8888, Modifier::Invalid, flags);
    frame.copy(&implicit, 0);
    peer.sync(&mut harness);
    assert_eq!(peer.take(&frame), [Event::ExportFailed]);

    // A second copy.
    let again = peer.export_frame(&mut harness, &manager, &handle, 0);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    again.copy(&buffer, 1);
    peer.sync(&mut harness);
    again.copy(&buffer, 1);
    assert_error(peer.roundtrip(&mut harness), EXPORT_FRAME, 0);
}

#[test]
fn a_first_copy_is_urgent_and_damage_is_sent_only_when_asked_for() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);

    // Quickshell's first copy ignores damage: it is drawn at once.
    let first = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&first);
    first.copy(&buffer, 1);
    peer.sync(&mut harness);
    let (stream, urgent) = harness.last_pending();
    assert!(urgent);
    assert!(harness.state.capture.frames.values().any(|record| record.ignore_damage));
    harness.render(stream, &[rect(0, 0, 8, 8)], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&first), [Event::Flags(0), Event::ExportReady], "no damage");
    first.destroy();

    // Its next copies want damage: they wait for the window to change, and get it.
    let next = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&next), export_batch(64, 32, true), "each frame gets the constraints");
    next.copy(&buffer, 0);
    peer.sync(&mut harness);
    assert_eq!(harness.last_pending(), (stream, false), "the same stream, waiting for a change");
    harness.render(stream, &[rect(8, 4, 16, 8)], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&next), [Event::Flags(0), Event::ExportDamage(8, 4, 16, 8), Event::ExportReady]);
    // Not destroyed: the stream takes the next frame all the same.

    // A copy that ignores damage again (a new preview of the same window) is drawn whole at
    // once, even if the window has not changed since the stream's last frame.
    let render = SessionRender::new((64, 32).into(), Scale::from(1.0));
    harness.state.capture.renders.insert(stream, render);
    let again = peer.export_frame(&mut harness, &manager, &handle, 0);
    again.copy(&buffer, 1);
    peer.sync(&mut harness);
    assert_eq!(harness.last_pending(), (stream, true));
    assert!(!harness.state.capture.renders.contains_key(&stream), "its damage tracking starts over");
}

#[test]
fn two_concurrent_frames_of_one_stream_both_complete() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let first = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&first);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    first.copy(&buffer, 1);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();

    // Asked for while the first is pending: a session of its own.
    let second = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&second), export_batch(64, 32, true));
    let other = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Argb8888);
    second.copy(&other, 1);
    peer.sync(&mut harness);
    let (throwaway, urgent) = harness.last_pending();
    assert!(urgent);
    assert_ne!(throwaway, stream);

    harness.render(throwaway, &[], Duration::ZERO);
    harness.render(stream, &[], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&second), [Event::Flags(0), Event::ExportReady]);
    assert_eq!(peer.take(&first), [Event::Flags(0), Event::ExportReady]);

    // The throw-away session goes with its frame; the stream stays.
    second.destroy();
    first.destroy();
    peer.sync(&mut harness);
    let sessions: Vec<SessionId> = harness.state.capture.sessions().map(|session| session.id).collect();
    assert_eq!(sessions, [stream]);
}

#[test]
fn destroying_the_manager_removes_its_streams_but_not_its_frames() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer, 1);
    peer.sync(&mut harness);
    peer.take(&frame);
    let (stream, _) = harness.last_pending();
    let in_flight = harness.state.capture.pending_frame(stream).unwrap().frame;
    harness.state.capture.frame_in_flight(in_flight);

    manager.destroy();
    peer.sync(&mut harness);
    assert!(harness.state.capture.sessions().next().is_none(), "the stream is gone");
    // The frame the GPU draws is still delivered.
    harness.state.capture.frame_ready(in_flight, &[], Duration::ZERO);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Flags(0), Event::ExportReady]);
}

#[test]
fn an_idle_stream_is_removed_after_five_seconds() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer, 1);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();

    // A frame that waits (for a minimized window to draw again, say) keeps it, however long.
    let later = Instant::now() + IDLE_STREAM * 3;
    export::refresh(&mut harness.state, later);
    assert!(harness.state.capture.session(stream).is_some());

    harness.render(stream, &[], Duration::ZERO);
    frame.destroy();
    peer.sync(&mut harness);
    export::refresh(&mut harness.state, Instant::now());
    assert!(harness.state.capture.session(stream).is_some(), "not idle for long yet");
    export::refresh(&mut harness.state, later);
    assert!(harness.state.capture.session(stream).is_none(), "idle for five seconds");

    // The next frame opens a new stream.
    let next = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&next), export_batch(64, 32, true));
    let sessions: Vec<SessionId> = harness.state.capture.sessions().map(|session| session.id).collect();
    assert_eq!(sessions.len(), 1);
    assert_ne!(sessions[0], stream);
}

/// A window on a hidden workspace is drawn only while something captures it (01 §3.14): a
/// preview stream of it, which lights no indicator, keeps it captured until it is idle, and its
/// pending frame is drawn and delivered as any window frame; a thumbnail keeps it captured too.
#[test]
fn a_preview_or_a_thumbnail_keeps_a_hidden_window_captured() {
    let mut harness = Harness::new();
    assert!(!harness.state.capture.is_window_captured(EXPORTED));
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&frame);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer, 0);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();
    let capture = &harness.state.capture;
    assert!(capture.is_window_captured(EXPORTED), "a preview captures it");
    assert!(!capture.is_captured(EXPORTED), "though the IPC lists no sharing");
    assert!(!capture.is_window_captured("another window"));

    harness.render(stream, &[rect(0, 0, 64, 32)], Duration::ZERO);
    peer.receive();
    let events = peer.take(&frame);
    assert_eq!(events.last(), Some(&Event::ExportReady), "{events:?}");
    frame.destroy();
    peer.sync(&mut harness);
    export::refresh(&mut harness.state, Instant::now());
    assert!(
        harness.state.capture.is_window_captured(EXPORTED),
        "not idle for long yet"
    );
    export::refresh(&mut harness.state, Instant::now() + IDLE_STREAM * 2);
    assert!(
        !harness.state.capture.is_window_captured(EXPORTED),
        "an idle stream lets it sleep"
    );

    let thumbnail = harness.state.capture.thumbnail_create(super::ThumbnailSpec {
        source: CaptureSource::Toplevel(EXPORTED.into()),
        max_size: (320, 180).into(),
        max_fps: 30,
        paint_cursor: false,
        shield: false,
    });
    assert!(
        harness.state.capture.is_window_captured(EXPORTED),
        "the picker's thumbnail"
    );
    harness.state.capture.thumbnail_destroy(thumbnail);
    assert!(!harness.state.capture.is_window_captured(EXPORTED));
}

#[test]
fn a_resize_before_the_draw_letterboxes_the_frame_and_never_fails_it() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&frame);
    let buffer = peer.shm_buffer(&mut harness, 64, 32, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer, 1);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();

    // The window grows between `buffer_done` and the draw.
    harness.state.windows.insert(EXPORTED.into(), window((0, 0, 80, 40), 1.0));
    harness.capture_pass();
    peer.receive();
    assert!(peer.take(&frame).is_empty(), "nothing is sent, nothing fails");
    assert_eq!(harness.state.capture.pending_frame(stream).unwrap().size, (64, 32).into());
    harness.render(stream, &[], Duration::ZERO);
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Flags(0), Event::ExportReady]);

    // The next frame has the new size.
    let next = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&next), export_batch(80, 40, true));

    // A window that closes fails the frame waiting for it.
    let buffer = peer.shm_buffer(&mut harness, 80, 40, wl_shm::Format::Xrgb8888);
    next.copy(&buffer, 0);
    peer.sync(&mut harness);
    harness.state.windows.clear();
    harness.capture_pass();
    peer.receive();
    assert_eq!(peer.take(&next), [Event::ExportFailed]);
}

#[test]
fn previews_count_as_sharing_as_indicator_previews_says() {
    let mut harness = Harness::new();
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let _frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 0);
    let changes = harness.state.changes.len();

    // A reload to `indicator_previews = true` reaches the running stream in the next pass.
    harness.state.previews_count = true;
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 1);
    assert_eq!(harness.state.changes[changes..], [1], "the indicator heard of it");
    assert!(harness.state.capture.is_captured(EXPORTED));

    // `stop-sharing` then stops it, and it never captures again.
    harness.state.capture.stop_all();
    harness.capture_pass();
    let next = peer.export_frame(&mut harness, &manager, &handle, 0);
    assert_eq!(peer.take(&next), [Event::ExportFailed]);

    // Back to false.
    harness.state.previews_count = false;
    let (mut other, manager, handle) = export_client(&mut harness, window((0, 0, 64, 32), 1.0));
    let _frame = other.export_frame(&mut harness, &manager, &handle, 0);
    harness.capture_pass();
    assert_eq!(harness.state.capture.active_sessions(), 0);
}

/// A shm buffer of `width` × `height` whose pixels the test reads back from `file`.
fn readable_shm_buffer(peer: &mut Peer, harness: &mut Harness, width: i32, height: i32) -> (WlBuffer, OwnedFd) {
    let shm: WlShm = peer.bind(harness, 1);
    let fd = rustix::fs::memfd_create("skarn-test-export", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    let size = width * height * 4;
    rustix::fs::ftruncate(&fd, size as u64).unwrap();
    let pool = shm.create_pool(fd.as_fd(), size, &peer.qh, ());
    let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, &peer.qh, ());
    pool.destroy();
    (buffer, fd)
}

/// Checks `rows` (`stride` bytes apart, B, G, R, X/A in memory) against the reference of the
/// export GPU test: [`EXPORT_SQUARE`] red over blue, `what` for the message.
fn check_export_pixels(rows: &[u8], stride: usize, what: &str) {
    let (sx, sy, size) = EXPORT_SQUARE;
    for y in 0..48 {
        for x in 0..64 {
            let at = y as usize * stride + x as usize * 4;
            let inside = (sx..sx + size).contains(&x) && (sy..sy + size).contains(&y);
            let expected: [u8; 3] = if inside { [0, 0, 255] } else { [255, 0, 0] };
            let pixel = &rows[at..at + 3];
            let close = pixel.iter().zip(expected).all(|(got, want)| got.abs_diff(want) <= 1);
            assert!(close, "{what}: pixel ({x}, {y}) is {pixel:?}, expected {expected:?}");
        }
    }
}

/// The red square of the export GPU test's window: x, y, side.
const EXPORT_SQUARE: (i32, i32, i32) = (20, 10, 12);

/// A scripted 64 × 48 window, a red square on blue, exported through the protocol into an shm
/// buffer and into a linear dma-buf the GPU renders into: both hold exactly the window.
#[test]
#[ignore = "needs a Vulkan device: cargo test -- --ignored"]
fn export_frames_in_shm_and_dmabuf_match_the_reference_on_the_gpu() {
    use smithay::backend::{
        allocator::{
            dmabuf::{AsDmabuf, DmabufMappingMode, DmabufSyncFlags},
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Allocator,
        },
        drm::DrmDeviceFd,
    };
    use smithay::utils::DeviceFd;

    let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
    renderer.set_output_color(OutputColorState::SDR);
    let node = renderer.render_node().expect("the renderer's render node");
    let formats = renderer.render_formats();
    let mut harness = Harness::new();
    harness.state.render_device = DmabufConstraints::new(node.dev_id(), &formats).map(Arc::new);
    let (mut peer, manager, handle) = export_client(&mut harness, window((0, 0, 64, 48), 1.0));
    let (sx, sy, side) = EXPORT_SQUARE;
    let square = solid(Rectangle::new((sx, sy).into(), (side, side).into()), Color32F::new(1.0, 0.0, 0.0, 1.0));
    let scene = Rc::new(CaptureScene::for_test(vec![square], Color32F::new(0.0, 0.0, 1.0, 1.0)));
    let size = (64, 48).into();

    // Into shm.
    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&frame);
    let (buffer, file) = readable_shm_buffer(&mut peer, &mut harness, 64, 48);
    frame.copy(&buffer, 1);
    peer.sync(&mut harness);
    let (stream, _) = harness.last_pending();
    let pending = harness.state.capture.pending_frame(stream).unwrap();
    let drawn = capture_render::draw_test_frame(&mut harness.state.capture, &mut renderer, &scene, size, pending)
        .expect("the frame is drawn");
    let id = drawn.0;
    wait_for([Some(drawn)]);
    capture_render::finish_test_frame(&mut harness.state.capture, &mut renderer, id);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Flags(0), Event::ExportReady]);
    let mut pixels = vec![0u8; 64 * 48 * 4];
    rustix::io::pread(&file, &mut pixels, 0).unwrap();
    check_export_pixels(&pixels, 64 * 4, "shm");
    frame.destroy();

    // Into a linear dma-buf of the render node, as a client allocates one with GBM.
    let linear = formats.iter().any(|format| format.code == Fourcc::Argb8888 && format.modifier == Modifier::Linear);
    assert!(linear, "the renderer renders into linear ARGB8888");
    let path = node.dev_path().expect("the render node's path");
    let file_handle = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let gbm = GbmDevice::new(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file_handle)))).unwrap();
    let mut allocator = GbmAllocator::new(gbm, GbmBufferFlags::RENDERING);
    let bo = allocator.create_buffer(64, 48, Fourcc::Argb8888, &[Modifier::Linear]).unwrap();
    let dmabuf = bo.export().unwrap();
    let linux_dmabuf: ZwpLinuxDmabufV1 = peer.bind(&mut harness, 3);
    let params = linux_dmabuf.create_params(&peer.qh, ());
    let (fd, offset, stride) =
        (dmabuf.handles().next().unwrap(), dmabuf.offsets().next().unwrap(), dmabuf.strides().next().unwrap());
    let modifier = u64::from(Modifier::Linear);
    params.add(fd, 0, offset, stride, (modifier >> 32) as u32, modifier as u32);
    let flags = zwp_linux_buffer_params_v1::Flags::empty();
    let wl_dmabuf = params.create_immed(64, 48, Fourcc::Argb8888 as u32, flags, &peer.qh, ());

    let frame = peer.export_frame(&mut harness, &manager, &handle, 0);
    peer.take(&frame);
    frame.copy(&wl_dmabuf, 1);
    peer.sync(&mut harness);
    assert_eq!(harness.last_pending(), (stream, true));
    let pending = harness.state.capture.pending_frame(stream).unwrap();
    let drawn = capture_render::draw_test_frame(&mut harness.state.capture, &mut renderer, &scene, size, pending)
        .expect("the frame is drawn");
    let id = drawn.0;
    wait_for([Some(drawn)]);
    capture_render::finish_test_frame(&mut harness.state.capture, &mut renderer, id);
    harness.display.flush_clients().unwrap();
    peer.receive();
    assert_eq!(peer.take(&frame), [Event::Flags(0), Event::ExportReady]);
    let _ = dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ);
    let mapping = dmabuf.map_plane(0, DmabufMappingMode::READ).unwrap();
    let length = offset as usize + stride as usize * 48;
    assert!(mapping.length() >= length);
    // SAFETY: the mapping covers the plane, `length` bytes of which were just checked.
    let rows = unsafe { std::slice::from_raw_parts(mapping.ptr().cast::<u8>(), length) };
    check_export_pixels(&rows[offset as usize..], stride as usize, "dma-buf");
    let _ = dmabuf.sync_plane(0, DmabufSyncFlags::END | DmabufSyncFlags::READ);
}
