//! `wp_color_manager_v1` as clients see it, in one process: Windows scRGB and the stability of
//! the preferred description.
//!
//! [`TestState`] is a compositor with surfaces, the real [`ColorManagementState`] and one output
//! whose colour state the tests change. Clients are wayland-client connections over socket
//! pairs; both ends take turns until the answer to a `wl_display.sync` arrives (the harness of
//! `src/effects/protocol/tests.rs`).
//!
//! What is covered: `windows_scrgb` in the feature list, `create_windows_scrgb` answering with a
//! ready description of the right identity (equal to the same parametric description and across
//! creations), `get_information` being refused as the protocol says, the description reaching a
//! surface on commit, the preferred description of an HDR output staying PQ/BT.2020 while a client
//! uses scRGB, and `preferred_changed` being sent only when the output's colour state really
//! changed, however often a client sets, unsets and queries descriptions.

use std::os::unix::net::UnixStream;

use smithay::{
    output::{Output, PhysicalProperties, Subpixel},
    reexports::wayland_server::{
        protocol::wl_surface::WlSurface as ServerSurface, Client, Display,
    },
    wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState},
};
use wayland_client::{
    backend::protocol::ProtocolError,
    delegate_noop,
    protocol::{wl_callback::WlCallback, wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_surface::WlSurface},
    Connection, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::WpColorManagementSurfaceV1,
    wp_color_manager_v1::{self, Feature, Primaries, RenderIntent, TransferFunction as WireTf, WpColorManagerV1},
    wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};

use super::{preferred_description, ColorManagementHandler, ColorManagementState, SUPPORTED_FEATURES};
use crate::{
    client::{test_client, ClientState},
    color::{ImageDescription, OutputColorState, SdrTransfer},
};

/*
 * The compositor
 */

/// A compositor with surfaces and the colour management global.
struct TestState {
    compositor: CompositorState,
    color: ColorManagementState,
    /// The only output, shown on by every surface (`None`: surfaces have no output).
    output: Option<Output>,
    /// The output's colour state.
    output_state: OutputColorState,
    /// For each commit, whether it changed the surface's description.
    commits: Vec<bool>,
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

    fn commit(&mut self, surface: &ServerSurface) {
        self.commits.push(ColorManagementState::commit_surface(surface));
    }
}
crate::dispatch::delegate_compositor!(TestState);

impl ColorManagementHandler for TestState {
    fn color_management_state(&mut self) -> &mut ColorManagementState {
        &mut self.color
    }

    fn output_color_state(&self, _output: &Output) -> OutputColorState {
        self.output_state
    }

    fn preferred_output(&self, _surface: &ServerSurface) -> Option<Output> {
        self.output.clone()
    }
}
crate::delegate_color_management!(TestState);

fn hdr() -> OutputColorState {
    OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)
}

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
}

impl Harness {
    fn new(output_state: OutputColorState) -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let compositor = CompositorState::new::<TestState>(&dh);
        let color = ColorManagementState::new::<TestState>(&dh);
        let output = Output::new(
            "TEST-1".into(),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        let state = TestState {
            compositor,
            color,
            output: Some(output),
            output_state,
            commits: Vec::new(),
        };
        Harness { display, state }
    }

    /// A regular client that has bound the compositor and the colour manager (version 1).
    fn app(&mut self) -> Peer {
        let (client, stream) = test_client(&self.display, ClientState::default());
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        let (registry, qh) = (&peer.registry, &peer.qh);
        peer.globals = Some(Globals {
            compositor: registry.bind(peer.name("wl_compositor"), 1, qh, ()),
            manager: registry.bind(peer.name("wp_color_manager_v1"), 1, qh, ()),
        });
        peer.sync(self);
        peer
    }

    /// Handles what the clients sent, sends the answers and the queued information, as a turn of
    /// the main loop does.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.state.color.flush_information();
        self.display.flush_clients().unwrap();
    }

    /// The compositor's object for `peer`'s `surface`.
    fn surface(&self, peer: &Peer, surface: &WlSurface) -> ServerSurface {
        peer.client
            .object_from_protocol_id(&self.display.handle(), surface.id().protocol_id())
            .expect("a live surface")
    }

    /// The output changes to `state`, announced as the backend does.
    fn set_output(&mut self, state: OutputColorState) {
        self.state.output_state = state;
        let output = self.state.output.clone().expect("an output");
        ColorManagementState::output_changed(&mut self.state, &output, &state);
        self.display.flush_clients().unwrap();
    }

    /// The preferred description of `surface` as the protocol resolves it right now.
    fn preferred(&self, surface: &ServerSurface) -> ImageDescription {
        preferred_description(&self.state, surface)
    }
}

/*
 * The clients
 */

/// How an image description object ended up.
#[derive(Clone, Debug, PartialEq)]
enum Fate {
    Pending,
    Ready(u32),
    Failed,
}

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    features: Vec<Feature>,
    /// The fate of each image description, by the index in its user data.
    descriptions: Vec<Fate>,
    /// The events of each information object, by index, as text.
    information: Vec<Vec<String>>,
    /// The identities of the `preferred_changed` events of each feedback object, by index.
    preferred_changed: Vec<Vec<u32>>,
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
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<WpColorManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_color_manager_v1::Event::SupportedFeature {
            feature: WEnum::Value(feature),
        } = event
        {
            seen.features.push(feature);
        }
    }
}

impl wayland_client::Dispatch<WpImageDescriptionV1, usize> for Seen {
    fn event(
        seen: &mut Self,
        _description: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        index: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.descriptions[*index] = match event {
            wp_image_description_v1::Event::Ready { identity } => Fate::Ready(identity),
            wp_image_description_v1::Event::Failed { .. } => Fate::Failed,
            _ => return,
        };
    }
}

impl wayland_client::Dispatch<WpImageDescriptionInfoV1, usize> for Seen {
    fn event(
        seen: &mut Self,
        _info: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        index: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.information[*index].push(format!("{event:?}"));
    }
}

impl wayland_client::Dispatch<WpColorManagementSurfaceFeedbackV1, usize> for Seen {
    fn event(
        seen: &mut Self,
        _feedback: &WpColorManagementSurfaceFeedbackV1,
        event: wp_color_management_surface_feedback_v1::Event,
        index: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_color_management_surface_feedback_v1::Event::PreferredChanged { identity } = event {
            seen.preferred_changed[*index].push(identity);
        }
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: WpColorManagementSurfaceV1);
delegate_noop!(Seen: WpImageDescriptionCreatorParamsV1);

struct Globals {
    compositor: WlCompositor,
    manager: WpColorManagerV1,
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
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched; the protocol error that ended the connection instead (`None`: it just closed).
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), Option<ProtocolError>> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => return Err(self.conn.protocol_error()),
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A roundtrip that must not end the connection.
    fn sync(&mut self, harness: &mut Harness) {
        if let Err(err) = self.roundtrip(harness) {
            panic!("the connection ended: {err:?}");
        }
    }

    fn name(&self, interface: &str) -> u32 {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    fn surface(&self) -> WlSurface {
        self.globals().compositor.create_surface(&self.qh, ())
    }

    /// A new description slot of the client's book-keeping.
    fn slot(&mut self) -> usize {
        self.seen.descriptions.push(Fate::Pending);
        self.seen.descriptions.len() - 1
    }

    /// `create_windows_scrgb`, answered.
    fn scrgb(&mut self, harness: &mut Harness) -> (WpImageDescriptionV1, usize) {
        let index = self.slot();
        let description = self.globals().manager.create_windows_scrgb(&self.qh, index);
        self.sync(harness);
        (description, index)
    }

    /// A parametric description: `tf` and `primaries`, with `luminances` (min in 1/10000 cd/m²,
    /// max, reference) when given.
    fn parametric(
        &mut self,
        harness: &mut Harness,
        tf: WireTf,
        primaries: Primaries,
        luminances: Option<(u32, u32, u32)>,
    ) -> (WpImageDescriptionV1, usize) {
        let index = self.slot();
        let creator = self.globals().manager.create_parametric_creator(&self.qh, ());
        creator.set_tf_named(tf);
        creator.set_primaries_named(primaries);
        if let Some((min, max, reference)) = luminances {
            creator.set_luminances(min, max, reference);
        }
        let description = creator.create(&self.qh, index);
        self.sync(harness);
        (description, index)
    }

    fn fate(&self, index: usize) -> Fate {
        self.seen.descriptions[index].clone()
    }

    fn identity(&self, index: usize) -> u32 {
        match self.fate(index) {
            Fate::Ready(identity) => identity,
            other => panic!("description {index} is {other:?}, not ready"),
        }
    }

    /// A feedback object of `surface`; its index in `preferred_changed`.
    fn feedback(&mut self, surface: &WlSurface) -> (WpColorManagementSurfaceFeedbackV1, usize) {
        self.seen.preferred_changed.push(Vec::new());
        let index = self.seen.preferred_changed.len() - 1;
        (self.globals().manager.get_surface_feedback(surface, &self.qh, index), index)
    }

    /// `get_preferred` on `feedback`, answered: the identity the client was told.
    fn preferred(&mut self, harness: &mut Harness, feedback: &WpColorManagementSurfaceFeedbackV1) -> u32 {
        let index = self.slot();
        let _description = feedback.get_preferred(&self.qh, index);
        self.sync(harness);
        self.identity(index)
    }

    /// `get_information` on `description`, answered: the events, as text.
    fn information(&mut self, harness: &mut Harness, description: &WpImageDescriptionV1) -> Vec<String> {
        self.seen.information.push(Vec::new());
        let index = self.seen.information.len() - 1;
        let _info = description.get_information(&self.qh, index);
        self.sync(harness);
        self.seen.information[index].clone()
    }
}

/*
 * Tests
 */

#[test]
fn windows_scrgb_is_advertised() {
    let mut harness = Harness::new(OutputColorState::SDR);
    let peer = harness.app();
    assert_eq!(peer.seen.features.len(), SUPPORTED_FEATURES.len());
    assert!(peer.seen.features.contains(&Feature::WindowsScrgb), "{:?}", peer.seen.features);
    // The global is version 1 and `create_windows_scrgb` has no `since`: it is a version 1 request.
    let (_, _, version) = peer.seen.globals.iter().find(|(_, i, _)| i == "wp_color_manager_v1").unwrap();
    assert_eq!(*version, 1);
}

#[test]
fn create_windows_scrgb_is_ready_at_once() {
    let mut harness = Harness::new(OutputColorState::SDR);
    let mut peer = harness.app();
    let (_description, index) = peer.scrgb(&mut harness);
    assert!(matches!(peer.fate(index), Fate::Ready(identity) if identity != 0), "{:?}", peer.fate(index));
}

#[test]
fn two_scrgb_descriptions_and_the_parametric_one_with_the_same_values_share_an_identity() {
    let mut harness = Harness::new(OutputColorState::SDR);
    let mut peer = harness.app();
    let (_a, a) = peer.scrgb(&mut harness);
    let (_b, b) = peer.scrgb(&mut harness);
    assert_eq!(peer.identity(a), peer.identity(b));
    // Extended linear in sRGB primaries, 1.0 = 80 cd/m², reference white 203: the same description.
    let (_parametric, p) = peer.parametric(
        &mut harness,
        WireTf::ExtLinear,
        Primaries::Srgb,
        Some((0, 80, 203)),
    );
    assert_eq!(peer.identity(p), peer.identity(a));
    // And another client sees the same number.
    let mut other = harness.app();
    let (_c, c) = other.scrgb(&mut harness);
    assert_eq!(other.identity(c), peer.identity(a));
    // A different description does not.
    let (_srgb, s) = peer.parametric(&mut harness, WireTf::Srgb, Primaries::Srgb, None);
    assert_ne!(peer.identity(s), peer.identity(a));
}

#[test]
fn windows_scrgb_does_not_allow_get_information() {
    let mut harness = Harness::new(OutputColorState::SDR);
    let mut peer = harness.app();
    let (description, _) = peer.scrgb(&mut harness);
    let _info = description.get_information(&peer.qh, 0);
    peer.seen.information.push(Vec::new());
    let error = peer.roundtrip(&mut harness).expect_err("the protocol error ends the connection");
    let error = error.expect("a protocol error");
    assert_eq!(error.object_interface, "wp_image_description_v1");
    assert_eq!(error.code, wp_image_description_v1::Error::NoInformation as u32);
}

#[test]
fn windows_scrgb_reaches_the_surface_on_commit() {
    let mut harness = Harness::new(hdr());
    let mut peer = harness.app();
    let (scrgb, _) = peer.scrgb(&mut harness);
    let surface = peer.surface();
    let colour = peer.globals().manager.get_surface(&surface, &peer.qh, ());
    colour.set_image_description(&scrgb, RenderIntent::Perceptual);
    peer.sync(&mut harness);
    let server = harness.surface(&peer, &surface);
    // Double buffered: nothing before the commit.
    assert_eq!(ColorManagementState::surface_description(&server), None);
    surface.commit();
    peer.sync(&mut harness);
    assert_eq!(
        ColorManagementState::surface_description(&server),
        Some(ImageDescription::WINDOWS_SCRGB)
    );
    assert_eq!(harness.state.commits, [true]);
    // The same description again is no change; unsetting is one.
    colour.set_image_description(&scrgb, RenderIntent::Relative);
    surface.commit();
    peer.sync(&mut harness);
    assert_eq!(harness.state.commits, [true, false]);
    colour.unset_image_description();
    surface.commit();
    peer.sync(&mut harness);
    assert_eq!(ColorManagementState::surface_description(&server), None);
    assert_eq!(harness.state.commits, [true, false, true]);
}

#[test]
fn an_hdr_outputs_preferred_description_stays_pq_while_a_client_uses_scrgb() {
    let mut harness = Harness::new(hdr());
    let mut peer = harness.app();
    let surface = peer.surface();
    let (feedback, index) = peer.feedback(&surface);
    peer.sync(&mut harness);
    let server = harness.surface(&peer, &surface);
    assert_eq!(harness.preferred(&server), hdr().description);
    // The preferred description is PQ / BT.2020, as `get_information` says.
    let slot = peer.slot();
    let preferred_object = feedback.get_preferred(&peer.qh, slot);
    peer.sync(&mut harness);
    let preferred = peer.identity(slot);
    let events = peer.information(&mut harness, &preferred_object);
    assert!(events.iter().any(|e| e.contains("St2084Pq")), "{events:?}");
    assert!(events.iter().any(|e| e.contains("Bt2020")), "{events:?}");

    // The client picks scRGB for its swapchain.
    let (scrgb, scrgb_index) = peer.scrgb(&mut harness);
    assert_ne!(peer.identity(scrgb_index), preferred);
    let colour = peer.globals().manager.get_surface(&surface, &peer.qh, ());
    colour.set_image_description(&scrgb, RenderIntent::Perceptual);
    surface.commit();
    peer.sync(&mut harness);
    assert_eq!(
        ColorManagementState::surface_description(&server),
        Some(ImageDescription::WINDOWS_SCRGB)
    );
    // Neither the preferred description nor its announcements changed.
    assert_eq!(harness.preferred(&server), hdr().description);
    assert_eq!(peer.preferred(&mut harness, &feedback), preferred);
    assert!(peer.seen.preferred_changed[index].is_empty(), "{:?}", peer.seen.preferred_changed);
}

/// A client that sets, unsets and queries descriptions over and over, as a game recreating its
/// swapchain does, gets no `preferred_changed` while the output's colour state stays what it is,
/// one per real change, and the same identity from every `get_preferred` in between.
#[test]
fn preferred_changed_is_sent_only_for_real_changes() {
    let mut harness = Harness::new(hdr());
    let mut peer = harness.app();
    let surface = peer.surface();
    let (feedback, index) = peer.feedback(&surface);
    let colour = peer.globals().manager.get_surface(&surface, &peer.qh, ());
    peer.sync(&mut harness);
    let server = harness.surface(&peer, &surface);
    let hdr_identity = peer.preferred(&mut harness, &feedback);
    let (scrgb, _) = peer.scrgb(&mut harness);
    let (pq, _) = peer.parametric(&mut harness, WireTf::St2084Pq, Primaries::Bt2020, None);

    for round in 0..40 {
        match round % 3 {
            0 => colour.set_image_description(&scrgb, RenderIntent::Perceptual),
            1 => colour.set_image_description(&pq, RenderIntent::Perceptual),
            _ => colour.unset_image_description(),
        }
        surface.commit();
        peer.sync(&mut harness);
        assert_eq!(peer.preferred(&mut harness, &feedback), hdr_identity, "round {round}");
        // A fresh feedback object learns the same identity.
        let (fresh, fresh_index) = peer.feedback(&surface);
        assert_eq!(peer.preferred(&mut harness, &fresh), hdr_identity, "round {round}");
        fresh.destroy();
        // The backend re-announcing an unchanged output, or a surface's output, is no change.
        let output = harness.state.output.clone().unwrap();
        ColorManagementState::output_changed(&mut harness.state, &output, &hdr());
        ColorManagementState::surface_output_changed(&mut harness.state, &server);
        peer.sync(&mut harness);
        assert!(peer.seen.preferred_changed[fresh_index].is_empty());
    }
    assert!(peer.seen.preferred_changed[index].is_empty(), "{:?}", peer.seen.preferred_changed);

    // A surface without a primary scanout output (occluded) keeps what it knew.
    let output = harness.state.output.take().expect("an output");
    ColorManagementState::surface_output_changed(&mut harness.state, &server);
    peer.sync(&mut harness);
    assert_eq!(peer.preferred(&mut harness, &feedback), hdr_identity);
    assert!(peer.seen.preferred_changed[index].is_empty());
    harness.state.output = Some(output);

    // A real change is announced once, however often the backend repeats it, and `get_preferred`
    // then answers what was announced.
    for _ in 0..5 {
        harness.set_output(OutputColorState::SDR);
        peer.sync(&mut harness);
    }
    let sdr_identity = peer.preferred(&mut harness, &feedback);
    assert_ne!(sdr_identity, hdr_identity);
    assert_eq!(peer.seen.preferred_changed[index], [sdr_identity]);
    harness.set_output(hdr());
    harness.set_output(hdr());
    peer.sync(&mut harness);
    assert_eq!(peer.seen.preferred_changed[index], [sdr_identity, hdr_identity]);
    assert_eq!(peer.preferred(&mut harness, &feedback), hdr_identity);
}
