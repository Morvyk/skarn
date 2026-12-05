//! The portal on a headless session (04 §4.7, "Portal", optional): PO-1, PO-2, PO-3. Scenarios
//! start their session with `SessionBuilder::new().portal()`, which runs the portal on the
//! session's private bus.
//!
//! The portal answers only xdg-desktop-portal, which no session here runs: a scenario that calls
//! the portal is the frontend itself ([`Frontend`]), under the frontend's name on that bus.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).

use std::collections::HashMap;

use skarn_e2e::testctl::BTN_LEFT;
use skarn_e2e::*;
use zbus::zvariant::{DynamicType, ObjectPath, OwnedValue, Value};

/// The portal's name on the bus, and the one its callers must own.
const BACKEND: &str = "org.freedesktop.impl.portal.desktop.skarn";
const FRONTEND: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP: &str = "org.freedesktop.impl.portal.RemoteDesktop";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";

/// `KEY_A` and `KEY_B`, keys no bind of the session means anything by.
const KEY_A: u32 = 30;
const KEY_B: u32 = 48;

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

/// xdg-desktop-portal's part: a connection that owns its name, on a runtime of its own.
struct Frontend {
    runtime: tokio::runtime::Runtime,
    connection: zbus::Connection,
}

impl Frontend {
    fn new(s: &Session) -> Frontend {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("cannot make a tokio runtime");
        let connection = runtime
            .block_on(async {
                zbus::connection::Builder::address(s.bus_address())?
                    .name(FRONTEND)?
                    .method_timeout(PATIENCE * 3)
                    .build()
                    .await
            })
            .expect("cannot be the frontend on the session's bus");
        Frontend { runtime, connection }
    }

    /// A handle as the frontend makes them: below the unique name of the application, which is
    /// this connection too (the portal looks for it on the bus).
    fn handle(&self, kind: &str, token: &str) -> ObjectPath<'static> {
        let name = self.connection.unique_name().expect("the connection has no name");
        let sender = name.trim_start_matches(':').replace('.', "_");
        ObjectPath::try_from(format!("{PORTAL_PATH}/{kind}/{sender}/{token}")).expect("not an object path")
    }

    /// A call of the RemoteDesktop interface.
    fn call(&self, member: &str, body: &(impl serde::Serialize + DynamicType)) -> zbus::Result<zbus::Message> {
        self.runtime.block_on(self.connection.call_method(
            Some(BACKEND),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            member,
            body,
        ))
    }

    /// A call that answers with a response and its results.
    fn request(&self, member: &str, body: &(impl serde::Serialize + DynamicType)) -> (u32, Results) {
        let reply = self.call(member, body).unwrap_or_else(|err| panic!("{member} failed: {err}"));
        reply.body().deserialize().unwrap_or_else(|err| panic!("{member} answered something else: {err}"))
    }

    /// Makes the remote control session `session` of the application `app`. The first call of a
    /// frontend: the portal hears of the name's new owner beside it, so a refusal is asked again.
    fn create_session(&self, session: &ObjectPath<'_>, app: &str) {
        let request = self.handle("request", "create");
        let body = (&request, session, app, Options::new());
        let reply = wait_until("the portal to know its frontend", PATIENCE, || {
            match self.call("CreateSession", &body) {
                Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == ACCESS_DENIED => None,
                reply => Some(reply),
            }
        });
        let (response, _): (u32, Results) = reply
            .expect("CreateSession failed")
            .body()
            .deserialize()
            .expect("CreateSession answered something else");
        assert_eq!(response, 0, "CreateSession");
    }

    /// Asks for the devices `types` in `session` and starts it, with `user` as the person at the
    /// screen while Skarn asks. Returns Start's response and results.
    fn start(&self, session: &ObjectPath<'_>, app: &str, token: &str, types: u32, user: impl FnOnce()) -> (u32, Results) {
        let select = self.handle("request", &format!("select_{token}"));
        let options = Options::from([("types", Value::from(types))]);
        let (response, _) = self.request("SelectDevices", &(&select, session, app, options));
        assert_eq!(response, 0, "SelectDevices");
        let start = self.handle("request", &format!("start_{token}"));
        std::thread::scope(|scope| {
            let started = scope.spawn(|| self.request("Start", &(&start, session, app, "", Options::new())));
            user();
            started.join().expect("Start panicked")
        })
    }

    /// Closes `session`, as the frontend does when its application closes it.
    fn close(&self, session: &ObjectPath<'_>) {
        self.runtime
            .block_on(self.connection.call_method(
                Some(BACKEND),
                session,
                Some("org.freedesktop.impl.portal.Session"),
                "Close",
                &(),
            ))
            .expect("Session.Close failed");
    }
}

/// How often `text` is in Skarn's log.
fn logged(s: &Session, text: &str) -> usize {
    s.log().matches(text).count()
}

/// Waits until Skarn's log has `text` more than `before` times.
fn wait_logged(s: &Session, text: &str, before: usize) {
    wait_until(&format!("another {text:?} in Skarn's log"), PATIENCE, || {
        (logged(s, text) > before).then_some(())
    })
}

scenario! {
    /// PO-3: remote control through the portal, with Skarn's own dialog between the two. Allowed
    /// (Allow takes no answer in the dialog's first moments), the session's key and button reach
    /// the window under the focus and the pointer as a keyboard's and a mouse's would; closed,
    /// the session is gone. A dialog answered with Escape fails the Start as cancelled, and that
    /// session's key goes nowhere.
    fn po_3_remote_control_is_asked_for_and_reaches_the_window() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().portal().start()?;
        s.wait_log("the portal is ready");
        let window = s.solid_window("app", [255, 0, 0]);
        let shown = s.wait_window(|w| w.app_id == "app" && w.visible && w.focused);
        let centre = (shown.geometry.x + shown.geometry.width / 2, shown.geometry.y + shown.geometry.height / 2);
        s.ctl().pointer_move(f64::from(centre.0), f64::from(centre.1));
        window.wait_json(|line| line["event"] == "pointer-enter");

        let frontend = Frontend::new(&s);
        let session = frontend.handle("session", "allowed");
        frontend.create_session(&session, "org.example.Remote");
        // Keyboard and pointer, no touchscreen.
        let (asked, armed) = (logged(&s, "remote control asked for"), logged(&s, "takes Allow from now on"));
        let (response, results) = frontend.start(&session, "org.example.Remote", "allowed", 3, || {
            wait_logged(&s, "remote control asked for", asked);
            wait_logged(&s, "takes Allow from now on", armed);
            // Cancel has the focus at first.
            s.ctl().tap("Tab");
            s.ctl().tap("Return");
        });
        assert_eq!(response, 0, "Start: {results:?}");
        assert_eq!(u32::try_from(&results["devices"]), Ok(3));
        s.wait_log("remote control allowed");
        // The dialog is gone and the window has the keyboard again.
        s.wait_window(|w| w.app_id == "app" && w.focused);

        let none = Options::new;
        let key = |session: &ObjectPath<'_>, state: u32| {
            frontend.call("NotifyKeyboardKeycode", &(session, none(), KEY_A as i32, state))
        };
        key(&session, 1).expect("NotifyKeyboardKeycode failed");
        key(&session, 0).expect("NotifyKeyboardKeycode failed");
        window.wait_json(|line| line["event"] == "key" && line["key"] == KEY_A && line["state"] == "pressed");
        window.wait_json(|line| line["event"] == "key" && line["key"] == KEY_A && line["state"] == "released");
        let button = |state: u32| frontend.call("NotifyPointerButton", &(&session, none(), BTN_LEFT as i32, state));
        button(1).expect("NotifyPointerButton failed");
        button(0).expect("NotifyPointerButton failed");
        window.wait_json(|line| line["event"] == "button" && line["button"] == BTN_LEFT && line["state"] == "pressed");
        window.wait_json(|line| line["event"] == "button" && line["button"] == BTN_LEFT && line["state"] == "released");

        // Closed, the session is no session any more, and Skarn heard of its end.
        frontend.close(&session);
        s.wait_log("remote control ended");
        let after = key(&session, 1).expect_err("a closed session sent a key");
        assert!(matches!(after, zbus::Error::MethodError(..)), "{after}");

        // Another application is refused: the same dialog, answered with Escape.
        let session = frontend.handle("session", "refused");
        frontend.create_session(&session, "org.example.Other");
        let asked = logged(&s, "remote control asked for");
        let (response, results) = frontend.start(&session, "org.example.Other", "refused", 3, || {
            wait_logged(&s, "remote control asked for", asked);
            s.ctl().tap("Escape");
        });
        assert_eq!(response, 1, "Start: {results:?}");
        s.wait_log("remote control refused");
        // Its key is taken and dropped; the keyboard's own key after it is the next the window
        // hears of.
        s.wait_window(|w| w.app_id == "app" && w.focused);
        let presses = |key: u32| {
            let pressed = |line: &&serde_json::Value| line["event"] == "key" && line["key"] == key && line["state"] == "pressed";
            window.json_lines().iter().filter(pressed).count()
        };
        let before = presses(KEY_A);
        key(&session, 1).expect("NotifyKeyboardKeycode failed");
        s.ctl().tap("b");
        wait_until("the keyboard's key", PATIENCE, || (presses(KEY_B) == 1).then_some(()));
        assert_eq!(presses(KEY_A), before, "a refused session sent a key");
        Ok(())
    }
}
