//! `NotifyClient` against an in-process notification server on a private session bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use skarn_testkit::notify::{NAME, PATH};
use skarn_testkit::{NotifyClient, PrivateBus};
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

/// A server that records what it was sent and, for a notification with actions, answers as a
/// click on its first action would: `ActivationToken`, then `ActionInvoked`, then
/// `NotificationClosed` with reason 2.
struct Server {
    received: Arc<Mutex<Vec<String>>>,
    next: u32,
}

#[interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &mut self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        _body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        timeout: i32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> u32 {
        let urgency = hints
            .get("urgency")
            .and_then(|value| u8::try_from(value.try_clone().unwrap()).ok());
        self.received.lock().unwrap().push(format!(
            "{app_name}|{replaces_id}|{summary}|{actions:?}|{urgency:?}|{timeout}"
        ));
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            self.next += 1;
            self.next
        };
        if let Some(key) = actions.first() {
            let _ = Server::activation_token(&emitter, id, "token-1").await;
            let _ = Server::action_invoked(&emitter, id, key).await;
            let _ = Server::notification_closed(&emitter, id, 2).await;
        }
        id
    }

    async fn close_notification(&self, id: u32, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        let _ = Server::notification_closed(&emitter, id, 3).await;
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("test".into(), "Skarn".into(), "0".into(), "1.3".into())
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, key: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activation_token(emitter: &SignalEmitter<'_>, id: u32, token: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_are_sent_and_signals_kept_in_order() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let received = Arc::new(Mutex::new(Vec::new()));
    let _server = zbus::connection::Builder::address(bus.address())
        .unwrap()
        .name(NAME)
        .unwrap()
        .serve_at(
            PATH,
            Server {
                received: received.clone(),
                next: 0,
            },
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let received = tokio::task::spawn_blocking(move || {
        let client = NotifyClient::connect(bus.address());
        assert_eq!(client.capabilities().unwrap(), ["body", "actions"]);
        assert_eq!(client.server_information().unwrap().3, "1.3");
        let first = client.notify("fixture-app", "Hello", "World");
        assert_eq!(first, 1);
        let hints = HashMap::from([("urgency".to_owned(), OwnedValue::from(2u8))]);
        let second = client.send(
            "fixture-app",
            0,
            "dialog-information",
            "Act",
            "",
            &["open", "Open"],
            hints,
            5000,
        );
        assert_eq!(second, 2);
        let replaced = client.send("fixture-app", second, "", "Again", "", &[], HashMap::new(), -1);
        assert_eq!(replaced, second);
        client.close(first).unwrap();
        client.wait_signal("NotificationClosed 1");
        assert_eq!(
            client.signals(),
            [
                "ActivationToken 2 token-1",
                "ActionInvoked 2 open",
                "NotificationClosed 2 2",
                "NotificationClosed 1 3"
            ]
        );
        drop(bus);
        received
    })
    .await
    .unwrap();
    assert_eq!(
        received.lock().unwrap().clone(),
        [
            "fixture-app|0|Hello|[]|None|-1",
            "fixture-app|0|Act|[\"open\", \"Open\"]|Some(2)|5000",
            "fixture-app|2|Again|[]|None|-1",
        ]
    );
}

#[test]
fn a_missing_server_is_an_error() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let client = NotifyClient::connect(bus.address());
    assert!(
        client
            .try_send("app", 0, "", "s", "b", &[], HashMap::new(), -1)
            .is_err()
    );
}
