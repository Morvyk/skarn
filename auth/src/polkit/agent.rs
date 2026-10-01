//! The agent on the system bus and its requests (01 §7.5, §8.3).
//!
//! One task owns everything: the registration, the pending requests and their conversations.
//! The D-Bus object ([`AgentObject`]) only forwards polkitd's calls to it and waits for the
//! answer, so a `BeginAuthentication` stays pending while the task goes on serving the link.
//!
//! **Registration.** `RegisterAuthenticationAgent(("unix-session", {"session-id": <logind Id of
//! GetSessionByPID(pid)>}), locale, OBJECT_PATH)`, hyprpolkitagent's subject. polkitd refuses a
//! second agent for a session ("An authentication agent already exists for the given subject"):
//! that is `Polkit: Taken` (polkit does not say who), and the agent tries again every
//! [`super::RETRY`] until it gets the session. Flags of the kind of `ReplaceExisting` do not
//! exist here: a user who runs another agent keeps it.
//!
//! **Callers.** Only the owner of `org.freedesktop.PolicyKit1` may begin or cancel an
//! authentication: anyone else on the system bus could otherwise open a password dialog with a
//! message of their choosing.

use std::collections::HashMap;
use std::time::Duration;

use skarn_panel_proto::auth::{FromAuth, Identity, IdentityKind, PolkitOutcome, PolkitRequest, Service, ServiceState};
use skarn_panel_proto::common::{Unavailable, bounds};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

use super::identity::{self, WireIdentity};
use super::session::{self, Event, Verdict};
use super::{AgentOptions, Command, MAX_PENDING, MAX_TRIES, OBJECT_PATH, clip};

/// polkitd's bus name.
pub const POLKIT_NAME: &str = "org.freedesktop.PolicyKit1";
/// Its authority.
pub const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
pub const AUTHORITY_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";

/// How long connecting, finding the session and registering may take before the agent reports
/// itself unavailable: Skarn's startup gate waits for this status (contract A16).
const SETUP_PATIENCE: Duration = Duration::from_secs(10);

/// The errors the agent answers polkitd with.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
pub enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    Cancelled(String),
}

/// polkitd's calls, forwarded to the task.
enum Call {
    Begin {
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<WireIdentity>,
        reply: oneshot::Sender<Result<(), AgentError>>,
    },
    Cancel {
        cookie: String,
    },
}

/// `org.freedesktop.PolicyKit1.AuthenticationAgent` at [`OBJECT_PATH`].
struct AgentObject {
    calls: UnboundedSender<Call>,
}

impl AgentObject {
    /// Whether `header`'s sender is polkitd (the current owner of its name).
    async fn from_polkit(connection: &Connection, header: &Header<'_>) -> Result<(), AgentError> {
        let sender = header.sender().map(|sender| sender.to_string());
        let owner = zbus::fdo::DBusProxy::new(connection)
            .await?
            .get_name_owner(POLKIT_NAME.try_into().map_err(zbus::Error::from)?)
            .await
            .ok()
            .map(|owner| owner.to_string());
        if sender.is_some() && sender == owner {
            Ok(())
        } else {
            warn!(
                "polkit: refused a call from {}, which is not polkitd",
                sender.as_deref().unwrap_or("?")
            );
            Err(AgentError::Failed(
                "only polkitd may call the authentication agent".into(),
            ))
        }
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl AgentObject {
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<WireIdentity>,
    ) -> Result<(), AgentError> {
        AgentObject::from_polkit(connection, &header).await?;
        let (reply, answer) = oneshot::channel();
        let call = Call::Begin {
            action_id,
            message,
            icon_name,
            details,
            cookie,
            identities,
            reply,
        };
        if self.calls.send(call).is_err() {
            return Err(AgentError::Failed("the agent is stopping".into()));
        }
        answer
            .await
            .unwrap_or_else(|_| Err(AgentError::Failed("the agent is stopping".into())))
    }

    async fn cancel_authentication(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        cookie: String,
    ) -> Result<(), AgentError> {
        AgentObject::from_polkit(connection, &header).await?;
        let _ = self.calls.send(Call::Cancel { cookie });
        Ok(())
    }
}

/// A request polkitd is waiting on.
struct Request {
    req: u64,
    cookie: String,
    action_id: String,
    identities: Vec<Identity>,
    /// The pending `BeginAuthentication`'s answer.
    reply: oneshot::Sender<Result<(), AgentError>>,
    /// Conversations that ended without success.
    tries: u32,
    session: Option<Conversation>,
}

/// A running conversation, stopped (socket closed, helper killed) when dropped.
struct Conversation {
    generation: u64,
    responses: UnboundedSender<skarn_panel_proto::Secret>,
    task: JoinHandle<()>,
}

impl Drop for Conversation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Which conversation an event is from: the request and the generation of its conversation, so
/// that the lines of a conversation already replaced are ignored.
type SessionKey = (u64, u64);

/// The task's state.
struct Agent {
    options: AgentOptions,
    events: UnboundedSender<FromAuth>,
    status: Option<ServiceState>,
    requests: Vec<Request>,
    next_req: u64,
    next_generation: u64,
    sessions: UnboundedSender<(SessionKey, Event)>,
    me: u32,
}

/// The task: sets up, then serves Skarn's commands, polkitd's calls and the conversations until
/// `commands` closes.
pub async fn run(
    enabled: bool,
    options: AgentOptions,
    mut commands: UnboundedReceiver<Command>,
    events: UnboundedSender<FromAuth>,
) {
    let (sessions_tx, mut sessions) = mpsc::unbounded_channel();
    let (calls_tx, mut calls) = mpsc::unbounded_channel();
    let mut agent = Agent {
        options,
        events,
        status: None,
        requests: Vec::new(),
        next_req: 1,
        next_generation: 1,
        sessions: sessions_tx,
        me: rustix::process::getuid().as_raw(),
    };

    // The connection and the subject; `None` when the agent cannot run.
    let mut registration = None;
    if enabled {
        match tokio::time::timeout(SETUP_PATIENCE, setup(&agent.options, calls_tx)).await {
            Ok(Ok(setup)) => registration = Some(setup),
            Ok(Err(state)) => agent.set_status(state),
            Err(_) => agent.set_status(unavailable(
                Unavailable::Failed,
                "the system bus did not answer in time",
            )),
        }
    } else {
        info!("polkit agent switched off ([panel] polkit_agent = false)");
        agent.set_status(ServiceState::Disabled);
    }

    let mut retry_at = None;
    if let Some((connection, subject)) = &registration {
        retry_at = agent.register(connection, subject).await;
    }

    loop {
        let retry = async {
            match retry_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = commands.recv() => match command {
                Some(command) => agent.command(command),
                // skarn-auth is stopping: dropping the connection unregisters the agent, and
                // dropping the requests fails their calls.
                None => return,
            },
            Some(call) = calls.recv() => agent.call(call),
            Some((key, event)) = sessions.recv() => agent.session_event(key, event),
            () = retry => {
                retry_at = None;
                if let Some((connection, subject)) = &registration {
                    retry_at = agent.register(connection, subject).await;
                }
            }
        }
    }
}

/// The subject: `("unix-session", {"session-id": id})`.
type Subject = (String, HashMap<String, Value<'static>>);

/// Connects to the system bus with the agent's object served, and finds the logind session.
async fn setup(options: &AgentOptions, calls: UnboundedSender<Call>) -> Result<(Connection, Subject), ServiceState> {
    let builder = match &options.system_bus {
        Some(address) => zbus::connection::Builder::address(address.as_str()),
        None => zbus::connection::Builder::system(),
    };
    let connection = async { builder?.serve_at(OBJECT_PATH, AgentObject { calls })?.build().await }
        .await
        .map_err(|err| {
            unavailable(
                Unavailable::NoSystemBus,
                &format!("cannot connect to the system bus: {err}"),
            )
        })?;
    let session = session_id(&connection, options.pid).await.map_err(|err| {
        unavailable(
            Unavailable::NotInSession,
            &format!("skarn-auth is not in a logind session: {err}"),
        )
    })?;
    debug!(session, "polkit: logind session");
    let subject = (
        "unix-session".to_owned(),
        HashMap::from([("session-id".to_owned(), Value::from(session))]),
    );
    Ok((connection, subject))
}

/// logind's `Id` of the session of `pid`.
async fn session_id(connection: &Connection, pid: u32) -> zbus::Result<String> {
    let path: OwnedObjectPath = connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(pid,),
        )
        .await?
        .body()
        .deserialize()?;
    let id: OwnedValue = connection
        .call_method(
            Some("org.freedesktop.login1"),
            &path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Session", "Id"),
        )
        .await?
        .body()
        .deserialize()?;
    String::try_from(id).map_err(zbus::Error::from)
}

fn unavailable(reason: Unavailable, detail: &str) -> ServiceState {
    ServiceState::Unavailable {
        reason,
        detail: clip(detail.to_owned(), bounds::STRING),
    }
}

/// polkitd's refusal of a second agent for a subject.
fn already_registered(err: &zbus::Error) -> bool {
    matches!(err, zbus::Error::MethodError(name, Some(text), _)
        if name.as_str() == "org.freedesktop.PolicyKit1.Error.Failed" && text.contains("already exists"))
}

impl Agent {
    /// Sends `Status { Polkit, state }` when it changed.
    fn set_status(&mut self, state: ServiceState) {
        if self.status.as_ref() == Some(&state) {
            return;
        }
        match &state {
            ServiceState::Ready => info!("polkit agent registered"),
            ServiceState::Taken { .. } => {
                warn!(
                    "another polkit agent holds this session; trying again every {:?}",
                    self.options.retry
                )
            }
            ServiceState::Unavailable { detail, .. } => warn!("polkit agent unavailable: {detail}"),
            _ => {}
        }
        self.status = Some(state.clone());
        self.send(FromAuth::Status {
            service: Service::Polkit,
            state,
        });
    }

    fn send(&self, msg: FromAuth) {
        let _ = self.events.send(msg);
    }

    /// Registers; the instant to try again when the session is taken.
    async fn register(&mut self, connection: &Connection, subject: &Subject) -> Option<Instant> {
        let locale = super::locale_from(|name| std::env::var(name).ok());
        let body = (subject, locale.as_str(), OBJECT_PATH);
        let call = connection.call_method(
            Some(POLKIT_NAME),
            AUTHORITY_PATH,
            Some(AUTHORITY_INTERFACE),
            "RegisterAuthenticationAgent",
            &body,
        );
        match tokio::time::timeout(SETUP_PATIENCE, call).await {
            Ok(Ok(_)) => {
                self.set_status(ServiceState::Ready);
                None
            }
            Ok(Err(err)) if already_registered(&err) => {
                self.set_status(ServiceState::Taken {
                    owner_pid: None,
                    owner: None,
                });
                Some(Instant::now() + self.options.retry)
            }
            Ok(Err(zbus::Error::MethodError(name, text, _)))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
                ) =>
            {
                self.set_status(unavailable(
                    Unavailable::NotInstalled,
                    &format!("polkitd is not running: {}", text.unwrap_or_default()),
                ));
                None
            }
            Ok(Err(err)) => {
                self.set_status(unavailable(Unavailable::Failed, &format!("cannot register: {err}")));
                None
            }
            Err(_) => {
                self.set_status(unavailable(Unavailable::Failed, "polkitd did not answer in time"));
                None
            }
        }
    }

    fn index_of(&self, req: u64) -> Option<usize> {
        self.requests.iter().position(|request| request.req == req)
    }

    fn call(&mut self, call: Call) {
        match call {
            Call::Begin {
                action_id,
                message,
                icon_name,
                details,
                cookie,
                identities,
                reply,
            } => self.begin(action_id, message, icon_name, details, cookie, identities, reply),
            Call::Cancel { cookie } => match self.requests.iter().position(|request| request.cookie == cookie) {
                Some(at) => {
                    debug!(req = self.requests[at].req, "polkit: polkitd cancelled the request");
                    self.end_cancelled(at, "polkitd cancelled the authentication");
                }
                None => debug!("polkit: cancel for no pending request"),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin(
        &mut self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        offered: Vec<WireIdentity>,
        reply: oneshot::Sender<Result<(), AgentError>>,
    ) {
        let identities = identity::identities(&offered, self.me, identity::system_name);
        let refused = if self.status != Some(ServiceState::Ready) {
            Some("the agent is not registered")
        } else if self.requests.iter().any(|request| request.cookie == cookie) {
            Some("a request with this cookie is pending already")
        } else if self.requests.len() >= MAX_PENDING {
            Some("too many pending authentications")
        } else if identities.is_empty() {
            Some("no identity to authenticate as")
        } else {
            None
        };
        if let Some(why) = refused {
            warn!("polkit: refused an authentication for {action_id}: {why}");
            let _ = reply.send(Err(AgentError::Failed(why.to_owned())));
            return;
        }
        let req = self.next_req;
        self.next_req += 1;
        let mut details: Vec<(String, String)> = details
            .into_iter()
            .map(|(key, value)| (clip(key, bounds::POLKIT_DETAIL), clip(value, bounds::POLKIT_DETAIL)))
            .collect();
        details.sort();
        details.truncate(bounds::POLKIT_DETAILS);
        info!(req, "polkit: authentication requested for {action_id}");
        self.send(FromAuth::PolkitBegin(PolkitRequest {
            req,
            action_id: clip(action_id.clone(), bounds::STRING),
            message: clip(message, bounds::STRING),
            icon_name: clip(icon_name, bounds::STRING),
            details,
            identities: identities.clone(),
        }));
        self.requests.push(Request {
            req,
            cookie,
            action_id,
            identities,
            reply,
            tries: 0,
            session: None,
        });
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Start { req, identity } => self.start(req, identity),
            Command::Respond { req, secret } => {
                match self.index_of(req).and_then(|at| self.requests[at].session.as_ref()) {
                    Some(session) => {
                        let _ = session.responses.send(secret);
                    }
                    None => debug!(req, "polkit: a response for no conversation"),
                }
            }
            Command::Cancel { req } => match self.index_of(req) {
                Some(at) => {
                    debug!(req, "polkit: Skarn cancelled the request");
                    self.end_cancelled(at, "the user cancelled the authentication");
                }
                None => debug!(req, "polkit: cancel for no pending request"),
            },
        }
    }

    /// Starts a conversation as the request's identity number `identity`, replacing one that
    /// runs.
    fn start(&mut self, req: u64, identity: u32) {
        let Some(at) = self.index_of(req) else {
            debug!(req, "polkit: start for no pending request");
            return;
        };
        let request = &mut self.requests[at];
        request.session = None;
        let user = match request.identities.get(identity as usize) {
            Some(Identity {
                kind: IdentityKind::User,
                id,
                ..
            }) => identity::user_name(*id),
            Some(Identity {
                kind: IdentityKind::Group,
                ..
            }) => {
                let outcome = PolkitOutcome::Error("cannot authenticate as a group; choose a user".into());
                self.send(FromAuth::PolkitResult { req, outcome });
                return;
            }
            None => {
                let outcome = PolkitOutcome::Error(format!("no identity {identity}"));
                self.send(FromAuth::PolkitResult { req, outcome });
                return;
            }
        };
        let Some(user) = user else {
            let outcome = PolkitOutcome::Error("the user is not in the password database".into());
            self.send(FromAuth::PolkitResult { req, outcome });
            return;
        };
        let generation = self.next_generation;
        self.next_generation += 1;
        let (responses, rx) = mpsc::unbounded_channel();
        debug!(req, generation, "polkit: conversation");
        let task = tokio::spawn(session::converse(
            self.options.helper.clone(),
            user,
            request.cookie.clone(),
            rx,
            (req, generation),
            self.sessions.clone(),
        ));
        request.session = Some(Conversation {
            generation,
            responses,
            task,
        });
    }

    fn session_event(&mut self, (req, generation): SessionKey, event: Event) {
        let Some(at) = self.index_of(req) else {
            return;
        };
        if self.requests[at].session.as_ref().map(|session| session.generation) != Some(generation) {
            return;
        }
        match event {
            Event::Prompt { echo, text } => self.send(FromAuth::PolkitPrompt { req, echo, text }),
            Event::Info { error, text } => self.send(FromAuth::PolkitInfo { req, error, text }),
            Event::Ended(Verdict::Success) => {
                let request = self.requests.remove(at);
                info!(req, "polkit: authorised {}", request.action_id);
                let _ = request.reply.send(Ok(()));
                self.send(FromAuth::PolkitResult {
                    req,
                    outcome: PolkitOutcome::Authorised,
                });
            }
            Event::Ended(verdict) => {
                let request = &mut self.requests[at];
                request.session = None;
                request.tries += 1;
                let outcome = match verdict {
                    Verdict::Error(detail) => {
                        warn!(req, "polkit: the conversation broke: {detail}");
                        PolkitOutcome::Error(clip(detail, bounds::STRING))
                    }
                    _ => {
                        debug!(req, tries = request.tries, "polkit: authentication failed");
                        PolkitOutcome::Failed
                    }
                };
                self.send(FromAuth::PolkitResult { req, outcome });
                if self.requests[at].tries >= MAX_TRIES {
                    let request = self.requests.remove(at);
                    info!(
                        req,
                        "polkit: giving up on {} after {MAX_TRIES} tries", request.action_id
                    );
                    let _ = request.reply.send(Err(AgentError::Failed(format!(
                        "authentication failed {MAX_TRIES} times"
                    ))));
                    self.send(FromAuth::PolkitCancelled { req });
                }
            }
        }
    }

    /// Ends request `at` as cancelled: the call fails with `…Error.Cancelled`, the conversation
    /// stops, Skarn closes the dialog.
    fn end_cancelled(&mut self, at: usize, why: &str) {
        let request = self.requests.remove(at);
        let _ = request.reply.send(Err(AgentError::Cancelled(why.to_owned())));
        self.send(FromAuth::PolkitCancelled { req: request.req });
    }
}
