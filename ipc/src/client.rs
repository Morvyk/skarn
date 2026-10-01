//! The blocking client (02 §6.5, feature `client`): one Unix stream connection, one request at a
//! time, with file descriptors passed alongside a request line (02 §4.6).
//!
//! It is what `skarn msg`, the headless harness and third-party Rust programs use. Events that
//! arrive while a call waits for its reply are kept and handed out later by the [`EventStream`],
//! so a caller can subscribe and still make calls on the same connection (I4).
//!
//! Replies and events are kept as JSON values until the caller asks for a type: `skarn msg --json`
//! prints what Skarn sent, fields and events this crate does not know included, and a typed caller
//! still gets the lenient deserialisation of 02 §5.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, IoSlice, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::action::{Action, ActionReply};
use crate::error::{ErrorBody, ErrorCode};
use crate::event::{Event, TopicSet};
use crate::request::{HelloParams, HelloReply, Method, Request, SubscribeParams};
use crate::socket::{DiscoverError, discover};
use crate::wire::{ClientMessage, Reply, ReplyResult, RequestId, to_line};

/// The longest line the client accepts from Skarn. Replies are not capped by the server's request
/// limit (a `windows` reply on a busy desktop is large); this only stops a broken peer from
/// growing the buffer without bound.
pub const MAX_REPLY_LINE: usize = 64 << 20;

/// The name the client gives in `hello` unless told otherwise.
const CLIENT_NAME: &str = "skarn-ipc";

/// Why a call failed.
#[derive(Debug)]
pub enum ClientError {
    /// No socket was found.
    Discover(DiscoverError),
    /// Connecting to the socket failed (it does not exist, or nothing listens on it).
    Connect(PathBuf, io::Error),
    Io(io::Error),
    /// Skarn sent something that is not the protocol: a malformed line or reply.
    Protocol(String),
    /// Skarn answered with an error.
    Server(ErrorBody),
    /// No reply within the timeout.
    Timeout,
    /// Skarn closed the connection.
    Closed,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Discover(err) => err.fmt(f),
            ClientError::Connect(path, err) => write!(f, "cannot connect to {}: {err}", path.display()),
            ClientError::Io(err) => write!(f, "{err}"),
            ClientError::Protocol(message) => write!(f, "protocol error: {message}"),
            ClientError::Server(body) => body.fmt(f),
            ClientError::Timeout => f.write_str("no reply in time"),
            ClientError::Closed => f.write_str("Skarn closed the connection"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> ClientError {
        match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => ClientError::Timeout,
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => ClientError::Closed,
            _ => ClientError::Io(err),
        }
    }
}

/// A connection to Skarn.
pub struct Client {
    stream: UnixStream,
    lines: crate::wire::LineBuffer,
    next_id: u64,
    /// Event lines read while a call waited for its reply.
    pending: VecDeque<Value>,
    timeout: Option<Duration>,
    hello: HelloReply,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("next_id", &self.next_id)
            .field("pending", &self.pending.len())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl std::os::fd::AsFd for Client {
    /// The connection descriptor, for cancellation with shutdown. Callers must not read from
    /// it independently: Client owns the JSON framing and pending replies.
    fn as_fd(&self) -> BorrowedFd<'_> { std::os::fd::AsFd::as_fd(&self.stream) }
}

impl Client {
    /// Finds the socket ([`discover`] over the process environment), connects and says `hello`.
    pub fn connect() -> Result<Client, ClientError> {
        let path = discover(&|name: &str| std::env::var_os(name)).map_err(ClientError::Discover)?;
        Client::connect_to(&path)
    }

    /// Connects to the socket at `path` and says `hello`, waiting as long as it takes.
    pub fn connect_to(path: &Path) -> Result<Client, ClientError> {
        Client::connect_with(path, CLIENT_NAME, None)
    }

    /// Connects to `path` and says `hello` as `name` (at most 64 bytes, for Skarn's log). The
    /// `timeout` bounds the `hello` and stays set for later calls. A peer that admission refuses
    /// gets the error it was sent (`sandboxed`, `too-many-connections`) as [`ClientError::Server`].
    pub fn connect_with(path: &Path, name: &str, timeout: Option<Duration>) -> Result<Client, ClientError> {
        let stream = UnixStream::connect(path).map_err(|err| ClientError::Connect(path.to_owned(), err))?;
        let mut client = Client {
            stream,
            lines: crate::wire::LineBuffer::new(MAX_REPLY_LINE),
            next_id: 1,
            pending: VecDeque::new(),
            timeout,
            hello: HelloReply::default(),
        };
        client.hello = client.call(&HelloParams {
            client: Some(name.to_owned()),
            ipc_major: Some(crate::PROTOCOL.major),
        })?;
        Ok(client)
    }

    /// What Skarn answered to `hello`: its version and this connection's permissions.
    pub fn hello(&self) -> &HelloReply {
        &self.hello
    }

    /// How long a call waits for its reply; `None` waits forever. The screenshot tool, the pickers
    /// and typed text reply only after a person or a job finished (contract A35), so a caller
    /// that sends those should not set one.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// A typed call.
    pub fn call<M: Method>(&mut self, params: &M) -> Result<M::Reply, ClientError> {
        let value = self.call_value(params, None)?;
        typed(value)
    }

    /// A typed call that delivers owner events while waiting for the terminal reply.
    /// Useful for interactive requests such as chord capture; callbacks must return promptly.
    pub fn call_with_events<M: Method>(&mut self, params: &M, mut event: impl FnMut(Event)) -> Result<M::Reply, ClientError> {
        let id = self.take_id();
        let message = ClientMessage::call(id, params).map_err(ClientError::Server)?;
        typed(self.exchange_events(&to_line(&message), &RequestId::Number(id), None, &mut |value| {
            let parsed = serde_json::from_value(value).map_err(|err| ClientError::Protocol(format!("malformed event: {err}")))?;
            event(parsed);
            Ok(())
        })?)
    }

    /// A typed call with a file descriptor attached to its line (the `screenshot` method's `fd`).
    pub fn call_with_fd<M: Method>(&mut self, params: &M, fd: BorrowedFd<'_>) -> Result<M::Reply, ClientError> {
        let value = self.call_value(params, Some(fd))?;
        typed(value)
    }

    /// Runs one action.
    pub fn action(&mut self, action: &Action) -> Result<ActionReply, ClientError> {
        self.call(action)
    }

    /// Sends `request` and returns the reply's `ok` object as it came.
    pub fn request(&mut self, request: &Request, fd: Option<BorrowedFd<'_>>) -> Result<Value, ClientError> {
        let id = self.take_id();
        let message = ClientMessage::new(id, request.clone());
        self.exchange(&to_line(&message), &RequestId::Number(id), fd)
    }

    /// Sends a request object as given (`{"method": …, "params": …}`, what `skarn msg request`
    /// takes) without checking it here: Skarn's answer is the check. An `id` is added when it is
    /// missing or `null`; one the caller gave is kept and the reply matched to it.
    pub fn request_raw(&mut self, mut object: Map<String, Value>) -> Result<Value, ClientError> {
        let id = match object.get("id") {
            None | Some(Value::Null) => {
                let id = self.take_id();
                object.insert("id".into(), Value::from(id));
                RequestId::Number(id)
            }
            Some(given) => match serde_json::from_value::<RequestId>(given.clone()) {
                Ok(id) => id,
                // Skarn answers `invalid-request` with a null id, which `exchange` takes.
                Err(_) => RequestId::Number(0),
            },
        };
        let mut line = serde_json::to_vec(&object).map_err(|err| ClientError::Protocol(err.to_string()))?;
        line.push(b'\n');
        self.exchange(&line, &id, None)
    }

    /// Subscribes to `topics` (`None`: Skarn's default set) and turns the connection into a
    /// stream of events; with `snapshot`, the stream starts with the snapshot of those topics.
    pub fn subscribe(mut self, topics: Option<TopicSet>, snapshot: bool) -> Result<EventStream, ClientError> {
        self.call(&SubscribeParams {
            topics: topics.map(|topics| topics.iter().collect()),
            snapshot,
        })?;
        Ok(self.events())
    }

    /// The events this connection receives without subscribing (a runtime bind's `bind-triggered`
    /// goes to its owner) and any already buffered.
    pub fn events(self) -> EventStream {
        EventStream { client: self }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn call_value<M: Method>(&mut self, params: &M, fd: Option<BorrowedFd<'_>>) -> Result<Value, ClientError> {
        let id = self.take_id();
        let message = ClientMessage::call(id, params).map_err(ClientError::Server)?;
        self.exchange(&to_line(&message), &RequestId::Number(id), fd)
    }

    /// Writes one request line and waits for its reply, keeping the events that come first.
    fn exchange(&mut self, line: &[u8], id: &RequestId, fd: Option<BorrowedFd<'_>>) -> Result<Value, ClientError> {
        let mut pending = VecDeque::new();
        let result = self.exchange_events(line, id, fd, &mut |event| { pending.push_back(event); Ok(()) });
        self.pending.extend(pending);
        result
    }

    fn exchange_events(&mut self, line: &[u8], id: &RequestId, fd: Option<BorrowedFd<'_>>, event: &mut dyn FnMut(Value) -> Result<(), ClientError>) -> Result<Value, ClientError> {
        self.write_line(line, fd)?;
        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        loop {
            let Some(message) = self.read_value(deadline)? else {
                return Err(ClientError::Closed);
            };
            if message.get("event").is_some() {
                event(message)?;
                continue;
            }
            let reply: Reply = serde_json::from_value(message)
                .map_err(|err| ClientError::Protocol(format!("malformed reply: {err}")))?;
            // A reply without an id answers a request Skarn could not read, or refuses the
            // connection (admission): it is this call's, as only one is in flight.
            match (&reply.id, reply.result) {
                (Some(reply_id), ReplyResult::Ok(value)) if reply_id == id => return Ok(value),
                (Some(reply_id), ReplyResult::Error(body)) if reply_id == id => return Err(ClientError::Server(body)),
                (None, ReplyResult::Error(body)) => return Err(ClientError::Server(body)),
                _ => {}
            }
        }
    }

    /// Sends a line; `fd` goes with its first byte (02 §4.6).
    fn write_line(&mut self, line: &[u8], fd: Option<BorrowedFd<'_>>) -> Result<(), ClientError> {
        let mut rest = line;
        if let Some(fd) = fd {
            let fds = [fd];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(ClientError::Io(io::Error::other("no room for the file descriptor")));
            }
            let sent = loop {
                match rustix::net::sendmsg(&self.stream, &[IoSlice::new(rest)], &mut control, SendFlags::NOSIGNAL) {
                    Ok(sent) => break sent,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(io::Error::from(err).into()),
                }
            };
            rest = &rest[sent..];
        }
        self.stream.write_all(rest)?;
        Ok(())
    }

    /// The next message (reply or event) as a JSON object; `None` when Skarn closed the
    /// connection.
    fn read_value(&mut self, deadline: Option<Instant>) -> Result<Option<Value>, ClientError> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            if let Some(line) = self.lines.next_line() {
                let line = line.map_err(|err| ClientError::Protocol(err.to_string()))?;
                let value: Value = serde_json::from_slice(&line)
                    .map_err(|err| ClientError::Protocol(format!("a line from Skarn is not JSON: {err}")))?;
                if !value.is_object() {
                    return Err(ClientError::Protocol(format!(
                        "a line from Skarn is not an object: {value}"
                    )));
                }
                return Ok(Some(value));
            }
            let wait = match deadline {
                Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => Some(left),
                    _ => return Err(ClientError::Timeout),
                },
                None => None,
            };
            self.stream.set_read_timeout(wait)?;
            match self.stream.read(&mut buf) {
                Ok(0) => return Ok(None),
                Ok(read) => self.lines.extend(&buf[..read]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// Deserialises a reply's `ok` object; a mismatch is a protocol error.
fn typed<T: DeserializeOwned>(value: Value) -> Result<T, ClientError> {
    serde_json::from_value(value).map_err(|err| ClientError::Protocol(format!("malformed reply: {err}")))
}

/// A subscribed connection: the events, in order. It owns the [`Client`], which still makes calls
/// through [`EventStream::client_mut`].
#[derive(Debug)]
pub struct EventStream {
    client: Client,
}

impl EventStream {
    /// The connection, for calls between events.
    pub fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }

    /// Gives the connection back.
    pub fn into_client(self) -> Client {
        self.client
    }

    /// The next event as Skarn sent it; `None` once Skarn closed the connection. Waits without a
    /// timeout. A stray reply (to nothing this client asked) is skipped.
    pub fn next_value(&mut self) -> Option<Result<Value, ClientError>> {
        if let Some(event) = self.client.pending.pop_front() {
            return Some(Ok(event));
        }
        loop {
            match self.client.read_value(None) {
                Ok(Some(message)) if message.get("event").is_some() => return Some(Ok(message)),
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(err) => return Some(Err(err)),
            }
        }
    }
}

impl Iterator for EventStream {
    type Item = Result<Event, ClientError>;

    fn next(&mut self) -> Option<Result<Event, ClientError>> {
        self.next_value().map(|value| {
            value.and_then(|value| {
                serde_json::from_value(value).map_err(|err| ClientError::Protocol(format!("malformed event: {err}")))
            })
        })
    }
}

impl ClientError {
    /// The error code of a server error.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            ClientError::Server(body) => Some(body.code),
            _ => None,
        }
    }
}
