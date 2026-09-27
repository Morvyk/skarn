//! `FakePolkit` and `FakeAgentHelper` against an in-process authentication agent on a private
//! system bus: the agent registers, the authority begins an authentication, the agent talks to
//! the helper socket and the authority learns the outcome.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use skarn_testkit::polkit::{ALREADY_EXISTS, AUTHORITY_PATH, NAME};
use skarn_testkit::{FakeAgentHelper, FakePolkit, HelperVerdict, Identity, Outcome, PrivateBus, TEST_PASSWORD};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use zbus::interface;
use zbus::zvariant::{OwnedValue, Value};

const AGENT_PATH: &str = "/org/skarn/PolkitAgent";

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    Cancelled(String),
}

/// A minimal agent: answers the helper's prompt with `answer`, or, without one, waits to be
/// cancelled.
struct Agent {
    socket: PathBuf,
    answer: Option<String>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
}

impl Agent {
    async fn converse(socket: PathBuf, cookie: String, answer: String) -> std::io::Result<String> {
        let stream = tokio::net::UnixStream::connect(socket).await?;
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        write.write_all(format!("tester\n{cookie}\n").as_bytes()).await?;
        let mut prompt = String::new();
        read.read_line(&mut prompt).await?;
        assert_eq!(prompt, "PAM_PROMPT_ECHO_OFF Password: \n");
        write.write_all(format!("{answer}\n").as_bytes()).await?;
        let mut verdict = String::new();
        read.read_line(&mut verdict).await?;
        Ok(verdict.trim_end().to_owned())
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    async fn begin_authentication(
        &self,
        action_id: String,
        _message: String,
        _icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> Result<(), AgentError> {
        assert_eq!(action_id, "org.skarn.test");
        assert_eq!(details.get("polkit.caller-pid").map(String::as_str), Some("42"));
        assert_eq!(identities[0].0, "unix-user");
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(cookie.clone(), cancel_tx);
        let Some(answer) = self.answer.clone() else {
            let _ = cancel_rx.await;
            return Err(AgentError::Cancelled("Authentication was cancelled".into()));
        };
        tokio::select! {
            verdict = Agent::converse(self.socket.clone(), cookie, answer) => match verdict {
                Ok(verdict) if verdict == "SUCCESS" => Ok(()),
                Ok(verdict) => Err(AgentError::Failed(format!("the helper said {verdict}"))),
                Err(err) => Err(AgentError::Failed(err.to_string())),
            },
            _ = cancel_rx => Err(AgentError::Cancelled("Authentication was cancelled".into())),
        }
    }

    fn cancel_authentication(&self, cookie: String) {
        if let Some(cancel) = self.pending.lock().unwrap().remove(&cookie) {
            let _ = cancel.send(());
        }
    }
}

fn subject(session: &str) -> (String, HashMap<String, Value<'static>>) {
    (
        "unix-session".to_owned(),
        HashMap::from([("session-id".to_owned(), Value::from(session.to_owned()))]),
    )
}

/// Serves an agent on a new connection and registers it for session `session`.
async fn agent(
    bus: &PrivateBus,
    socket: PathBuf,
    answer: Option<&str>,
    session: &str,
) -> (zbus::Connection, zbus::Result<()>) {
    let agent = Agent {
        socket,
        answer: answer.map(str::to_owned),
        pending: Default::default(),
    };
    let connection = zbus::connection::Builder::address(bus.address())
        .unwrap()
        .serve_at(AGENT_PATH, agent)
        .unwrap()
        .build()
        .await
        .unwrap();
    let result = register(&connection, session).await;
    (connection, result)
}

async fn register(connection: &zbus::Connection, session: &str) -> zbus::Result<()> {
    connection
        .call_method(
            Some(NAME),
            AUTHORITY_PATH,
            Some("org.freedesktop.PolicyKit1.Authority"),
            "RegisterAuthenticationAgent",
            &(subject(session), "en_US.UTF-8", AGENT_PATH),
        )
        .await
        .map(drop)
}

fn helper_socket(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("agent-helper.socket")
}

fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("skarn-polkit")
        .tempdir_in("/tmp")
        .unwrap()
}

/// The test runs as the user the fake helper answers for.
fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_right_password_authorises_through_the_helper() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let dir = short_dir();
    let polkit = FakePolkit::start(bus.address());
    let helper = FakeAgentHelper::start(&helper_socket(&dir), polkit.address());
    let (_agent, registered) = agent(&bus, helper_socket(&dir), Some(TEST_PASSWORD), "c1").await;
    registered.unwrap();
    let registration = polkit.wait_agent();
    assert_eq!(registration.subject_kind, "unix-session");
    assert_eq!(registration.subject.get("session-id").map(String::as_str), Some("c1"));
    assert_eq!(registration.locale, "en_US.UTF-8");
    assert_eq!(registration.path, AGENT_PATH);

    let handle = polkit.begin(
        "org.skarn.test",
        "Authentication is needed",
        "dialog-password",
        &[("polkit.caller-pid", "42")],
        "cookie-1",
        &[Identity::User(uid())],
    );
    let outcome = tokio::task::spawn_blocking(move || (handle.wait(), handle))
        .await
        .unwrap();
    assert_eq!(outcome.0, Outcome::Ok);
    assert!(outcome.1.authorized());
    let responses = polkit.responses();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].cookie, "cookie-1");
    assert_eq!(responses[0].uid, uid());
    assert_eq!(responses[0].identity, Some(Identity::User(uid())));
    let sessions = helper.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        (sessions[0].user.as_str(), sessions[0].cookie.as_str()),
        ("tester", "cookie-1")
    );
    assert_eq!(sessions[0].verdict, HelperVerdict::Correct);
    // No record holds the password.
    assert!(!format!("{:?} {:?}", polkit.calls(), sessions).contains(TEST_PASSWORD));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_fails_and_is_not_authorised() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let dir = short_dir();
    let polkit = FakePolkit::start(bus.address());
    let helper = FakeAgentHelper::start(&helper_socket(&dir), polkit.address());
    let (_agent, registered) = agent(&bus, helper_socket(&dir), Some("not-it"), "c1").await;
    registered.unwrap();
    let handle = polkit.begin(
        "org.skarn.test",
        "m",
        "",
        &[("polkit.caller-pid", "42")],
        "cookie-2",
        &[Identity::User(uid())],
    );
    let (outcome, handle) = tokio::task::spawn_blocking(move || (handle.wait(), handle))
        .await
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Failed("org.freedesktop.PolicyKit1.Error.Failed".into())
    );
    assert!(!handle.authorized());
    assert!(polkit.responses().is_empty());
    assert_eq!(
        helper.wait_sessions(1, skarn_testkit::PATIENCE)[0].verdict,
        HelperVerdict::Wrong
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_authority_cancels_a_pending_request() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let dir = short_dir();
    let polkit = FakePolkit::start(bus.address());
    let (_agent, registered) = agent(&bus, helper_socket(&dir), None, "c1").await;
    registered.unwrap();
    let handle = polkit.begin(
        "org.skarn.test",
        "m",
        "",
        &[("polkit.caller-pid", "42")],
        "cookie-3",
        &[Identity::User(uid())],
    );
    assert_eq!(handle.outcome(), None);
    let polkit = tokio::task::spawn_blocking(move || {
        // The begin is pending in the agent: cancelling it must not wait for it.
        std::thread::sleep(std::time::Duration::from_millis(50));
        polkit.cancel("cookie-3");
        assert_eq!(handle.wait(), Outcome::Cancelled);
        polkit
    })
    .await
    .unwrap();
    assert!(polkit.calls().contains(&"CancelAuthentication cookie-3".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registrations_are_refused_and_forgotten_as_polkitd_does() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let dir = short_dir();
    let polkit = FakePolkit::start(bus.address());
    let (first, registered) = agent(&bus, helper_socket(&dir), None, "c1").await;
    registered.unwrap();
    // A second agent for the same subject.
    let (_second, refused) = agent(&bus, helper_socket(&dir), None, "c1").await;
    match refused {
        Err(zbus::Error::MethodError(name, message, _)) => {
            assert_eq!(name.as_str(), "org.freedesktop.PolicyKit1.Error.Failed");
            assert_eq!(message.as_deref(), Some(ALREADY_EXISTS));
        }
        other => panic!("a second agent was not refused: {other:?}"),
    }
    // Refused on demand, whatever the subject.
    polkit.reject_registration(true);
    assert!(agent(&bus, helper_socket(&dir), None, "c2").await.1.is_err());
    polkit.reject_registration(false);
    assert_eq!(polkit.agents().len(), 1);
    // Unregistering, then a connection that goes away.
    first
        .call_method(
            Some(NAME),
            AUTHORITY_PATH,
            Some("org.freedesktop.PolicyKit1.Authority"),
            "UnregisterAuthenticationAgent",
            &(subject("c1"), AGENT_PATH),
        )
        .await
        .unwrap();
    assert!(polkit.agents().is_empty());
    register(&first, "c1").await.unwrap();
    assert_eq!(polkit.agents().len(), 1);
    drop(first);
    tokio::task::spawn_blocking(move || {
        skarn_testkit::wait_until("the agent to be forgotten", skarn_testkit::PATIENCE, || {
            polkit.agents().is_empty().then_some(())
        })
    })
    .await
    .unwrap();
}

#[test]
fn the_fake_refuses_the_real_system_bus() {
    assert!(FakePolkit::try_start("unix:path=/run/dbus/system_bus_socket").is_err());
    assert!(FakePolkit::try_start("unix:path=/var/run/dbus/system_bus_socket").is_err());
}
