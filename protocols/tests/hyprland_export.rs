//! Both sides of the vendored `hyprland_toplevel_export_v1` in one process: a wayland-server
//! display with a stub wlr-foreign-toplevel manager (for the handles frames are addressed by), a
//! stub `wl_shm` and the export manager, and a wayland-client connection over a socket pair.
//!
//! Every request and event of the protocol crosses the wire once, so a message the scanner
//! generates wrongly, or a `zwlr_foreign_toplevel_handle_v1` argument that is not the type of
//! the `wayland-protocols-wlr` crate Smithay re-exports, fails here rather than in a live
//! session. The compositor is a stub: what it answers is scripted, not Skarn's capture code.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use skarn_protocols::hyprland::toplevel_export::v1::client::{
    hyprland_toplevel_export_frame_v1::{self as frame_client, HyprlandToplevelExportFrameV1},
    hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_callback::WlCallback, wl_registry, wl_registry::WlRegistry, wl_shm, wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
};
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1,
    zwlr_foreign_toplevel_manager_v1::{self as ftm_client, ZwlrForeignToplevelManagerV1},
};
use wayland_server::Display;

use compositor::Compositor;

/// The compositor's side: wayland-server, the generated server code and the wlr handle type of
/// `wayland-protocols-wlr`.
mod compositor {
    use skarn_protocols::hyprland::toplevel_export::v1::server::{
        hyprland_toplevel_export_frame_v1::{self, Flags, HyprlandToplevelExportFrameV1},
        hyprland_toplevel_export_manager_v1::{self, HyprlandToplevelExportManagerV1},
    };
    use wayland_protocols_wlr::foreign_toplevel::v1::server::{
        zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
        zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
    };
    use wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool};
    use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

    /// The size of the one window the stub lists.
    pub const SIZE: (u32, u32) = (320, 200);

    /// A compositor that logs every request and answers from a script: the wlr manager lists
    /// one window ("term"); a frame of its handle is offered XRGB8888 shm and two dma-buf
    /// fourccs; a copy is `flags(0)`, one damage rectangle unless it ignores damage, and
    /// `ready`; a frame of a Hyprland window address is `failed`.
    #[derive(Default)]
    pub struct Compositor {
        pub requests: Vec<String>,
    }

    impl Compositor {
        pub fn create_globals(dh: &DisplayHandle) {
            dh.create_global::<Self, ZwlrForeignToplevelManagerV1, ()>(3, ());
            dh.create_global::<Self, HyprlandToplevelExportManagerV1, ()>(2, ());
            dh.create_global::<Self, WlShm, ()>(1, ());
        }

        pub fn take_requests(&mut self) -> Vec<String> {
            std::mem::take(&mut self.requests)
        }
    }

    /// User data of the handles: the window they name.
    pub struct Window(pub &'static str);

    impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            dh: &DisplayHandle,
            client: &Client,
            resource: New<ZwlrForeignToplevelManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            let manager = data_init.init(resource, ());
            let handle = client
                .create_resource::<ZwlrForeignToplevelHandleV1, _, Self>(dh, manager.version(), Window("term"))
                .expect("a handle");
            manager.toplevel(&handle);
            handle.app_id("term".into());
            handle.done();
        }
    }

    impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _: &Client,
            _: &ZwlrForeignToplevelManagerV1,
            request: zwlr_foreign_toplevel_manager_v1::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
            state.requests.push(format!("wlr.{request:?}"));
        }
    }

    impl Dispatch<ZwlrForeignToplevelHandleV1, Window> for Compositor {
        fn request(
            state: &mut Self,
            _: &Client,
            _: &ZwlrForeignToplevelHandleV1,
            request: zwlr_foreign_toplevel_handle_v1::Request,
            _: &Window,
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
            state.requests.push(format!("handle.{request:?}"));
        }
    }

    impl GlobalDispatch<HyprlandToplevelExportManagerV1, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            resource: New<HyprlandToplevelExportManagerV1>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<HyprlandToplevelExportManagerV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _: &Client,
            _: &HyprlandToplevelExportManagerV1,
            request: hyprland_toplevel_export_manager_v1::Request,
            _: &(),
            _: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            use hyprland_toplevel_export_manager_v1::Request;
            match request {
                Request::CaptureToplevel {
                    frame,
                    overlay_cursor,
                    handle,
                } => {
                    state
                        .requests
                        .push(format!("manager.capture_toplevel {overlay_cursor} {handle}"));
                    data_init.init(frame, ()).failed();
                }
                Request::CaptureToplevelWithWlrToplevelHandle {
                    frame,
                    overlay_cursor,
                    handle,
                } => {
                    // The handle arrives as the wlr crate's own type, with its user data.
                    let window = handle.data::<Window>().expect("a handle of the wlr manager").0;
                    state.requests.push(format!(
                        "manager.capture_toplevel_with_wlr_toplevel_handle {overlay_cursor} {window}"
                    ));
                    let frame = data_init.init(frame, ());
                    let (width, height) = SIZE;
                    frame.buffer(wl_shm::Format::Xrgb8888, width, height, width * 4);
                    frame.linux_dmabuf(u32::from_le_bytes(*b"XR24"), width, height);
                    frame.linux_dmabuf(u32::from_le_bytes(*b"AR24"), width, height);
                    frame.buffer_done();
                }
                Request::Destroy => state.requests.push("manager.destroy".into()),
                _ => unreachable!(),
            }
        }
    }

    impl Dispatch<HyprlandToplevelExportFrameV1, ()> for Compositor {
        fn request(
            state: &mut Self,
            _: &Client,
            frame: &HyprlandToplevelExportFrameV1,
            request: hyprland_toplevel_export_frame_v1::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
            use hyprland_toplevel_export_frame_v1::Request;
            match request {
                Request::Copy { buffer, ignore_damage } => {
                    let size = buffer.data::<(i32, i32)>().copied().expect("a buffer of the stub shm");
                    state
                        .requests
                        .push(format!("frame.copy {}x{} {ignore_damage}", size.0, size.1));
                    frame.flags(Flags::empty());
                    if ignore_damage == 0 {
                        frame.damage(8, 4, 16, 12);
                    }
                    frame.ready(1, 2, 3);
                }
                Request::Destroy => state.requests.push("frame.destroy".into()),
                _ => unreachable!(),
            }
        }
    }

    impl GlobalDispatch<WlShm, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            resource: New<WlShm>,
            _: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<WlShm, ()> for Compositor {
        fn request(
            _state: &mut Self,
            _: &Client,
            _: &WlShm,
            request: wl_shm::Request,
            _: &(),
            _: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wl_shm::Request::CreatePool { id, .. } = request {
                data_init.init(id, ());
            }
        }
    }

    impl Dispatch<WlShmPool, ()> for Compositor {
        fn request(
            _state: &mut Self,
            _: &Client,
            _: &WlShmPool,
            request: wayland_server::protocol::wl_shm_pool::Request,
            _: &(),
            _: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let wayland_server::protocol::wl_shm_pool::Request::CreateBuffer { id, width, height, .. } = request {
                data_init.init(id, (width, height));
            }
        }
    }

    impl Dispatch<WlBuffer, (i32, i32)> for Compositor {
        fn request(
            _state: &mut Self,
            _: &Client,
            _: &WlBuffer,
            _: wayland_server::protocol::wl_buffer::Request,
            _: &(i32, i32),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }
}

/// The client's side: every event, as text, in order.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    handles: Vec<ZwlrForeignToplevelHandleV1>,
    events: Vec<String>,
    syncs: usize,
}

impl Seen {
    fn global(&self, interface: &str) -> (u32, u32) {
        self.globals
            .iter()
            .find(|(_, name, _)| name == interface)
            .map(|(name, _, version)| (*name, *version))
            .unwrap_or_else(|| panic!("{interface} is not listed"))
    }

    fn take_events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<ZwlrForeignToplevelManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: ftm_client::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ftm_client::Event::Toplevel { toplevel } = event {
            seen.handles.push(toplevel);
        }
    }

    wayland_client::event_created_child!(Seen, ZwlrForeignToplevelManagerV1, [
        ftm_client::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl wayland_client::Dispatch<HyprlandToplevelExportFrameV1, &'static str> for Seen {
    fn event(
        seen: &mut Self,
        _: &HyprlandToplevelExportFrameV1,
        event: frame_client::Event,
        name: &&'static str,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use frame_client::Event;
        let text = match event {
            Event::Buffer {
                format,
                width,
                height,
                stride,
            } => format!("buffer {format:?} {width} {height} {stride}"),
            Event::LinuxDmabuf { format, width, height } => {
                let fourcc = String::from_utf8_lossy(&format.to_le_bytes()).into_owned();
                format!("linux_dmabuf {fourcc} {width} {height}")
            }
            Event::BufferDone => "buffer_done".into(),
            Event::Flags { flags } => format!("flags {flags:?}"),
            Event::Damage { x, y, width, height } => format!("damage {x} {y} {width} {height}"),
            Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => format!("ready {tv_sec_hi} {tv_sec_lo} {tv_nsec}"),
            Event::Failed => "failed".into(),
            _ => unreachable!(),
        };
        seen.events.push(format!("{name}.{text}"));
    }
}

wayland_client::delegate_noop!(Seen: ignore ZwlrForeignToplevelHandleV1);
wayland_client::delegate_noop!(Seen: HyprlandToplevelExportManagerV1);
wayland_client::delegate_noop!(Seen: ignore WlShm);
wayland_client::delegate_noop!(Seen: WlShmPool);
wayland_client::delegate_noop!(Seen: ignore WlBuffer);

struct Server {
    display: Display<Compositor>,
    state: Compositor,
}

struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    registry: WlRegistry,
    seen: Seen,
}

impl Server {
    fn new() -> Self {
        let display = Display::<Compositor>::new().expect("display");
        Compositor::create_globals(&display.handle());
        Server {
            display,
            state: Compositor::default(),
        }
    }

    fn connect(&mut self) -> Peer {
        let (server_end, client_end) = UnixStream::pair().expect("socket pair");
        self.display
            .handle()
            .insert_client(server_end, Arc::new(NoData))
            .expect("insert client");
        let conn = Connection::from_socket(client_end).expect("client connection");
        let queue = conn.new_event_queue();
        let registry = conn.display().get_registry(&queue.handle(), ());
        Peer {
            conn,
            queue,
            registry,
            seen: Seen::default(),
        }
    }
}

struct NoData;
impl wayland_server::backend::ClientData for NoData {}

impl Peer {
    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched: both sides take turns on this thread until a `wl_display.sync` is answered.
    fn roundtrip(&mut self, server: &mut Server) {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.queue.handle(), ());
        for _ in 0..16 {
            self.conn.flush().expect("client flush");
            server
                .display
                .dispatch_clients(&mut server.state)
                .expect("server dispatch");
            server.display.flush_clients().expect("server flush");
            self.queue.blocking_dispatch(&mut self.seen).expect("client dispatch");
            if self.seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }
}

#[test]
fn every_message_round_trips() {
    let mut server = Server::new();
    let mut peer = server.connect();
    peer.roundtrip(&mut server);
    let qh = peer.queue.handle();

    let (export_name, export_version) = peer.seen.global("hyprland_toplevel_export_manager_v1");
    assert_eq!(export_version, 2);
    let (wlr_name, _) = peer.seen.global("zwlr_foreign_toplevel_manager_v1");
    let (shm_name, _) = peer.seen.global("wl_shm");
    let _wlr: ZwlrForeignToplevelManagerV1 = peer.registry.bind(wlr_name, 3, &qh, ());
    let manager: HyprlandToplevelExportManagerV1 = peer.registry.bind(export_name, 2, &qh, ());
    let shm: WlShm = peer.registry.bind(shm_name, 1, &qh, ());
    peer.roundtrip(&mut server);
    let handle = peer
        .seen
        .handles
        .first()
        .cloned()
        .expect("the wlr manager listed the window");
    assert_eq!(handle.version(), 3);

    // A frame of the window's handle, with the pointer; its buffer; a copy that wants damage.
    let frame = manager.capture_toplevel_with_wlr_toplevel_handle(1, &handle, &qh, "frame");
    assert_eq!(frame.version(), 2, "a frame has its manager's version");
    peer.roundtrip(&mut server);
    let (width, height) = compositor::SIZE;
    assert_eq!(
        peer.seen.take_events(),
        [
            format!("frame.buffer Value(Xrgb8888) {width} {height} {}", width * 4),
            format!("frame.linux_dmabuf XR24 {width} {height}"),
            format!("frame.linux_dmabuf AR24 {width} {height}"),
            "frame.buffer_done".into(),
        ]
    );
    let fd = rustix::fs::memfd_create("hyprland-export-test", rustix::fs::MemfdFlags::CLOEXEC).expect("memfd");
    let bytes = (width * height * 4) as i32;
    rustix::fs::ftruncate(&fd, bytes as u64).expect("ftruncate");
    let pool = shm.create_pool(fd.as_fd(), bytes, &qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        width as i32 * 4,
        wl_shm::Format::Xrgb8888,
        &qh,
        (),
    );
    frame.copy(&buffer, 0);
    peer.roundtrip(&mut server);
    assert_eq!(
        peer.seen.take_events(),
        [
            "frame.flags Value(Flags(0x0))",
            "frame.damage 8 4 16 12",
            "frame.ready 1 2 3"
        ]
    );

    // A copy that ignores damage gets none.
    let quiet = manager.capture_toplevel_with_wlr_toplevel_handle(0, &handle, &qh, "quiet");
    peer.roundtrip(&mut server);
    peer.seen.take_events();
    quiet.copy(&buffer, 1);
    peer.roundtrip(&mut server);
    assert_eq!(
        peer.seen.take_events(),
        ["quiet.flags Value(Flags(0x0))", "quiet.ready 1 2 3"]
    );

    // Version 1's request, by Hyprland window address.
    let legacy = manager.capture_toplevel(0, 0xd161_e7b0, &qh, "legacy");
    peer.roundtrip(&mut server);
    assert_eq!(peer.seen.take_events(), ["legacy.failed"]);

    frame.destroy();
    quiet.destroy();
    legacy.destroy();
    manager.destroy();
    peer.roundtrip(&mut server);
    assert_eq!(
        server.state.take_requests(),
        [
            "manager.capture_toplevel_with_wlr_toplevel_handle 1 term",
            "frame.copy 320x200 0",
            "manager.capture_toplevel_with_wlr_toplevel_handle 0 term",
            "frame.copy 320x200 1",
            "manager.capture_toplevel 0 3512854448",
            "frame.destroy",
            "frame.destroy",
            "frame.destroy",
            "manager.destroy",
        ]
    );
}

/// The interfaces keep the versions and opcodes of the vendored file, which Quickshell's
/// bindings were generated from.
#[test]
fn versions_and_opcodes_are_the_vendored_ones() {
    use skarn_protocols::hyprland::toplevel_export::v1::server::{
        hyprland_toplevel_export_frame_v1 as frame, hyprland_toplevel_export_manager_v1 as manager,
    };
    use wayland_server::Resource;

    assert_eq!(manager::HyprlandToplevelExportManagerV1::interface().version, 2);
    assert_eq!(frame::HyprlandToplevelExportFrameV1::interface().version, 2);
    assert_eq!(
        [
            manager::REQ_CAPTURE_TOPLEVEL_OPCODE,
            manager::REQ_DESTROY_OPCODE,
            manager::REQ_CAPTURE_TOPLEVEL_WITH_WLR_TOPLEVEL_HANDLE_OPCODE,
        ],
        [0, 1, 2]
    );
    assert_eq!(manager::REQ_CAPTURE_TOPLEVEL_WITH_WLR_TOPLEVEL_HANDLE_SINCE, 2);
    assert_eq!([frame::REQ_COPY_OPCODE, frame::REQ_DESTROY_OPCODE], [0, 1]);
    assert_eq!(
        [
            frame::EVT_BUFFER_OPCODE,
            frame::EVT_DAMAGE_OPCODE,
            frame::EVT_FLAGS_OPCODE,
            frame::EVT_READY_OPCODE,
            frame::EVT_FAILED_OPCODE,
            frame::EVT_LINUX_DMABUF_OPCODE,
            frame::EVT_BUFFER_DONE_OPCODE,
        ],
        [0, 1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        [frame::Error::AlreadyUsed as u32, frame::Error::InvalidBuffer as u32],
        [0, 1]
    );
}
