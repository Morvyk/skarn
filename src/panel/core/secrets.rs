//! The secret outbox (05 §4.2, ND8): how a popup hands the helper a password, a PIN or a passkey.
//!
//! A secret may not travel as an [`Intent`](crate::panel::component::Intent): intents are `Clone`
//! and `Debug`, recorded by the tests, and keep no care of what they hold. A popup instead puts the
//! secret in the [`SecretOutbox`] of the [`World`](crate::panel::component::World) it is given
//! (`cx.world.secrets`), as the polkit dialog leaves its answer in its model's outbox, and
//! [`Skarn::panel_secrets_drain`] sends it at the end of every [`Skarn::panel_apply`] (so at the
//! end of the input event that made it): the message is one of the three that carry a
//! [`Secret`] ([`ToHelper::NetConnectSecret`], [`ToHelper::NetConnectHidden`],
//! [`ToHelper::PromptSecret`]), whose page is zeroed when it is dropped, sent or not.
//!
//! [`Skarn::panel_send_secret`] is the one way a secret reaches the link: it queues the message
//! when the panel is on and a helper is connected, and drops it otherwise. It never logs the
//! message but its kind. A secret is never queued twice, and none waits for a helper that is not
//! there: an answer to a prompt of a dead helper is no answer.
//!
//! The results of the three messages are not replies: they are state (the row's `conn` and
//! `failure`, the prompt going), which the component already watches.

// The password and prompt popups (NET.3, BT.3) use the whole of it.
#![allow(dead_code)]

use std::{cell::RefCell, fmt, rc::Rc};

use skarn_panel_proto::{
    panel::{HiddenSecurity, NetRowId, PromptRef, ToHelper, Validate},
    Secret, WireMessage,
};
use tracing::{debug, warn};

use crate::state::Skarn;

/// The secrets the popups left for the panel, in order. Cloning shares the same queue: the world
/// holds one, and every component and popup reaches it through `cx.world`.
#[derive(Clone, Default)]
pub struct SecretOutbox(Rc<RefCell<Vec<ToHelper>>>);

impl SecretOutbox {
    /// The password of a first connection to the secured network of `row`.
    pub fn net_connect(&self, row: NetRowId, secret: Secret) {
        self.0.borrow_mut().push(ToHelper::NetConnectSecret { row, secret });
    }

    /// A hidden network to join; `secret` is `None` exactly for [`HiddenSecurity::Open`].
    pub fn net_connect_hidden(&self, ssid: Vec<u8>, security: HiddenSecurity, secret: Option<Secret>) {
        self.0
            .borrow_mut()
            .push(ToHelper::NetConnectHidden { ssid, security, secret });
    }

    /// The typed answer (a password, a PIN, a passkey) to `prompt`.
    pub fn answer(&self, prompt: PromptRef, secret: Secret) {
        self.0.borrow_mut().push(ToHelper::PromptSecret { prompt, secret });
    }

    /// How many are waiting.
    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    /// Everything waiting, in order.
    fn take(&self) -> Vec<ToHelper> {
        std::mem::take(&mut *self.0.borrow_mut())
    }

    /// Drops everything waiting, zeroing it (the panel went off, the session locked).
    pub fn clear(&self) {
        self.take();
    }
}

/// The count only: what is queued is secret.
impl fmt::Debug for SecretOutbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretOutbox({} waiting)", self.len())
    }
}

impl Skarn {
    /// Sends `message`, one of the three that carry a secret, to the helper; dropped (and the
    /// secret zeroed) when the panel is off, no helper is connected, or the message is not one of
    /// them or breaks a bound. Returns whether it was queued.
    pub fn panel_send_secret(&mut self, message: ToHelper) -> bool {
        if !matches!(
            message,
            ToHelper::NetConnectSecret { .. } | ToHelper::NetConnectHidden { .. } | ToHelper::PromptSecret { .. }
        ) {
            warn!(
                kind = message.kind(),
                "a message that carries no secret was sent as one; dropped"
            );
            return false;
        }
        if !self.panel.enabled || !self.panel.core.connected() {
            debug!(kind = message.kind(), "no panel helper to take a secret; dropped");
            return false;
        }
        if let Err(err) = message.validate() {
            warn!(
                kind = message.kind(),
                "a secret message breaks a bound, not sent: {err}"
            );
            return false;
        }
        self.panel_queue(message);
        true
    }

    /// Sends what the popups left in the outbox ([`SecretOutbox`]); the end of every
    /// [`Skarn::panel_apply`].
    pub(crate) fn panel_secrets_drain(&mut self) {
        let waiting = self.panel.ui.world.secrets.take();
        for message in waiting {
            self.panel_send_secret(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::PromptId;

    use super::*;

    #[test]
    fn the_outbox_keeps_order_shares_its_queue_and_prints_no_secret() {
        let outbox = SecretOutbox::default();
        let shared = outbox.clone();
        outbox.net_connect(NetRowId(1), Secret::from_bytes(b"skarn-test-password").unwrap());
        shared.answer(PromptRef::Bt(PromptId(2)), Secret::from_bytes(b"1234").unwrap());
        assert_eq!(outbox.len(), 2);
        assert_eq!(format!("{outbox:?}"), "SecretOutbox(2 waiting)");
        let taken = outbox.take();
        assert!(outbox.is_empty() && shared.is_empty());
        assert!(matches!(taken[0], ToHelper::NetConnectSecret { .. }));
        assert!(matches!(taken[1], ToHelper::PromptSecret { .. }));
        outbox.net_connect_hidden(b"x".to_vec(), HiddenSecurity::Open, None);
        outbox.clear();
        assert!(outbox.is_empty());
    }

    /// A password left in the outbox goes to the helper once, as the secret message and nothing
    /// else (`FakeHelper` checks every message for it), and the outbox is empty after.
    #[test]
    fn a_password_in_the_outbox_goes_out_once_as_a_secret() {
        use crate::panel::testkit::PanelHarness;

        let Some(mut h) = PanelHarness::new() else { return };
        h.helper.watch_secret("skarn-test-password");
        h.state
            .panel
            .ui
            .world
            .secrets
            .net_connect(NetRowId(7), Secret::from_bytes(b"skarn-test-password").unwrap());
        h.state.panel_apply();
        assert!(h.state.panel.ui.world.secrets.is_empty());
        loop {
            match h.helper_next() {
                ToHelper::NetConnectSecret { row, secret } => {
                    assert_eq!(row, NetRowId(7));
                    assert_eq!(secret.expose(), b"skarn-test-password");
                    break;
                }
                other => assert!(!format!("{other:?}").contains("skarn-test-password")),
            }
        }
        // A message that carries no secret is refused, and a secret with a NUL breaks a bound.
        assert!(!h.state.panel_send_secret(ToHelper::Shutdown));
        assert!(!h.state.panel_send_secret(ToHelper::PromptSecret {
            prompt: PromptRef::Bt(PromptId(1)),
            secret: Secret::from_bytes(b"1\x002").unwrap(),
        }));
    }
}
