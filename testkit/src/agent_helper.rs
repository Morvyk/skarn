//! `FakeAgentHelper`: polkit's agent-helper socket, as `polkit-agent-helper-1
//! --socket-activated` serves `/run/polkit/agent-helper.socket` (04 §2.6.1).
//!
//! The line protocol is polkit's as [HS §6] reads it (`polkitagentsession.c:482-520, 555-566,
//! 640-686`, `helper.c:346-371`): the agent writes `<user>\n` (socket mode only) and
//! `<cookie>\n`; the helper answers with lines, `PAM_PROMPT_ECHO_OFF <prompt>`,
//! `PAM_PROMPT_ECHO_ON <prompt>`, `PAM_ERROR_MSG <msg>` or `PAM_TEXT_INFO <msg>`, and the agent
//! answers a prompt with `<response>\n`; last comes `SUCCESS` or `FAILURE`. Here the one prompt
//! is `PAM_PROMPT_ECHO_OFF Password: ` and the one right answer is the test password (never a
//! real one). On the right answer the helper first calls `AuthenticationAgentResponse2` on the
//! authority, as the real helper does before it prints `SUCCESS`, so the agent's
//! `BeginAuthentication` can only return after polkitd knows.
//!
//! It records each conversation's user, cookie and verdict, never the response's text.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{PATIENCE, TEST_PASSWORD};

/// The prompt line the fake writes.
pub const PROMPT: &str = "PAM_PROMPT_ECHO_OFF Password: ";

/// How a conversation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperVerdict {
    /// The response was the password: `SUCCESS`.
    Correct,
    /// It was not: `FAILURE`.
    Wrong,
    /// The agent closed the connection before it answered.
    Aborted,
}

/// One conversation, without the response's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperSession {
    pub user: String,
    pub cookie: String,
    pub verdict: HelperVerdict,
}

/// A fake agent-helper socket. Stopped, and its socket removed, when dropped.
pub struct FakeAgentHelper {
    socket: PathBuf,
    sessions: Arc<Mutex<Vec<HelperSession>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeAgentHelper {
    /// Listens at `socket`, accepts [`TEST_PASSWORD`], and reports right answers to the
    /// authority on the bus at `polkit_address` ([`crate::FakePolkit::address`]).
    pub fn start(socket: &Path, polkit_address: &str) -> FakeAgentHelper {
        FakeAgentHelper::with_password(socket, TEST_PASSWORD, Some(polkit_address))
    }

    /// Listens at `socket` and accepts `password`; reports right answers to the authority at
    /// `polkit_address` when there is one.
    pub fn with_password(socket: &Path, password: &str, polkit_address: Option<&str>) -> FakeAgentHelper {
        let _ = std::fs::remove_file(socket);
        let listener =
            UnixListener::bind(socket).unwrap_or_else(|err| panic!("cannot listen at {}: {err}", socket.display()));
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let sessions = sessions.clone();
            let stop = stop.clone();
            let password = password.to_owned();
            let polkit = polkit_address.map(str::to_owned);
            std::thread::Builder::new()
                .name("fake-agent-helper".into())
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(stream) = stream else {
                            continue;
                        };
                        let sessions = sessions.clone();
                        let password = password.clone();
                        let polkit = polkit.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(PATIENCE * 6));
                            let Ok(output) = stream.try_clone() else {
                                return;
                            };
                            let session = converse(BufReader::new(stream), output, None, &password, |cookie| {
                                if let Some(address) = &polkit {
                                    respond(address, cookie);
                                }
                            });
                            if let Some(session) = session {
                                sessions.lock().unwrap().push(session);
                            }
                        });
                    }
                })
                .expect("cannot start the fake agent helper")
        };
        FakeAgentHelper {
            socket: socket.to_owned(),
            sessions,
            stop,
            thread: Some(thread),
        }
    }

    /// The socket's path, for `SKARN_AUTH_POLKIT_SOCKET`.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The conversations that ended, in order.
    pub fn sessions(&self) -> Vec<HelperSession> {
        self.sessions.lock().unwrap().clone()
    }

    /// Waits until `count` conversations ended and returns them.
    pub fn wait_sessions(&self, count: usize, timeout: Duration) -> Vec<HelperSession> {
        crate::wait_until(&format!("{count} agent-helper conversations"), timeout, || {
            let sessions = self.sessions();
            (sessions.len() >= count).then_some(sessions)
        })
    }
}

impl Drop for FakeAgentHelper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept.
        let _ = UnixStream::connect(&self.socket);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// One conversation of the line protocol on `input` and `output`. `user` is the helper's argument
/// in spawn mode; in socket mode (`None`) the agent writes it first. `on_correct` runs with the
/// cookie before `SUCCESS` is written. `None` when the agent went away before naming its cookie.
pub fn converse(
    mut input: impl BufRead,
    mut output: impl Write,
    user: Option<&str>,
    password: &str,
    on_correct: impl FnOnce(&str),
) -> Option<HelperSession> {
    let mut read_line = || {
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.strip_suffix('\n').unwrap_or(&line).to_owned()),
        }
    };
    let user = match user {
        Some(user) => user.to_owned(),
        None => read_line()?,
    };
    let cookie = read_line()?;
    let mut session = HelperSession {
        user,
        cookie,
        verdict: HelperVerdict::Aborted,
    };
    if writeln!(output, "{PROMPT}").and_then(|()| output.flush()).is_err() {
        return Some(session);
    }
    let Some(response) = read_line() else {
        return Some(session);
    };
    let correct = response == password;
    drop(response);
    if correct {
        on_correct(&session.cookie);
        session.verdict = HelperVerdict::Correct;
        let _ = writeln!(output, "SUCCESS").and_then(|()| output.flush());
    } else {
        session.verdict = HelperVerdict::Wrong;
        let _ = writeln!(output, "FAILURE").and_then(|()| output.flush());
    }
    Some(session)
}

/// `AuthenticationAgentResponse2(uid, cookie, unix-user uid)` on the authority at `address`, as
/// the real helper sends it, from a connection of its own.
fn respond(address: &str, cookie: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("cannot make a tokio runtime");
    let uid = rustix::process::getuid().as_raw();
    let result = runtime.block_on(async {
        let connection = zbus::connection::Builder::address(address)?.build().await?;
        let identity = (
            "unix-user".to_owned(),
            std::collections::HashMap::from([("uid".to_owned(), zbus::zvariant::Value::U32(uid))]),
        );
        connection
            .call_method(
                Some(crate::polkit::NAME),
                crate::polkit::AUTHORITY_PATH,
                Some("org.freedesktop.PolicyKit1.Authority"),
                "AuthenticationAgentResponse2",
                &(uid, cookie, identity),
            )
            .await
            .map(drop)
    });
    if let Err(err) = result {
        eprintln!("fake agent helper: AuthenticationAgentResponse2 failed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(input: &str, user: Option<&str>) -> (Option<HelperSession>, String, Vec<String>) {
        let mut output = Vec::new();
        let mut answered = Vec::new();
        let session = converse(input.as_bytes(), &mut output, user, "right", |cookie| {
            answered.push(cookie.to_owned())
        });
        (session, String::from_utf8(output).unwrap(), answered)
    }

    #[test]
    fn socket_mode_reads_the_user_then_the_cookie() {
        let (session, output, answered) = run("alice\ncookie-1\nright\n", None);
        let session = session.unwrap();
        assert_eq!(session.user, "alice");
        assert_eq!(session.cookie, "cookie-1");
        assert_eq!(session.verdict, HelperVerdict::Correct);
        assert_eq!(output, "PAM_PROMPT_ECHO_OFF Password: \nSUCCESS\n");
        assert_eq!(answered, ["cookie-1"]);
    }

    #[test]
    fn a_wrong_answer_fails_without_a_response() {
        let (session, output, answered) = run("alice\ncookie-1\nwrong\n", None);
        assert_eq!(session.unwrap().verdict, HelperVerdict::Wrong);
        assert_eq!(output, "PAM_PROMPT_ECHO_OFF Password: \nFAILURE\n");
        assert!(answered.is_empty());
    }

    #[test]
    fn spawn_mode_takes_the_user_as_an_argument() {
        let (session, _, _) = run("cookie-2\nright\n", Some("bob"));
        let session = session.unwrap();
        assert_eq!((session.user.as_str(), session.cookie.as_str()), ("bob", "cookie-2"));
    }

    #[test]
    fn a_closed_connection_is_aborted_or_nothing() {
        assert_eq!(run("alice\n", None).0, None);
        let (session, output, _) = run("alice\ncookie-3\n", None);
        assert_eq!(session.unwrap().verdict, HelperVerdict::Aborted);
        assert_eq!(output, "PAM_PROMPT_ECHO_OFF Password: \n");
    }

    #[test]
    fn the_record_never_holds_the_response() {
        let (session, _, _) = run("alice\ncookie-4\nsecret-typo\n", None);
        assert!(!format!("{session:?}").contains("secret-typo"));
    }
}
