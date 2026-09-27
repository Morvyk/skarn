//! `FakePolkit`: `org.freedesktop.PolicyKit1`'s authority on a private system bus (04 §2.6.1,
//! 01's `FakePolkitAuthority`).
//!
//! It keeps the agents that register (and forgets one whose connection goes away, as polkitd
//! does), refuses a second agent for the same subject with polkitd's error, and plays polkitd's
//! part of an authentication: [`FakePolkit::begin`] calls the registered agent's
//! `BeginAuthentication` and reports how that call ended, and `AuthenticationAgentResponse2`
//! (what `polkit-agent-helper-1`, or [`crate::FakeAgentHelper`], calls once the password was right)
//! is recorded, so a test can tell an authorised request from one the agent merely finished.
//! It refuses to start on the real system bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use zbus::interface;
use zbus::message::Header;
use zbus::zvariant::{OwnedValue, Value};

use crate::bus::{RealSystemBus, refuse_real_system_bus};
use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The bus name.
pub const NAME: &str = "org.freedesktop.PolicyKit1";
/// The authority's object.
pub const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
/// The interface an agent serves.
pub const AGENT_INTERFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
/// The error an agent answers a cancelled `BeginAuthentication` with.
pub const CANCELLED: &str = "org.freedesktop.PolicyKit1.Error.Cancelled";
/// The message polkitd refuses a second agent for a subject with.
pub const ALREADY_EXISTS: &str = "An authentication agent already exists for the given subject";

/// An identity polkit may authenticate as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    User(u32),
    Group(u32),
}

impl Identity {
    /// polkit's `(sa{sv})` form: `("unix-user", {"uid": <u32>})`, `("unix-group", {"gid": …})`.
    fn to_wire(self) -> (String, HashMap<String, Value<'static>>) {
        let (kind, key, id) = match self {
            Identity::User(uid) => ("unix-user", "uid", uid),
            Identity::Group(gid) => ("unix-group", "gid", gid),
        };
        (kind.to_owned(), HashMap::from([(key.to_owned(), Value::U32(id))]))
    }

    fn from_wire(kind: &str, details: &HashMap<String, OwnedValue>) -> Option<Identity> {
        let id = |key: &str| details.get(key).and_then(|value| u32::try_from(value).ok());
        match kind {
            "unix-user" => id("uid").map(Identity::User),
            "unix-group" => id("gid").map(Identity::Group),
            _ => None,
        }
    }
}

/// An agent as it registered.
#[derive(Clone, Debug)]
pub struct AgentRegistration {
    /// Its connection's unique name.
    pub sender: String,
    /// The subject's kind (`unix-session`, `unix-process`) and details as text
    /// (`session-id` → `c1`).
    pub subject_kind: String,
    pub subject: HashMap<String, String>,
    pub locale: String,
    pub path: String,
    /// Whether it used `RegisterAuthenticationAgentWithOptions`.
    pub with_options: bool,
    pub at: Instant,
}

/// How an agent's `BeginAuthentication` ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It returned (the agent finished; see [`BeginHandle::authorized`] for the password).
    Ok,
    /// It failed with `org.freedesktop.PolicyKit1.Error.Cancelled`.
    Cancelled,
    /// It failed with this error name.
    Failed(String),
}

/// A response the agent helper sent: the password was right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub uid: u32,
    pub cookie: String,
    pub identity: Option<Identity>,
}

#[derive(Default)]
struct State {
    calls: Calls,
    agents: Mutex<Vec<AgentRegistration>>,
    reject: Mutex<bool>,
    responses: Mutex<Vec<Response>>,
}

/// A request [`FakePolkit::begin`] made.
pub struct BeginHandle {
    cookie: String,
    outcome: Arc<Mutex<Option<Outcome>>>,
    state: Arc<State>,
}

impl BeginHandle {
    pub fn cookie(&self) -> &str {
        &self.cookie
    }

    /// How the call ended, once it did.
    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome.lock().unwrap().clone()
    }

    /// Waits for the call to end.
    pub fn wait(&self) -> Outcome {
        self.wait_for(PATIENCE)
    }

    pub fn wait_for(&self, timeout: Duration) -> Outcome {
        crate::wait_until(&format!("BeginAuthentication {} to end", self.cookie), timeout, || {
            self.outcome()
        })
    }

    /// Whether the agent returned and the helper answered this cookie first: what polkitd counts
    /// as authorised.
    pub fn authorized(&self) -> bool {
        self.outcome() == Some(Outcome::Ok)
            && self
                .state
                .responses
                .lock()
                .unwrap()
                .iter()
                .any(|response| response.cookie == self.cookie)
    }
}

/// A fake polkit authority. Stopped, with its name, when dropped.
pub struct FakePolkit {
    service: Service,
    state: Arc<State>,
    address: String,
}

impl FakePolkit {
    /// Serves the authority on the private system bus at `address`. Panics on the real system
    /// bus.
    pub fn start(address: &str) -> FakePolkit {
        FakePolkit::try_start(address).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Serves the authority, or refuses when `address` leads to the real system bus (checked
    /// before anything connects).
    pub fn try_start(address: &str) -> Result<FakePolkit, RealSystemBus> {
        refuse_real_system_bus(Some(address))?;
        let state = Arc::new(State::default());
        let authority = Authority { state: state.clone() };
        let mut service = Service::start(address, "the fake polkit", move |builder| {
            builder.name(NAME)?.serve_at(AUTHORITY_PATH, authority)
        });
        service.owns(NAME);
        // polkitd forgets an agent whose connection went away.
        let connection = service.connection().clone();
        let watched = state.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        service.spawn(async move {
            let Ok(dbus) = zbus::fdo::DBusProxy::new(&connection).await else {
                let _ = ready_tx.send(());
                return;
            };
            let Ok(mut changes) = dbus.receive_name_owner_changed().await else {
                let _ = ready_tx.send(());
                return;
            };
            let _ = ready_tx.send(());
            while let Some(change) = changes.next().await {
                let Ok(args) = change.args() else {
                    continue;
                };
                if args.new_owner().is_none() {
                    let gone = args.name().to_string();
                    watched.agents.lock().unwrap().retain(|agent| agent.sender != gone);
                }
            }
        });
        let _ = ready_rx.recv_timeout(PATIENCE);
        Ok(FakePolkit {
            service,
            state,
            address: address.to_owned(),
        })
    }

    /// The bus address, for the agent helper's response.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The calls so far: `RegisterAuthenticationAgent unix-session /path`, `BeginAuthentication
    /// <action> <cookie>`, `AuthenticationAgentResponse2 <uid> <cookie>`, …
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    pub fn wait_call(&self, prefix: &str) -> String {
        self.state.calls.wait(prefix, PATIENCE)
    }

    /// The agents registered now, oldest first.
    pub fn agents(&self) -> Vec<AgentRegistration> {
        self.state.agents.lock().unwrap().clone()
    }

    /// Waits until an agent is registered and returns the newest.
    pub fn wait_agent(&self) -> AgentRegistration {
        crate::wait_until("an agent to register", PATIENCE, || self.agents().pop())
    }

    /// While `reject` is true every registration fails as polkitd refuses a second agent:
    /// `org.freedesktop.PolicyKit1.Error.Failed: An authentication agent already exists for the
    /// given subject`.
    pub fn reject_registration(&self, reject: bool) {
        *self.state.reject.lock().unwrap() = reject;
    }

    /// The responses the agent helper sent.
    pub fn responses(&self) -> Vec<Response> {
        self.state.responses.lock().unwrap().clone()
    }

    /// Calls the newest agent's `BeginAuthentication(action_id, message, icon, details, cookie,
    /// identities)` without waiting; the handle tells how it ended. Panics when no agent is
    /// registered.
    pub fn begin(
        &self,
        action_id: &str,
        message: &str,
        icon: &str,
        details: &[(&str, &str)],
        cookie: &str,
        identities: &[Identity],
    ) -> BeginHandle {
        let agent = self.agents().pop().expect("no authentication agent is registered");
        self.state
            .calls
            .push(format!("BeginAuthentication {action_id} {cookie}"));
        let outcome = Arc::new(Mutex::new(None));
        let details: HashMap<String, String> = details
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let identities: Vec<_> = identities.iter().map(|identity| identity.to_wire()).collect();
        let body = (
            action_id.to_owned(),
            message.to_owned(),
            icon.to_owned(),
            details,
            cookie.to_owned(),
            identities,
        );
        let connection = self.service.connection().clone();
        let ended = outcome.clone();
        self.service.spawn(async move {
            let reply = connection
                .call_method(
                    Some(agent.sender.as_str()),
                    agent.path.as_str(),
                    Some(AGENT_INTERFACE),
                    "BeginAuthentication",
                    &body,
                )
                .await;
            *ended.lock().unwrap() = Some(match reply {
                Ok(_) => Outcome::Ok,
                Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == CANCELLED => Outcome::Cancelled,
                Err(zbus::Error::MethodError(name, _, _)) => Outcome::Failed(name.to_string()),
                Err(err) => Outcome::Failed(err.to_string()),
            });
        });
        BeginHandle {
            cookie: cookie.to_owned(),
            outcome,
            state: self.state.clone(),
        }
    }

    /// Calls the newest agent's `CancelAuthentication(cookie)`, as polkitd does when the
    /// requesting process goes away, and waits for its reply.
    pub fn cancel(&self, cookie: &str) {
        let agent = self.agents().pop().expect("no authentication agent is registered");
        self.state.calls.push(format!("CancelAuthentication {cookie}"));
        let connection = self.service.connection().clone();
        let cookie = cookie.to_owned();
        self.service
            .run(async move {
                connection
                    .call_method(
                        Some(agent.sender.as_str()),
                        agent.path.as_str(),
                        Some(AGENT_INTERFACE),
                        "CancelAuthentication",
                        &(cookie,),
                    )
                    .await
                    .map(drop)
            })
            .expect("CancelAuthentication failed");
    }
}

/// polkitd's errors, as agents see them.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
}

type Subject = (String, HashMap<String, OwnedValue>);

struct Authority {
    state: Arc<State>,
}

impl Authority {
    fn register(
        &self,
        header: &Header<'_>,
        subject: Subject,
        locale: String,
        path: String,
        with_options: bool,
    ) -> Result<(), PolkitError> {
        let method = if with_options {
            "RegisterAuthenticationAgentWithOptions"
        } else {
            "RegisterAuthenticationAgent"
        };
        self.state.calls.push(format!("{method} {} {path}", subject.0));
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let registration = AgentRegistration {
            sender,
            subject_kind: subject.0,
            subject: subject
                .1
                .iter()
                .map(|(key, value)| (key.clone(), value_text(value)))
                .collect(),
            locale,
            path,
            with_options,
            at: Instant::now(),
        };
        let mut agents = self.state.agents.lock().unwrap();
        let taken = agents
            .iter()
            .any(|agent| agent.subject_kind == registration.subject_kind && agent.subject == registration.subject);
        if *self.state.reject.lock().unwrap() || taken {
            return Err(PolkitError::Failed(ALREADY_EXISTS.to_owned()));
        }
        agents.push(registration);
        Ok(())
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    fn register_authentication_agent(
        &self,
        #[zbus(header)] header: Header<'_>,
        subject: Subject,
        locale: String,
        object_path: String,
    ) -> Result<(), PolkitError> {
        self.register(&header, subject, locale, object_path, false)
    }

    fn register_authentication_agent_with_options(
        &self,
        #[zbus(header)] header: Header<'_>,
        subject: Subject,
        locale: String,
        object_path: String,
        _options: HashMap<String, OwnedValue>,
    ) -> Result<(), PolkitError> {
        self.register(&header, subject, locale, object_path, true)
    }

    fn unregister_authentication_agent(
        &self,
        #[zbus(header)] header: Header<'_>,
        subject: Subject,
        object_path: String,
    ) -> Result<(), PolkitError> {
        self.state
            .calls
            .push(format!("UnregisterAuthenticationAgent {} {object_path}", subject.0));
        let sender = header.sender().map(|sender| sender.to_string()).unwrap_or_default();
        let mut agents = self.state.agents.lock().unwrap();
        let before = agents.len();
        agents.retain(|agent| !(agent.sender == sender && agent.path == object_path));
        if agents.len() == before {
            return Err(PolkitError::Failed("No such agent registered".to_owned()));
        }
        Ok(())
    }

    fn authentication_agent_response(&self, cookie: String, identity: Subject) {
        self.state.calls.push(format!("AuthenticationAgentResponse {cookie}"));
        self.respond(rustix::process::getuid().as_raw(), cookie, identity);
    }

    fn authentication_agent_response2(&self, uid: u32, cookie: String, identity: Subject) {
        self.state
            .calls
            .push(format!("AuthenticationAgentResponse2 {uid} {cookie}"));
        self.respond(uid, cookie, identity);
    }

    #[zbus(property)]
    fn backend_name(&self) -> String {
        "skarn-testkit".to_owned()
    }

    #[zbus(property)]
    fn backend_version(&self) -> String {
        "0".to_owned()
    }
}

impl Authority {
    fn respond(&self, uid: u32, cookie: String, identity: Subject) {
        self.state.responses.lock().unwrap().push(Response {
            uid,
            cookie,
            identity: Identity::from_wire(&identity.0, &identity.1),
        });
    }
}

/// A subject detail as text: a string as itself, a number in decimal.
fn value_text(value: &OwnedValue) -> String {
    match &**value {
        Value::Str(text) => text.to_string(),
        Value::U32(number) => number.to_string(),
        Value::I32(number) => number.to_string(),
        Value::U64(number) => number.to_string(),
        Value::I64(number) => number.to_string(),
        other => format!("{other:?}"),
    }
}
