//! wlr-gamma-control as its clients see it, on a whole headless compositor (the seat harness
//! made headless). A headless output has no gamma table, so most tests give it a stand-in
//! ([`Fake`]): what is under test is the protocol and when a table is written and put back, not
//! KMS. The compositor tests need a render node Skarn can render on; without one they print why
//! and pass.

use std::{
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use smithay::{
    output::Output,
    reexports::wayland_server::{backend::ClientData, Client},
    wayland::security_context::SecurityContext,
};
use wayland_client::{
    protocol::{
        wl_callback::WlCallback,
        wl_output::WlOutput,
        wl_registry::{self, WlRegistry},
    },
    Connection, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    client::{ClientRole, ClientState},
    color::ColorMode,
    config::OutputConfig,
    input::seat_tests::{Harness, Watchdog},
};

const MANAGER: &str = "zwlr_gamma_control_manager_v1";
/// The entries of a ramp of the stand-in table.
const SIZE: u32 = 4;

/// The seat harness made headless, with one 320x240 output (`,hdr`: one that can do HDR).
fn headless(spec: &str, mode: ColorMode) -> Option<(Harness, Output)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse(spec).unwrap();
    harness.state.config.outputs.insert(
        spec.name.clone(),
        OutputConfig {
            hdr: mode,
            ..OutputConfig::default()
        },
    );
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    Some((harness, output))
}

fn sdr() -> Option<(Harness, Output)> {
    headless("HEADLESS-1=320x240@60", ColorMode::Sdr)
}

/// Gives the outputs a table: what a CRTC with an untouched one has.
fn fake(harness: &mut Harness) {
    harness.state.gamma.fake = Some(Fake {
        size: SIZE,
        table: identity(SIZE),
        writes: 0,
        refuse: false,
    });
}

fn table(harness: &Harness) -> (Vec<u16>, usize) {
    let fake = harness.state.gamma.fake.as_ref().unwrap();
    (fake.table.clone(), fake.writes)
}

fn is_hdr(harness: &Harness, output: &Output) -> bool {
    let id = output.user_data().get::<OutputId>().unwrap();
    harness.state.backend.devices[&id.node].surfaces[&id.crtc].color.state.is_hdr()
}

/// Turns the event loop (with a short wait, for timers and fences) until `done` holds.
fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(harness) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
    }
}

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// Per `zwlr_gamma_control_v1` (by its index among the client's), what it was told.
    events: Vec<(usize, String)>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(seen: &mut Self, _: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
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

impl wayland_client::Dispatch<ZwlrGammaControlV1, usize> for Seen {
    fn event(
        seen: &mut Self,
        _: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => format!("size {size}"),
            zwlr_gamma_control_v1::Event::Failed => "failed".to_owned(),
            other => format!("{other:?}"),
        };
        seen.events.push((*index, event));
    }
}

wayland_client::delegate_noop!(Seen: ignore WlOutput);
wayland_client::delegate_noop!(Seen: ZwlrGammaControlManagerV1);

/// A client of the compositor.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    objects: usize,
    /// Its server side.
    client: Client,
}

impl Peer {
    fn connect(harness: &mut Harness, data: std::sync::Arc<dyn ClientData>) -> Peer {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        let server = harness
            .state
            .display_handle
            .insert_client(server, data)
            .expect("the client is inserted");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut peer = Peer {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            objects: 0,
            client: server,
        };
        assert!(peer.sync(harness));
        peer
    }

    fn with_role(harness: &mut Harness, role: ClientRole) -> Peer {
        Peer::connect(harness, std::sync::Arc::new(ClientState::with_role(role)))
    }

    fn regular(harness: &mut Harness) -> Peer {
        Peer::with_role(harness, ClientRole::Regular)
    }

    /// Sends what is queued and returns once the compositor answered everything; `false` when
    /// the connection died (a protocol error).
    fn sync(&mut self, harness: &mut Harness) -> bool {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            if self.conn.flush().is_err() {
                return false;
            }
            let until = Instant::now() + Duration::from_millis(2);
            pump_until(harness, "time to pass", |_| Instant::now() >= until);
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                return false;
            }
            if self.seen.syncs > syncs {
                return true;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn offered(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(_, _, version)| *version)
    }

    fn bind<I: Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0;
        self.registry.bind(name, version, &self.qh, ())
    }

    /// A control of the client's `wl_output`; its events are filed under the index returned.
    fn control(&mut self) -> (ZwlrGammaControlV1, usize) {
        let manager: ZwlrGammaControlManagerV1 = self.bind(MANAGER, 1);
        let output: WlOutput = self.bind("wl_output", 4);
        let index = self.objects;
        self.objects += 1;
        (manager.get_gamma_control(&output, &self.qh, index), index)
    }

    fn events(&mut self, index: usize) -> Vec<String> {
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.seen.events)
            .into_iter()
            .partition(|(of, _)| *of == index);
        self.seen.events = others;
        mine.into_iter().map(|(_, event)| event).collect()
    }
}

/// A file holding `entries`, as a client hands its table over.
fn file_of(entries: &[u16]) -> std::fs::File {
    let fd = rustix::fs::memfd_create("gamma", rustix::fs::MemfdFlags::CLOEXEC).expect("a memfd");
    let mut file = std::fs::File::from(fd);
    for entry in entries {
        file.write_all(&entry.to_ne_bytes()).unwrap();
    }
    file
}

/// A table that is not the identity: each ramp its own slope.
fn warm() -> Vec<u16> {
    let ramp = |top: u32| (0..SIZE).map(move |i| (i * top / (SIZE - 1)) as u16);
    ramp(65535).chain(ramp(50000)).chain(ramp(30000)).collect()
}

#[test]
fn the_identity_table_is_three_straight_ramps() {
    assert_eq!(identity(2), [0, 65535, 0, 65535, 0, 65535]);
    let table = identity(256);
    assert_eq!(table.len(), 768);
    for ramp in table.chunks_exact(256) {
        assert_eq!((ramp[0], ramp[255]), (0, 65535));
        assert_eq!(ramp[128], 32896);
        assert!(ramp.windows(2).all(|pair| pair[1] == pair[0] + 257));
    }
}

#[test]
fn a_table_is_read_from_the_start_of_a_file_and_never_waited_for() {
    let table = warm();
    let read = |file: &std::fs::File, size: u32| read_table(file.as_fd().try_clone_to_owned().unwrap(), size);
    assert_eq!(read(&file_of(&table), SIZE).unwrap(), table);
    // Wherever the client left the file's position.
    let file = file_of(&table);
    assert_eq!(read(&file, SIZE).unwrap(), table);
    assert_eq!(read(&file, SIZE).unwrap(), table);
    // Less than three ramps is an error.
    assert!(read(&file_of(&table[..table.len() - 1]), SIZE).is_err());
    assert!(read(&file_of(&[]), SIZE).is_err());
    // An empty pipe would block a reader: it is refused instead.
    let (reader, _writer) = rustix::pipe::pipe().unwrap();
    let started = Instant::now();
    assert!(read_table(reader, SIZE).is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn the_manager_is_offered_to_regular_clients_only() {
    let _watchdog = Watchdog::new("gamma: the_manager_is_offered_to_regular_clients_only");
    let Some((mut harness, _output)) = sdr() else { return };
    let regular = Peer::regular(&mut harness);
    assert_eq!(regular.offered(MANAGER), Some(1));
    let sandboxed = ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: Some("1".into()),
        creator_client_id: regular.client.id(),
    });
    for (who, role) in [
        ("sandboxed", sandboxed),
        ("dialog", ClientRole::PortalDialog { dialog: 1 }),
        ("portal", ClientRole::Portal),
    ] {
        let peer = Peer::with_role(&mut harness, role);
        assert!(peer.offered("wl_output").is_some(), "{who} lists the globals");
        assert_eq!(peer.offered(MANAGER), None, "{who}");
    }
}

#[test]
fn a_headless_output_has_no_table() {
    let _watchdog = Watchdog::new("gamma: a_headless_output_has_no_table");
    let Some((mut harness, _output)) = sdr() else { return };
    let mut peer = Peer::regular(&mut harness);
    let (control, index) = peer.control();
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), ["failed"]);
    // What is sent to a failed control is ignored.
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), [] as [&str; 0]);
}

#[test]
fn one_client_sets_the_table_and_it_is_put_back_when_the_control_goes() {
    let _watchdog = Watchdog::new("gamma: one_client_sets_the_table");
    let Some((mut harness, _output)) = sdr() else { return };
    fake(&mut harness);
    let mut first = Peer::regular(&mut harness);
    let (control, a) = first.control();
    assert!(first.sync(&mut harness));
    assert_eq!(first.events(a), [format!("size {SIZE}")]);
    // Asking is not setting.
    assert_eq!(table(&harness), (identity(SIZE), 0));

    control.set_gamma(file_of(&warm()).as_fd());
    assert!(first.sync(&mut harness));
    assert_eq!(table(&harness), (warm(), 1));
    assert_eq!(first.events(a), [] as [&str; 0]);

    // The output has its control: another one fails, for this client and for any other.
    let (_again, a2) = first.control();
    let mut second = Peer::regular(&mut harness);
    let (_other, b) = second.control();
    assert!(first.sync(&mut harness) && second.sync(&mut harness));
    assert_eq!(first.events(a2), ["failed"]);
    assert_eq!(second.events(b), ["failed"]);
    assert_eq!(table(&harness), (warm(), 1), "and changes nothing");

    // A new table replaces the old one.
    let mut cooler = warm();
    cooler[2 * SIZE as usize + 3] = 40000;
    control.set_gamma(file_of(&cooler).as_fd());
    assert!(first.sync(&mut harness));
    assert_eq!(table(&harness), (cooler, 2));

    // Destroyed: what was there before is back, and the output is free again.
    control.destroy();
    assert!(first.sync(&mut harness));
    assert_eq!(table(&harness), (identity(SIZE), 3));
    let (_other, b2) = second.control();
    assert!(second.sync(&mut harness));
    assert_eq!(second.events(b2), [format!("size {SIZE}")]);
}

#[test]
fn a_client_that_goes_takes_its_table_with_it() {
    let _watchdog = Watchdog::new("gamma: a_client_that_goes_takes_its_table_with_it");
    let Some((mut harness, _output)) = sdr() else { return };
    fake(&mut harness);
    let mut peer = Peer::regular(&mut harness);
    let (control, _) = peer.control();
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(table(&harness).0, warm());
    drop(peer);
    pump_until(&mut harness, "the table to be put back", |harness| table(harness).0 == identity(SIZE));

    // A control that never set anything writes nothing when it goes.
    let writes = table(&harness).1;
    let mut peer = Peer::regular(&mut harness);
    let (control, _) = peer.control();
    assert!(peer.sync(&mut harness));
    control.destroy();
    assert!(peer.sync(&mut harness));
    assert_eq!(table(&harness).1, writes);
}

#[test]
fn a_table_of_the_wrong_size_is_a_protocol_error() {
    let _watchdog = Watchdog::new("gamma: a_table_of_the_wrong_size_is_a_protocol_error");
    let Some((mut harness, _output)) = sdr() else { return };
    fake(&mut harness);
    let mut peer = Peer::regular(&mut harness);
    let (control, _) = peer.control();
    assert!(peer.sync(&mut harness));
    control.set_gamma(file_of(&warm()[..5]).as_fd());
    assert!(!peer.sync(&mut harness), "the connection is closed");
    let error = peer.conn.protocol_error().expect("a protocol error");
    assert_eq!(error.object_interface, "zwlr_gamma_control_v1");
    assert_eq!(error.code, zwlr_gamma_control_v1::Error::InvalidGamma as u32);
    assert_eq!(table(&harness), (identity(SIZE), 0));
}

#[test]
fn a_table_the_driver_refuses_fails_the_control() {
    let _watchdog = Watchdog::new("gamma: a_table_the_driver_refuses_fails_the_control");
    let Some((mut harness, _output)) = sdr() else { return };
    fake(&mut harness);
    let mut peer = Peer::regular(&mut harness);
    let (control, index) = peer.control();
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), [format!("size {SIZE}")]);
    harness.state.gamma.fake.as_mut().unwrap().refuse = true;
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), ["failed"]);
    // The control is gone: the output can have another.
    harness.state.gamma.fake.as_mut().unwrap().refuse = false;
    let (_next, next) = peer.control();
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(next), [format!("size {SIZE}")]);
}

#[test]
fn the_table_is_put_back_when_the_output_goes_and_when_skarn_exits() {
    let _watchdog = Watchdog::new("gamma: the_table_is_put_back_when_the_output_goes");
    let Some((mut harness, output)) = sdr() else { return };
    fake(&mut harness);
    let mut peer = Peer::regular(&mut harness);
    let (control, index) = peer.control();
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), [format!("size {SIZE}")]);

    // Another master wrote its own table while the session was away: back, the client's is
    // written again.
    let node = output.user_data().get::<OutputId>().unwrap().node;
    harness.state.gamma.fake.as_mut().unwrap().table = identity(SIZE);
    harness.state.gamma_reapply(node);
    assert_eq!(table(&harness), (warm(), 2));

    // Skarn exits: the table goes back, and the client hears that its control is over.
    harness.state.gamma_restore_all();
    assert_eq!(table(&harness), (identity(SIZE), 3));
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), ["failed"]);

    // The output is unplugged: the same.
    let (control, index) = peer.control();
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(table(&harness), (warm(), 4));
    harness.state.remove_headless_output(&output.name()).expect("the output is removed");
    assert_eq!(table(&harness), (identity(SIZE), 5));
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), [format!("size {SIZE}"), "failed".to_owned()]);
}

#[test]
fn an_output_in_hdr_takes_no_table() {
    let _watchdog = Watchdog::new("gamma: an_output_in_hdr_takes_no_table");
    let Some((mut harness, output)) = headless("HDR-1=320x240@60,hdr", ColorMode::Sdr) else { return };
    fake(&mut harness);
    let mut peer = Peer::regular(&mut harness);
    let (control, index) = peer.control();
    control.set_gamma(file_of(&warm()).as_fd());
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), [format!("size {SIZE}")]);
    assert_eq!(table(&harness), (warm(), 1));

    // The output enters HDR: ramps for an SDR signal must not bend PQ. The table is put back
    // and the control fails.
    harness.state.toggle_hdr(&output.name());
    if !harness.state.backend.devices.values().any(|device| device.surfaces.values().any(|surface| surface.color.hdr_capable)) {
        eprintln!("skipped: the renderer cannot draw FP16");
        return;
    }
    pump_until(&mut harness, "the output to be in HDR", |harness| is_hdr(harness, &output));
    assert_eq!(table(&harness), (identity(SIZE), 2));
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(index), ["failed"]);

    // And while it is in HDR no control is given, table or not.
    let (_next, next) = peer.control();
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(next), ["failed"]);
    assert_eq!(table(&harness), (identity(SIZE), 2));

    // Back in SDR it has one again.
    harness.state.toggle_hdr(&output.name());
    pump_until(&mut harness, "the output to be in SDR", |harness| !is_hdr(harness, &output));
    let (_next, next) = peer.control();
    assert!(peer.sync(&mut harness));
    assert_eq!(peer.events(next), [format!("size {SIZE}")]);
}
