//! The notification for a failed Bluetooth attempt (05 §2.8.6): raised only while the popup is
//! closed (while it is open, the device's row says it), through Skarn's own notification path as
//! "Locking is unavailable" is. Successful connections raise nothing, as KDE's raise none.

use skarn_panel_proto::panel::{BtFailure, BtOp};
use tracing::debug;

use super::strings;
use crate::{
    panel::component::PopupId,
    portal::notify::{Notification, NotifyActions, Urgency},
    state::Skarn,
};

/// The notification for `op` on `name` failing with `failure`. Nothing the failure carries is a
/// secret: a PIN or a passkey never appears in a `BtFailure` (05 §4.2).
pub fn notification(name: &str, op: BtOp, failure: &BtFailure) -> Notification {
    Notification {
        app_name: "Skarn".into(),
        app_icon: "bluetooth".into(),
        summary: strings::failure_title(op, name),
        body: strings::failure(failure),
        image: None,
        file: None,
        actions: NotifyActions::empty(),
        urgency: Urgency::Normal,
        timeout_ms: -1,
    }
}

impl Skarn {
    /// The helper reported a failed attempt on a Bluetooth device.
    pub(crate) fn panel_bt_attempt_failed(&mut self, name: &str, op: BtOp, failure: &BtFailure) {
        let open = self
            .panel
            .ui
            .popup
            .as_ref()
            .is_some_and(|open| open.popup.id() == PopupId::Bluetooth);
        if open || !self.panel.enabled {
            return;
        }
        if let Err(err) = self.notify(notification(name, op, failure)) {
            debug!("a failed Bluetooth attempt is not notified: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notification_names_the_device_and_the_reason_and_nothing_else() {
        let note = notification("Buds", BtOp::Connecting, &BtFailure::HostDown);
        assert_eq!(note.summary, "Could not connect to Buds");
        assert_eq!(note.body, "The device is not reachable");
        assert_eq!(note.urgency, Urgency::Normal);
        let note = notification("Kbd", BtOp::Pairing, &BtFailure::AuthRejected);
        assert_eq!(note.summary, "Could not pair with Kbd");
    }
}
