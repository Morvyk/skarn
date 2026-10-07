//! What the Network component keeps of the helper's `Network` domain (05 §2.1): one owned copy,
//! built when the domain changes, never read from the replica inside a layout (the host lays
//! surfaces out through `&self` of a source that cannot reach the panel core, UI-KIT §11).
//!
//! NB.0 copies the objects as the replica holds them (in id order, unsorted). NET.2 adds the
//! comparator and the visibility rule of 05 §2.6.1 next to it (`sort.rs`) and builds the popup's
//! sections from this.

use skarn_panel_proto::{
    common::DomainSet,
    panel::{Domain, NetDevice, NetPrompt, NetRow, NetStatus},
};

use crate::panel::core::model::PanelModel;

/// The `Network` domain as the component draws from it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetView {
    pub status: Option<NetStatus>,
    pub devices: Vec<NetDevice>,
    /// The connectable rows, in id order.
    pub rows: Vec<NetRow>,
    /// The secrets NetworkManager is waiting for.
    pub prompts: Vec<NetPrompt>,
    /// The helper that published it is gone: what shows is dimmed and its controls disabled.
    pub stale: bool,
    /// A snapshot of the domain has been applied since the panel was switched on.
    pub synced: bool,
}

impl NetView {
    /// The view of `model`.
    pub fn of(model: &PanelModel) -> NetView {
        let replica = model.domain(Domain::Network);
        NetView {
            status: model.net_status().cloned(),
            devices: model.net_devices().cloned().collect(),
            rows: model.net_rows().cloned().collect(),
            prompts: model.net_prompts().cloned().collect(),
            stale: replica.stale,
            synced: replica.synced,
        }
    }

    /// Whether a change of `changed` is this domain's.
    pub fn concerns(changed: DomainSet) -> bool {
        changed.contains(DomainSet::NETWORK)
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{NetRowId, Object, ObjectRef};

    use super::*;
    use crate::panel::core::model::{Staged, tests_support::net_row};

    #[test]
    fn the_view_is_the_replica_in_id_order_and_follows_its_state() {
        let mut model = PanelModel::default();
        assert_eq!(NetView::of(&model), NetView::default());
        model.stage(Staged::Snapshot(Domain::Network)).unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(2, "Home")))).unwrap();
        model.stage(Staged::Upsert(Object::NetRow(net_row(1, "Cafe")))).unwrap();
        model.apply_done().unwrap();
        let view = NetView::of(&model);
        assert_eq!(
            view.rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["Cafe", "Home"]
        );
        assert!(view.synced && !view.stale && view.status.is_none());

        model.mark_stale();
        assert!(NetView::of(&model).stale);
        model.stage(Staged::Remove(ObjectRef::NetRow(NetRowId(1)))).unwrap();
        model.apply_done().unwrap();
        assert_eq!(NetView::of(&model).rows.len(), 1);
        assert!(NetView::concerns(DomainSet::NETWORK | DomainSet::AUDIO));
        assert!(!NetView::concerns(DomainSet::BLUETOOTH));
    }
}
