//! What the Bluetooth component keeps of the helper's `Bluetooth` domain (05 §2.1): one owned
//! copy, built when the domain changes, never read from the replica inside a layout (UI-KIT §11).
//!
//! NB.0 copies the objects as the replica holds them (in id order, unsorted). BT.2 adds the two
//! comparators and the named rule of 05 §2.6.2 next to it (`sort.rs`) and builds the popup's
//! sections from this.

use skarn_panel_proto::{
    common::DomainSet,
    panel::{BtAdapter, BtDevice, BtPrompt, BtStatus, Domain},
};

use super::sort;
use crate::panel::core::model::PanelModel;

/// The `Bluetooth` domain as the component draws from it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtView {
    pub status: Option<BtStatus>,
    pub adapters: Vec<BtAdapter>,
    /// The devices the helper publishes (paired, connected, and the nearby ones while scanning),
    /// in id order.
    pub devices: Vec<BtDevice>,
    /// The requests bluetoothd is waiting for.
    pub prompts: Vec<BtPrompt>,
    /// The helper that published it is gone: what shows is dimmed and its controls disabled.
    pub stale: bool,
    /// A snapshot of the domain has been applied since the panel was switched on.
    pub synced: bool,
}

impl BtView {
    /// The view of `model`.
    pub fn of(model: &PanelModel) -> BtView {
        let replica = model.domain(Domain::Bluetooth);
        BtView {
            status: model.bt_status().cloned(),
            adapters: model.bt_adapters().cloned().collect(),
            devices: model.bt_devices().cloned().collect(),
            prompts: model.bt_prompts().cloned().collect(),
            stale: replica.stale,
            synced: replica.synced,
        }
    }

    /// Whether a change of `changed` is this domain's.
    pub fn concerns(changed: DomainSet) -> bool {
        changed.contains(DomainSet::BLUETOOTH)
    }

    /// The devices that are connected.
    pub fn connected(&self) -> usize {
        self.devices.iter().filter(|device| device.connected).count()
    }

    /// The devices that are connected, by name.
    pub fn connected_devices(&self) -> Vec<&BtDevice> {
        let mut devices: Vec<&BtDevice> = self.devices.iter().filter(|device| device.connected).collect();
        devices.sort_by(|a, b| sort::paired_compare(a, b));
        devices
    }

    /// Whether any adapter is powered.
    pub fn powered(&self) -> bool {
        self.adapters.iter().any(|adapter| adapter.powered)
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{BtDeviceId, Object, ObjectRef};

    use super::*;
    use crate::panel::core::model::{tests_support::bt_device, Staged};

    #[test]
    fn the_view_is_the_replica_in_id_order_and_counts_what_is_connected() {
        let mut model = PanelModel::default();
        assert_eq!(BtView::of(&model), BtView::default());
        model.stage(Staged::Snapshot(Domain::Bluetooth)).unwrap();
        let mut buds = bt_device(2, "Buds");
        buds.connected = true;
        model.stage(Staged::Upsert(Object::BtDevice(buds))).unwrap();
        model
            .stage(Staged::Upsert(Object::BtDevice(bt_device(1, "Speaker"))))
            .unwrap();
        model.apply_done().unwrap();
        let view = BtView::of(&model);
        assert_eq!(
            view.devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["Speaker", "Buds"]
        );
        assert_eq!(view.connected(), 1);
        assert!(!view.powered() && view.synced && !view.stale);

        model.mark_stale();
        assert!(BtView::of(&model).stale);
        model.stage(Staged::Remove(ObjectRef::BtDevice(BtDeviceId(2)))).unwrap();
        model.apply_done().unwrap();
        assert_eq!(BtView::of(&model).connected(), 0);
        assert!(BtView::concerns(DomainSet::BLUETOOTH) && !BtView::concerns(DomainSet::NETWORK));
    }
}
