//! `ext-background-effect-v1` and KDE's blur as clients see them, in one process.
//!
//! [`TestState`] is a compositor with surfaces (and subsurfaces) and the real
//! [`BackgroundEffectState`]; its commit handler does what Skarn's does (`commit_surface`) and
//! records whether the commit changed what the surface asks for. Clients are wayland-client
//! connections over socket pairs, inserted with the [`ClientState`] (and so the role) a real client
//! has; both ends take turns until the answer to a `wl_display.sync` arrives, as in the xdg-foreign
//! harness (`src/foreign/tests.rs`).
//!
//! What is covered: who sees the globals, the capability on bind and on change, the error of a
//! second object, the copy semantics of a region, double buffering, the initial empty region,
//! `null`, `destroy`, `surface_destroyed`, the region conversion on the wire, KDE's `null` = whole
//! surface, `unset` and `release`, the ext request winning, and subsurface requests being stored.

use std::os::unix::net::UnixStream;

use smithay::{
    delegate_compositor,
    reexports::wayland_server::{
        backend::ClientData, protocol::wl_surface::WlSurface as ServerSurface, Client, Display, Resource as _,
    },
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        security_context::SecurityContext,
    },
};
use wayland_client::{
    backend::protocol::ProtocolError,
    delegate_noop,
    protocol::{
        wl_callback::WlCallback, wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
        wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, Capability, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};

use super::{BackgroundEffectHandler, BackgroundEffectState};
use crate::{
    client::{test_client, ClientRole, ClientState},
    effects::client::{client_blur, BlurShape, BlurSource, ClientBlur, MAX_RECTS},
};

/*
 * The compositor
 */

/// A compositor with surfaces and the two blur protocols.
struct TestState {
    compositor: CompositorState,
    effects: BackgroundEffectState,
    /// For each commit, whether it changed what its surface asks for.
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
        let changed = BackgroundEffectState::commit_surface(surface);
        self.commits.push(changed);
    }
}
delegate_compositor!(TestState);

impl BackgroundEffectHandler for TestState {
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState {
        &mut self.effects
    }
}
crate::delegate_background_effect!(TestState);

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
}

impl Harness {
    fn new() -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let compositor = CompositorState::new::<TestState>(&dh);
        let effects = BackgroundEffectState::new::<TestState>(&dh, true);
        let state = TestState {
            compositor,
            effects,
            commits: Vec::new(),
        };
        Harness { display, state }
    }

    /// A client with `data` (its role); it has seen the registry.
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        peer
    }

    /// A regular client that has bound both managers.
    fn app(&mut self) -> Peer {
        let mut peer = self.connect(ClientState::default());
        peer.bind_globals();
        peer.sync(self);
        peer
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// The compositor's object for `peer`'s `surface`.
    fn surface(&self, peer: &Peer, surface: &WlSurface) -> ServerSurface {
        peer.client
            .object_from_protocol_id(&self.display.handle(), surface.id().protocol_id())
            .expect("a live surface")
    }

    /// What the last commit of `peer`'s `surface` left as its request.
    fn blur(&self, peer: &Peer, surface: &WlSurface) -> Option<ClientBlur> {
        client_blur(&self.surface(peer, surface))
    }
}

fn sandboxed(creator: &Client) -> ClientState {
    ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.Browser".into()),
        instance_id: None,
        creator_client_id: creator.id(),
    }))
}

/*
 * The clients
 */

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// The flags of every `capabilities` event, in order.
    capabilities: Vec<u32>,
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

impl wayland_client::Dispatch<ExtBackgroundEffectManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let ext_background_effect_manager_v1::Event::Capabilities { flags } = event else {
            return;
        };
        seen.capabilities
            .push(flags.into_result().map(|flags| flags.bits()).unwrap_or(u32::MAX));
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: WlSubcompositor);
delegate_noop!(Seen: WlSubsurface);
delegate_noop!(Seen: WlRegion);
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ExtBackgroundEffectSurfaceV1);
delegate_noop!(Seen: OrgKdeKwinBlurManager);
delegate_noop!(Seen: OrgKdeKwinBlur);

/// The globals a client binds.
struct Globals {
    compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    ext: ExtBackgroundEffectManagerV1,
    kde: OrgKdeKwinBlurManager,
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

/// A rectangle in surface-local coordinates.
fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (w, h).into())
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
    /// dispatched. When the compositor ended the connection instead, the protocol error it
    /// posted, or `None` when it just closed it.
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

    /// Whether the registry listed `interface`.
    fn sees(&self, interface: &str) -> bool {
        self.seen.globals.iter().any(|(_, other, _)| other == interface)
    }

    fn name(&self, interface: &str) -> u32 {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0
    }

    /// Binds the compositor, the subcompositor and both managers, each at version 1.
    fn bind_globals(&mut self) {
        let (registry, qh) = (&self.registry, &self.qh);
        self.globals = Some(Globals {
            compositor: registry.bind(self.name("wl_compositor"), 1, qh, ()),
            subcompositor: registry.bind(self.name("wl_subcompositor"), 1, qh, ()),
            ext: registry.bind(self.name("ext_background_effect_manager_v1"), 1, qh, ()),
            kde: registry.bind(self.name("org_kde_kwin_blur_manager"), 1, qh, ()),
        });
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    fn surface(&self) -> WlSurface {
        self.globals().compositor.create_surface(&self.qh, ())
    }

    fn subsurface(&self, parent: &WlSurface) -> WlSurface {
        let surface = self.surface();
        let _ = self
            .globals()
            .subcompositor
            .get_subsurface(&surface, parent, &self.qh, ());
        surface
    }

    fn ext(&self, surface: &WlSurface) -> ExtBackgroundEffectSurfaceV1 {
        self.globals().ext.get_background_effect(surface, &self.qh, ())
    }

    fn kde(&self, surface: &WlSurface) -> OrgKdeKwinBlur {
        self.globals().kde.create(surface, &self.qh, ())
    }

    /// A `wl_region` of these operations: `true` adds, `false` subtracts.
    fn region(&self, ops: &[(bool, Rectangle<i32, Logical>)]) -> WlRegion {
        let region = self.globals().compositor.create_region(&self.qh, ());
        for (add, rect) in ops {
            let (x, y, w, h) = (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h);
            if *add {
                region.add(x, y, w, h);
            } else {
                region.subtract(x, y, w, h);
            }
        }
        region
    }

    /// A region of one rectangle.
    fn one(&self, rect: Rectangle<i32, Logical>) -> WlRegion {
        self.region(&[(true, rect)])
    }

    /// Commits `surface` and waits for the compositor to have handled it.
    fn commit(&mut self, harness: &mut Harness, surface: &WlSurface) {
        surface.commit();
        self.sync(harness);
    }
}

/// Asserts that `result` is the protocol error `code` of `interface`.
fn assert_error(result: Result<(), Option<ProtocolError>>, interface: &str, code: u32) {
    let err = result
        .expect_err("a protocol error")
        .expect("a protocol error, not just a closed connection");
    assert_eq!(
        (err.object_interface.as_str(), err.code),
        (interface, code),
        "{}",
        err.message
    );
}

fn ext_request(rects: Vec<Rectangle<i32, Logical>>) -> Option<ClientBlur> {
    ClientBlur::new(BlurShape::Rects(rects), BlurSource::Ext)
}

/*
 * Who sees it
 */

#[test]
fn regular_and_sandboxed_clients_see_both_globals() {
    let mut harness = Harness::new();
    let regular = harness.connect(ClientState::default());
    let browser = harness.connect(sandboxed(&regular.client));
    for peer in [&regular, &browser] {
        assert!(peer.sees("ext_background_effect_manager_v1"));
        assert!(peer.sees("org_kde_kwin_blur_manager"));
        let versions: Vec<_> = peer
            .seen
            .globals
            .iter()
            .filter(|(_, interface, _)| interface.contains("background_effect") || interface.contains("kwin_blur"))
            .map(|(_, _, version)| *version)
            .collect();
        assert_eq!(versions, [1, 1]);
    }
}

#[test]
fn portal_dialog_and_typist_clients_see_neither() {
    let mut harness = Harness::new();
    for role in [
        ClientRole::Portal,
        ClientRole::PortalDialog { dialog: 1 },
        ClientRole::Typist,
    ] {
        let peer = harness.connect(ClientState::with_role(role.clone()));
        assert!(!peer.sees("ext_background_effect_manager_v1"), "{role}");
        assert!(!peer.sees("org_kde_kwin_blur_manager"), "{role}");
        assert!(peer.sees("wl_compositor"), "{role}");
    }
}

/*
 * Capabilities
 */

#[test]
fn the_capability_is_sent_on_bind() {
    let mut harness = Harness::new();
    let peer = harness.app();
    assert_eq!(peer.seen.capabilities, [Capability::Blur.bits()]);
}

#[test]
fn a_bind_while_blur_is_off_gets_no_flags() {
    let mut harness = Harness::new();
    harness.state.effects.set_blur_capability(false);
    let peer = harness.app();
    assert_eq!(peer.seen.capabilities, [0]);
}

#[test]
fn a_change_reaches_every_bound_manager_once() {
    let mut harness = Harness::new();
    let mut first = harness.app();
    let mut second = harness.app();
    assert!(harness.state.effects.set_blur_capability(false));
    // Nothing changes when the value is the same: no event.
    assert!(!harness.state.effects.set_blur_capability(false));
    first.sync(&mut harness);
    second.sync(&mut harness);
    assert_eq!(first.seen.capabilities, [1, 0]);
    assert_eq!(second.seen.capabilities, [1, 0]);
    assert!(harness.state.effects.set_blur_capability(true));
    first.sync(&mut harness);
    second.sync(&mut harness);
    assert_eq!(first.seen.capabilities, [1, 0, 1]);
    assert_eq!(second.seen.capabilities, [1, 0, 1]);
}

#[test]
fn a_destroyed_manager_hears_no_more() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    peer.globals().ext.destroy();
    peer.sync(&mut harness);
    assert!(harness.state.effects.managers.is_empty());
    harness.state.effects.set_blur_capability(false);
    peer.sync(&mut harness);
    assert_eq!(peer.seen.capabilities, [1]);
}

#[test]
fn requests_are_kept_while_the_capability_is_off() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 10, 10))));
    peer.commit(&mut harness, &surface);
    harness.state.effects.set_blur_capability(false);
    peer.sync(&mut harness);
    // The protocol stores; the decision not to apply is the renderer's (EFX.8).
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 0, 10, 10)]));
    harness.state.effects.set_blur_capability(true);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 0, 10, 10)]));
}

/*
 * The ext object
 */

#[test]
fn a_second_object_for_a_surface_is_an_error() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let _first = peer.ext(&surface);
    peer.sync(&mut harness);
    let _second = peer.ext(&surface);
    assert_error(peer.roundtrip(&mut harness), "ext_background_effect_manager_v1", 0);
}

#[test]
fn a_new_object_is_fine_once_the_old_one_is_destroyed() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let first = peer.ext(&surface);
    first.destroy();
    let second = peer.ext(&surface);
    second.set_blur_region(Some(&peer.one(rect(1, 2, 3, 4))));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(1, 2, 3, 4)]));
}

#[test]
fn two_surfaces_have_one_object_each() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let (a, b) = (peer.surface(), peer.surface());
    let _ = (peer.ext(&a), peer.ext(&b));
    peer.sync(&mut harness);
}

#[test]
fn the_initial_region_is_empty() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let _effect = peer.ext(&surface);
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
    // Nothing was asked, nothing changed.
    assert_eq!(harness.state.commits, [false]);
}

#[test]
fn a_region_applies_with_the_commit_and_not_before() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 20, 10))));
    peer.sync(&mut harness);
    assert_eq!(harness.blur(&peer, &surface), None);
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 0, 20, 10)]));
    assert_eq!(harness.state.commits, [true]);
    // A commit that asks for nothing new changes nothing.
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.state.commits, [true, false]);
}

#[test]
fn the_region_is_copied_at_the_request() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    let region = peer.one(rect(5, 6, 7, 8));
    effect.set_blur_region(Some(&region));
    region.destroy();
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(5, 6, 7, 8)]));
    // Changing another region afterwards does not reach the surface either.
    let region = peer.one(rect(0, 0, 1, 1));
    effect.set_blur_region(Some(&region));
    region.add(10, 10, 5, 5);
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 0, 1, 1)]));
}

#[test]
fn null_removes_the_effect_at_the_next_commit() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 4, 4))));
    peer.commit(&mut harness, &surface);
    effect.set_blur_region(None);
    peer.sync(&mut harness);
    assert!(harness.blur(&peer, &surface).is_some(), "still the committed request");
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
    assert_eq!(harness.state.commits, [true, true]);
}

#[test]
fn an_empty_region_asks_for_nothing() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 4, 4))));
    peer.commit(&mut harness, &surface);
    effect.set_blur_region(Some(&peer.region(&[])));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
    // One that subtracts everything it added is empty too.
    effect.set_blur_region(Some(
        &peer.region(&[(true, rect(0, 0, 4, 4)), (false, rect(-1, -1, 9, 9))]),
    ));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
}

#[test]
fn destroying_the_object_clears_the_region_at_the_next_commit() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 4, 4))));
    peer.commit(&mut harness, &surface);
    effect.destroy();
    peer.sync(&mut harness);
    assert!(harness.blur(&peer, &surface).is_some());
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
}

#[test]
fn a_request_after_the_surface_is_destroyed_is_an_error() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    surface.destroy();
    peer.sync(&mut harness);
    effect.set_blur_region(None);
    assert_error(peer.roundtrip(&mut harness), "ext_background_effect_surface_v1", 0);
}

#[test]
fn regions_are_resolved_into_disjoint_rectangles() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(
        &peer.region(&[(true, rect(0, 0, 10, 10)), (false, rect(0, 0, 10, 5))]),
    ));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 5, 10, 5)]));
    effect.set_blur_region(Some(
        &peer.region(&[(true, rect(0, 0, 10, 10)), (true, rect(5, 0, 10, 10))]),
    ));
    peer.commit(&mut harness, &surface);
    let request = harness.blur(&peer, &surface).unwrap();
    let BlurShape::Rects(rects) = request.shape else {
        panic!("rectangles")
    };
    let area: i32 = rects.iter().map(|r| r.size.w * r.size.h).sum();
    assert_eq!(area, 150);
    assert!(rects
        .iter()
        .enumerate()
        .all(|(i, a)| rects[i + 1..].iter().all(|b| !a.overlaps(*b))));
}

#[test]
fn a_huge_region_is_bounded() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    let ops: Vec<_> = (0..300)
        .map(|i| (true, rect((i % 30) * 4, (i / 30) * 4, 2, 2)))
        .collect();
    effect.set_blur_region(Some(&peer.region(&ops)));
    peer.commit(&mut harness, &surface);
    let request = harness.blur(&peer, &surface).unwrap();
    let BlurShape::Rects(rects) = request.shape else {
        panic!("rectangles")
    };
    assert!(!rects.is_empty() && rects.len() <= MAX_RECTS, "{}", rects.len());
}

#[test]
fn a_subsurface_request_is_stored() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let parent = peer.surface();
    let child = peer.subsurface(&parent);
    let effect = peer.ext(&child);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 4, 4))));
    peer.commit(&mut harness, &child);
    peer.commit(&mut harness, &parent);
    // Stored; EFX.8 only reads the roots of toplevels, layer surfaces and popups.
    assert_eq!(harness.blur(&peer, &child), ext_request(vec![rect(0, 0, 4, 4)]));
    assert_eq!(harness.blur(&peer, &parent), None);
}

/*
 * KDE
 */

#[test]
fn kde_commit_without_a_region_blurs_the_whole_surface() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let blur = peer.kde(&surface);
    blur.commit();
    peer.sync(&mut harness);
    assert_eq!(harness.blur(&peer, &surface), None, "pending until the surface commits");
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Whole, BlurSource::Kde)
    );
}

#[test]
fn kde_creating_the_object_asks_for_nothing_until_commit() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let blur = peer.kde(&surface);
    blur.set_region(Some(&peer.one(rect(0, 0, 4, 4))));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
}

#[test]
fn kde_region_is_copied_and_null_means_whole() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let blur = peer.kde(&surface);
    let region = peer.one(rect(2, 2, 6, 6));
    blur.set_region(Some(&region));
    region.destroy();
    blur.commit();
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Rects(vec![rect(2, 2, 6, 6)]), BlurSource::Kde)
    );
    blur.set_region(None);
    blur.commit();
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Whole, BlurSource::Kde)
    );
}

#[test]
fn kde_set_region_alone_is_not_pending() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let blur = peer.kde(&surface);
    blur.commit();
    peer.commit(&mut harness, &surface);
    blur.set_region(Some(&peer.one(rect(0, 0, 2, 2))));
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Whole, BlurSource::Kde)
    );
}

#[test]
fn kde_unset_and_release_remove_the_request() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let blur = peer.kde(&surface);
    blur.commit();
    peer.commit(&mut harness, &surface);
    peer.globals().kde.unset(&surface);
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);

    let blur = peer.kde(&surface);
    blur.commit();
    peer.commit(&mut harness, &surface);
    assert!(harness.blur(&peer, &surface).is_some());
    blur.release();
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), None);
}

#[test]
fn an_older_kde_object_released_leaves_the_newer_ones_request() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let old = peer.kde(&surface);
    let new = peer.kde(&surface);
    new.commit();
    old.release();
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Whole, BlurSource::Kde)
    );
}

#[test]
fn the_ext_request_wins_over_kdes() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let kde = peer.kde(&surface);
    kde.commit();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 3, 3))));
    peer.commit(&mut harness, &surface);
    assert_eq!(harness.blur(&peer, &surface), ext_request(vec![rect(0, 0, 3, 3)]));
    // Without an ext request, KDE's shows through.
    effect.set_blur_region(None);
    peer.commit(&mut harness, &surface);
    assert_eq!(
        harness.blur(&peer, &surface),
        ClientBlur::new(BlurShape::Whole, BlurSource::Kde)
    );
}

#[test]
fn a_client_that_goes_away_leaves_no_request_behind() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    let surface = peer.surface();
    let effect = peer.ext(&surface);
    effect.set_blur_region(Some(&peer.one(rect(0, 0, 3, 3))));
    peer.commit(&mut harness, &surface);
    let server = harness.surface(&peer, &surface);
    // The connection closes with the objects still alive: their destruction must not trip.
    drop((effect, surface));
    drop(peer);
    harness.dispatch();
    harness.dispatch();
    assert!(!server.is_alive());
}
