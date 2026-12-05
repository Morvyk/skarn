//! DRM leasing as its clients see it, on a whole compositor (the seat harness made headless)
//! with a lease global of the machine's GPU and connectors that exist in name only: what is
//! under test is who is offered a headset, what a client is told when one comes, goes or is
//! asked for, and not KMS. A lease itself needs a GPU Skarn is the master of, which a headless
//! compositor is not: here every lease is refused, and that it is refused cleanly is tested.
//! The tests need a render node Skarn can render on and its device node; without them they
//! print why and pass.

use std::{
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::drm::{DrmNode, NodeType},
    reexports::{
        drm::control::{connector, crtc, from_u32},
        wayland_server::{backend::ClientData, Client},
    },
    wayland::security_context::SecurityContext,
};
use wayland_client::{
    protocol::{
        wl_callback::WlCallback,
        wl_registry::{self, WlRegistry},
    },
    Connection, EventQueue, QueueHandle,
};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1::{self, WpDrmLeaseConnectorV1},
    wp_drm_lease_device_v1::{self, WpDrmLeaseDeviceV1},
    wp_drm_lease_request_v1::WpDrmLeaseRequestV1,
    wp_drm_lease_v1::{self, WpDrmLeaseV1},
};

use super::lease::Leasing;
use crate::{
    backend::headless::headless_for_tests,
    client::{ClientRole, ClientState},
    input::seat_tests::{Harness, Watchdog},
};

const DEVICE: &str = "wp_drm_lease_device_v1";

fn connector(id: u32) -> connector::Handle {
    from_u32(id).unwrap()
}

fn crtc(id: u32) -> crtc::Handle {
    from_u32(id).unwrap()
}

/// The harness with the lease global of its GPU, and that GPU.
fn leasing() -> Option<(Harness, DrmNode)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let node = harness.state.backend.primary_node;
    let Some(leasing) = Leasing::new(&harness.state.display_handle, node) else {
        eprintln!("skipped: the GPU's device node cannot be opened");
        return None;
    };
    harness.state.backend.leasing.insert(node, leasing);
    Some((harness, node))
}

fn of(harness: &mut Harness, node: DrmNode) -> &mut Leasing {
    harness.state.backend.leasing.get_mut(&node).unwrap()
}

/// Turns the event loop (with a short wait) until `done` holds.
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
    /// Every event of the lease protocol, in the order it came.
    events: Vec<String>,
    /// The connectors it was told of, in that order.
    connectors: Vec<WpDrmLeaseConnectorV1>,
    /// The file descriptors of the device it was handed.
    fds: Vec<OwnedFd>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(seen: &mut Self, _: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_registry::Event::Global { name, interface, version } => seen.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => seen.globals.retain(|(other, _, _)| *other != name),
            _ => {}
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

impl wayland_client::Dispatch<WpDrmLeaseDeviceV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WpDrmLeaseDeviceV1,
        event: wp_drm_lease_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            wp_drm_lease_device_v1::Event::DrmFd { fd } => {
                seen.fds.push(fd);
                "device fd".to_owned()
            }
            wp_drm_lease_device_v1::Event::Connector { id } => {
                seen.connectors.push(id);
                "device connector".to_owned()
            }
            wp_drm_lease_device_v1::Event::Done => "device done".to_owned(),
            wp_drm_lease_device_v1::Event::Released => "device released".to_owned(),
            other => format!("device {other:?}"),
        };
        seen.events.push(event);
    }

    wayland_client::event_created_child!(Seen, WpDrmLeaseDeviceV1, [
        wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (WpDrmLeaseConnectorV1, ()),
    ]);
}

impl wayland_client::Dispatch<WpDrmLeaseConnectorV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WpDrmLeaseConnectorV1,
        event: wp_drm_lease_connector_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        seen.events.push(match event {
            wp_drm_lease_connector_v1::Event::Name { name } => format!("connector name {name}"),
            wp_drm_lease_connector_v1::Event::Description { description } => format!("connector description {description}"),
            wp_drm_lease_connector_v1::Event::ConnectorId { connector_id } => format!("connector id {connector_id}"),
            wp_drm_lease_connector_v1::Event::Done => "connector done".to_owned(),
            wp_drm_lease_connector_v1::Event::Withdrawn => "connector withdrawn".to_owned(),
            other => format!("connector {other:?}"),
        });
    }
}

impl wayland_client::Dispatch<WpDrmLeaseV1, ()> for Seen {
    fn event(seen: &mut Self, _: &WpDrmLeaseV1, event: wp_drm_lease_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        seen.events.push(match event {
            wp_drm_lease_v1::Event::LeaseFd { .. } => "lease fd".to_owned(),
            wp_drm_lease_v1::Event::Finished => "lease finished".to_owned(),
            other => format!("lease {other:?}"),
        });
    }
}

wayland_client::delegate_noop!(Seen: WpDrmLeaseRequestV1);

/// A client of the compositor.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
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

    /// The GPU's lease device, bound.
    fn device(&self) -> WpDrmLeaseDeviceV1 {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == DEVICE)
            .unwrap_or_else(|| panic!("{DEVICE} is not listed"))
            .0;
        self.registry.bind(name, 1, &self.qh, ())
    }

    /// The lease events since the last call, once the compositor answered everything.
    fn events(&mut self, harness: &mut Harness) -> Vec<String> {
        assert!(self.sync(harness), "the connection lives");
        std::mem::take(&mut self.seen.events)
    }
}

#[test]
fn the_lease_global_is_offered_to_the_session_s_own_programs_only() {
    let _watchdog = Watchdog::new("lease: the_lease_global_is_offered_to_the_session_s_own_programs_only");
    let Some((mut harness, node)) = leasing() else { return };
    of(&mut harness, node).offer(connector(77), crtc(51), "DP-3".into(), "VLV Index HMD".into());
    let regular = Peer::regular(&mut harness);
    assert_eq!(regular.offered(DEVICE), Some(1));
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
        ("typist", ClientRole::Typist),
    ] {
        let peer = Peer::with_role(&mut harness, role);
        assert!(peer.offered("wl_compositor").is_some(), "{who} lists the globals");
        assert_eq!(peer.offered(DEVICE), None, "{who}");
    }
}

#[test]
fn a_headset_is_listed_while_it_is_plugged_in_and_the_session_has_the_gpu() {
    let _watchdog = Watchdog::new("lease: a_headset_is_listed_while_it_is_plugged_in_and_the_session_has_the_gpu");
    let Some((mut harness, node)) = leasing() else { return };
    of(&mut harness, node).offer(connector(77), crtc(51), "DP-3".into(), "VLV Index HMD".into());

    // What is on offer when the client comes, with the device to read its properties from:
    // the GPU's own node, and never one that is the master of it.
    let mut peer = Peer::regular(&mut harness);
    let device = peer.device();
    assert_eq!(
        peer.events(&mut harness),
        [
            "device fd",
            "device connector",
            "connector name DP-3",
            "connector description VLV Index HMD",
            "connector id 77",
            "connector done",
            "device done",
        ]
    );
    let handed = DrmNode::from_file(peer.seen.fds[0].as_fd()).expect("the descriptor is a DRM device");
    assert_eq!(handed.ty(), NodeType::Primary);
    assert_eq!(Some(handed), node.node_with_type(NodeType::Primary).and_then(Result::ok));

    // A second one is plugged in while the client runs: announced whole, with its own `done`.
    of(&mut harness, node).offer(connector(78), crtc(52), "DP-4".into(), "HTC Vive".into());
    assert_eq!(
        peer.events(&mut harness),
        [
            "device connector",
            "connector name DP-4",
            "connector description HTC Vive",
            "connector id 78",
            "connector done",
            "device done",
        ]
    );
    let offered: Vec<&str> = of(&mut harness, node).offered().iter().map(|offer| offer.name.as_str()).collect();
    assert_eq!(offered, ["DP-3", "DP-4"]);

    // The first is unplugged: withdrawn, and no longer on offer; the other stays.
    assert!(of(&mut harness, node).withdraw(connector(77)));
    assert_eq!(peer.events(&mut harness), ["connector withdrawn", "device done"]);
    assert!(!of(&mut harness, node).offers(connector(77)));
    assert!(of(&mut harness, node).offers(connector(78)));
    // A monitor of the desktop that is unplugged was never on offer.
    assert!(!of(&mut harness, node).withdraw(connector(40)));
    assert_eq!(peer.events(&mut harness), [] as [&str; 0]);

    // The session loses the GPU to another virtual terminal, and gets it back.
    of(&mut harness, node).suspend();
    assert_eq!(peer.events(&mut harness), ["connector withdrawn", "device done"]);
    let mut late = Peer::regular(&mut harness);
    let _late_device = late.device();
    assert_eq!(late.events(&mut harness), ["device fd", "device done"], "nothing is on offer meanwhile");
    of(&mut harness, node).resume();
    let back = [
        "device connector",
        "connector name DP-4",
        "connector description HTC Vive",
        "connector id 78",
        "connector done",
        "device done",
    ];
    assert_eq!(peer.events(&mut harness), back);
    assert_eq!(late.events(&mut harness), back);

    // The GPU is unplugged: what it offered is withdrawn and its global is gone.
    of(&mut harness, node).retire();
    assert_eq!(peer.events(&mut harness), ["connector withdrawn", "device done"]);
    assert_eq!(peer.offered(DEVICE), None);
    assert_eq!(Peer::regular(&mut harness).offered(DEVICE), None);
    assert!(of(&mut harness, node).offered().is_empty());
    drop(device);
}

#[test]
fn a_lease_is_refused_where_skarn_is_not_the_master_of_the_gpu() {
    let _watchdog = Watchdog::new("lease: a_lease_is_refused_where_skarn_is_not_the_master_of_the_gpu");
    let Some((mut harness, node)) = leasing() else { return };
    of(&mut harness, node).offer(connector(77), crtc(51), "DP-3".into(), "VLV Index HMD".into());
    let mut peer = Peer::regular(&mut harness);
    let device = peer.device();
    assert_eq!(peer.events(&mut harness).len(), 7);

    // A headless compositor has the GPU's render node and no KMS device: the lease ends at
    // once, the client is not disconnected, and nothing is leased.
    let request = device.create_lease_request(&peer.qh, ());
    request.request_connector(&peer.seen.connectors[0]);
    let lease = request.submit(&peer.qh, ());
    assert_eq!(peer.events(&mut harness), ["lease finished"]);
    assert!(of(&mut harness, node).leased().is_empty());
    assert!(of(&mut harness, node).offers(connector(77)), "the headset is still on offer");
    lease.destroy();
    assert_eq!(peer.events(&mut harness), [] as [&str; 0]);

    // A lease of nothing is a protocol error.
    let request = device.create_lease_request(&peer.qh, ());
    let _lease = request.submit(&peer.qh, ());
    assert!(!peer.sync(&mut harness), "an empty lease disconnects the client");
}
