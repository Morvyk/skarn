//! The server harness (02 §22): a real calloop loop whose data is a fake [`Dispatcher`], real
//! Unix sockets in a temporary 0700 `XDG_RUNTIME_DIR`, fixture `/proc` trees for sandboxed
//! peers, and injected clocks for the deadlines.

use std::{
    io::{IoSlice, Read, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use serde_json::{json, Value};
use skarn_ipc::{model::Peer, Action, ActionReply, Class, ClassSet, ErrorCode, LineBuffer, Request, Topic};
use smithay::reexports::calloop::{EventLoop, LoopHandle};

use crate::config::Chord;

use super::{
    actions::{ActionContext, ActionOrigin, ActionStart},
    admission::tests::FakeProc,
    binds::{self, ClientBind},
    publisher::Update,
    server::{self, Dispatcher, Handled},
    ConnId, IpcConfig, IpcState, JobId, MAX_ASYNC, MAX_BATCH, MAX_CONNECTIONS, MAX_LINE, STALL_TIMEOUT,
};

/// Sends `bytes` on `stream` with `fd` attached to them (`SCM_RIGHTS`).
pub(crate) fn send_with_fd(stream: &UnixStream, bytes: &[u8], fd: &impl AsFd) {
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    let sent = rustix::net::sendmsg(stream, &[IoSlice::new(bytes)], &mut control, SendFlags::NOSIGNAL).unwrap();
    assert_eq!(sent, bytes.len());
}

/// A dispatcher that records what reaches it.
struct Host {
    ipc: IpcState,
    handle: LoopHandle<'static, Host>,
    /// Actions run, with the context they ran in.
    actions: Vec<(Action, ActionContext)>,
    /// Methods the server handed on: the method and whether a descriptor came with it.
    requests: Vec<(String, bool)>,
    closed: Vec<ConnId>,
    /// Jobs the fake started (`type` actions), to complete by hand.
    jobs: Vec<JobId>,
    /// The size of the `windows` reply.
    windows_bytes: usize,
    /// Chords `[binds]` or a global shortcut has, by bind id.
    taken: Vec<(Chord, String)>,
    /// How often the runtime binds changed.
    binds_changed: usize,
    /// Whether the `binds` topic is built (from the runtime binds alone).
    publish_binds: bool,
}

impl Dispatcher for Host {
    fn ipc(&mut self) -> &mut IpcState {
        &mut self.ipc
    }

    fn loop_handle(&self) -> LoopHandle<'static, Self> {
        self.handle.clone()
    }

    fn run_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart {
        self.actions.push((action.clone(), ctx.clone()));
        if !ctx.allowed.contains(action.class()) {
            return ActionStart::Done(Err(skarn_ipc::ErrorBody::new(ErrorCode::PermissionDenied, "class")));
        }
        match action {
            Action::Type { .. } | Action::KillWindow { .. } => {
                let ActionOrigin::Ipc { conn, .. } = &ctx.origin else {
                    panic!("only the IPC runs these here");
                };
                let job = self.ipc.new_job(*conn);
                self.jobs.push(job);
                ActionStart::Pending(job)
            }
            Action::CloseWindow { .. } => ActionStart::Done(Err(skarn_ipc::ErrorBody::new(
                ErrorCode::NoFocusedWindow,
                "nothing focused",
            ))),
            _ => ActionStart::Done(Ok(ActionReply {
                pid: Some(7),
                ..ActionReply::default()
            })),
        }
    }

    fn request(&mut self, _conn: ConnId, _peer: &Peer, request: &Request, fd: Option<OwnedFd>) -> Handled {
        self.requests.push((request.method().to_owned(), fd.is_some()));
        match request {
            Request::Windows(_) => Handled::Done(Ok(json!({ "padding": "x".repeat(self.windows_bytes) }))),
            Request::Screenshot(_) | Request::ClipboardEntry(_) => Handled::Done(Ok(json!({ "fd": fd.is_some() }))),
            request => server::unsupported(request.method()),
        }
    }

    fn features(&self) -> Vec<String> {
        vec!["test".into()]
    }

    fn connection_closed(&mut self, conn: ConnId) {
        self.closed.push(conn);
    }

    fn bind_taken(&self, chord: &Chord) -> Option<String> {
        self.taken
            .iter()
            .find(|(taken, _)| taken == chord)
            .map(|(_, id)| id.clone())
    }

    fn client_binds_changed(&mut self) {
        self.binds_changed += 1;
    }

    fn event_update(&mut self, _now: Instant) -> Update {
        Update {
            binds: self
                .publish_binds
                .then(|| self.ipc.client_binds.iter().map(ClientBind::to_model).collect()),
            ..Update::default()
        }
    }

    fn time_ms(&self) -> u64 {
        42
    }
}

/// A server on a temporary runtime directory, and its loop.
struct Harness {
    event_loop: EventLoop<'static, Host>,
    host: Host,
    path: PathBuf,
    runtime: PathBuf,
}

impl Harness {
    fn new(name: &str) -> Harness {
        Harness::with_config(name, IpcConfig::default(), |_| {})
    }

    /// A server with `config`; `setup` adjusts the state before the socket opens.
    fn with_config(name: &str, config: IpcConfig, setup: impl FnOnce(&mut IpcState)) -> Harness {
        let runtime = std::env::temp_dir().join(format!("sk-ipc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime);
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let event_loop = EventLoop::<Host>::try_new().unwrap();
        let mut ipc = IpcState::new(config);
        setup(&mut ipc);
        let mut host = Host {
            ipc,
            handle: event_loop.handle(),
            actions: Vec::new(),
            requests: Vec::new(),
            closed: Vec::new(),
            jobs: Vec::new(),
            windows_bytes: 16,
            taken: Vec::new(),
            binds_changed: 0,
            publish_binds: false,
        };
        let path = server::start(&mut host, Some(&runtime), "wayland-9").unwrap();
        Harness {
            event_loop,
            host,
            path,
            runtime,
        }
    }

    /// One loop turn, ended as Skarn's main loop ends it.
    fn turn(&mut self) {
        self.event_loop
            .dispatch(Some(Duration::from_millis(2)), &mut self.host)
            .unwrap();
        server::refresh(&mut self.host, Instant::now());
    }

    /// Connects a client and waits until the server has admitted it.
    fn connect(&mut self) -> Client {
        let before = self.host.ipc.next_conn;
        let stream = UnixStream::connect(&self.path).unwrap();
        self.until(|host| host.ipc.next_conn > before && host.ipc.admitting.is_empty());
        Client::new(stream)
    }

    /// Turns the loop until `done` holds (two seconds at most).
    fn until(&mut self, done: impl Fn(&Host) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done(&self.host) {
            assert!(Instant::now() < deadline, "timed out waiting for the server");
            self.turn();
        }
    }

    /// Turns the loop until `client` has `count` lines, and returns them.
    fn read(&mut self, client: &mut Client, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut lines = Vec::new();
        while lines.len() < count {
            assert!(Instant::now() < deadline, "got {lines:?}, wanted {count} lines");
            self.turn();
            lines.extend(client.lines());
        }
        assert_eq!(lines.len(), count, "{lines:?}");
        lines
    }

    /// Turns the loop until `client` sees the server close the connection; the lines before.
    fn read_to_eof(&mut self, client: &mut Client) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut lines = Vec::new();
        loop {
            assert!(Instant::now() < deadline, "the server did not close the connection");
            self.turn();
            lines.extend(client.lines());
            if client.eof {
                return lines;
            }
        }
    }

    fn call(&mut self, client: &mut Client, request: Value) -> Value {
        client.send(&request.to_string());
        self.read(client, 1).remove(0)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

/// The client end of a connection, non-blocking.
struct Client {
    stream: UnixStream,
    lines: LineBuffer,
    eof: bool,
}

impl Client {
    fn new(stream: UnixStream) -> Client {
        stream.set_nonblocking(true).unwrap();
        Client {
            stream,
            lines: LineBuffer::new(64 << 20),
            eof: false,
        }
    }

    fn send(&mut self, line: &str) {
        self.send_bytes(format!("{line}\n").as_bytes());
    }

    fn send_bytes(&mut self, mut bytes: &[u8]) {
        // Blocking writes: the server reads on the loop turns `read` makes.
        self.stream.set_nonblocking(false).unwrap();
        self.stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        while !bytes.is_empty() {
            let written = self.stream.write(bytes).unwrap();
            bytes = &bytes[written..];
        }
        self.stream.set_nonblocking(true).unwrap();
    }

    /// Whatever whole lines have arrived.
    fn lines(&mut self) -> Vec<Value> {
        let mut buf = [0u8; 65536];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(read) => self.lines.extend(&buf[..read]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {
                    self.eof = true;
                    break;
                }
                Err(err) => panic!("{err}"),
            }
        }
        let mut lines = Vec::new();
        while let Some(line) = self.lines.next_line() {
            lines.push(serde_json::from_slice(&line.unwrap()).unwrap());
        }
        lines
    }
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("not an error: {reply}"))
}

#[test]
fn hello_version_and_permissions() {
    let mut harness = Harness::new("hello");
    let mut client = harness.connect();
    let hello = harness.call(
        &mut client,
        json!({"id": 1, "method": "hello", "params": {"client": "t".repeat(100), "ipc_major": 1}}),
    );
    assert_eq!(hello["id"], 1);
    assert_eq!(hello["ok"]["ipc"], json!({"major": 1, "minor": 0}));
    assert_eq!(hello["ok"]["features"], json!(["test"]));
    assert_eq!(hello["ok"]["permissions"]["sandboxed"], false);
    assert_eq!(hello["ok"]["permissions"]["peer"]["pid"], std::process::id());
    assert_eq!(
        hello["ok"]["permissions"]["allowed"],
        serde_json::to_value(Class::ALL).unwrap(),
        "RQ-IPC-14: every class"
    );
    let conn = *harness.host.ipc.connections.keys().next().unwrap();
    assert_eq!(
        harness.host.ipc.connections[&conn].client_name.as_deref(),
        Some("t".repeat(64).as_str()),
        "the name is cut to 64 bytes"
    );

    let version = harness.call(&mut client, json!({"id": "v", "method": "version"}));
    assert_eq!(version["id"], "v");
    assert_eq!(version["ok"]["compositor"], env!("CARGO_PKG_VERSION"));
    let permissions = harness.call(&mut client, json!({"method": "permissions"}));
    assert_eq!(permissions["id"], Value::Null);
    assert_eq!(permissions["ok"]["peer"]["pid"], std::process::id());

    // Another major: the reply, then the connection closes.
    client.send(r#"{"id":2,"method":"hello","params":{"ipc_major":2}}"#);
    let lines = harness.read_to_eof(&mut client);
    assert_eq!(lines.len(), 1);
    assert_eq!(code(&lines[0]), "unsupported-version");
    assert_eq!(lines[0]["id"], 2);
    harness.until(|host| host.closed.len() == 1);
}

#[test]
fn framing() {
    let mut harness = Harness::new("framing");
    let mut client = harness.connect();
    // CRLF, empty lines, and a request split over two writes.
    client.send_bytes(b"\r\n\n{\"id\":1,\"method\":\"version\"}\r\n{\"id\":2,");
    let first = harness.read(&mut client, 1);
    assert_eq!(first[0]["id"], 1);
    client.send_bytes(b"\"method\":\"version\"}\n");
    assert_eq!(harness.read(&mut client, 1)[0]["id"], 2);

    // Invalid UTF-8 and non-objects are answered and the connection stays.
    client.send_bytes(b"\xff\xfe\n[1]\n{\"id\":3,\"method\":\"nope\"}\n{\"id\":4,\"method\":\"version\",\"x\":1}\n");
    let errors = harness.read(&mut client, 4);
    assert_eq!(code(&errors[0]), "parse-error");
    assert_eq!(code(&errors[1]), "parse-error");
    assert_eq!((code(&errors[2]), &errors[2]["id"]), ("unknown-method", &json!(3)));
    assert_eq!((code(&errors[3]), &errors[3]["id"]), ("invalid-request", &json!(4)));
    assert_eq!(
        harness.call(&mut client, json!({"id": 5, "method": "version"}))["id"],
        5
    );

    // A line over the limit: `request-too-large`, then the connection closes.
    let long = format!(
        "{{\"method\":\"version\",\"params\":{{\"x\":\"{}\"}}}}\n",
        "a".repeat(MAX_LINE)
    );
    client.send_bytes(long.as_bytes());
    let lines = harness.read_to_eof(&mut client);
    assert_eq!(lines.len(), 1);
    assert_eq!(code(&lines[0]), "request-too-large");
}

#[test]
fn pipelined_requests_are_answered_in_order() {
    let mut harness = Harness::new("order");
    let mut client = harness.connect();
    let batch: String = (1..=50)
        .map(|id| format!("{{\"id\":{id},\"method\":\"version\"}}\n"))
        .collect();
    client.send_bytes(batch.as_bytes());
    let replies = harness.read(&mut client, 50);
    for (index, reply) in replies.iter().enumerate() {
        assert_eq!(reply["id"], index + 1);
    }
}

#[test]
fn reading_pauses_while_replies_wait_to_be_written() {
    let mut harness = Harness::new("pipelined");
    harness.host.windows_bytes = 60_000;
    let mut client = harness.connect();
    let requests: String = (1..=200)
        .map(|id| format!("{{\"id\":{id},\"method\":\"windows\"}}\n"))
        .collect();
    // The server reads what it can while the client does not read.
    client.send_bytes(requests.as_bytes());
    for _ in 0..20 {
        harness.turn();
    }
    let answered = harness.host.requests.len();
    assert!(
        answered < 200,
        "reading stopped with the socket full ({answered} answered)"
    );
    let conn = harness.host.ipc.connections.values().next().unwrap();
    assert!(
        conn.unanswered() >= super::MAX_PIPELINED,
        "{} unanswered",
        conn.unanswered()
    );
    // Reading the replies lets the rest through, in order.
    let replies = harness.read(&mut client, 200);
    for (index, reply) in replies.iter().enumerate() {
        assert_eq!(reply["id"], index + 1);
    }
}

#[test]
fn classes_are_checked_per_method_and_action() {
    let config = IpcConfig {
        allow: [Class::Read, Class::Window].into_iter().collect(),
        ..IpcConfig::default()
    };
    let mut harness = Harness::with_config("classes", config, |_| {});
    let mut client = harness.connect();
    let denied = harness.call(&mut client, json!({"id": 1, "method": "action", "params": "exit"}));
    assert_eq!(code(&denied), "permission-denied");
    assert_eq!(denied["error"]["data"], json!({"class": "session"}));
    let denied = harness.call(&mut client, json!({"id": 2, "method": "cursor"}));
    assert_eq!(denied["error"]["data"], json!({"class": "cursor"}));
    let denied = harness.call(
        &mut client,
        json!({"id": 3, "method": "subscribe", "params": {"topics": ["windows", "cursor"]}}),
    );
    assert_eq!(denied["error"]["data"], json!({"class": "cursor"}));
    let denied = harness.call(
        &mut client,
        json!({"id": 4, "method": "action", "params": {"spawn": "kitty"}}),
    );
    assert_eq!(denied["error"]["data"], json!({"class": "exec"}));
    assert!(harness.host.actions.is_empty(), "nothing ran");

    // What is allowed runs, with the connection's origin and classes.
    let ok = harness.call(
        &mut client,
        json!({"id": 5, "method": "action", "params": "toggle-maximize"}),
    );
    assert_eq!(ok["ok"], json!({"pid": 7}));
    let (action, ctx) = &harness.host.actions[0];
    assert_eq!(action, &Action::ToggleMaximize {});
    assert_eq!(ctx.allowed, [Class::Read, Class::Window].into_iter().collect());
    assert!(matches!(&ctx.origin, ActionOrigin::Ipc { peer, .. } if peer.pid == Some(std::process::id())));

    // A reload's classes apply to the next request.
    harness.host.ipc.config.allow = ClassSet::ALL;
    let ok = harness.call(&mut client, json!({"id": 6, "method": "action", "params": "exit"}));
    assert!(ok.get("ok").is_some(), "{ok}");
}

#[test]
fn batches_check_every_class_first_and_stop_at_errors() {
    let config = IpcConfig {
        allow: [Class::Read, Class::Window].into_iter().collect(),
        ..IpcConfig::default()
    };
    let mut harness = Harness::with_config("batch", config, |_| {});
    let mut client = harness.connect();
    let denied = harness.call(
        &mut client,
        json!({"id": 1, "method": "batch", "params": {"actions": ["toggle-maximize", "exit"]}}),
    );
    assert_eq!(code(&denied), "permission-denied");
    assert!(harness.host.actions.is_empty(), "all or nothing");

    let actions = json!(["toggle-maximize", "close-window", "toggle-fullscreen"]);
    let stopped = harness.call(
        &mut client,
        json!({"id": 2, "method": "batch", "params": {"actions": actions}}),
    );
    let results = stopped["ok"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{stopped}");
    assert_eq!(results[0], json!({"ok": {"pid": 7}}));
    assert_eq!(results[1]["error"]["code"], "no-focused-window");

    let all = harness.call(
        &mut client,
        json!({"id": 3, "method": "batch", "params": {"actions": actions, "stop_on_error": false}}),
    );
    assert_eq!(all["ok"]["results"].as_array().unwrap().len(), 3);

    let not_batchable = harness.call(
        &mut client,
        json!({"id": 4, "method": "batch", "params": {"actions": ["toggle-maximize", {"type": {"text": "x"}}]}}),
    );
    assert_eq!(
        code(&not_batchable),
        "permission-denied",
        "the input class is checked first"
    );
    harness.host.ipc.config.allow = ClassSet::ALL;
    let not_batchable = harness.call(
        &mut client,
        json!({"id": 5, "method": "batch", "params": {"actions": ["toggle-maximize", {"type": {"text": "x"}}]}}),
    );
    assert_eq!(code(&not_batchable), "not-batchable");
    let too_large = harness.call(
        &mut client,
        json!({"id": 6, "method": "batch", "params": {"actions": vec!["toggle-maximize"; MAX_BATCH + 1]}}),
    );
    assert_eq!(code(&too_large), "batch-too-large");
}

#[test]
fn sync_answers_after_the_turn_and_keeps_the_order() {
    let mut harness = Harness::new("sync");
    let mut client = harness.connect();
    client.send_bytes(b"{\"id\":1,\"method\":\"sync\"}\n{\"id\":2,\"method\":\"version\"}\n");
    // Dispatching alone answers nothing: the sync waits for the end of the turn, and the
    // request after it waits for the sync.
    for _ in 0..3 {
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(2)), &mut harness.host)
            .unwrap();
    }
    assert!(client.lines().is_empty());
    let replies = harness.read(&mut client, 2);
    assert_eq!(replies[0], json!({"id": 1, "ok": {"seq": 0, "time_ms": 42}}));
    assert_eq!(replies[1]["id"], 2);
}

#[test]
fn descriptors_are_claimed_by_their_request_or_closed() {
    let mut harness = Harness::new("fds");
    let mut client = harness.connect();
    let request = br#"{"id":1,"method":"screenshot","params":{"target":"focused-output","fd":true}}
"#;
    let (sent, _keep) = UnixStream::pair().unwrap();
    send_with_fd(&client.stream, request, &sent);
    let reply = harness.read(&mut client, 1).remove(0);
    assert_eq!(reply["ok"], json!({"fd": true}));
    assert_eq!(harness.host.requests, [("screenshot".to_owned(), true)]);

    // `fd: true` without one.
    let reply = harness.call(
        &mut client,
        json!({"id": 2, "method": "screenshot", "params": {"target": "focused-output", "fd": true}}),
    );
    assert_eq!(code(&reply), "invalid-params");
    assert_eq!(reply["error"]["data"], json!({"field": "params.fd"}));

    // A descriptor nobody claims is closed once its line was handled: the other end of the
    // socket pair sees the end of the stream.
    let (sent, mut other) = UnixStream::pair().unwrap();
    send_with_fd(&client.stream, b"{\"id\":3,\"method\":\"version\"}\n", &sent);
    drop(sent);
    assert_eq!(harness.read(&mut client, 1)[0]["id"], 3);
    other.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 1];
    assert_eq!(other.read(&mut buf).unwrap(), 0, "the server closed its copy");
}

#[test]
fn jobs_answer_later_and_are_limited() {
    let mut harness = Harness::new("jobs");
    let mut client = harness.connect();
    client.send(r#"{"id":1,"method":"action","params":{"type":{"text":"hi"}}}"#);
    client.send(r#"{"id":2,"method":"version"}"#);
    // The later request's reply comes first.
    assert_eq!(harness.read(&mut client, 1)[0]["id"], 2);
    let job = harness.host.jobs[0];
    harness.host.ipc.complete(
        job,
        Ok(ActionReply {
            window: Some("abc".into()),
            ..ActionReply::default()
        }),
    );
    assert_eq!(
        harness.read(&mut client, 1)[0],
        json!({"id": 1, "ok": {"window": "abc"}})
    );

    // At most MAX_ASYNC in flight.
    for id in 0..MAX_ASYNC {
        client.send(&json!({"id": 10 + id, "method": "action", "params": {"type": {"text": "x"}}}).to_string());
    }
    client.send(r#"{"id":99,"method":"action","params":{"type":{"text":"x"}}}"#);
    let busy = harness.read(&mut client, 1).remove(0);
    assert_eq!((code(&busy), &busy["id"]), ("busy", &json!(99)));
    let failed = *harness.host.jobs.last().unwrap();
    harness
        .host
        .ipc
        .complete::<ActionReply>(failed, Err(skarn_ipc::ErrorBody::new(ErrorCode::Cancelled, "gone")));
    let reply = harness.read(&mut client, 1).remove(0);
    assert_eq!((code(&reply), &reply["id"]), ("cancelled", &json!(10 + MAX_ASYNC - 1)));

    // A closed connection's jobs complete into nothing, and the dispatcher hears of it.
    drop(client);
    harness.until(|host| host.closed.len() == 1);
    let job = harness.host.jobs[1];
    harness.host.ipc.complete(job, Ok(ActionReply::default()));
    assert!(harness.host.ipc.jobs.is_empty());
}

#[test]
fn a_peer_that_shuts_its_writing_half_still_gets_its_replies() {
    let mut harness = Harness::new("halfclose");
    let mut client = harness.connect();
    client.send(r#"{"id":1,"method":"version"}"#);
    client.stream.shutdown(Shutdown::Write).unwrap();
    let lines = harness.read_to_eof(&mut client);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["id"], 1);
    harness.until(|host| host.closed.len() == 1);
}

#[test]
fn a_reader_that_stalls_is_closed() {
    let mut harness = Harness::new("stall");
    // One reply larger than the socket takes.
    harness.host.windows_bytes = 8 << 20;
    let mut client = harness.connect();
    client.send(r#"{"id":1,"method":"windows"}"#);
    harness.until(|host| !host.requests.is_empty());
    let conn = *harness.host.ipc.connections.keys().next().unwrap();
    assert!(harness.host.ipc.connections[&conn].out_bytes() > 0);
    server::check_deadlines(&mut harness.host, Instant::now() + STALL_TIMEOUT / 2);
    assert!(harness.host.closed.is_empty());
    server::check_deadlines(&mut harness.host, Instant::now() + STALL_TIMEOUT);
    assert_eq!(harness.host.closed, [conn]);
}

#[test]
fn too_many_connections_are_refused() {
    let mut harness = Harness::new("many");
    let mut clients: Vec<Client> = (0..MAX_CONNECTIONS).map(|_| harness.connect()).collect();
    let stream = UnixStream::connect(&harness.path).unwrap();
    let mut refused = Client::new(stream);
    let lines = harness.read_to_eof(&mut refused);
    assert_eq!(lines.len(), 1);
    assert_eq!(code(&lines[0]), "too-many-connections");
    assert_eq!(harness.host.ipc.connections.len(), MAX_CONNECTIONS);
    let reply = harness.call(&mut clients[0], json!({"id": 1, "method": "version"}));
    assert_eq!(reply["id"], 1);
}

#[test]
fn stopping_says_shutdown_and_unlinks_the_socket() {
    let mut harness = Harness::new("stop");
    let mut client = harness.connect();
    server::stop(&mut harness.host, "exit");
    let mut lines = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !client.eof && Instant::now() < deadline {
        lines.extend(client.lines());
    }
    assert_eq!(lines, [json!({"event": "shutdown", "reason": "exit"})]);
    assert!(!harness.path.exists());
    assert_eq!(harness.host.closed.len(), 1);
    assert!(harness.host.ipc.path().is_none());

    // Disabling on reload: the same event, the connection closes on the loop.
    let mut harness = Harness::new("disable");
    let mut client = harness.connect();
    server::disable(&mut harness.host, "disabled");
    assert!(!harness.path.exists());
    let lines = harness.read_to_eof(&mut client);
    assert_eq!(lines, [json!({"event": "shutdown", "reason": "disabled"})]);
}

/// A server whose peers (this process) look as if they ran in another mount namespace, with
/// `fake` as their `/proc`.
fn sandbox_harness(name: &str, fake: &FakeProc, config: IpcConfig) -> Harness {
    let root = fake.root.clone();
    Harness::with_config(name, config, move |ipc| {
        ipc.proc_root = root;
    })
}

#[test]
fn sandboxed_peers_are_refused_unless_listed_for_reading() {
    let fake = FakeProc::new("sandbox");
    fake.flatpak("org.example.Shell");
    let mut harness = sandbox_harness("sandbox", &fake, IpcConfig::default());
    let mut client = Client::new(UnixStream::connect(&harness.path).unwrap());
    let lines = harness.read_to_eof(&mut client);
    assert_eq!(lines.len(), 1);
    assert_eq!(code(&lines[0]), "sandboxed");
    assert!(harness.host.ipc.connections.is_empty());

    let config = IpcConfig {
        sandboxed_read: vec!["org.example.Shell".into()],
        ..IpcConfig::default()
    };
    let mut harness = sandbox_harness("sandbox-read", &fake, config);
    let mut client = harness.connect();
    let permissions = harness.call(&mut client, json!({"id": 1, "method": "permissions"}));
    assert_eq!(permissions["ok"]["sandboxed"], true);
    assert_eq!(permissions["ok"]["allowed"], json!(["read"]));
    let denied = harness.call(
        &mut client,
        json!({"id": 2, "method": "action", "params": "toggle-maximize"}),
    );
    assert_eq!(code(&denied), "permission-denied");
    assert!(harness.host.actions.is_empty());

    // A Snap: refused.
    std::fs::remove_file(fake.process().join("root/.flatpak-info")).unwrap();
    std::fs::write(fake.process().join("cgroup"), "0::/app.slice/snap.foo.foo-1.scope\n").unwrap();
    let mut client = Client::new(UnixStream::connect(&harness.path).unwrap());
    assert_eq!(code(&harness.read_to_eof(&mut client)[0]), "sandboxed");

    // Another mount namespace without a sandbox's marks is a host process.
    std::fs::write(fake.process().join("cgroup"), "0::/user.slice\n").unwrap();
    let mut client = harness.connect();
    let permissions = harness.call(&mut client, json!({"id": 1, "method": "permissions"}));
    assert_eq!(permissions["ok"]["sandboxed"], false);
    assert_eq!(permissions["ok"]["allowed"].as_array().unwrap().len(), Class::ALL.len());
}

#[test]
fn a_worker_that_never_answers_is_refused_at_its_deadline() {
    let fake = FakeProc::new("hang");
    // Opening a FIFO without a writer blocks: the worker hangs as on a stuck FUSE root.
    let fifo = fake.process().join("root/.flatpak-info");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let mut harness = sandbox_harness("hang", &fake, IpcConfig::default());
    let mut clients = Vec::new();
    for _ in 0..super::admission::MAX_WORKERS {
        clients.push(Client::new(UnixStream::connect(&harness.path).unwrap()));
    }
    harness.until(|host| host.ipc.admitting.len() == super::admission::MAX_WORKERS);
    // With every worker stuck, the next peer is refused at once.
    let mut late = Client::new(UnixStream::connect(&harness.path).unwrap());
    assert_eq!(code(&harness.read_to_eof(&mut late)[0]), "sandboxed");
    assert_eq!(harness.host.ipc.admitting.len(), super::admission::MAX_WORKERS);

    // Nothing before the deadline (a fake clock), everything at it.
    server::expire_admissions(&mut harness.host, Instant::now());
    assert_eq!(harness.host.ipc.admitting.len(), super::admission::MAX_WORKERS);
    server::expire_admissions(&mut harness.host, Instant::now() + super::ADMISSION_DEADLINE);
    assert!(harness.host.ipc.admitting.is_empty());
    for client in &mut clients {
        assert_eq!(code(&harness.read_to_eof(client)[0]), "sandboxed");
    }
    assert!(harness.host.ipc.connections.is_empty());

    // Let the workers go: their late answers are dropped.
    for _ in 0..super::admission::MAX_WORKERS {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo);
    }
    harness.until(|host| host.ipc.pool.has_room());
    assert!(harness.host.ipc.connections.is_empty());
}

/// A `MakeWriter` into a shared buffer.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

/// The audit tests run in a process of their own ([`audit_log_child`]): `tracing` caches whether
/// a call site is enabled across all threads, and other tests hitting the same call sites while
/// a scoped subscriber is being installed leave it thinking nobody listens.
#[test]
fn the_audit_log_names_connections_classes_and_privileged_actions() {
    for mode in ["on", "off"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "ipc::tests::audit_log_child",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(AUDIT_CHILD, mode)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "audit {mode}:\n{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "audit {mode} ran nothing:\n{stdout}");
    }
}

/// Set to `on` or `off` for [`audit_log_child`] to run.
const AUDIT_CHILD: &str = "SKARN_IPC_AUDIT_CHILD";

/// The audit log with `[ipc] audit` on (lines at info) or off (at debug, so none at info).
/// Returns at once unless [`the_audit_log_names_connections_classes_and_privileged_actions`]
/// runs it alone in a child process.
#[test]
fn audit_log_child() {
    let Ok(mode) = std::env::var(AUDIT_CHILD) else {
        return;
    };
    let config = IpcConfig {
        audit: mode == "on",
        ..IpcConfig::default()
    };
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let mut harness = Harness::with_config("audit", config, |_| {});
        let mut client = harness.connect();
        harness.call(
            &mut client,
            json!({"id": 1, "method": "action", "params": {"spawn": "kitty"}}),
        );
        harness.call(
            &mut client,
            json!({"id": 2, "method": "action", "params": "toggle-maximize"}),
        );
    });
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    if mode != "on" {
        assert!(!log.contains("skarn::ipc::audit"), "{log}");
        return;
    }
    let line = |needle: &str| {
        log.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{log}"))
            .to_owned()
    };
    let admitted = line("IPC connection admitted");
    assert!(
        admitted.contains("skarn::ipc::audit") && admitted.contains("kind=\"host\""),
        "{admitted}"
    );
    assert!(admitted.contains(&format!("pid={}", std::process::id())), "{admitted}");
    assert!(line("IPC class used").contains("class=\"exec\""));
    let action = line("IPC action");
    assert!(
        action.contains("spawn") && action.contains("kitty") && action.contains("result=\"ok\""),
        "{action}"
    );
    // Window actions are not audited one by one.
    assert_eq!(
        log.lines().filter(|line| line.contains("IPC action")).count(),
        1,
        "{log}"
    );
}

/// A `custom` notification of `bytes` bytes.
fn custom(name: &str, bytes: usize) -> skarn_ipc::Event {
    skarn_ipc::Event::Custom {
        name: name.into(),
        data: json!("x".repeat(bytes)),
        from: None,
    }
}

#[test]
fn subscribing_is_answered_after_the_turn_with_its_snapshot() {
    let mut harness = Harness::new("subscribe");
    let mut client = harness.connect();
    client.send(r#"{"id":1,"method":"subscribe","params":{"topics":["custom"]}}"#);
    client.send(r#"{"id":2,"method":"version"}"#);
    let lines = harness.read(&mut client, 3);
    assert_eq!(lines[0], json!({"id": 1, "ok": {"topics": ["custom"], "seq": 0}}));
    assert_eq!(
        lines[1],
        json!({"event": "done", "seq": 0, "snapshot": true, "time_ms": 42})
    );
    assert_eq!(
        lines[2]["id"], 2,
        "what came after the subscribe is read after its answer"
    );

    harness.host.ipc.notify(custom("hi", 1));
    let lines = harness.read(&mut client, 2);
    assert_eq!(lines[0]["event"], "custom");
    assert_eq!(
        lines[1],
        json!({"event": "done", "seq": 1, "snapshot": false, "time_ms": 42})
    );
    let sync = harness.call(&mut client, json!({"id": 3, "method": "sync"}));
    assert_eq!(sync["ok"]["seq"], 1);

    let reply = harness.call(&mut client, json!({"id": 4, "method": "unsubscribe"}));
    assert_eq!(reply, json!({"id": 4, "ok": {"topics": []}}));
    harness.host.ipc.notify(custom("gone", 1));
    harness.turn();
    assert!(client.lines().is_empty(), "nothing after unsubscribing");
    assert!(harness.host.ipc.publisher.wanted().is_empty());
}

#[test]
fn a_subscriber_behind_gets_its_sync_after_what_it_missed_and_a_stalled_one_is_closed() {
    let mut harness = Harness::new("behind");
    let mut client = harness.connect();
    let reply = harness.call(
        &mut client,
        json!({"id": 1, "method": "subscribe", "params": {"topics": ["custom"], "snapshot": false}}),
    );
    assert_eq!(reply["ok"]["topics"], json!(["custom"]));
    let conn = *harness.host.ipc.connections.keys().next().unwrap();
    // The client does not read: the socket fills, then the queue passes the soft limit.
    let mut sent = 0;
    while !harness.host.ipc.publisher.in_pending(conn) {
        harness.host.ipc.notify(custom(&sent.to_string(), 32 << 10));
        harness.turn();
        sent += 1;
        assert!(sent < 1000, "never fell behind");
    }
    for _ in 0..3 {
        harness.host.ipc.notify(custom(&sent.to_string(), 32 << 10));
        harness.turn();
        sent += 1;
    }
    client.send(r#"{"id":2,"method":"sync"}"#);
    for _ in 0..5 {
        harness.turn();
    }
    assert!(harness.host.ipc.connections[&conn].sync.is_some(), "held while behind");

    // Reading catches up: every notification (none was lost), `done`, then the sync.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut lines = Vec::new();
    while !lines.last().is_some_and(|line: &Value| line.get("id").is_some()) {
        assert!(Instant::now() < deadline, "no sync reply");
        harness.turn();
        lines.extend(client.lines());
    }
    let customs = lines.iter().filter(|line| line["event"] == "custom").count();
    assert_eq!(customs, sent);
    assert!(lines.iter().all(|line| line["event"] != "events-lost"));
    let sync = lines.pop().unwrap();
    assert_eq!(lines.pop().unwrap()["event"], "done");
    assert_eq!(sync["ok"]["seq"], harness.host.ipc.publisher.seq());

    // Behind again and never reading: closed after the stall timeout.
    while !harness.host.ipc.publisher.in_pending(conn) {
        harness.host.ipc.notify(custom("more", 32 << 10));
        harness.turn();
    }
    server::check_deadlines(&mut harness.host, Instant::now() + STALL_TIMEOUT / 2);
    assert!(harness.host.closed.is_empty());
    server::check_deadlines(&mut harness.host, Instant::now() + STALL_TIMEOUT);
    assert_eq!(harness.host.closed, [conn]);
    assert!(harness.host.ipc.publisher.idle(), "its subscription went with it");
}

#[test]
fn the_clipboard_class_guards_the_history_and_its_topic() {
    // The default is every class for the user's own programs, the history included.
    let mut harness = Harness::new("clipboard-default");
    let mut client = harness.connect();
    let permissions = harness.call(&mut client, json!({"id": 1, "method": "permissions"}));
    assert!(permissions["ok"]["allowed"].as_array().unwrap().contains(&json!("clipboard")));

    // Without the class: every clipboard method and the topic are refused, the rest is not.
    let allow: ClassSet = Class::ALL.into_iter().filter(|class| *class != Class::Clipboard).collect();
    let config = IpcConfig {
        allow,
        ..IpcConfig::default()
    };
    let mut harness = Harness::with_config("clipboard-denied", config, |_| {});
    let mut client = harness.connect();
    for (id, request) in [
        json!({"method": "clipboard-history"}),
        json!({"method": "clipboard-entry", "params": {"id": 1}}),
        json!({"method": "clipboard-copy", "params": {"id": 1}}),
        json!({"method": "clipboard-delete", "params": {"id": 1}}),
        json!({"method": "clipboard-clear"}),
        json!({"method": "clipboard-set", "params": {"text": "x"}}),
        json!({"method": "subscribe", "params": {"topics": ["clipboard"]}}),
        json!({"method": "subscribe", "params": {"topics": ["windows", "clipboard"]}}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut request = request;
        request["id"] = json!(id);
        let reply = harness.call(&mut client, request.clone());
        assert_eq!(code(&reply), "permission-denied", "{request}");
        assert_eq!(reply["error"]["data"], json!({"class": "clipboard"}), "{request}");
    }
    assert!(harness.host.requests.is_empty(), "none reached the compositor");
    // Subscribing to what the default means leaves the history out.
    let reply = harness.call(&mut client, json!({"id": 20, "method": "subscribe", "params": {"snapshot": false}}));
    assert!(!reply["ok"]["topics"].as_array().unwrap().contains(&json!("clipboard")), "{reply}");

    // Allowed, the topic is opt-in: the default subscription does not include it either.
    let mut harness = Harness::new("clipboard-topic");
    let mut client = harness.connect();
    let reply = harness.call(&mut client, json!({"id": 1, "method": "subscribe", "params": {"snapshot": false}}));
    assert!(!reply["ok"]["topics"].as_array().unwrap().contains(&json!("clipboard")), "{reply}");
    let reply = harness.call(
        &mut client,
        json!({"id": 2, "method": "subscribe", "params": {"topics": ["clipboard"], "snapshot": false}}),
    );
    assert!(reply["ok"]["topics"].as_array().unwrap().contains(&json!("clipboard")), "{reply}");

    // A reload that takes the class away ends the subscription.
    harness.host.ipc.config.allow = Class::ALL.into_iter().filter(|class| *class != Class::Clipboard).collect();
    server::revoke_topics(&mut harness.host, Instant::now());
    let lines = harness.read(&mut client, 1);
    assert_eq!(
        lines[0],
        json!({"event": "unsubscribed", "topics": ["clipboard"], "reason": "permission"})
    );
}

#[test]
fn a_sandboxed_peer_never_gets_the_clipboard_class() {
    let fake = FakeProc::new("sandbox-clipboard");
    fake.flatpak("org.example.Shell");
    // Even an `allow` that has the class, and a listed application.
    let config = IpcConfig {
        sandboxed_read: vec!["org.example.Shell".into()],
        allow: ClassSet::ALL,
        ..IpcConfig::default()
    };
    let mut harness = sandbox_harness("sandbox-clipboard", &fake, config);
    let mut client = harness.connect();
    let permissions = harness.call(&mut client, json!({"id": 1, "method": "permissions"}));
    assert_eq!(permissions["ok"]["allowed"], json!(["read"]));
    let reply = harness.call(&mut client, json!({"id": 2, "method": "clipboard-history"}));
    assert_eq!(code(&reply), "permission-denied");
    assert_eq!(reply["error"]["data"], json!({"class": "clipboard"}));
    let reply = harness.call(
        &mut client,
        json!({"id": 3, "method": "subscribe", "params": {"topics": ["clipboard"]}}),
    );
    assert_eq!(reply["error"]["data"], json!({"class": "clipboard"}));
}

#[test]
fn a_clipboard_entry_takes_the_fd_it_asks_for() {
    let mut harness = Harness::new("clipboard-fd");
    let mut client = harness.connect();
    let request = br#"{"id":1,"method":"clipboard-entry","params":{"id":3,"fd":true}}
"#;
    let (sent, _keep) = UnixStream::pair().unwrap();
    send_with_fd(&client.stream, request, &sent);
    let reply = harness.read(&mut client, 1).remove(0);
    assert_eq!(reply["ok"], json!({"fd": true}));
    assert_eq!(harness.host.requests, [("clipboard-entry".to_owned(), true)]);

    let reply = harness.call(
        &mut client,
        json!({"id": 2, "method": "clipboard-entry", "params": {"id": 3, "fd": true}}),
    );
    assert_eq!(code(&reply), "invalid-params");
    assert_eq!(reply["error"]["data"], json!({"field": "params.fd"}));
    let reply = harness.call(&mut client, json!({"id": 3, "method": "clipboard-entry", "params": {"id": 3}}));
    assert_eq!(reply["ok"], json!({"fd": false}));
}

#[test]
fn a_reload_that_takes_a_class_away_unsubscribes() {
    let mut harness = Harness::new("revoke");
    let mut client = harness.connect();
    let reply = harness.call(
        &mut client,
        json!({"id": 1, "method": "subscribe", "params": {"topics": ["cursor", "custom"], "snapshot": false}}),
    );
    assert_eq!(reply["ok"]["topics"], json!(["cursor", "custom"]));
    harness.host.ipc.config.allow = [Class::Read].into_iter().collect();
    server::revoke_topics(&mut harness.host, Instant::now());
    let lines = harness.read(&mut client, 1);
    assert_eq!(
        lines[0],
        json!({"event": "unsubscribed", "topics": ["cursor"], "reason": "permission"})
    );
    assert_eq!(harness.host.ipc.publisher.wanted(), Topic::Custom.into());
}

#[test]
fn runtime_binds_are_registered_checked_and_notify_only_their_owner() {
    let mut harness = Harness::new("binds");
    harness.host.publish_binds = true;
    let taken = binds::check_chord("Super+Return").unwrap().0;
    harness.host.taken.push((taken, "config:Super+Return".into()));
    let mut owner = harness.connect();
    let mut other = harness.connect();
    let owner_conn = ConnId(harness.host.ipc.next_conn - 2);

    let register = |id: u64, chord: &str| json!({"id": id, "method": "register-bind", "params": {"chord": chord}});
    let reply = harness.call(&mut owner, register(1, "a"));
    assert_eq!(code(&reply), "unsafe-chord");
    let reply = harness.call(&mut owner, register(2, "Shift+A"));
    assert_eq!(code(&reply), "unsafe-chord");
    let reply = harness.call(&mut owner, register(3, "Super+Nope"));
    assert_eq!(code(&reply), "invalid-chord");
    let reply = harness.call(&mut owner, register(4, "super+return"));
    assert_eq!(code(&reply), "bind-conflict");
    assert_eq!(reply["error"]["data"]["with"], "config:Super+Return");
    assert_eq!(harness.host.binds_changed, 0, "nothing registered");

    let reply = harness.call(
        &mut owner,
        json!({"id": 5, "method": "register-bind", "params": {"chord": "Alt+Tab", "description": "Switch", "on": "both"}}),
    );
    let bind = &reply["ok"]["bind"];
    assert_eq!(bind["id"], "client:1", "{reply}");
    assert_eq!(bind["chord"], "Alt+Tab");
    assert_eq!(bind["description"], "Switch");
    assert_eq!(bind["source"], "client");
    assert_eq!(bind["on"], "both");
    assert_eq!(bind["owner"]["pid"], std::process::id());
    assert_eq!(harness.host.binds_changed, 1);

    // Another connection sees the bind in the list, cannot have its chord or remove it.
    other.send(r#"{"id":1,"method":"subscribe","params":{"topics":["binds"],"snapshot":true}}"#);
    let lines = harness.read(&mut other, 3);
    assert!(lines[0]["ok"].is_object(), "{lines:?}");
    assert_eq!(lines[1]["event"], "binds-snapshot");
    assert_eq!(lines[1]["binds"][0]["id"], "client:1");
    let reply = harness.call(&mut other, register(2, "alt+TAB"));
    assert_eq!(code(&reply), "bind-conflict");
    assert_eq!(reply["error"]["data"]["with"], "client:1");
    let reply = harness.call(
        &mut other,
        json!({"id": 3, "method": "unregister-bind", "params": {"id": "client:1"}}),
    );
    assert_eq!(code(&reply), "no-such-bind");

    // A press and a release go to the owner alone.
    for state in [skarn_ipc::action::KeyState::Press, skarn_ipc::action::KeyState::Release] {
        let event = skarn_ipc::Event::BindTriggered {
            id: "client:1".into(),
            state,
        };
        harness.host.ipc.notify_owner(owner_conn, &event);
    }
    let lines = harness.read(&mut owner, 2);
    assert_eq!(
        lines[0],
        json!({"event": "bind-triggered", "id": "client:1", "state": "press"})
    );
    assert_eq!(
        lines[1],
        json!({"event": "bind-triggered", "id": "client:1", "state": "release"})
    );
    for _ in 0..3 {
        harness.turn();
    }
    assert!(
        other.lines().is_empty(),
        "another connection hears nothing of the presses"
    );

    // The owner goes: its bind with it, and the subscriber is told.
    drop(owner);
    harness.until(|host| host.closed.contains(&owner_conn));
    assert_eq!(harness.host.ipc.client_binds.iter().count(), 0);
    assert_eq!(harness.host.binds_changed, 2);
    let lines = harness.read(&mut other, 2);
    assert_eq!(lines[0], json!({"event": "bind-removed", "id": "client:1"}));
    assert_eq!(lines[1]["event"], "done");

    // Now the chord is free; the new owner unregisters it again.
    // The reply comes before the events of its effect.
    other.send(&register(4, "Alt+Tab").to_string());
    let lines = harness.read(&mut other, 3);
    assert_eq!(lines[0]["ok"]["bind"]["id"], "client:2", "{lines:?}");
    assert_eq!(lines[1]["event"], "bind-added");
    other.send(r#"{"id":5,"method":"unregister-bind","params":{"id":"client:2"}}"#);
    let lines = harness.read(&mut other, 3);
    assert_eq!(lines[0], json!({"id": 5, "ok": {}}));
    assert_eq!(lines[1], json!({"event": "bind-removed", "id": "client:2"}));
    assert_eq!(harness.host.binds_changed, 4);
}
