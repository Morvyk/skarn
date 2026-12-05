//! DRM leasing (`wp_drm_lease_device_v1`): a display that is no monitor of a desktop is lent to
//! the program that drives it.
//!
//! A VR headset is a connector of the GPU like any monitor, and its driver marks it with the
//! connector property `non-desktop`. Skarn makes no output of such a connector: no window is
//! ever placed on a headset's lenses. It offers the connector on the GPU's lease global
//! instead, and a client that asks for it (Monado, SteamVR's compositor, XWayland for the X11
//! ones) is handed a DRM file descriptor that owns the connector, the CRTC kept for it and
//! that CRTC's planes, to drive with KMS itself, until it gives the lease back, exits, or the
//! headset is unplugged.
//!
//! One [`Leasing`] per GPU, kept by node in [`super::Backend::leasing`] for as long as Skarn
//! runs: the protocol's objects name the GPU and outlive it when it is unplugged.

use std::collections::HashMap;

use smithay::{
    backend::drm::DrmNode,
    reexports::{
        drm::control::{connector, crtc},
        wayland_server::{Client, DisplayHandle},
    },
    wayland::drm_lease::{DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState, LeaseRejected},
    xwayland::XWaylandClientData,
};
use tracing::{info, warn};

use crate::{
    client::{client_role, may_lease_displays},
    state::Skarn,
};

/// A connector that can be leased.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub connector: connector::Handle,
    /// The CRTC kept for it: what a lease of it gets.
    pub crtc: crtc::Handle,
    /// The connector's name (`DP-3`).
    pub name: String,
}

/// What a GPU offers for lease and what is leased of it.
pub struct Leasing {
    state: DrmLeaseState,
    offered: Vec<Offer>,
    /// The leases that run. Dropping one revokes it.
    active: Vec<DrmLease>,
}

/// Why a lease is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The connector is none Skarn offers: a monitor of the desktop, or one that is gone.
    NotOffered(connector::Handle),
    /// The connector is in a lease that runs.
    Leased(connector::Handle),
}

/// The connector and CRTC pairs a lease of `requested` holds: every one of them has to be on
/// offer and in no lease that runs (`leased`).
pub fn parts(
    offered: &[Offer],
    leased: &[connector::Handle],
    requested: &[connector::Handle],
) -> Result<Vec<(connector::Handle, crtc::Handle)>, Refusal> {
    requested
        .iter()
        .map(|connector| {
            let offer = offered
                .iter()
                .find(|offer| offer.connector == *connector)
                .ok_or(Refusal::NotOffered(*connector))?;
            if leased.contains(connector) {
                return Err(Refusal::Leased(*connector));
            }
            Ok((offer.connector, offer.crtc))
        })
        .collect()
}

fn client_may_lease(client: &Client) -> bool {
    may_lease_displays(client_role(client), client.get_data::<XWaylandClientData>().is_some())
}

impl Leasing {
    /// The lease global of the GPU `node`. `None`, and why in the log, where the device cannot
    /// be opened a second time without the rights of a master, which is what a lease's client
    /// reads the device's properties through.
    pub fn new(display: &DisplayHandle, node: DrmNode) -> Option<Leasing> {
        match DrmLeaseState::new_with_filter::<Skarn, _>(display, &node, client_may_lease) {
            Ok(state) => Some(Leasing {
                state,
                offered: Vec::new(),
                active: Vec::new(),
            }),
            Err(err) => {
                warn!(%node, "no display of this GPU can be leased: {err}");
                None
            }
        }
    }

    /// Offers `connector` (named `name`, a `description` for people) with the CRTC kept for it.
    pub fn offer(&mut self, connector: connector::Handle, crtc: crtc::Handle, name: String, description: String) {
        self.withdraw(connector);
        self.state.add_connector::<Skarn>(connector, name.clone(), description);
        self.offered.push(Offer { connector, crtc, name });
    }

    /// Takes `connector` back: it is no longer offered and a lease that holds it is revoked.
    /// Returns whether it was offered.
    pub fn withdraw(&mut self, connector: connector::Handle) -> bool {
        let Some(at) = self.offered.iter().position(|offer| offer.connector == connector) else {
            return false;
        };
        let offer = self.offered.remove(at);
        self.state.withdraw_connector(connector);
        let before = self.active.len();
        self.active.retain(|lease| !lease.connectors().any(|leased| *leased == connector));
        if self.active.len() != before {
            info!(connector = offer.name, "the lease of a display that is gone is revoked");
        }
        true
    }

    /// Whether `connector` is offered for lease (and so no output of Skarn's).
    pub fn offers(&self, connector: connector::Handle) -> bool {
        self.offered.iter().any(|offer| offer.connector == connector)
    }

    /// The connectors on offer.
    pub fn offered(&self) -> &[Offer] {
        &self.offered
    }

    /// The connectors in leases that run.
    pub fn leased(&self) -> Vec<connector::Handle> {
        self.active.iter().flat_map(|lease| lease.connectors().copied()).collect()
    }

    /// The session lost the devices (another virtual terminal has them): nothing is on offer
    /// until it has them back.
    pub fn suspend(&mut self) {
        self.state.suspend();
    }

    /// The session has the devices again.
    pub fn resume(&mut self) {
        self.state.resume::<Skarn>();
    }

    /// The GPU is gone: its global with it, every offer and every lease.
    pub fn retire(&mut self) {
        for offer in std::mem::take(&mut self.offered) {
            self.state.withdraw_connector(offer.connector);
        }
        self.active.clear();
        self.state.disable_global::<Skarn>();
    }
}

/// The lease globals by GPU.
pub type Leasings = HashMap<DrmNode, Leasing>;

impl DrmLeaseHandler for Skarn {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        // The objects of the protocol exist only for a node that has a `Leasing`, and one is
        // never dropped while Skarn runs.
        &mut self
            .backend
            .leasing
            .get_mut(&node)
            .expect("a lease object of a GPU that never had a lease global")
            .state
    }

    fn lease_request(&mut self, node: DrmNode, request: DrmLeaseRequest) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let leasing = self.backend.leasing.get(&node).ok_or_else(LeaseRejected::default)?;
        let pairs = parts(&leasing.offered, &leasing.leased(), &request.connectors).map_err(|refusal| {
            warn!(%node, ?refusal, "a lease is refused");
            LeaseRejected::default()
        })?;
        let Some(kms) = self.backend.devices.get(&node).and_then(|device| device.kms.as_ref()) else {
            warn!(%node, "a lease is refused: the GPU is gone");
            return Err(LeaseRejected::default());
        };
        let drm = kms.drm_output_manager.device();
        let mut builder = DrmLeaseBuilder::new(drm);
        for (connector, crtc) in pairs {
            builder.add_connector(connector);
            builder.add_crtc(crtc);
            // The CRTC's primary plane, without which it shows nothing, and its cursor plane.
            let planes = drm.planes(&crtc).map_err(LeaseRejected::with_cause)?;
            let primary = planes
                .primary
                .iter()
                .find_map(|plane| drm.claim_plane(plane.handle, crtc).map(|claim| (plane.handle, claim)));
            let Some((plane, claim)) = primary else {
                warn!(%node, ?crtc, "a lease is refused: the CRTC's primary plane is taken");
                return Err(LeaseRejected::default());
            };
            builder.add_plane(plane, claim);
            let cursor = planes
                .cursor
                .iter()
                .find_map(|plane| drm.claim_plane(plane.handle, crtc).map(|claim| (plane.handle, claim)));
            if let Some((plane, claim)) = cursor {
                builder.add_plane(plane, claim);
            }
        }
        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        let Some(leasing) = self.backend.leasing.get_mut(&node) else {
            return;
        };
        let names: Vec<&str> = leasing
            .offered
            .iter()
            .filter(|offer| lease.connectors().any(|connector| *connector == offer.connector))
            .map(|offer| offer.name.as_str())
            .collect();
        info!(%node, lease = lease.id(), displays = ?names, "a display is leased");
        leasing.active.push(lease);
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease_id: u32) {
        let Some(leasing) = self.backend.leasing.get_mut(&node) else {
            return;
        };
        let before = leasing.active.len();
        leasing.active.retain(|lease| lease.id() != lease_id);
        if leasing.active.len() != before {
            info!(%node, lease = lease_id, "a lease ended");
        }
    }
}

crate::dispatch::delegate_drm_lease!(Skarn);

#[cfg(test)]
mod tests {
    use smithay::reexports::drm::control::from_u32;

    use super::*;

    fn connector(id: u32) -> connector::Handle {
        from_u32(id).unwrap()
    }

    fn crtc(id: u32) -> crtc::Handle {
        from_u32(id).unwrap()
    }

    fn headset() -> Offer {
        Offer {
            connector: connector(77),
            crtc: crtc(51),
            name: "DP-3".into(),
        }
    }

    #[test]
    fn a_lease_holds_what_is_offered_and_free_and_nothing_else() {
        let offered = [
            headset(),
            Offer {
                connector: connector(78),
                crtc: crtc(52),
                name: "DP-4".into(),
            },
        ];
        // The headset alone, and both displays of one with two.
        assert_eq!(parts(&offered, &[], &[connector(77)]), Ok(vec![(connector(77), crtc(51))]));
        assert_eq!(
            parts(&offered, &[], &[connector(78), connector(77)]),
            Ok(vec![(connector(78), crtc(52)), (connector(77), crtc(51))])
        );
        // A monitor of the desktop is never lent, with a headset or without.
        assert_eq!(parts(&offered, &[], &[connector(40)]), Err(Refusal::NotOffered(connector(40))));
        assert_eq!(
            parts(&offered, &[], &[connector(77), connector(40)]),
            Err(Refusal::NotOffered(connector(40)))
        );
        // Nor what a lease that runs holds; the other display is free.
        assert_eq!(parts(&offered, &[connector(77)], &[connector(77)]), Err(Refusal::Leased(connector(77))));
        assert_eq!(parts(&offered, &[connector(77)], &[connector(78)]), Ok(vec![(connector(78), crtc(52))]));
        // Nothing is on offer without a headset.
        assert_eq!(parts(&[], &[], &[connector(77)]), Err(Refusal::NotOffered(connector(77))));
    }
}
