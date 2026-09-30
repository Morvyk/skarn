//! `skarn msg` against a fake server (02 §21.2 S1.ipc.8): a thread with a `UnixListener` in a
//! temporary directory that answers `hello`, records what the CLI sends and replies as a test
//! scripts it.

#![cfg(feature = "cli")]

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use serde_json::{Value, json};
use skarn_ipc::cli::{self, Context};
use skarn_ipc::request::Request;
use skarn_ipc::wire::{ClientMessage, LineBuffer};

/// A fresh private directory for a socket.
fn temp_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("skarn-ipc-cli-{}-{name}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One accepted connection of the fake server.
struct Conn {
    stream: UnixStream,
    lines: LineBuffer,
    fds: VecDeque<OwnedFd>,
}

impl Conn {
    fn new(stream: UnixStream) -> Conn {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Conn {
            stream,
            lines: LineBuffer::new(1 << 20),
            fds: VecDeque::new(),
        }
    }

    /// The next request line as JSON, with the descriptors that came with it; `None` at EOF.
    fn read(&mut self) -> Option<(Value, Vec<OwnedFd>)> {
        loop {
            if let Some(line) = self.lines.next_line() {
                let value = serde_json::from_slice(&line.unwrap()).unwrap();
                return Some((value, self.fds.drain(..).collect()));
            }
            let mut buf = [0u8; 4096];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let received = rustix::net::recvmsg(
                &self.stream,
                &mut [IoSliceMut::new(&mut buf)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
            .ok()?;
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(fds) = message {
                    self.fds.extend(fds);
                }
            }
            if received.bytes == 0 {
                return None;
            }
            self.lines.extend(&buf[..received.bytes]);
        }
    }

    /// Reads a request and answers `ok`; returns the request.
    fn answer(&mut self, ok: Value) -> Value {
        let (request, _) = self.read().expect("a request");
        self.send(json!({"id": request["id"], "ok": ok}));
        request
    }

    /// Answers `hello` as Skarn does.
    fn hello(&mut self) {
        let request = self.answer(json!({
            "compositor": "0.1.0",
            "commit": null,
            "ipc": {"major": 1, "minor": 0},
            "features": [],
            "permissions": {"peer": {"pid": 1, "program": "skarn"}, "sandboxed": false, "allowed": ["read"]},
        }));
        assert_eq!(request["method"], "hello");
        assert_eq!(request["params"]["client"], "skarn-msg");
        assert_eq!(request["params"]["ipc_major"], 1);
    }

    fn send(&mut self, value: Value) {
        let mut line = serde_json::to_vec(&value).unwrap();
        line.push(b'\n');
        let _ = self.stream.write_all(&line);
    }

    fn send_raw(&mut self, line: &[u8]) {
        let _ = self.stream.write_all(line);
    }
}

/// A server that runs `script` on its first connection.
fn serve(name: &str, script: impl FnOnce(&mut Conn) + Send + 'static) -> (PathBuf, JoinHandle<()>) {
    let path = temp_dir(name).join("skarn.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        script(&mut Conn::new(stream));
    });
    (path, handle)
}

/// What a run of the CLI left.
#[derive(Debug)]
struct Outcome {
    code: u8,
    stdout: String,
    stderr: String,
}

/// Runs `skarn msg ARGS` with an empty environment, stdin `input` and a stdout that is not a
/// terminal; `stdout_fd` is what `screenshot -o -` sends.
fn run_with(args: &[&str], input: &str, stdout_fd: Option<&UnixStream>, terminal: bool) -> Outcome {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut stdin = io::Cursor::new(input.as_bytes().to_vec());
    let env = |_: &str| -> Option<OsString> { None };
    let (spare, _other) = UnixStream::pair().unwrap();
    let fd = stdout_fd.unwrap_or(&spare).as_fd();
    let mut ctx = Context {
        stdout: &mut stdout,
        stderr: &mut stderr,
        stdin: &mut stdin,
        env: &env,
        stdout_fd: fd,
        stdout_is_terminal: terminal,
    };
    let code = cli::run(&args, &mut ctx);
    Outcome {
        code,
        stdout: String::from_utf8(stdout).unwrap(),
        stderr: String::from_utf8(stderr).unwrap(),
    }
}

fn run(args: &[&str]) -> Outcome {
    run_with(args, "", None, false)
}

/// `--socket PATH` in front of `args`.
fn with_socket<'a>(path: &'a Path, args: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec!["--socket", path.to_str().unwrap()];
    all.extend_from_slice(args);
    all
}

#[test]
fn every_command_sends_the_expected_request() {
    let cases: Vec<(Vec<&str>, &str, Value)> = vec![
        (vec!["version"], "version", json!({})),
        (vec!["permissions"], "permissions", json!({})),
        (vec!["windows"], "windows", json!({})),
        (vec!["clients"], "windows", json!({})),
        (vec!["window"], "focused-window", json!({})),
        (vec!["window", "Qb3k"], "window", json!({"id": "Qb3k"})),
        (
            vec!["window-at", "900", "500.5"],
            "window-at",
            json!({"x": 900.0, "y": 500.5}),
        ),
        (
            vec!["icon", "Qb3k", "--size", "32", "--scale", "1.5"],
            "window-icon",
            json!({"id": "Qb3k", "size": 32, "scale": 1.5}),
        ),
        (vec!["workspaces"], "workspaces", json!({})),
        (
            vec!["workspaces", "--output", "DP-1"],
            "workspaces",
            json!({"output": "DP-1"}),
        ),
        (vec!["workspace"], "focused-workspace", json!({})),
        (
            vec!["workspace", "special:magic"],
            "workspace",
            json!({"id": "special:magic"}),
        ),
        (vec!["outputs"], "outputs", json!({})),
        (vec!["monitors"], "outputs", json!({})),
        (vec!["output"], "focused-output", json!({})),
        (vec!["output", "DP-1"], "output", json!({"name": "DP-1"})),
        (vec!["focus"], "focus", json!({})),
        (vec!["layers"], "layers", json!({})),
        (vec!["keyboard"], "keyboard", json!({})),
        (vec!["devices"], "input-devices", json!({})),
        (vec!["cursor"], "cursor", json!({})),
        (vec!["binds"], "binds", json!({})),
        (vec!["config"], "config", json!({})),
        (
            vec!["config", "general.repeat_rate"],
            "config-get",
            json!({"key": "general.repeat_rate"}),
        ),
        (vec!["captures"], "capture-sessions", json!({})),
        (vec!["session"], "session", json!({})),
        (vec!["sync"], "sync", json!({})),
        (vec!["pick-window"], "pick-window", json!({})),
        (vec!["pick-color"], "pick-color", json!({})),
        // Actions: named, through `action`, positional, field=value and JSON.
        (vec!["focus-workspace", "3"], "action", json!({"focus-workspace": 3})),
        (
            vec!["action", "focus-workspace", "special:magic", "output=DP-2"],
            "action",
            json!({"focus-workspace": {"workspace": "special:magic", "output": "DP-2"}}),
        ),
        (
            vec!["action", r#"{"focus-window":{"app_id":"firefox"}}"#],
            "action",
            json!({"focus-window": {"app_id": "firefox"}}),
        ),
        (
            vec!["focus-window", "app-id=firefox", "raise=false"],
            "action",
            json!({"focus-window": {"app_id": "firefox", "raise": false}}),
        ),
        (
            vec!["set-output-power", "off"],
            "action",
            json!({"set-output-power": "off"}),
        ),
        (
            vec!["configure-output", "output=DP-1", "scale=1.25"],
            "action",
            json!({"configure-output": {"output": "DP-1", "scale": 1.25}}),
        ),
        (
            vec!["batch", "focus-window id=Qb3k; move-window-to-workspace 4 follow=true"],
            "batch",
            json!({"actions": [
                {"focus-window": {"id": "Qb3k"}},
                {"move-window-to-workspace": {"workspace": 4, "follow": true}},
            ]}),
        ),
        (
            vec!["type", "Hello, wörld €"],
            "action",
            json!({"type": "Hello, wörld €"}),
        ),
        (vec!["key", "ctrl+shift+t"], "action", json!({"key": "ctrl+shift+t"})),
        (
            vec!["key", "Super_L", "--press", "--binds"],
            "action",
            json!({"key": {"key": "Super_L", "state": "press", "binds": true}}),
        ),
        // The panel's actions (S2 A5): a volume that reads as a JSON number is the string.
        (
            vec!["panel-toggle", "launcher"],
            "action",
            json!({"panel-toggle": "launcher"}),
        ),
        (vec!["volume", "-5"], "action", json!({"volume": "-5"})),
        (
            vec!["volume", "40", "target=input"],
            "action",
            json!({"volume": {"change": "40", "target": "input"}}),
        ),
        // The effects' actions: an opacity reads as a JSON number, `reset` and the blur words as strings.
        (
            vec!["set-window-opacity", "0.8"],
            "action",
            json!({"set-window-opacity": 0.8}),
        ),
        (
            vec!["set-window-opacity", "reset", "id=Qb3k"],
            "action",
            json!({"set-window-opacity": {"opacity": "reset", "id": "Qb3k"}}),
        ),
        (
            vec!["set-window-blur", "toggle"],
            "action",
            json!({"set-window-blur": "toggle"}),
        ),
        (vec!["lock"], "action", json!("lock")),
        (vec!["click"], "action", json!({"pointer-button": "left"})),
        (vec!["click", "right"], "action", json!({"pointer-button": "right"})),
        (
            vec!["move", "10", "20.5"],
            "action",
            json!({"pointer-move": {"x": 10.0, "y": 20.5}}),
        ),
        (
            vec!["move-by", "-5", "3"],
            "action",
            json!({"pointer-move-relative": {"dx": -5.0, "dy": 3.0}}),
        ),
        (vec!["scroll", "2"], "action", json!({"pointer-scroll": {"dy": 2.0}})),
        (
            vec!["scroll", "-1", "0.5"],
            "action",
            json!({"pointer-scroll": {"dy": -1.0, "dx": 0.5}}),
        ),
        (
            vec!["screenshot"],
            "screenshot",
            json!({"target": "interactive", "save": "config"}),
        ),
        (
            vec!["screenshot", "focused-output", "--edit", "--clipboard"],
            "screenshot",
            json!({"target": "focused-output", "edit": true, "clipboard": true, "save": "config"}),
        ),
        (
            vec!["screenshot", "output", "DP-1", "-o", "/tmp/shot.png"],
            "screenshot",
            json!({"target": {"output": "DP-1"}, "save": {"file": "/tmp/shot.png"}}),
        ),
        (
            vec!["screenshot", "window", "Qb3k", "--decorations", "--cursor", "--notify"],
            "screenshot",
            json!({"target": {"window": "Qb3k"}, "decorations": true, "cursor": true, "notify": true, "save": "config"}),
        ),
        (
            vec!["screenshot", "region", "10,20 300x200", "--hide-caller"],
            "screenshot",
            json!({"target": {"region": {"x": 10, "y": 20, "width": 300, "height": 200}}, "hide_caller": true,
                   "save": "config"}),
        ),
        (
            vec!["screenshot", "region", "10,20", "300x200"],
            "screenshot",
            json!({"target": {"region": {"x": 10, "y": 20, "width": 300, "height": 200}}, "save": "config"}),
        ),
    ];

    let path = temp_dir("commands").join("skarn.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let count = cases.len();
    let (sent, received) = mpsc::channel();
    let server = thread::spawn(move || {
        for _ in 0..count {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = Conn::new(stream);
            conn.hello();
            let request = conn.answer(json!({}));
            sent.send(request).unwrap();
        }
    });
    for (args, method, params) in cases {
        let outcome = run(&with_socket(&path, &[&["--json"], &args[..]].concat()));
        assert_eq!(outcome.code, 0, "{args:?}: {outcome:?}");
        assert_eq!(outcome.stdout, "{}\n", "{args:?}");
        let request = received.recv().unwrap();
        let sent = ClientMessage::parse(&serde_json::to_vec(&request).unwrap())
            .unwrap_or_else(|err| panic!("{args:?} sent {request}: {err}"));
        let expected = Request::from_parts(method, Some(params)).unwrap();
        assert_eq!(sent.request, expected, "{args:?} sent {request}");
        assert!(sent.id.is_some(), "{args:?} sent no id");
    }
    server.join().unwrap();
}

#[test]
fn batch_reads_one_action_per_line_from_stdin() {
    let (path, server) = serve("batch-stdin", |conn| {
        conn.hello();
        let request =
            conn.answer(json!({"results": [{"ok": {}}, {"error": {"code": "no-such-window", "message": "gone"}}]}));
        assert_eq!(
            request["params"]["actions"],
            json!([{"focus-workspace": {"workspace": 2}}, {"close-window": {}}])
        );
    });
    let outcome = run_with(
        &with_socket(&path, &["batch", "-"]),
        "# a comment\nfocus-workspace 2\n\n\"close-window\"\n",
        None,
        false,
    );
    server.join().unwrap();
    assert_eq!(outcome.code, 1, "a failed action fails the batch: {outcome:?}");
    assert_eq!(
        outcome.stdout,
        "focus-workspace: done\nclose-window: error: no-such-window: gone\n"
    );
}

#[test]
fn request_prints_the_ok_object_and_errors_on_stderr() {
    let (path, server) = serve("request-ok", |conn| {
        conn.hello();
        let request = conn.answer(json!({"window": null, "layer": null, "over": "none", "future": 1}));
        assert_eq!(request["method"], "window-at");
        assert!(request["id"].is_u64(), "an id is added: {request}");
    });
    let outcome = run(&with_socket(
        &path,
        &["request", r#"{"method":"window-at","params":{"x":900,"y":500}}"#],
    ));
    server.join().unwrap();
    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert_eq!(
        outcome.stdout,
        "{\"future\":1,\"layer\":null,\"over\":\"none\",\"window\":null}\n"
    );

    // A given id is kept and the reply matched to it.
    let (path, server) = serve("request-id", |conn| {
        conn.hello();
        let (request, _) = conn.read().unwrap();
        assert_eq!(request["id"], "mine");
        // A reply to something else first is skipped.
        conn.send(json!({"id": 99, "ok": {"wrong": true}}));
        conn.send(json!({"id": "mine", "ok": {"right": true}}));
    });
    let outcome = run(&with_socket(&path, &["request", r#"{"id":"mine","method":"sync"}"#]));
    server.join().unwrap();
    assert_eq!((outcome.code, outcome.stdout.as_str()), (0, "{\"right\":true}\n"));

    let (path, server) = serve("request-error", |conn| {
        conn.hello();
        let (request, _) = conn.read().unwrap();
        conn.send(json!({"id": request["id"], "error": {"code": "permission-denied",
            "message": "this connection may not use the input class ([ipc] allow)", "data": {"class": "input"}}}));
    });
    let outcome = run(&with_socket(
        &path,
        &["request", r#"{"method":"action","params":{"key":"ctrl+alt+t"}}"#],
    ));
    server.join().unwrap();
    assert_eq!(outcome.code, 1, "{outcome:?}");
    assert_eq!(outcome.stdout, "");
    assert_eq!(
        outcome.stderr,
        "Error: permission-denied: this connection may not use the input class ([ipc] allow)\n"
    );
}

#[test]
fn exit_codes() {
    // 0, with the human output.
    let (path, server) = serve("exit-0", |conn| {
        conn.hello();
        conn.answer(json!({"workspace": "9", "output": "DP-1"}));
    });
    let outcome = run(&with_socket(&path, &["focus-workspace", "9"]));
    server.join().unwrap();
    assert_eq!(
        (outcome.code, outcome.stdout.as_str()),
        (0, "focus-workspace: workspace 9, output DP-1\n")
    );

    // 1: an error reply.
    let (path, server) = serve("exit-1", |conn| {
        conn.hello();
        let (request, _) = conn.read().unwrap();
        conn.send(
            json!({"id": request["id"], "error": {"code": "no-such-window", "message": "no window with id \"Zz9\""}}),
        );
    });
    let outcome = run(&with_socket(&path, &["close-window", "Zz9"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 1);
    assert_eq!(outcome.stderr, "Error: no-such-window: no window with id \"Zz9\"\n");

    // 2: usage errors, before anything connects.
    let nowhere = temp_dir("exit-2").join("none.sock");
    for args in [
        vec!["frobnicate"],
        vec![],
        vec!["--bogus", "windows"],
        vec!["windows", "extra"],
        vec!["focus-workspace", "bogus"],
        vec!["screenshot", "interactive", "--edit"],
        vec!["request", "[1]"],
        vec!["event-stream", "hologram"],
        vec!["watch", "captures"],
        vec!["schema"],
    ] {
        let outcome = run(&with_socket(&nowhere, &args));
        assert_eq!(outcome.code, 2, "{args:?}: {outcome:?}");
        assert!(outcome.stderr.starts_with("skarn msg: "), "{args:?}: {outcome:?}");
    }

    // 3: no socket; nothing listening; no socket found in the environment; admission refused.
    let outcome = run(&with_socket(&nowhere, &["windows"]));
    assert_eq!(outcome.code, 3, "{outcome:?}");
    assert!(outcome.stderr.contains("cannot connect"), "{outcome:?}");
    assert_eq!(run(&["windows"]).code, 3, "nothing in the environment");
    assert_eq!(run(&["--json", "event-stream"]).code, 3, "the port's event stream");
    let (path, server) = serve("exit-3", |conn| {
        let _ = conn.read();
        conn.send(
            json!({"id": null, "error": {"code": "sandboxed", "message": "Flatpak applications may not connect"}}),
        );
    });
    let outcome = run(&with_socket(&path, &["windows"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 3, "{outcome:?}");

    // 4: a malformed reply, a reply of the wrong shape, another protocol major, a closed
    // connection, a timeout.
    let (path, server) = serve("exit-4-json", |conn| {
        conn.hello();
        let _ = conn.read();
        conn.send_raw(b"this is not JSON\n");
    });
    assert_eq!(run(&with_socket(&path, &["windows"])).code, 4);
    server.join().unwrap();
    let (path, server) = serve("exit-4-shape", |conn| {
        conn.hello();
        conn.answer(json!({"windows": "many"}));
    });
    let outcome = run(&with_socket(&path, &["windows"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 4, "{outcome:?}");
    let (path, server) = serve("exit-4-version", |conn| {
        let (request, _) = conn.read().unwrap();
        conn.send(json!({"id": request["id"], "error": {"code": "unsupported-version", "message": "IPC 2"}}));
    });
    assert_eq!(run(&with_socket(&path, &["windows"])).code, 4);
    server.join().unwrap();
    let (path, server) = serve("exit-4-closed", |conn| {
        conn.hello();
        let _ = conn.read();
    });
    assert_eq!(run(&with_socket(&path, &["windows"])).code, 4);
    server.join().unwrap();
    let (path, server) = serve("exit-4-timeout", |conn| {
        conn.hello();
        let _ = conn.read();
        thread::sleep(Duration::from_millis(500));
    });
    let outcome = run(&with_socket(&path, &["--timeout", "50", "windows"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 4, "{outcome:?}");
}

#[test]
fn screenshot_to_stdout_sends_the_fd_and_refuses_a_terminal() {
    // A terminal: refused before connecting.
    let nowhere = temp_dir("shot-tty").join("none.sock");
    let outcome = run_with(
        &with_socket(&nowhere, &["screenshot", "focused-output", "-o", "-"]),
        "",
        None,
        true,
    );
    assert_eq!(outcome.code, 2, "{outcome:?}");

    let (path, server) = serve("shot-fd", |conn| {
        conn.hello();
        let (request, fds) = conn.read().unwrap();
        assert_eq!(request["method"], "screenshot");
        assert_eq!(request["params"]["fd"], true);
        assert_eq!(request["params"]["target"], "focused-output");
        let [fd] = <[OwnedFd; 1]>::try_from(fds).expect("one descriptor with the request");
        let mut out = std::fs::File::from(fd);
        out.write_all(b"\x89PNG fake image").unwrap();
        drop(out);
        conn.send(json!({"id": request["id"], "ok": {"screenshot": {"id": 1, "width": 2, "height": 1, "path": null}}}));
    });
    let (stdout, mut reader) = UnixStream::pair().unwrap();
    let outcome = run_with(
        &with_socket(&path, &["screenshot", "focused-output", "-o", "-"]),
        "",
        Some(&stdout),
        false,
    );
    server.join().unwrap();
    drop(stdout);
    assert_eq!(outcome.code, 0, "{outcome:?}");
    assert_eq!(outcome.stdout, "", "nothing but the image goes to stdout");
    let mut image = Vec::new();
    reader.read_to_end(&mut image).unwrap();
    assert_eq!(image, b"\x89PNG fake image");
}

/// Answers `subscribe` and checks its params.
fn subscribed(conn: &mut Conn, topics: Value) {
    let request = conn.answer(json!({"topics": topics, "seq": 7}));
    assert_eq!(request["method"], "subscribe");
    assert_eq!(request["params"]["topics"], topics);
}

fn workspace(id: &str, label: &str, windows: u32) -> Value {
    json!({"id": id, "number": id.parse::<u32>().ok(), "label": label, "output": "DP-1", "windows": windows})
}

fn window(id: &str, title: &str) -> Value {
    json!({"id": id, "title": title, "workspace": "1"})
}

#[test]
fn watch_prints_only_when_the_projection_changes() {
    let (path, server) = serve("watch", |conn| {
        conn.hello();
        subscribed(conn, json!(["workspaces"]));
        conn.send(
            json!({"event": "workspaces-snapshot", "workspaces": [workspace("2", "2", 0), workspace("1", "1", 1)]}),
        );
        conn.send(json!({"event": "done", "seq": 7, "snapshot": true, "time_ms": 1}));
        // Another topic's change (a title) does not reprint `workspaces`.
        conn.send(json!({"event": "window-changed", "window": window("a", "new title"), "changed": ["title"]}));
        conn.send(json!({"event": "done", "seq": 8, "snapshot": false, "time_ms": 2}));
        // A workspace event that changes nothing.
        conn.send(json!({"event": "workspace-changed", "workspace": workspace("1", "1", 1), "changed": []}));
        conn.send(json!({"event": "done", "seq": 9, "snapshot": false, "time_ms": 3}));
        // A real change.
        conn.send(json!({"event": "workspace-changed", "workspace": workspace("2", "web", 3), "changed": ["label", "windows"]}));
        conn.send(json!({"event": "done", "seq": 10, "snapshot": false, "time_ms": 4}));
    });
    let outcome = run(&with_socket(&path, &["watch", "workspaces"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 0, "the stream ended: {outcome:?}");
    let lines: Vec<Value> = outcome
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{}", outcome.stdout);
    let ids = |line: &Value| -> Vec<String> {
        line["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|workspace| workspace["label"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids(&lines[0]), ["1", "2"], "in number order");
    assert_eq!(ids(&lines[1]), ["1", "web"]);
    assert_eq!(lines[1]["workspaces"][1]["windows"], 3);
}

#[test]
fn event_stream_passes_events_through_and_ends_with_the_stream() {
    let (path, server) = serve("events", |conn| {
        conn.hello();
        subscribed(conn, json!(["windows", "focus"]));
        conn.send(json!({"event": "windows-snapshot", "windows": [window("a", "kitty")]}));
        conn.send(json!({"event": "done", "seq": 7, "snapshot": true, "time_ms": 1}));
        conn.send(json!({"event": "hologram", "x": 1}));
        conn.send(json!({"event": "focus-changed", "focus": {"window": "a"}}));
        conn.send(json!({"event": "done", "seq": 8, "snapshot": false, "time_ms": 2}));
    });
    let outcome = run(&with_socket(&path, &["--json", "event-stream", "windows", "focus"]));
    server.join().unwrap();
    assert_eq!(outcome.code, 0, "{outcome:?}");
    let lines: Vec<Value> = outcome
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(
        lines[2],
        json!({"event": "hologram", "x": 1}),
        "unknown events are kept"
    );
    assert_eq!(
        lines[3]["focus"],
        json!({"window": "a"}),
        "as Skarn sent it, not refilled with defaults"
    );

    let (path, server) = serve("events-human", |conn| {
        conn.hello();
        let request = conn.answer(json!({"topics": [], "seq": 1}));
        assert_eq!(request["params"], json!({"snapshot": false}));
        conn.send(json!({"event": "window-opened", "window": window("a", "kitty")}));
        conn.send(json!({"event": "done", "seq": 2, "snapshot": false, "time_ms": 2}));
    });
    let outcome = run(&with_socket(&path, &["event-stream", "--no-snapshot"]));
    server.join().unwrap();
    assert_eq!(outcome.stdout, "Window opened: a \"kitty\" on workspace 1\n");
}

#[test]
fn bind_prints_one_line_per_trigger() {
    let (path, server) = serve("bind", |conn| {
        conn.hello();
        let request = conn.answer(json!({"bind": {"id": "client:1", "chord": "Super+F9", "source": "client"}}));
        assert_eq!(request["method"], "register-bind");
        assert_eq!(request["params"]["chord"], "Super+F9");
        assert_eq!(request["params"]["on"], "both");
        conn.send(json!({"event": "bind-triggered", "id": "client:1", "state": "press"}));
        conn.send(json!({"event": "bind-triggered", "id": "config:Super+Q", "state": "press"}));
        conn.send(json!({"event": "bind-triggered", "id": "client:1", "state": "release"}));
    });
    let outcome = run(&with_socket(&path, &["bind", "Super+F9", "--both"]));
    server.join().unwrap();
    assert_eq!(
        (outcome.code, outcome.stdout.as_str()),
        (0, "Super+F9 press\nSuper+F9 release\n")
    );
}

#[test]
fn the_cargo_runner_does_not_build_the_portal_for_msg() {
    let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/cargo-runner.sh");
    let output = Process::new("sh")
        .arg(&runner)
        .args(["/bin/echo", "msg", "x"])
        .env("CARGO", "false")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"msg x\n");

    // The same with a binary called skarn, where the runner would build the helpers first.
    let dir = temp_dir("runner");
    let skarn = dir.join("skarn");
    std::os::unix::fs::symlink("/bin/echo", &skarn).unwrap();
    let run = |args: &[&str]| {
        Process::new("sh")
            .arg(&runner)
            .arg(&skarn)
            .args(args)
            .env("CARGO", "false")
            .env("CARGO_MANIFEST_DIR", &dir)
            .output()
            .unwrap()
    };
    let output = run(&["msg", "windows"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"msg windows\n");
    // A session start does call cargo, whose failure (`false`) stops it.
    let output = run(&[]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
}
