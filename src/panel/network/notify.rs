//! The failure notification (05 §2.8.6): when an attempt to connect fails while the Network popup
//! is not open, one notification says which network and why; while the popup is open the row says
//! it and nothing else does. At most one per kind of failure every five seconds. A success raises
//! nothing (KDE raises none), and neither does the user's own cancel. The text is the failure's
//! words ([`strings::failure`]) and the network's name: never anything the user typed.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use skarn_panel_proto::panel::NetFailure;
use tracing::debug;

use super::strings;
use crate::{
    panel::component::PopupId,
    portal::notify::{Notification, NotifyActions, Urgency},
    state::Skarn,
};

/// How soon the same kind of failure may notify again.
pub const MIN_GAP: Duration = Duration::from_secs(5);

/// Which failures may notify, once per [`MIN_GAP`] each.
#[derive(Debug, Default)]
pub struct Limiter {
    last: HashMap<&'static str, Instant>,
}

impl Limiter {
    /// Whether a failure of `kind` may notify at `now` (and notes that it did).
    pub fn allow(&mut self, kind: &'static str, now: Instant) -> bool {
        match self.last.get(kind) {
            Some(last) if now.duration_since(*last) < MIN_GAP => false,
            _ => {
                self.last.insert(kind, now);
                true
            }
        }
    }
}

/// The kind a failure is limited as.
pub fn kind(failure: &NetFailure) -> &'static str {
    match failure {
        NetFailure::WrongPassword => "wrong-password",
        NetFailure::NoSecrets => "no-secrets",
        NetFailure::SsidNotFound => "not-found",
        NetFailure::Dhcp => "dhcp",
        NetFailure::Config => "config",
        NetFailure::Timeout => "timeout",
        NetFailure::CableUnplugged => "cable",
        NetFailure::Denied => "denied",
        NetFailure::Unsupported => "unsupported",
        NetFailure::Other(_) | NetFailure::Rejected(_) => "other",
    }
}

/// Whether a failure is worth a notification: the user's own cancel is not.
pub fn notifies(failure: &NetFailure) -> bool {
    !matches!(failure, NetFailure::NoSecrets)
}

/// The summary and the body of the notification.
pub fn text(name: &str, failure: &NetFailure) -> (String, String) {
    (
        format!("Could not connect to {name}"),
        strings::failure(failure).to_owned(),
    )
}

static LIMITER: Mutex<Option<Limiter>> = Mutex::new(None);

impl Skarn {
    /// An attempt to connect failed (`PanelEvent::NetAttemptFailed`).
    pub(crate) fn panel_net_failed(&mut self, name: &str, failure: &NetFailure) {
        if !notifies(failure) {
            return;
        }
        let open = self
            .panel
            .ui
            .popup
            .as_ref()
            .is_some_and(|open| open.popup.id() == PopupId::Network);
        if open {
            return;
        }
        let allowed = LIMITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(Limiter::default)
            .allow(kind(failure), Instant::now());
        if !allowed {
            return;
        }
        let (summary, body) = text(name, failure);
        let notification = Notification {
            app_name: "Skarn".into(),
            app_icon: "network-wireless-disconnected".into(),
            summary,
            body,
            image: None,
            file: None,
            actions: NotifyActions::empty(),
            urgency: Urgency::Normal,
            timeout_ms: -1,
        };
        if let Err(err) = self.notify(notification) {
            debug!("a failed connection is not notified: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_notifies_once_in_five_seconds() {
        let mut limiter = Limiter::default();
        let start = Instant::now();
        assert!(limiter.allow("dhcp", start));
        assert!(!limiter.allow("dhcp", start + Duration::from_secs(4)));
        assert!(
            limiter.allow("wrong-password", start + Duration::from_secs(4)),
            "another kind"
        );
        assert!(limiter.allow("dhcp", start + Duration::from_secs(5)));
    }

    #[test]
    fn a_cancel_is_not_a_failure_to_tell_and_the_text_has_no_secret_in_it() {
        assert!(!notifies(&NetFailure::NoSecrets));
        for failure in [
            NetFailure::WrongPassword,
            NetFailure::Dhcp,
            NetFailure::Rejected("boom".into()),
            NetFailure::Other(53),
        ] {
            assert!(notifies(&failure));
        }
        let (summary, body) = text("HomeNet", &NetFailure::WrongPassword);
        assert_eq!(summary, "Could not connect to HomeNet");
        assert_eq!(body, "Wrong password");
        let (_, body) = text("x", &NetFailure::Rejected("a D-Bus text".into()));
        assert_eq!(body, "Could not connect", "the D-Bus text is not shown");
    }
}
