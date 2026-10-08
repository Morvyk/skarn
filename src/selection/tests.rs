//! Selections as clients see them, in one process, and the writers that serve Skarn's own.
//!
//! The writers are tested over pipes in a bare event loop: large payloads that fill the pipe
//! again and again, a reader that goes away, one that never reads (with a short timeout standing
//! in for the 30 s one), and more readers than Skarn serves at once.
//!
//! [`TestState`] is a compositor with surfaces, a seat with a keyboard, `wl_data_device` and the
//! real [`SelectionState`] (primary selection, ext- and wlr-data-control); its selection handler
//! serves owned selections through [`serve_owned`] as Skarn's does, and records the client
//! selections Skarn would offer to X clients. Clients are wayland-client connections over socket
//! pairs, inserted with the [`ClientState`] (and so the role) a real client would have, as in
//! `src/foreign/tests.rs`; a client that owns a selection answers reads of it from its dispatch.

use std::{
    collections::HashMap,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::{
    fs::OFlags,
    io::Errno,
    pipe::{pipe_with, PipeFlags},
};
use smithay::{
    delegate_compositor, delegate_seat,
    input::{keyboard::XkbConfig, Seat, SeatHandler, SeatState},
    reexports::{
        calloop::{EventLoop, LoopHandle},
        wayland_server::{backend::ClientData, protocol::wl_surface::WlSurface as ServerSurface, Client, Display},
    },
    utils::SERIAL_COUNTER,
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        security_context::SecurityContext,
        selection::{
            data_device::{ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler},
            SelectionSource,
        },
    },
};
use wayland_client::{
    backend::ObjectId,
    delegate_noop, event_created_child,
    protocol::{
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_registry::WlRegistry,
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::{
    ext::data_control::v1::client::{
        ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
        ext_data_control_manager_v1::ExtDataControlManagerV1,
        ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
        ext_data_control_source_v1::{self, ExtDataControlSourceV1},
    },
    wp::primary_selection::zv1::client::{
        zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
        zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
        zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
    },
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use super::*;
use crate::{
    client::{test_client, ClientRole, ClientState},
    input::seat_tests::Harness as SeatHarness,
};

/*
 * Owned selections
 */

#[test]
fn a_text_selection_is_offered_as_every_text_type() {
    let selection = OwnedSelection::text("grüße");
    assert_eq!(selection.mime_types(), TEXT_MIME_TYPES);
    for mime_type in TEXT_MIME_TYPES {
        assert_eq!(
            selection.bytes(mime_type).map(|bytes| &bytes[..]),
            Some("grüße".as_bytes())
        );
    }
    assert!(selection.bytes("image/png").is_none());
    assert_eq!(selection.len(), "grüße".len());
}

#[test]
fn a_png_selection_is_offered_as_image_png_only() {
    let png: Arc<[u8]> = Arc::from(&b"\x89PNG\r\n\x1a\n"[..]);
    let selection = OwnedSelection::png(png.clone());
    assert_eq!(selection.mime_types(), ["image/png"]);
    assert!(Arc::ptr_eq(selection.bytes("image/png").unwrap(), &png));
    assert!(selection.bytes("text/plain").is_none());
}

#[test]
fn owned_selections_get_increasing_ids_and_oversized_ones_are_refused() {
    let display = Display::<TestState>::new().unwrap();
    let mut state = SelectionState::new::<TestState>(&display.handle());
    let first = state.admit(OwnedSelection::text("one")).unwrap();
    let second = state.admit(OwnedSelection::text("two")).unwrap();
    assert_eq!((first.id, second.id), (1, 2));

    let entry: Arc<[u8]> = Arc::from(vec![0u8; 600]);
    let selection = OwnedSelection {
        id: 0,
        entries: vec![(vec!["a/b".into()], entry.clone()), (vec!["c/d".into()], entry)],
    };
    assert_eq!(selection.len(), 1200);
    assert!(state.admit_within(selection, 1000).is_none());
    // A refused selection does not use up an id.
    assert_eq!(state.admit(OwnedSelection::text("three")).unwrap().id, 3);
}

/*
 * Writers
 */

/// A pipe whose write end is the reader's fd as a client would pass it, and whose read end
/// does not block.
fn pipe() -> (OwnedFd, OwnedFd) {
    let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
    rustix::fs::fcntl_setfl(&read, OFlags::NONBLOCK).unwrap();
    (read, write)
}

/// A payload whose bytes differ from position to position.
fn payload(len: usize) -> Arc<[u8]> {
    (0..len)
        .map(|index| (index * 7 + index / 251) as u8)
        .collect::<Vec<u8>>()
        .into()
}

/// Reads what is there; `None` at EOF.
fn read_available(fd: &OwnedFd, into: &mut Vec<u8>) -> Option<usize> {
    let mut buffer = [0u8; 16 << 10];
    let mut total = 0;
    loop {
        match rustix::io::read(fd, &mut buffer) {
            Ok(0) => return None,
            Ok(read) => {
                into.extend_from_slice(&buffer[..read]);
                total += read;
            }
            Err(Errno::AGAIN) => return Some(total),
            Err(err) => panic!("read: {err}"),
        }
    }
}

/// Reads everything up to EOF. Other tests of this binary start processes: between their fork
/// and exec a child briefly holds a copy of every fd, so a closed write end may take a moment
/// to read as EOF.
fn read_to_end(fd: &OwnedFd) -> Vec<u8> {
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_available(fd, &mut received).is_some() {
        assert!(Instant::now() < deadline, "no EOF");
        std::thread::sleep(Duration::from_millis(1));
    }
    received
}

#[test]
fn a_large_selection_is_written_as_the_reader_drains_it() {
    let mut event_loop: EventLoop<'static, ()> = EventLoop::try_new().unwrap();
    let writers = SelectionWriters::new(WRITE_TIMEOUT);
    let (read, write) = pipe();
    // A small pipe: every wake-up ends in a partial write and EAGAIN.
    let _ = rustix::pipe::fcntl_setpipe_size(&write, 4096);
    let bytes = payload(1 << 20 | 7);
    assert!(writers.spawn(&event_loop.handle(), write, bytes.clone()));
    assert_eq!(writers.live(), 1);

    event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
    let mut received = Vec::new();
    let first = read_available(&read, &mut received).expect("the writer still has more");
    assert!(
        first > 0 && first < bytes.len(),
        "a full pipe stops the writer ({first} bytes)"
    );
    assert_eq!(writers.live(), 1);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        event_loop.dispatch(Some(Duration::from_millis(5)), &mut ()).unwrap();
        if read_available(&read, &mut received).is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the read never finished ({} bytes)",
            received.len()
        );
    }
    assert!(received == *bytes, "the reader gets exactly the bytes");
    assert_eq!(writers.live(), 0);
}

#[test]
fn a_reader_that_goes_away_ends_the_write() {
    let mut event_loop: EventLoop<'static, ()> = EventLoop::try_new().unwrap();
    let writers = SelectionWriters::new(WRITE_TIMEOUT);
    let (read, write) = pipe();
    assert!(writers.spawn(&event_loop.handle(), write, payload(4 << 20)));
    event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
    assert_eq!(writers.live(), 1, "the pipe is full, the writer waits");

    drop(read);
    // EPIPE removes the writer (once no forked child of another test holds the read end).
    let deadline = Instant::now() + Duration::from_secs(10);
    while writers.live() > 0 {
        event_loop.dispatch(Some(Duration::from_millis(5)), &mut ()).unwrap();
        assert!(Instant::now() < deadline, "the writer outlived its reader");
    }
}

#[test]
fn a_reader_that_never_reads_is_dropped_after_the_timeout() {
    let mut event_loop: EventLoop<'static, ()> = EventLoop::try_new().unwrap();
    // The 30 s timeout, shortened.
    let writers = SelectionWriters::new(Duration::from_millis(30));
    let (read, write) = pipe();
    assert!(writers.spawn(&event_loop.handle(), write, payload(4 << 20)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while writers.live() > 0 {
        event_loop.dispatch(Some(Duration::from_millis(10)), &mut ()).unwrap();
        assert!(Instant::now() < deadline, "the timeout never fired");
    }
    // The write end is closed: the reader drains what was written, then sees EOF.
    let received = read_to_end(&read);
    assert!(!received.is_empty() && received.len() < 4 << 20);
}

#[test]
fn reads_beyond_the_limit_get_nothing() {
    let mut event_loop: EventLoop<'static, ()> = EventLoop::try_new().unwrap();
    let writers = SelectionWriters::new(WRITE_TIMEOUT);
    let bytes = payload(100);
    let mut readers = Vec::new();
    for _ in 0..MAX_WRITERS {
        let (read, write) = pipe();
        assert!(writers.spawn(&event_loop.handle(), write, bytes.clone()));
        readers.push(read);
    }
    assert_eq!(writers.live(), MAX_WRITERS);

    let (refused, write) = pipe();
    assert!(!writers.spawn(&event_loop.handle(), write, bytes.clone()));
    assert!(read_to_end(&refused).is_empty(), "EOF at once");

    // The loop may hand out the ready writers over several wake-ups.
    let deadline = Instant::now() + Duration::from_secs(10);
    while writers.live() > 0 {
        event_loop.dispatch(Some(Duration::from_millis(5)), &mut ()).unwrap();
        assert!(Instant::now() < deadline, "{} writers never finished", writers.live());
    }
    for read in &readers {
        assert!(read_to_end(read) == *bytes);
    }
}

#[test]
fn a_regular_file_gets_nothing() {
    let event_loop: EventLoop<'static, ()> = EventLoop::try_new().unwrap();
    let writers = SelectionWriters::new(WRITE_TIMEOUT);
    // epoll cannot wait on a regular file, so it is closed at once.
    let path = std::env::temp_dir().join(format!("skarn-selection-test-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(!writers.spawn(&event_loop.handle(), file.into(), payload(10)));
    assert_eq!(writers.live(), 0);
}

/*
 * The harness
 */

/// A compositor with surfaces, a seat with a keyboard, `wl_data_device` and Skarn's selections.
struct TestState {
    dh: DisplayHandle,
    compositor: CompositorState,
    seat_state: SeatState<TestState>,
    data_device: DataDeviceState,
    selection: SelectionState,
    handle: LoopHandle<'static, TestState>,
    /// The client selections, as Skarn offers them to X clients: (target, mime types).
    client_selections: Vec<(SelectionTarget, Option<Vec<String>>)>,
    /// What the persistence is told and asks of this compositor.
    keep: Keep,
    seat: Seat<TestState>,
}

/// The compositor side of the persistence ([`persist::PersistHost`]) in the tests.
#[derive(Default)]
struct Keep {
    /// What is kept of a selection; none: nothing (most tests).
    limits: Option<persist::Limits>,
    /// Whether the primary selection is kept too.
    primary: bool,
    /// The app that owns the selection, and the apps never kept.
    app_id: Option<String>,
    ignore_apps: Vec<String>,
    /// What the X owner would answer, by mime type.
    x11: HashMap<String, Vec<u8>>,
    /// What Skarn took over, by target: the mime types and the bytes of each.
    taken: Vec<(SelectionTarget, Vec<(Vec<String>, Vec<u8>)>)>,
    /// The targets cleared because the owner went and nothing was kept.
    lost: Vec<SelectionTarget>,
}

impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("a client with a ClientState")
            .compositor_state
    }

    fn commit(&mut self, _surface: &ServerSurface) {}
}
delegate_compositor!(TestState);

impl SeatHandler for TestState {
    type KeyboardFocus = ServerSurface;
    type PointerFocus = ServerSurface;
    type TouchFocus = ServerSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    /// As Skarn's: both selections follow the keyboard.
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&ServerSurface>) {
        let client = focused.and_then(smithay::reexports::wayland_server::Resource::client);
        set_selection_focus(&self.dh, seat, client);
    }
}
delegate_seat!(TestState);

impl SelectionHandler for TestState {
    type SelectionUserData = SkarnSelection;

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        persist::selection_changed(self, ty, source.clone());
        self.client_selections
            .push((ty, source.map(|source| source.mime_types())));
    }

    fn send_selection(
        &mut self,
        _ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        user_data: &SkarnSelection,
    ) {
        match user_data {
            SkarnSelection::Owned(selection) => {
                serve_owned(self.selection.writers(), &self.handle, selection, &mime_type, fd)
            }
            SkarnSelection::X11 => panic!("no X client here"),
        }
    }
}

impl persist::PersistHost for TestState {
    fn persist(&mut self) -> &mut persist::Persist {
        &mut self.selection.persist
    }

    fn persist_handle(&self) -> LoopHandle<'static, TestState> {
        self.handle.clone()
    }

    fn persist_limits(&self, target: SelectionTarget) -> Option<persist::Limits> {
        self.keep
            .limits
            .filter(|_| target == SelectionTarget::Clipboard || self.keep.primary)
    }

    fn persist_wanted(&self, _target: SelectionTarget, _owner: &persist::PersistOwner, mime_types: &[String]) -> bool {
        persist::persistable(mime_types, self.keep.app_id.as_deref(), &self.keep.ignore_apps)
    }

    fn persist_request(
        &mut self,
        target: SelectionTarget,
        owner: &persist::PersistOwner,
        mime_type: &str,
        fd: OwnedFd,
    ) -> bool {
        match owner {
            persist::PersistOwner::Client { .. } => match target {
                SelectionTarget::Clipboard => request_data_device_client_selection(&self.seat, mime_type.to_owned(), fd).is_ok(),
                SelectionTarget::Primary => {
                    smithay::wayland::selection::primary_selection::request_primary_client_selection(
                        &self.seat,
                        mime_type.to_owned(),
                        fd,
                    )
                    .is_ok()
                }
            },
            persist::PersistOwner::X11 { .. } => match self.keep.x11.get(mime_type) {
                Some(bytes) => {
                    let bytes: Arc<[u8]> = Arc::from(bytes.as_slice());
                    self.selection.writers().spawn(&self.handle, fd, bytes)
                }
                None => false,
            },
        }
    }

    fn persist_take(&mut self, target: SelectionTarget, selection: OwnedSelection) {
        let entries = selection
            .entries
            .iter()
            .map(|(mimes, bytes)| (mimes.clone(), bytes.to_vec()))
            .collect();
        self.keep.taken.push((target, entries));
        let selection = self.selection.admit(selection).unwrap();
        offer_owned(&self.dh, &self.seat, target, selection);
    }

    fn persist_lost(&mut self, target: SelectionTarget) {
        self.keep.lost.push(target);
        match target {
            SelectionTarget::Clipboard => clear_data_device_selection(&self.dh, &self.seat),
            SelectionTarget::Primary => clear_primary_selection(&self.dh, &self.seat),
        }
    }
}

impl DataDeviceHandler for TestState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for TestState {}
impl ServerDndGrabHandler for TestState {}

impl PrimarySelectionHandler for TestState {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        self.selection.primary()
    }
}

impl ExtDataControlHandler for TestState {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.selection.ext_control
    }
}

impl WlrDataControlHandler for TestState {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.selection.wlr_control
    }
}
delegate_selections!(TestState);

/// The display and event loop serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    event_loop: EventLoop<'static, TestState>,
    state: TestState,
    seat: Seat<TestState>,
}

impl Harness {
    fn new() -> Self {
        let display = Display::<TestState>::new().unwrap();
        let event_loop = EventLoop::<TestState>::try_new().unwrap();
        let dh = display.handle();
        let compositor = CompositorState::new::<TestState>(&dh);
        let data_device = DataDeviceState::new::<TestState>(&dh);
        let selection = SelectionState::new::<TestState>(&dh);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 600, 25)
            .expect("the default keymap");
        let state = TestState {
            dh,
            compositor,
            seat_state,
            data_device,
            selection,
            handle: event_loop.handle(),
            client_selections: Vec::new(),
            keep: Keep::default(),
            seat: seat.clone(),
        };
        Harness {
            display,
            event_loop,
            state,
            seat,
        }
    }

    /// A client with `data` (its role), which has bound every selection global it sees.
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        peer.bind_globals();
        peer.sync(self);
        peer
    }

    /// A regular client.
    fn app(&mut self) -> Peer {
        self.connect(ClientState::default())
    }

    /// Handles what the clients sent, runs the writers once and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
        self.event_loop.dispatch(Some(Duration::ZERO), &mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// Gives the keyboard focus to a new surface of `peer`.
    fn focus(&mut self, peer: &mut Peer) {
        let surface = peer.globals().compositor.create_surface(&peer.qh, ());
        peer.sync(self);
        let server: ServerSurface = peer
            .client
            .object_from_protocol_id(&self.display.handle(), surface.id().protocol_id())
            .expect("a live surface");
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut self.state, Some(server), SERIAL_COUNTER.next_serial());
        peer.surfaces.push(surface);
        self.display.flush_clients().unwrap();
    }

    /// Makes `selection` Skarn's selection of `target`; returns its id.
    fn own(&mut self, target: SelectionTarget, selection: OwnedSelection) -> u64 {
        let selection = self.state.selection.admit(selection).unwrap();
        let id = selection.id;
        offer_owned(&self.display.handle(), &self.seat, target, selection);
        self.display.flush_clients().unwrap();
        id
    }
}

fn sandboxed(creator: &Client) -> ClientState {
    ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: creator.id(),
    }))
}

/*
 * The clients
 */

/// The selection devices a client can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Device {
    /// `wl_data_device` (the clipboard).
    Data,
    /// `zwp_primary_selection_device_v1`.
    Primary,
    /// ext-data-control's clipboard.
    ExtClipboard,
    /// ext-data-control's primary selection.
    ExtPrimary,
    /// wlr-data-control's clipboard.
    WlrClipboard,
    /// wlr-data-control's primary selection.
    WlrPrimary,
}

/// An offer of any of the four protocols.
#[derive(Clone, Debug)]
enum Offer {
    Data(WlDataOffer),
    Primary(ZwpPrimarySelectionOfferV1),
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl Offer {
    fn id(&self) -> ObjectId {
        match self {
            Offer::Data(offer) => offer.id(),
            Offer::Primary(offer) => offer.id(),
            Offer::Ext(offer) => offer.id(),
            Offer::Wlr(offer) => offer.id(),
        }
    }

    fn receive(&self, mime_type: &str, fd: BorrowedFd<'_>) {
        let mime_type = mime_type.to_string();
        match self {
            Offer::Data(offer) => offer.receive(mime_type, fd),
            Offer::Primary(offer) => offer.receive(mime_type, fd),
            Offer::Ext(offer) => offer.receive(mime_type, fd),
            Offer::Wlr(offer) => offer.receive(mime_type, fd),
        }
    }
}

/// What a client received: the globals it was told about, the mime types of each offer, the
/// current offer of each device, and what its own sources serve.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    mime_types: HashMap<ObjectId, Vec<String>>,
    selections: HashMap<Device, Option<Offer>>,
    /// The bytes each of the client's sources serves, by source.
    sources: HashMap<ObjectId, Vec<u8>>,
    /// The sources told another selection replaced theirs.
    cancelled: Vec<ObjectId>,
}

impl Seen {
    fn offered(&mut self, id: ObjectId) {
        self.mime_types.insert(id, Vec::new());
    }

    fn mime_type(&mut self, id: ObjectId, mime_type: String) {
        self.mime_types.entry(id).or_default().push(mime_type);
    }

    /// Answers a read of one of the client's sources.
    fn send(&mut self, source: ObjectId, fd: OwnedFd) {
        let bytes = self.sources.get(&source).expect("a known source");
        rustix::io::write(&fd, bytes).unwrap();
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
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

delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: WlDataDeviceManager);
delegate_noop!(Seen: ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(Seen: ExtDataControlManagerV1);
delegate_noop!(Seen: ZwlrDataControlManagerV1);

impl wayland_client::Dispatch<WlDataDevice, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => seen.offered(id.id()),
            wl_data_device::Event::Selection { id } => {
                seen.selections.insert(Device::Data, id.map(Offer::Data));
            }
            _ => {}
        }
    }

    event_created_child!(Seen, WlDataDevice, [wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ())]);
}

impl wayland_client::Dispatch<WlDataOffer, ()> for Seen {
    fn event(
        seen: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            seen.mime_type(offer.id(), mime_type);
        }
    }
}

impl wayland_client::Dispatch<WlDataSource, ()> for Seen {
    fn event(
        seen: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => seen.send(source.id(), fd),
            wl_data_source::Event::Cancelled => seen.cancelled.push(source.id()),
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ZwpPrimarySelectionDeviceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => seen.offered(offer.id()),
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                seen.selections.insert(Device::Primary, id.map(Offer::Primary));
            }
            _ => {}
        }
    }

    event_created_child!(Seen, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, ())
    ]);
}

impl wayland_client::Dispatch<ZwpPrimarySelectionOfferV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        offer: &ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            seen.mime_type(offer.id(), mime_type);
        }
    }
}

impl wayland_client::Dispatch<ZwpPrimarySelectionSourceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        source: &ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => seen.send(source.id(), fd),
            zwp_primary_selection_source_v1::Event::Cancelled => seen.cancelled.push(source.id()),
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ExtDataControlDeviceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => seen.offered(id.id()),
            ext_data_control_device_v1::Event::Selection { id } => {
                seen.selections.insert(Device::ExtClipboard, id.map(Offer::Ext));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                seen.selections.insert(Device::ExtPrimary, id.map(Offer::Ext));
            }
            _ => {}
        }
    }

    event_created_child!(Seen, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
    ]);
}

impl wayland_client::Dispatch<ExtDataControlOfferV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            seen.mime_type(offer.id(), mime_type);
        }
    }
}

impl wayland_client::Dispatch<ExtDataControlSourceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { fd, .. } => seen.send(source.id(), fd),
            ext_data_control_source_v1::Event::Cancelled => seen.cancelled.push(source.id()),
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ZwlrDataControlDeviceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => seen.offered(id.id()),
            zwlr_data_control_device_v1::Event::Selection { id } => {
                seen.selections.insert(Device::WlrClipboard, id.map(Offer::Wlr));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                seen.selections.insert(Device::WlrPrimary, id.map(Offer::Wlr));
            }
            _ => {}
        }
    }

    event_created_child!(Seen, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ())
    ]);
}

impl wayland_client::Dispatch<ZwlrDataControlOfferV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            seen.mime_type(offer.id(), mime_type);
        }
    }
}

impl wayland_client::Dispatch<ZwlrDataControlSourceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { fd, .. } => seen.send(source.id(), fd),
            zwlr_data_control_source_v1::Event::Cancelled => seen.cancelled.push(source.id()),
            _ => {}
        }
    }
}

/// The globals and devices of a client; the data-control ones only when it sees them.
struct Globals {
    compositor: WlCompositor,
    data_manager: WlDataDeviceManager,
    data_device: WlDataDevice,
    primary_manager: ZwpPrimarySelectionDeviceManagerV1,
    primary_device: ZwpPrimarySelectionDeviceV1,
    ext: Option<(ExtDataControlManagerV1, ExtDataControlDeviceV1)>,
    wlr: Option<(ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1)>,
}

/// One client: its connection and what it received.
struct Peer {
    client: Client,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    globals: Option<Globals>,
    surfaces: Vec<WlSurface>,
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
            globals: None,
            surfaces: Vec::new(),
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched; `Err` when the compositor ended the connection instead.
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), ()> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => return Err(()),
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn sync(&mut self, harness: &mut Harness) {
        self.roundtrip(harness).expect("the connection ended");
    }

    /// Reads and dispatches what arrived, without waiting.
    fn pump(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.seen).unwrap();
        let _ = self.conn.flush();
    }

    /// The global `interface`'s name, if the client was told about it.
    fn global(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(name, _, _)| *name)
    }

    fn sees(&self, interface: &str) -> bool {
        self.global(interface).is_some()
    }

    /// Binds the seat and the selection globals it sees, and makes a device of each.
    fn bind_globals(&mut self) {
        let (registry, qh) = (&self.registry, &self.qh);
        let name = |interface: &str| self.global(interface);
        let seat: WlSeat = registry.bind(name("wl_seat").unwrap(), 1, qh, ());
        let data_manager: WlDataDeviceManager = registry.bind(name("wl_data_device_manager").unwrap(), 3, qh, ());
        let primary_manager: ZwpPrimarySelectionDeviceManagerV1 =
            registry.bind(name("zwp_primary_selection_device_manager_v1").unwrap(), 1, qh, ());
        let ext = name("ext_data_control_manager_v1").map(|global| {
            let manager: ExtDataControlManagerV1 = registry.bind(global, 1, qh, ());
            let device = manager.get_data_device(&seat, qh, ());
            (manager, device)
        });
        let wlr = name("zwlr_data_control_manager_v1").map(|global| {
            let manager: ZwlrDataControlManagerV1 = registry.bind(global, 2, qh, ());
            let device = manager.get_data_device(&seat, qh, ());
            (manager, device)
        });
        let globals = Globals {
            compositor: registry.bind(name("wl_compositor").unwrap(), 1, qh, ()),
            data_device: data_manager.get_data_device(&seat, qh, ()),
            data_manager,
            primary_device: primary_manager.get_device(&seat, qh, ()),
            primary_manager,
            ext,
            wlr,
        };
        self.globals = Some(globals);
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    /// The current offer of `device`, if any.
    fn selection(&self, device: Device) -> Option<Offer> {
        self.seen.selections.get(&device).cloned().flatten()
    }

    /// The mime types of the current offer of `device`.
    fn offered(&self, device: Device) -> Option<Vec<String>> {
        let offer = self.selection(device)?;
        Some(self.seen.mime_types.get(&offer.id()).cloned().unwrap_or_default())
    }

    /// Reads `device`'s current selection as `mime_type`, letting `owners` answer when a client
    /// owns it.
    fn read(&mut self, harness: &mut Harness, owners: &mut [&mut Peer], device: Device, mime_type: &str) -> Vec<u8> {
        let offer = self
            .selection(device)
            .unwrap_or_else(|| panic!("{device:?} has no selection"));
        let (read, write) = pipe();
        offer.receive(mime_type, write.as_fd());
        drop(write);
        let _ = self.conn.flush();
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            harness.dispatch();
            for owner in owners.iter_mut() {
                owner.pump();
            }
            self.pump();
            if read_available(&read, &mut received).is_none() {
                return received;
            }
            assert!(
                Instant::now() < deadline,
                "the read never finished ({} bytes)",
                received.len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Sets the clipboard through `wl_data_device` to `bytes` as `mime_type`.
    fn copy(&mut self, mime_type: &str, bytes: &[u8]) {
        let globals = self.globals.as_ref().unwrap();
        let source = globals.data_manager.create_data_source(&self.qh, ());
        source.offer(mime_type.into());
        globals
            .data_device
            .set_selection(Some(&source), SERIAL_COUNTER.next_serial().into());
        self.seen.sources.insert(source.id(), bytes.to_vec());
    }

    /// Sets `target` through ext-data-control to `bytes` as `mime_type`.
    fn ext_copy(&mut self, target: SelectionTarget, mime_type: &str, bytes: &[u8]) {
        let (manager, device) = self.globals.as_ref().unwrap().ext.as_ref().expect("ext-data-control");
        let source = manager.create_data_source(&self.qh, ());
        source.offer(mime_type.into());
        match target {
            SelectionTarget::Clipboard => device.set_selection(Some(&source)),
            SelectionTarget::Primary => device.set_primary_selection(Some(&source)),
        }
        self.seen.sources.insert(source.id(), bytes.to_vec());
    }

    /// Sets `target` through wlr-data-control to `bytes` as `mime_type`.
    fn wlr_copy(&mut self, target: SelectionTarget, mime_type: &str, bytes: &[u8]) {
        let (manager, device) = self.globals.as_ref().unwrap().wlr.as_ref().expect("wlr-data-control");
        let source = manager.create_data_source(&self.qh, ());
        source.offer(mime_type.into());
        match target {
            SelectionTarget::Clipboard => device.set_selection(Some(&source)),
            SelectionTarget::Primary => device.set_primary_selection(Some(&source)),
        }
        self.seen.sources.insert(source.id(), bytes.to_vec());
    }
}

/// The text mime types as a client sees them.
fn text_types() -> Vec<String> {
    TEXT_MIME_TYPES.iter().map(|mime| mime.to_string()).collect()
}

/*
 * Globals
 */

#[test]
fn data_control_is_for_regular_clients_and_primary_for_all() {
    let mut harness = Harness::new();
    let app = harness.app();
    assert!(app.sees("ext_data_control_manager_v1"));
    let wlr = app
        .seen
        .globals
        .iter()
        .find(|global| global.1 == "zwlr_data_control_manager_v1");
    assert_eq!(
        wlr.map(|global| global.2),
        Some(2),
        "wlr-data-control v2, with the primary selection"
    );

    let roles = [
        ClientState::with_role(ClientRole::Portal),
        ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }),
        sandboxed(&app.client),
    ];
    for data in roles {
        let peer = harness.connect(data);
        assert!(peer.sees("zwp_primary_selection_device_manager_v1"));
        assert!(!peer.sees("ext_data_control_manager_v1"));
        assert!(!peer.sees("zwlr_data_control_manager_v1"));
    }
}

#[test]
fn a_sandboxed_client_cannot_bind_data_control() {
    let mut harness = Harness::new();
    let app = harness.app();
    for interface in ["ext_data_control_manager_v1", "zwlr_data_control_manager_v1"] {
        let name = app.global(interface).unwrap();
        let (client, stream) = test_client(&harness.display, sandboxed(&app.client));
        let mut peer = Peer::new(client, stream);
        peer.sync(&mut harness);
        if interface == "ext_data_control_manager_v1" {
            let _: ExtDataControlManagerV1 = peer.registry.bind(name, 1, &peer.qh, ());
        } else {
            let _: ZwlrDataControlManagerV1 = peer.registry.bind(name, 2, &peer.qh, ());
        }
        assert!(
            peer.roundtrip(&mut harness).is_err(),
            "{interface} bound by a sandboxed client"
        );
    }
}

/*
 * Owned selections through wl_data_device
 */

#[test]
fn a_data_device_reads_an_owned_text_and_png_selection() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    harness.focus(&mut app);

    harness.own(SelectionTarget::Clipboard, OwnedSelection::text("from Skarn"));
    app.sync(&mut harness);
    assert_eq!(app.offered(Device::Data), Some(text_types()));
    for mime_type in TEXT_MIME_TYPES {
        assert_eq!(app.read(&mut harness, &mut [], Device::Data, mime_type), b"from Skarn");
    }
    // A type that is not offered reads as nothing.
    assert!(app.read(&mut harness, &mut [], Device::Data, "image/png").is_empty());

    // Several times a pipe's worth: the writer keeps going as the client drains it.
    let png = payload(3 << 20 | 11);
    harness.own(SelectionTarget::Clipboard, OwnedSelection::png(png.clone()));
    app.sync(&mut harness);
    assert_eq!(app.offered(Device::Data), Some(vec!["image/png".to_string()]));
    assert!(app.read(&mut harness, &mut [], Device::Data, "image/png") == *png);
    assert_eq!(harness.state.selection.writers().live(), 0);
}

#[test]
fn clearing_an_owned_selection_leaves_a_newer_one_alone() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    harness.focus(&mut app);
    let dh = harness.display.handle();

    let old = harness.own(SelectionTarget::Clipboard, OwnedSelection::text("old"));
    let new = harness.own(SelectionTarget::Clipboard, OwnedSelection::text("new"));
    assert!(!clear_owned(&dh, &harness.seat, SelectionTarget::Clipboard, old));
    assert!(
        !clear_owned(&dh, &harness.seat, SelectionTarget::Primary, new),
        "another target"
    );
    app.sync(&mut harness);
    assert_eq!(app.read(&mut harness, &mut [], Device::Data, "text/plain"), b"new");

    assert!(clear_owned(&dh, &harness.seat, SelectionTarget::Clipboard, new));
    harness.display.flush_clients().unwrap();
    app.sync(&mut harness);
    assert!(app.selection(Device::Data).is_none());
    assert!(current_owned(&harness.seat, SelectionTarget::Clipboard).is_none());

    // A client's selection is not Skarn's to clear.
    let owned = harness.own(SelectionTarget::Clipboard, OwnedSelection::text("mine"));
    app.copy("text/plain", b"the app's");
    app.sync(&mut harness);
    assert!(current_owned(&harness.seat, SelectionTarget::Clipboard).is_none());
    assert!(!clear_owned(&dh, &harness.seat, SelectionTarget::Clipboard, owned));
    assert_eq!(app.offered(Device::Data), Some(vec!["text/plain".to_string()]));
}

/*
 * The primary selection
 */

#[test]
fn the_primary_selection_follows_the_keyboard_focus() {
    let mut harness = Harness::new();
    let mut first = harness.app();
    let mut second = harness.app();
    harness.own(SelectionTarget::Primary, OwnedSelection::text("middle click"));
    first.sync(&mut harness);
    second.sync(&mut harness);
    assert!(first.selection(Device::Primary).is_none(), "nobody has the focus");
    assert!(second.selection(Device::Primary).is_none());

    harness.focus(&mut first);
    first.sync(&mut harness);
    second.sync(&mut harness);
    assert_eq!(first.offered(Device::Primary), Some(text_types()));
    assert!(second.selection(Device::Primary).is_none());
    assert_eq!(
        first.read(&mut harness, &mut [], Device::Primary, "UTF8_STRING"),
        b"middle click"
    );
    // The clipboard is a separate selection.
    assert!(first.selection(Device::Data).is_none());

    harness.focus(&mut second);
    second.sync(&mut harness);
    assert_eq!(second.offered(Device::Primary), Some(text_types()));

    // A focused client's own primary selection reaches the next focused client.
    let source = second.globals().primary_manager.create_source(&second.qh, ());
    source.offer("text/plain".into());
    second
        .globals()
        .primary_device
        .set_selection(Some(&source), SERIAL_COUNTER.next_serial().into());
    second.seen.sources.insert(source.id(), b"second's".to_vec());
    second.sync(&mut harness);
    let plain = Some(vec!["text/plain".to_string()]);
    assert!(harness
        .state
        .client_selections
        .contains(&(SelectionTarget::Primary, plain.clone())));
    harness.focus(&mut first);
    first.sync(&mut harness);
    assert_eq!(first.offered(Device::Primary), plain);
    assert_eq!(
        first.read(&mut harness, &mut [&mut second], Device::Primary, "text/plain"),
        b"second's"
    );
}

/*
 * Data-control
 */

#[test]
fn data_control_sees_owned_selections_without_focus() {
    let mut harness = Harness::new();
    let mut manager = harness.app();
    let png = payload(200_000);
    harness.own(SelectionTarget::Clipboard, OwnedSelection::png(png.clone()));
    harness.own(SelectionTarget::Primary, OwnedSelection::text("primary"));
    manager.sync(&mut harness);

    for device in [Device::ExtClipboard, Device::WlrClipboard] {
        assert_eq!(
            manager.offered(device),
            Some(vec!["image/png".to_string()]),
            "{device:?}"
        );
        assert!(manager.read(&mut harness, &mut [], device, "image/png") == *png);
    }
    for device in [Device::ExtPrimary, Device::WlrPrimary] {
        assert_eq!(manager.offered(device), Some(text_types()), "{device:?}");
        assert_eq!(manager.read(&mut harness, &mut [], device, "text/plain"), b"primary");
    }
    // No keyboard focus was involved.
    assert!(manager.selection(Device::Data).is_none());
}

#[test]
fn data_control_sees_a_client_selection() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let mut manager = harness.app();
    harness.focus(&mut app);
    app.copy("text/plain;charset=utf-8", b"copied in an app");
    app.sync(&mut harness);
    manager.sync(&mut harness);

    for device in [Device::ExtClipboard, Device::WlrClipboard] {
        assert_eq!(
            manager.offered(device),
            Some(vec!["text/plain;charset=utf-8".to_string()])
        );
        let read = manager.read(&mut harness, &mut [&mut app], device, "text/plain;charset=utf-8");
        assert_eq!(read, b"copied in an app", "{device:?}");
    }
}

#[test]
fn data_control_sets_both_selections() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let mut manager = harness.app();
    harness.focus(&mut app);

    // ext: the clipboard, over one of Skarn's.
    let owned = harness.own(SelectionTarget::Clipboard, OwnedSelection::text("Skarn's"));
    manager.ext_copy(SelectionTarget::Clipboard, "text/plain", b"from ext");
    manager.sync(&mut harness);
    app.sync(&mut harness);
    assert_eq!(app.offered(Device::Data), Some(vec!["text/plain".to_string()]));
    assert_eq!(
        app.read(&mut harness, &mut [&mut manager], Device::Data, "text/plain"),
        b"from ext"
    );
    assert!(current_owned(&harness.seat, SelectionTarget::Clipboard).is_none());
    assert!(!clear_owned(
        &harness.display.handle(),
        &harness.seat,
        SelectionTarget::Clipboard,
        owned
    ));

    // wlr: the primary selection (version 2).
    manager.wlr_copy(SelectionTarget::Primary, "text/plain", b"from wlr");
    manager.sync(&mut harness);
    app.sync(&mut harness);
    assert_eq!(
        app.read(&mut harness, &mut [&mut manager], Device::Primary, "text/plain"),
        b"from wlr"
    );

    // The ext device sees what wlr set, and the handler heard both (for the X clients).
    assert_eq!(
        manager.offered(Device::ExtPrimary),
        Some(vec!["text/plain".to_string()])
    );
    let heard: Vec<SelectionTarget> = harness
        .state
        .client_selections
        .iter()
        .map(|(target, _)| *target)
        .collect();
    assert_eq!(heard, [SelectionTarget::Clipboard, SelectionTarget::Primary]);

    // wlr: the clipboard replaces ext's, whose source is cancelled.
    manager.wlr_copy(SelectionTarget::Clipboard, "text/plain", b"from wlr too");
    manager.sync(&mut harness);
    app.sync(&mut harness);
    assert_eq!(manager.seen.cancelled.len(), 1);
    assert_eq!(
        app.read(&mut harness, &mut [&mut manager], Device::Data, "text/plain"),
        b"from wlr too"
    );
}

/*
 * Pastes into the panel's fields (the whole compositor: the seat harness)
 */

/// Sends what `peer` queued and returns once the compositor of `harness` answered everything.
fn skarn_sync(peer: &mut Peer, harness: &mut SeatHarness) {
    let syncs = peer.seen.syncs;
    let _callback = peer.conn.display().sync(&peer.qh, ());
    for _ in 0..16 {
        let _ = peer.conn.flush();
        harness.dispatch();
        peer.queue.blocking_dispatch(&mut peer.seen).expect("client dispatch");
        if peer.seen.syncs > syncs {
            return;
        }
    }
    panic!("the compositor never answered wl_display.sync");
}

/// A regular client of the whole compositor, with every selection device it sees.
fn skarn_peer(harness: &mut SeatHarness) -> Peer {
    let (server, stream) = UnixStream::pair().expect("a socket pair");
    let client = harness
        .state
        .display_handle
        .insert_client(server, Arc::new(ClientState::default()))
        .expect("a client");
    let mut peer = Peer::new(client, stream);
    skarn_sync(&mut peer, harness);
    peer.bind_globals();
    skarn_sync(&mut peer, harness);
    peer
}

/// Runs the compositor and `peer` until a paste arrives; what arrived.
fn pasted(harness: &mut SeatHarness, peer: &mut Peer) -> Vec<(ShellId, String)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        harness.dispatch();
        peer.pump();
        let pastes = harness.state.take_pastes();
        if !pastes.is_empty() {
            return pastes;
        }
        assert!(Instant::now() < deadline, "the paste never arrived");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_paste_reads_a_clients_text_without_blocking() {
    let Some(mut harness) = SeatHarness::new() else {
        return;
    };
    let mut peer = skarn_peer(&mut harness);
    let field = ShellId(7);
    peer.ext_copy(
        SelectionTarget::Clipboard,
        "text/plain;charset=utf-8",
        "grüße\nzwei".as_bytes(),
    );
    skarn_sync(&mut peer, &mut harness);
    assert!(harness.state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, field));
    assert!(
        harness.state.take_pastes().is_empty(),
        "nothing before the owner answered"
    );
    assert_eq!(pasted(&mut harness, &mut peer), [(field, "grüße\nzwei".to_owned())]);
    assert!(harness.state.selection.pastes.reading.is_empty());

    // An owner offering plain `text/plain` only is read as that; at most `limit` bytes, a char
    // cut off at the limit left out.
    peer.ext_copy(SelectionTarget::Clipboard, "text/plain", "ååååå".as_bytes());
    skarn_sync(&mut peer, &mut harness);
    assert!(harness.state.read_selection_text(7, PASTE_TIMEOUT, field));
    assert_eq!(pasted(&mut harness, &mut peer), [(field, "ååå".to_owned())]);

    // No text on the clipboard: nothing to read.
    peer.ext_copy(SelectionTarget::Clipboard, "image/png", b"\x89PNG");
    skarn_sync(&mut peer, &mut harness);
    assert!(!harness.state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, field));
    // Only the clipboard: the primary selection is never pasted.
    peer.ext_copy(SelectionTarget::Primary, "text/plain", b"primary");
    skarn_sync(&mut peer, &mut harness);
    assert!(!harness.state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, field));
    assert!(harness.state.selection.pastes.reading.is_empty());
}

#[test]
fn skarns_own_clipboard_pastes_at_once_and_a_silent_owner_times_out() {
    let Some(mut harness) = SeatHarness::new() else {
        return;
    };
    let state = &mut harness.state;
    assert!(
        !state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, ShellId(1)),
        "an empty clipboard"
    );
    state.set_compositor_clipboard(CompositorSelection::Text(Arc::from("recognised text")));
    assert!(state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, ShellId(1)));
    assert_eq!(state.take_pastes(), [(ShellId(1), "recognised text".to_owned())]);
    state.set_compositor_clipboard(CompositorSelection::Png(Arc::from(&b"\x89PNG"[..])));
    assert!(!state.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, ShellId(1)));

    // An owner that never writes nor closes: given up after the timeout, with nothing pasted.
    let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
    assert!(harness
        .state
        .read_paste(read, PASTE_LIMIT, Duration::from_millis(20), ShellId(2)));
    rustix::io::write(&write, b"partial").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !harness.state.selection.pastes.reading.is_empty() {
        assert!(Instant::now() < deadline, "the paste never timed out");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .unwrap();
    }
    assert!(harness.state.take_pastes().is_empty());

    // A newer paste for the same surface replaces one being read.
    let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
    assert!(harness.state.read_paste(read, PASTE_LIMIT, PASTE_TIMEOUT, ShellId(3)));
    let (newer, newer_write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
    assert!(harness.state.read_paste(newer, PASTE_LIMIT, PASTE_TIMEOUT, ShellId(3)));
    rustix::io::write(&write, b"old").unwrap();
    drop(write);
    rustix::io::write(&newer_write, b"new").unwrap();
    drop(newer_write);
    let deadline = Instant::now() + Duration::from_secs(10);
    let pastes = loop {
        harness.dispatch();
        let pastes = harness.state.take_pastes();
        if !pastes.is_empty() {
            break pastes;
        }
        assert!(Instant::now() < deadline, "the paste never arrived");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(pastes, [(ShellId(3), "new".to_owned())]);
}

#[test]
fn a_paste_cut_off_mid_char_drops_it_and_invalid_bytes_are_replaced() {
    assert_eq!(paste_text("aå".as_bytes()[..2].to_vec()), "a");
    assert_eq!(paste_text(b"a\xffb".to_vec()), "a\u{fffd}b");
    assert_eq!(paste_text(Vec::new()), "");
}
