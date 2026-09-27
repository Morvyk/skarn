//! `NotifyClient`: an application that sends notifications on a private session bus, as
//! `notify-send` does, and listens to what the server answers (04 §2.6.1; 01's `FakeNotifier`).
//!
//! It calls `org.freedesktop.Notifications` with raw zbus calls, so a test controls every
//! argument (`replaces_id`, actions, hints, the timeout), and records the server's signals in the
//! order they arrived: `ActivationToken <id> <token>`, `ActionInvoked <id> <key>`,
//! `NotificationClosed <id> <reason>`. Its match rule is in place before the first call, so no
//! signal of a notification it sent is missed.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::message::Type;
use zbus::zvariant::OwnedValue;
use zbus::{MatchRule, MessageStream};

use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The server's name, object and interface.
pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";

/// A notification-sending client. Stops listening when dropped.
pub struct NotifyClient {
    service: Service,
    signals: Calls,
}

impl NotifyClient {
    /// Connects to the session bus at `address` and starts listening to the server's signals.
    pub fn connect(address: &str) -> NotifyClient {
        let service = Service::start(address, "the notification client", Ok);
        let signals = Calls::default();
        let connection = service.connection().clone();
        let recorded = signals.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        service.spawn(async move {
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .interface(NAME)
                .and_then(|rule| rule.path(PATH))
                .map(|rule| rule.build());
            let stream = match rule {
                Ok(rule) => MessageStream::for_match_rule(rule, &connection, None).await,
                Err(err) => Err(err),
            };
            let _ = ready_tx.send(stream.is_ok());
            let Ok(mut stream) = stream else {
                return;
            };
            while let Some(Ok(message)) = stream.next().await {
                if let Some(text) = describe(&message) {
                    recorded.push(text);
                }
            }
        });
        assert_eq!(
            ready_rx.recv_timeout(PATIENCE),
            Ok(true),
            "the notification client cannot listen to signals"
        );
        NotifyClient { service, signals }
    }

    /// `Notify(app, replaces_id, icon, summary, body, actions, hints, timeout)`: the id the server
    /// gave. `actions` are `[key, label, key, label, …]`. Panics when the server fails the call.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &self,
        app: &str,
        replaces_id: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<String, OwnedValue>,
        timeout: i32,
    ) -> u32 {
        self.try_send(app, replaces_id, icon, summary, body, actions, hints, timeout)
            .unwrap_or_else(|err| panic!("Notify failed: {err}"))
    }

    /// [`NotifyClient::send`], with the server's error.
    #[allow(clippy::too_many_arguments)]
    pub fn try_send(
        &self,
        app: &str,
        replaces_id: u32,
        icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<String, OwnedValue>,
        timeout: i32,
    ) -> zbus::Result<u32> {
        let actions: Vec<String> = actions.iter().map(|action| (*action).to_owned()).collect();
        let body = (
            app.to_owned(),
            replaces_id,
            icon.to_owned(),
            summary.to_owned(),
            body.to_owned(),
            actions,
            hints,
            timeout,
        );
        self.call("Notify", body)
    }

    /// A plain notification from `app` with no actions, hints or timeout.
    pub fn notify(&self, app: &str, summary: &str, body: &str) -> u32 {
        self.send(app, 0, "", summary, body, &[], HashMap::new(), -1)
    }

    /// `CloseNotification(id)`.
    pub fn close(&self, id: u32) -> zbus::Result<()> {
        self.call("CloseNotification", (id,))
    }

    /// `GetCapabilities()`.
    pub fn capabilities(&self) -> zbus::Result<Vec<String>> {
        self.call("GetCapabilities", ())
    }

    /// `GetServerInformation()`: name, vendor, version, specification version.
    pub fn server_information(&self) -> zbus::Result<(String, String, String, String)> {
        self.call("GetServerInformation", ())
    }

    /// The server's signals so far, in order.
    pub fn signals(&self) -> Vec<String> {
        self.signals.all()
    }

    /// Waits for a signal whose text starts with `prefix`.
    pub fn wait_signal(&self, prefix: &str) -> String {
        self.signals.wait(prefix, PATIENCE)
    }

    fn call<B, R>(&self, method: &'static str, body: B) -> zbus::Result<R>
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType + Send + Sync + 'static,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d> + Send + 'static,
    {
        let connection = self.service.connection().clone();
        self.service.run(async move {
            let reply = connection
                .call_method(Some(NAME), PATH, Some(NAME), method, &body)
                .await?;
            reply.body().deserialize::<R>()
        })
    }
}

/// A signal of the server as text, or `None` for one it does not send.
fn describe(message: &zbus::Message) -> Option<String> {
    let header = message.header();
    let body = message.body();
    match header.member()?.as_str() {
        "ActionInvoked" => {
            let (id, key): (u32, String) = body.deserialize().ok()?;
            Some(format!("ActionInvoked {id} {key}"))
        }
        "ActivationToken" => {
            let (id, token): (u32, String) = body.deserialize().ok()?;
            Some(format!("ActivationToken {id} {token}"))
        }
        "NotificationClosed" => {
            let (id, reason): (u32, u32) = body.deserialize().ok()?;
            Some(format!("NotificationClosed {id} {reason}"))
        }
        _ => None,
    }
}
