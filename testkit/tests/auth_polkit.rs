//! The polkit agent (01 §8.3, §14.2 AUTH.2) against the test kit's fakes on a private system bus:
//! `FakeLogind` gives the session, `FakePolkit` plays polkitd and `FakeAgentHelper` polkit's
//! agent-helper socket; a shell script stands in for the helper binary of the spawn mode. This
//! test plays Skarn: it reads the agent's `FromAuth` messages and sends its commands. No test
//! reaches the machine's system bus (the fakes refuse it, and the agent is given the private
//! bus's address) or uses a real password.
//!
//! It lives in the test kit, not in skarn-auth, so that skarn-auth's dependency tree keeps no
//! PipeWire, even as a dev-dependency (contract §2 AUTH.1).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use skarn_auth::polkit::{AgentOptions, Command, OBJECT_PATH, Polkit};
use skarn_panel_proto::Secret;
use skarn_panel_proto::auth::{FromAuth, IdentityKind, PolkitOutcome, PolkitRequest, Service, ServiceState};
use skarn_panel_proto::common::Unavailable;
use skarn_testkit::logind::SESSION_ID;
use skarn_testkit::{
    FakeAgentHelper, FakeLogind, FakePolkit, HelperVerdict, Identity, Outcome, PATIENCE, PrivateBus, TEST_PASSWORD,
};

/// The agent on a runtime thread of its own, as in skarn-auth (a current-thread runtime), with
/// its messages to Skarn forwarded to the test.
struct Agent {
    polkit: Option<Polkit>,
    events: mpsc::Receiver<FromAuth>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Agent {
    fn start(enabled: bool, options: AgentOptions) -> Agent {
        let (handle_tx, handle_rx) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                handle_tx.send(Polkit::spawn(enabled, options, tx)).unwrap();
                while let Some(event) = rx.recv().await {
                    if events_tx.send(event).is_err() {
                        break;
                    }
                }
            });
        });
        Agent {
            polkit: Some(handle_rx.recv().unwrap()),
            events,
            thread: Some(thread),
        }
    }

    fn send(&self, command: Command) {
        self.polkit.as_ref().unwrap().send(command);
    }

    fn start_as(&self, req: u64, identity: u32) {
        self.send(Command::Start { req, identity });
    }

    fn respond(&self, req: u64, answer: &str) {
        self.send(Command::Respond {
            req,
            secret: Secret::from_bytes(answer.as_bytes()).unwrap(),
        });
    }

    /// The next message; none ever holds the password or a cookie (the cookie never leaves
    /// skarn-auth, 01 §8.3).
    fn recv(&self) -> FromAuth {
        let event = self
            .events
            .recv_timeout(PATIENCE)
            .expect("no message from the agent in time");
        let text = format!("{event:?}");
        assert!(!text.contains(TEST_PASSWORD) && !text.contains("cookie-"), "{text}");
        event
    }

    fn status(&self) -> ServiceState {
        match self.recv() {
            FromAuth::Status {
                service: Service::Polkit,
                state,
            } => state,
            other => panic!("expected the agent's status, got {other:?}"),
        }
    }

    fn begin(&self) -> PolkitRequest {
        match self.recv() {
            FromAuth::PolkitBegin(request) => request,
            other => panic!("expected a request, got {other:?}"),
        }
    }

    fn prompt(&self, req: u64) -> (bool, String) {
        match self.recv() {
            FromAuth::PolkitPrompt { req: r, echo, text } if r == req => (echo, text),
            other => panic!("expected a prompt for {req}, got {other:?}"),
        }
    }

    fn result(&self, req: u64) -> PolkitOutcome {
        match self.recv() {
            FromAuth::PolkitResult { req: r, outcome } if r == req => outcome,
            other => panic!("expected the result of {req}, got {other:?}"),
        }
    }

    fn cancelled(&self, req: u64) {
        match self.recv() {
            FromAuth::PolkitCancelled { req: r } if r == req => {}
            other => panic!("expected {req} cancelled, got {other:?}"),
        }
    }

    /// Nothing more arrives for a while.
    fn quiet(&self) {
        if let Ok(event) = self.events.recv_timeout(Duration::from_millis(200)) {
            panic!("unexpected {event:?}");
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        // The handle's end stops the agent, which ends the forwarding and the thread.
        self.polkit.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The private system bus with the fakes, and a short directory for the helper's socket.
struct Rig {
    bus: PrivateBus,
    logind: Option<FakeLogind>,
    polkit: Option<FakePolkit>,
    dir: tempfile::TempDir,
}

impl Rig {
    /// `None` (a skip already printed) without `dbus-daemon`.
    fn new() -> Option<Rig> {
        let bus = PrivateBus::system().ok()?;
        let logind = Some(FakeLogind::start(bus.address()));
        let polkit = Some(FakePolkit::start(bus.address()));
        let dir = tempfile::Builder::new()
            .prefix("skarn-auth-polkit")
            .tempdir_in("/tmp")
            .unwrap();
        Some(Rig {
            bus,
            logind,
            polkit,
            dir,
        })
    }

    fn polkit(&self) -> &FakePolkit {
        self.polkit.as_ref().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("agent-helper.socket")
    }

    /// The fake helper socket, answering to the fake polkitd.
    fn helper(&self) -> FakeAgentHelper {
        FakeAgentHelper::start(&self.socket(), self.polkit().address())
    }

    fn options(&self, binary: &Path) -> AgentOptions {
        let mut options = AgentOptions::private(self.bus.address(), self.socket(), binary.to_owned());
        options.retry = Duration::from_millis(200);
        options
    }

    /// An agent in socket mode (no binary to fall back on), registered.
    fn agent(&self) -> Agent {
        let agent = Agent::start(true, self.options(Path::new("/nonexistent/polkit-agent-helper-1")));
        assert_eq!(agent.status(), ServiceState::Ready);
        agent
    }
}

fn me() -> u32 {
    rustix::process::getuid().as_raw()
}

fn my_name() -> String {
    skarn_auth::polkit::identity::user_name(me()).expect("the test's user has a name")
}

const ACTION: &str = "org.skarn.test.action";

fn begin(rig: &Rig, cookie: &str) -> skarn_testkit::BeginHandle {
    rig.polkit().begin(
        ACTION,
        "Authentication is needed to test Skarn",
        "dialog-password",
        &[("polkit.caller-pid", "4242"), ("command_line", "/usr/bin/true")],
        cookie,
        &[Identity::User(0), Identity::User(me())],
    )
}

#[test]
fn the_agent_registers_for_its_logind_session() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let _agent = rig.agent();
    let registration = rig.polkit().wait_agent();
    assert_eq!(registration.subject_kind, "unix-session");
    assert_eq!(
        registration.subject.get("session-id").map(String::as_str),
        Some(SESSION_ID)
    );
    assert_eq!(registration.path, OBJECT_PATH);
    assert!(!registration.with_options);
    assert!(!registration.locale.is_empty());
    let pid = std::process::id();
    assert!(
        rig.logind
            .as_ref()
            .unwrap()
            .calls()
            .contains(&format!("GetSessionByPID {pid}")),
        "{:?}",
        rig.logind.as_ref().unwrap().calls()
    );
}

#[test]
fn the_right_password_authorises_and_the_call_returns() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let helper = rig.helper();
    let agent = rig.agent();
    let handle = begin(&rig, "cookie-right");

    let request = agent.begin();
    assert_eq!(request.action_id, ACTION);
    assert_eq!(request.message, "Authentication is needed to test Skarn");
    assert_eq!(request.icon_name, "dialog-password");
    assert_eq!(
        request.details,
        [
            ("command_line".to_owned(), "/usr/bin/true".to_owned()),
            ("polkit.caller-pid".to_owned(), "4242".to_owned())
        ]
    );
    // The current user first, named from the password database.
    let identities: Vec<_> = request
        .identities
        .iter()
        .map(|identity| (identity.kind, identity.id, identity.name.clone()))
        .collect();
    if me() == 0 {
        assert_eq!(identities, [(IdentityKind::User, 0, "root".to_owned())]);
    } else {
        assert_eq!(
            identities,
            [
                (IdentityKind::User, me(), my_name()),
                (IdentityKind::User, 0, "root".to_owned())
            ]
        );
    }
    assert_eq!(handle.outcome(), None, "the call stays pending");

    agent.start_as(request.req, 0);
    assert_eq!(agent.prompt(request.req), (false, "Password: ".to_owned()));
    agent.respond(request.req, TEST_PASSWORD);
    assert_eq!(agent.result(request.req), PolkitOutcome::Authorised);
    assert_eq!(handle.wait(), Outcome::Ok);
    assert!(handle.authorized());

    let sessions = helper.wait_sessions(1, PATIENCE);
    assert_eq!(sessions[0].user, my_name());
    assert_eq!(sessions[0].cookie, "cookie-right");
    assert_eq!(sessions[0].verdict, HelperVerdict::Correct);
    agent.quiet();
}

#[test]
fn a_failure_keeps_the_call_pending_for_another_try() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let helper = rig.helper();
    let agent = rig.agent();
    let handle = begin(&rig, "cookie-retry");
    let req = agent.begin().req;

    agent.start_as(req, 0);
    agent.prompt(req);
    agent.respond(req, "not-the-password");
    assert_eq!(agent.result(req), PolkitOutcome::Failed);
    agent.quiet();
    assert_eq!(handle.outcome(), None, "a failed try leaves the call pending");

    agent.start_as(req, 0);
    agent.prompt(req);
    agent.respond(req, TEST_PASSWORD);
    assert_eq!(agent.result(req), PolkitOutcome::Authorised);
    assert_eq!(handle.wait(), Outcome::Ok);
    assert!(handle.authorized());
    let verdicts: Vec<_> = helper
        .wait_sessions(2, PATIENCE)
        .iter()
        .map(|session| (session.cookie.clone(), session.verdict))
        .collect();
    assert_eq!(
        verdicts,
        [
            ("cookie-retry".to_owned(), HelperVerdict::Wrong),
            ("cookie-retry".to_owned(), HelperVerdict::Correct)
        ]
    );
}

#[test]
fn the_third_failure_fails_the_call() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let _helper = rig.helper();
    let agent = rig.agent();
    let handle = begin(&rig, "cookie-three");
    let req = agent.begin().req;
    for _ in 0..3 {
        agent.start_as(req, 0);
        agent.prompt(req);
        agent.respond(req, "wrong");
        assert_eq!(agent.result(req), PolkitOutcome::Failed);
    }
    agent.cancelled(req);
    assert_eq!(
        handle.wait(),
        Outcome::Failed("org.freedesktop.PolicyKit1.Error.Failed".into())
    );
    assert!(!handle.authorized());
    // The request is gone: a fourth start does nothing.
    agent.start_as(req, 0);
    agent.quiet();
}

#[test]
fn skarn_cancels_a_request_mid_conversation() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let helper = rig.helper();
    let agent = rig.agent();
    let handle = begin(&rig, "cookie-skarn-cancel");
    let req = agent.begin().req;
    agent.start_as(req, 0);
    agent.prompt(req);
    agent.send(Command::Cancel { req });
    agent.cancelled(req);
    assert_eq!(handle.wait(), Outcome::Cancelled);
    // The conversation was closed without an answer.
    assert_eq!(helper.wait_sessions(1, PATIENCE)[0].verdict, HelperVerdict::Aborted);
    agent.respond(req, TEST_PASSWORD);
    agent.quiet();
    assert!(rig.polkit().responses().is_empty());
}

#[test]
fn polkitd_cancels_a_pending_request() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let _helper = rig.helper();
    let agent = rig.agent();
    let handle = begin(&rig, "cookie-authority-cancel");
    let req = agent.begin().req;
    agent.start_as(req, 0);
    agent.prompt(req);
    rig.polkit().cancel("cookie-authority-cancel");
    agent.cancelled(req);
    assert_eq!(handle.wait(), Outcome::Cancelled);
    // A cancel of an unknown cookie changes nothing.
    rig.polkit().cancel("cookie-unknown");
    agent.quiet();
}

#[test]
fn a_taken_session_is_reported_and_retaken_when_free() {
    let Some(rig) = Rig::new() else {
        return;
    };
    rig.polkit().reject_registration(true);
    let agent = Agent::start(true, rig.options(Path::new("/nonexistent")));
    assert_eq!(
        agent.status(),
        ServiceState::Taken {
            owner_pid: None,
            owner: None
        }
    );
    // Still taken at the next try: no second status.
    rig.polkit().wait_call("RegisterAuthenticationAgent unix-session");
    std::thread::sleep(Duration::from_millis(500));
    let tries = rig
        .polkit()
        .calls()
        .iter()
        .filter(|call| call.starts_with("RegisterAuthenticationAgent"))
        .count();
    assert!(tries >= 2, "the agent tries again: {tries}");
    rig.polkit().reject_registration(false);
    assert_eq!(agent.status(), ServiceState::Ready);
    assert_eq!(rig.polkit().wait_agent().path, OBJECT_PATH);
}

#[test]
fn switched_off_it_never_touches_the_bus() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let agent = Agent::start(false, rig.options(Path::new("/nonexistent")));
    assert_eq!(agent.status(), ServiceState::Disabled);
    agent.quiet();
    assert!(rig.polkit().calls().is_empty());
    assert!(rig.logind.as_ref().unwrap().calls().is_empty());
}

#[test]
fn without_a_session_or_polkitd_it_is_unavailable() {
    let Some(mut rig) = Rig::new() else {
        return;
    };
    rig.polkit = None;
    let agent = Agent::start(true, rig.options(Path::new("/nonexistent")));
    match agent.status() {
        ServiceState::Unavailable {
            reason: Unavailable::NotInstalled,
            ..
        } => {}
        other => panic!("expected NotInstalled, got {other:?}"),
    }
    drop(agent);

    rig.logind = None;
    let agent = Agent::start(true, rig.options(Path::new("/nonexistent")));
    match agent.status() {
        ServiceState::Unavailable {
            reason: Unavailable::NotInSession,
            ..
        } => {}
        other => panic!("expected NotInSession, got {other:?}"),
    }

    let mut options = rig.options(Path::new("/nonexistent"));
    options.system_bus = Some(format!("unix:path={}", rig.dir.path().join("no-bus").display()));
    let agent = Agent::start(true, options);
    match agent.status() {
        ServiceState::Unavailable {
            reason: Unavailable::NoSystemBus,
            ..
        } => {}
        other => panic!("expected NoSystemBus, got {other:?}"),
    }
}

/// Anyone but polkitd calling the agent gets an error, and Skarn hears nothing.
#[test]
fn only_polkitd_may_begin_an_authentication() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let agent = rig.agent();
    let registration = rig.polkit().wait_agent();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        let connection = zbus::connection::Builder::address(rig.bus.address())
            .unwrap()
            .build()
            .await
            .unwrap();
        let identities: Vec<(String, std::collections::HashMap<String, zbus::zvariant::Value<'_>>)> = vec![(
            "unix-user".into(),
            [("uid".to_owned(), zbus::zvariant::Value::U32(me()))].into(),
        )];
        connection
            .call_method(
                Some(registration.sender.as_str()),
                OBJECT_PATH,
                Some("org.freedesktop.PolicyKit1.AuthenticationAgent"),
                "BeginAuthentication",
                &(
                    ACTION,
                    "Please type your password",
                    "",
                    std::collections::HashMap::<String, String>::new(),
                    "cookie-spoofed",
                    identities,
                ),
            )
            .await
            .map(drop)
    });
    match result {
        Err(zbus::Error::MethodError(name, _, _)) => {
            assert_eq!(name.as_str(), "org.freedesktop.PolicyKit1.Error.Failed")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    agent.quiet();
}

#[test]
fn a_group_or_a_missing_identity_is_an_error_not_a_try() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let _helper = rig.helper();
    let agent = rig.agent();
    let handle = rig.polkit().begin(
        ACTION,
        "m",
        "",
        &[],
        "cookie-group",
        &[Identity::User(me()), Identity::Group(0)],
    );
    let request = agent.begin();
    assert_eq!(request.identities[1].kind, IdentityKind::Group);
    for identity in [1, 7] {
        agent.start_as(request.req, identity);
        assert!(matches!(agent.result(request.req), PolkitOutcome::Error(_)));
    }
    // Neither counted: three real tries are still left.
    for _ in 0..2 {
        agent.start_as(request.req, 0);
        agent.prompt(request.req);
        agent.respond(request.req, "wrong");
        assert_eq!(agent.result(request.req), PolkitOutcome::Failed);
    }
    agent.start_as(request.req, 0);
    agent.prompt(request.req);
    agent.respond(request.req, TEST_PASSWORD);
    assert_eq!(agent.result(request.req), PolkitOutcome::Authorised);
    assert_eq!(handle.wait(), Outcome::Ok);
}

/// A private directory in the target directory (executable, unlike some `/tmp`s).
fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("skarn-auth-polkit-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
}

/// A stand-in for `polkit-agent-helper-1 <user>` (spawn mode): the cookie on stdin, then the
/// lines of `script` (a shell fragment that may read the answer into `$answer`). It records its
/// user and cookie in `<dir>/record`.
fn fake_binary(dir: &Path, script: &str) -> PathBuf {
    let path = dir.join("polkit-agent-helper-1");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nread -r cookie\nprintf '%s %s\\n' \"$1\" \"$cookie\" >> '{}'\n{script}\n",
            dir.join("record").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn without_the_socket_the_helper_binary_is_run() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let dir = private_dir();
    let binary = fake_binary(
        dir.path(),
        &format!(
            "echo 'PAM_TEXT_INFO Touch\\tthe key'\necho 'PAM_PROMPT_ECHO_ON Code:'\nread -r code\n\
             echo 'PAM_PROMPT_ECHO_OFF Password: '\nread -r answer\n\
             if [ \"$code\" = 123 ] && [ \"$answer\" = '{TEST_PASSWORD}' ]; then echo SUCCESS; else echo FAILURE; fi"
        ),
    );
    // No socket at `rig.socket()`: spawn mode.
    let agent = Agent::start(true, rig.options(&binary));
    assert_eq!(agent.status(), ServiceState::Ready);
    let handle = begin(&rig, "cookie-spawn");
    let req = agent.begin().req;

    agent.start_as(req, 0);
    assert_eq!(
        agent.recv(),
        FromAuth::PolkitInfo {
            req,
            error: false,
            text: "Touch\tthe key".into()
        }
    );
    assert_eq!(agent.prompt(req), (true, "Code:".to_owned()));
    agent.respond(req, "123");
    assert_eq!(agent.prompt(req), (false, "Password: ".to_owned()));
    agent.respond(req, TEST_PASSWORD);
    assert_eq!(agent.result(req), PolkitOutcome::Authorised);
    assert_eq!(handle.wait(), Outcome::Ok);
    let record = fs::read_to_string(dir.path().join("record")).unwrap();
    assert_eq!(record, format!("{} cookie-spawn\n", my_name()));
}

#[test]
fn a_helper_that_breaks_the_protocol_ends_the_try_with_an_error() {
    let Some(rig) = Rig::new() else {
        return;
    };
    let dir = private_dir();
    let binary = fake_binary(dir.path(), "echo 'SOMETHING ELSE'");
    let agent = Agent::start(true, rig.options(&binary));
    assert_eq!(agent.status(), ServiceState::Ready);
    let handle = begin(&rig, "cookie-broken");
    let req = agent.begin().req;
    for _ in 0..3 {
        agent.start_as(req, 0);
        assert!(matches!(agent.result(req), PolkitOutcome::Error(_)));
    }
    agent.cancelled(req);
    assert_eq!(
        handle.wait(),
        Outcome::Failed("org.freedesktop.PolicyKit1.Error.Failed".into())
    );

    // A helper that cannot be run at all, in an agent that takes the session over once the
    // first one has gone.
    drop(agent);
    let agent2 = Agent::start(true, rig.options(&dir.path().join("missing")));
    let mut status = agent2.status();
    if matches!(status, ServiceState::Taken { .. }) {
        status = agent2.status();
    }
    assert_eq!(status, ServiceState::Ready);
    let _handle = begin(&rig, "cookie-missing");
    let req = agent2.begin().req;
    agent2.start_as(req, 0);
    match agent2.result(req) {
        PolkitOutcome::Error(detail) => assert!(detail.contains("cannot run"), "{detail}"),
        other => panic!("expected an error, got {other:?}"),
    }
}
