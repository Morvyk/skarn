//! The IPC end to end (04 §4.7, "IPC"): IPC-1…IPC-8 are S1.TEST.8's (contract A32), IPC-9 is
//! S1.IPC.14's. Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32). A
//! scenario that needs the event stream calls `s.ipc().require_events()?` (it skips with
//! `SKIP: ipc` on a Skarn without one, A25).

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use skarn_e2e::session::Client;
use skarn_e2e::*;
use skarn_ipc::model::{IconSourceKind, Power};

/// A connection to the IPC spoken line by line, for what the harness's client hides: the exact
/// order of a snapshot, and a reader that stops reading.
struct RawConn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl RawConn {
    fn connect(path: &Path) -> RawConn {
        let stream = UnixStream::connect(path).unwrap_or_else(|err| panic!("cannot connect to the IPC: {err}"));
        RawConn {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
        }
    }

    fn send(&mut self, request: Value) {
        let mut line = request.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).unwrap();
    }

    /// The next line as JSON; `None` once Skarn closed the connection. Panics after `timeout`.
    fn next(&mut self, timeout: Duration) -> Option<Value> {
        self.reader.get_ref().set_read_timeout(Some(timeout)).unwrap();
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap_or_else(|err| panic!("not JSON ({err}): {line}"))),
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                panic!("no line from the IPC within {timeout:?}")
            }
            // A connection Skarn closed with unread input may be reset rather than ended.
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => None,
            Err(err) => panic!("cannot read the IPC: {err}"),
        }
    }

    /// Subscribes (`topics`: null for the default set) with the snapshot; returns the reply's `ok`
    /// and the snapshot's events up to its `done`.
    fn subscribe(&mut self, topics: Value) -> (Value, Vec<Value>) {
        let mut params = json!({ "snapshot": true });
        if !topics.is_null() {
            params["topics"] = topics;
        }
        self.send(json!({ "id": 1, "method": "subscribe", "params": params }));
        let reply = self.next(PATIENCE).expect("the IPC closed the connection");
        let ok = reply
            .get("ok")
            .unwrap_or_else(|| panic!("subscribe failed: {reply}"))
            .clone();
        let mut events = Vec::new();
        loop {
            let event = self
                .next(PATIENCE)
                .expect("the IPC closed the connection during the snapshot");
            let done = event["event"] == "done";
            events.push(event);
            if done {
                return (ok, events);
            }
        }
    }
}

/// The event names of `events`.
fn names(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["event"].as_str().unwrap_or("?")).collect()
}

/// The batch `events[index]` belongs to: from after the previous `done` to its own `done`.
fn batch_of(events: &[Value], index: usize) -> &[Value] {
    let start = events[..index]
        .iter()
        .rposition(|e| e["event"] == "done")
        .map_or(0, |i| i + 1);
    let end = events[index..]
        .iter()
        .position(|e| e["event"] == "done")
        .map(|i| index + i)
        .unwrap_or_else(|| panic!("the batch of {} has no done yet", events[index]));
    &events[start..=end]
}

/// Waits for an event matching `pred` after `mark`, and for the `done` of its batch; its index
/// among all events.
fn wait_index(s: &Session, mark: usize, what: &str, pred: impl Fn(&Value) -> bool) -> usize {
    s.ipc().wait_for_after(mark, &pred, PATIENCE);
    let index = mark + s.ipc().events()[mark..].iter().position(&pred).unwrap();
    wait_until(&format!("the done after {what}"), PATIENCE, || {
        s.ipc().events()[index..]
            .iter()
            .any(|e| e["event"] == "done")
            .then_some(())
    });
    index
}

/// The RQ-IPC-6 fields (02 §7.1): what the port reads from every window.
const WINDOW_FIELDS: &[&str] = &[
    "id",
    "created_seq",
    "app_id",
    "title",
    "pid",
    "xwayland",
    "workspace",
    "output",
    "geometry",
    "focused",
    "urgent",
    "fullscreen",
    "maximized",
    "minimized",
    "focus_seq",
    "icon",
];

scenario! {
    /// IPC-1: a subscription with two windows open starts with the snapshot in order (outputs,
    /// workspaces, windows, focus, `done {snapshot: true}`), and every window carries the fields
    /// the port reads (RQ-IPC-6).
    fn ipc1_snapshot_order_and_window_fields() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.ipc().require_events()?;
        let first = s.solid_window("first", [255, 0, 0]);
        s.wait_window(|w| w.app_id == "first" && w.visible);
        let second = s.solid_window("second", [0, 0, 255]);
        s.wait_window(|w| w.app_id == "second" && w.visible && w.focused);

        let mut conn = RawConn::connect(s.ipc().path());
        let (ok, events) = conn.subscribe(json!(["windows", "workspaces", "outputs", "focus"]));
        assert_eq!(
            names(&events),
            ["outputs-snapshot", "workspaces-snapshot", "windows-snapshot", "focus-changed", "done"],
            "{events:?}"
        );
        let done = &events[4];
        assert_eq!(done["snapshot"], true, "{done}");
        assert_eq!(done["seq"], ok["seq"], "the snapshot's done names the reply's seq: {ok} {done}");

        let outputs: Vec<&str> = events[0]["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["name"].as_str().unwrap())
            .collect();
        assert_eq!(outputs, ["HEADLESS-1"]);
        let workspaces: Vec<&Value> = events[1]["workspaces"].as_array().unwrap().iter().map(|w| &w["id"]).collect();
        let windows = events[2]["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 2, "{windows:?}");
        for window in windows {
            for field in WINDOW_FIELDS {
                assert!(window.get(*field).is_some(), "a window has no {field}: {window}");
            }
            // Every reference resolves inside the snapshot.
            assert!(workspaces.contains(&&window["workspace"]), "{window}");
            assert!(outputs.contains(&window["output"].as_str().unwrap()), "{window}");
            for field in ["x", "y", "width", "height"] {
                assert!(window["geometry"][field].is_i64(), "{window}");
            }
            assert!(window["icon"]["source"].is_string(), "{window}");
        }
        // Listed in created order, with the clients' pids; the focus is the newer one's.
        assert_eq!(windows[0]["app_id"], "first");
        assert_eq!(windows[1]["app_id"], "second");
        assert!(windows[0]["created_seq"].as_u64() < windows[1]["created_seq"].as_u64());
        assert_eq!(windows[0]["pid"], json!(first.pid()));
        assert_eq!(windows[1]["pid"], json!(second.pid()));
        assert_eq!(windows[0]["xwayland"], false);
        assert_eq!((windows[0]["focused"].as_bool(), windows[1]["focused"].as_bool()), (Some(false), Some(true)));
        assert!(windows[1]["focus_seq"].as_u64() > windows[0]["focus_seq"].as_u64());
        let focus = &events[3]["focus"];
        assert_eq!(focus["window"], windows[1]["id"], "{focus}");
        assert_eq!(focus["output"], "HEADLESS-1");
        assert_eq!(focus["workspace"], "1");
        Ok(())
    }
}

scenario! {
    /// IPC-2: opening, retitling, closing and focusing each come as events in the batch of the
    /// loop turn that made them, each batch closed by `done`; `created_seq` increases.
    fn ipc2_deltas_come_in_their_turns_batch() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.ipc().require_events()?;

        // Opened: `window-opened`, and the focus moving to it in the same batch.
        let mark = s.ipc().mark();
        let mut a = s.solid_window("delta-a", [255, 0, 0]);
        let opened = wait_index(&s, mark, "window-opened", |e| {
            e["event"] == "window-opened" && e["window"]["app_id"] == "delta-a"
        });
        let events = s.ipc().events();
        let a_window = events[opened]["window"].clone();
        let a_id = a_window["id"].clone();
        let focused = wait_index(&s, mark, "focus-changed", |e| {
            e["event"] == "focus-changed" && e["focus"]["window"] == a_id
        });
        let events = s.ipc().events();
        assert_eq!(batch_of(&events, opened), batch_of(&events, focused), "the focus came in another batch");

        // Retitled: `window-changed` naming only the title.
        let mark = s.ipc().mark();
        a.send_line("title renamed");
        let changed = wait_index(&s, mark, "window-changed", |e| {
            e["event"] == "window-changed" && e["window"]["id"] == a_id
        });
        let events = s.ipc().events();
        assert_eq!(events[changed]["changed"], json!(["title"]), "{}", events[changed]);
        assert_eq!(events[changed]["window"]["title"], "renamed");
        assert_eq!(batch_of(&events, changed).last().unwrap()["snapshot"], false);

        // A second window: a larger created_seq, and it takes the focus.
        let mark = s.ipc().mark();
        let mut b = s.solid_window("delta-b", [0, 255, 0]);
        let opened_b = wait_index(&s, mark, "window-opened", |e| {
            e["event"] == "window-opened" && e["window"]["app_id"] == "delta-b"
        });
        let events = s.ipc().events();
        let b_window = events[opened_b]["window"].clone();
        assert!(
            b_window["created_seq"].as_u64() > a_window["created_seq"].as_u64(),
            "created_seq does not increase: {a_window} then {b_window}"
        );
        let b_focused = wait_index(&s, mark, "focus-changed", |e| {
            e["event"] == "focus-changed" && e["focus"]["window"] == b_window["id"]
        });
        let events = s.ipc().events();
        assert_eq!(batch_of(&events, opened_b), batch_of(&events, b_focused));

        // Closed: `window-closed`, and the focus going back to the first, in one batch.
        let mark = s.ipc().mark();
        b.send_line("quit");
        let closed = wait_index(&s, mark, "window-closed", |e| {
            e["event"] == "window-closed" && e["id"] == b_window["id"]
        });
        let back = wait_index(&s, mark, "focus-changed", |e| {
            e["event"] == "focus-changed" && e["focus"]["window"] == a_id
        });
        let events = s.ipc().events();
        let batch = batch_of(&events, closed);
        assert_eq!(batch, batch_of(&events, back), "the focus came in another batch");
        // Within a batch the removal comes after the focus change that no longer names it.
        let order = names(batch);
        let pos = |name: &str| order.iter().position(|n| *n == name).unwrap();
        assert!(pos("focus-changed") < pos("window-closed"), "{order:?}");

        // Every batch since the start ended with a done of a larger seq.
        let seqs: Vec<u64> = events
            .iter()
            .filter(|e| e["event"] == "done")
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
        Ok(())
    }
}

scenario! {
    /// IPC-3: a window's IPC id is its ext-foreign-toplevel-list identifier (Wayland and X11).
    fn ipc3_window_ids_are_toplevel_identifiers() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().xwayland().start()?;
        let _a = s.solid_window("ident-a", [255, 0, 0]);
        let _b = s.solid_window("ident-b", [0, 255, 0]);
        let x11 = s.spawn(&["e2e-x11-window", "--class", "ident-x11", "--colour", "0000ff"]);
        x11.wait_json(|line| line["event"] == "mapped");
        s.wait_window(|w| w.app_id == "ident-a");
        s.wait_window(|w| w.app_id == "ident-b");
        s.wait_window(|w| w.app_id == "ident-x11" && w.xwayland);

        let windows = s.ipc().windows();
        let listed = probes::toplevels(&s);
        assert_eq!(listed.len(), windows.len(), "{listed:?}\n{windows:?}");
        for window in &windows {
            let entry = listed
                .iter()
                .find(|t| t["identifier"] == json!(window.id))
                .unwrap_or_else(|| panic!("no toplevel with the id of {window:?}: {listed:?}"));
            assert_eq!(entry["app_id"], json!(window.app_id));
            assert_eq!(entry["title"], json!(window.title));
        }
        Ok(())
    }
}

/// Finds a desktop entry the way the icon index does: `$XDG_DATA_DIRS` (default
/// `/usr/local/share:/usr/share`), `applications/<id>`.
fn find_desktop_entry(id: &str) -> Option<PathBuf> {
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.split(':')
        .map(|dir| Path::new(dir).join("applications").join(id))
        .find(|path| path.exists())
}

scenario! {
    /// IPC-4: icons from the three sources: a toplevel icon buffer (green) and an X11
    /// `_NET_WM_ICON` (blue) as PNGs of their pixels, and kitty's desktop entry.
    fn ipc4_window_icons() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().xwayland().start()?;
        let check_png = |path: &str, colour: Rgb| {
            let image = Image::load(Path::new(path)).unwrap_or_else(|err| panic!("{path}: {err}"));
            assert!(image.width >= 32 && image.height >= 32, "{path} is {}x{}", image.width, image.height);
            assert!(image.all_near(colour, 2), "{path}: {}", image.describe());
        };

        let _green = s.solid_window_with("icon-green", [10, 20, 30], &["--icon-colour", "00ff00"]);
        let green = s.wait_window(|w| w.app_id == "icon-green" && w.icon.path.is_some());
        assert_eq!(green.icon.source, IconSourceKind::ToplevelBuffer, "{:?}", green.icon);
        check_png(green.icon.path.as_deref().unwrap(), Rgb(0, 255, 0));

        let x11 = s.spawn(&["e2e-x11-window", "--class", "icon-x11", "--icon-colour", "0000ff"]);
        x11.wait_json(|line| line["event"] == "mapped");
        let blue = s.wait_window(|w| w.app_id == "icon-x11" && w.icon.path.is_some());
        assert_eq!(blue.icon.source, IconSourceKind::X11, "{:?}", blue.icon);
        check_png(blue.icon.path.as_deref().unwrap(), Rgb(0, 0, 255));

        // kitty's own entry (the window only borrows its app id).
        if find_desktop_entry("kitty.desktop").is_none() {
            return Err(tools::skip("kitty.desktop not installed"));
        }
        let _kitty = s.solid_window("kitty", [40, 40, 40]);
        let kitty = s.wait_window(|w| w.app_id == "kitty" && w.icon.source != IconSourceKind::None);
        assert_eq!(kitty.icon.source, IconSourceKind::DesktopEntry, "{:?}", kitty.icon);
        assert_eq!(kitty.icon.desktop_id.as_deref(), Some("kitty.desktop"), "{:?}", kitty.icon);
        assert!(kitty.icon.name.is_some() || kitty.icon.file.is_some(), "{:?}", kitty.icon);
        assert!(kitty.icon.path.is_none(), "a desktop entry's icon has no pixels of its own: {:?}", kitty.icon);
        Ok(())
    }
}

/// The IPC's view of one output.
fn output(s: &Session, name: &str) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|o| o.name == name)
        .unwrap_or_else(|| panic!("no output {name}"))
}

scenario! {
    /// IPC-5: `cursor` follows a warp; `set-output-power` off blanks the output, an IPC `key`
    /// does not wake it (synthetic input is not user activity, A8) and a key on the (test-socket)
    /// keyboard does.
    fn ipc5_cursor_and_output_power() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let ipc = s.ipc();
        let _red = s.solid_window("lit", [255, 0, 0]);
        let window = s.wait_window(|w| w.app_id == "lit" && w.visible);

        ipc.action(json!({ "pointer-move": { "x": 500.0, "y": 300.0 } })).expect("pointer-move failed");
        let cursor = ipc.request("cursor", Value::Null).expect("cursor failed")["cursor"].clone();
        assert_eq!((cursor["x"].as_f64(), cursor["y"].as_f64()), (Some(500.0), Some(300.0)), "{cursor}");
        assert_eq!(cursor["output"], "HEADLESS-1");
        s.ctl().pointer_move(1200.0, 700.0);
        let cursor = ipc.request("cursor", Value::Null).expect("cursor failed")["cursor"].clone();
        assert_eq!((cursor["x"].as_f64(), cursor["y"].as_f64()), (Some(1200.0), Some(700.0)), "{cursor}");
        assert_eq!(cursor["window"], json!(window.id), "{cursor}");
        s.park_pointer();

        let inside = LogicalRect::new(window.geometry.x + 8, window.geometry.y + 8, 100, 100);
        ipc.action(json!({ "set-output-power": { "state": "off" } })).expect("set-output-power failed");
        // An output with a flip in flight goes dark once it completes.
        wait_until("the output to go dark", PATIENCE, || {
            (output(&s, "HEADLESS-1").power == Power::Off).then_some(())
        });
        s.wait_idle();
        let dark = s.readback("HEADLESS-1", Some(inside));
        assert!(dark.all_near(Rgb(0, 0, 0), 0), "a powered-off output shows: {}", dark.describe());

        ipc.action(json!({ "key": { "key": "a" } })).expect("key failed");
        ipc.action(json!({ "pointer-move": { "x": 600.0, "y": 400.0 } })).expect("pointer-move failed");
        ipc.request("sync", Value::Null).expect("sync failed");
        assert_eq!(
            output(&s, "HEADLESS-1").power,
            Power::Off,
            "IPC input woke the output"
        );

        s.ctl().tap("a");
        wait_until("the output to wake", PATIENCE, || {
            (output(&s, "HEADLESS-1").power == Power::On).then_some(())
        });
        s.park_pointer();
        s.wait_idle();
        let lit = s.readback("HEADLESS-1", Some(inside));
        assert!(lit.all_near(Rgb(255, 0, 0), 0), "{}", lit.describe());
        Ok(())
    }
}

/// Runs `skarn msg <args>` in the session to completion: its exit code and output.
fn msg(s: &Session, args: &[&str]) -> (i32, String) {
    let skarn = s.skarn_path().to_str().expect("the Skarn path is not UTF-8").to_owned();
    let mut argv = vec![skarn.as_str(), "msg"];
    argv.extend_from_slice(args);
    let mut client = s.spawn(&argv);
    let status = client
        .wait_exit(PATIENCE)
        .unwrap_or_else(|| panic!("skarn msg {} did not finish:\n{}", args.join(" "), client.log()));
    (status.code().expect("skarn msg was killed"), client.log())
}

scenario! {
    /// IPC-6: `skarn msg`: `request` prints the reply's `ok` object and exits 0, 1 on an error
    /// reply, 3 when it cannot connect; `event-stream` exits 0 when Skarn exits.
    fn ipc6_skarn_msg() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;

        let (code, out) = msg(&s, &["--json", "request", r#"{"method":"version"}"#]);
        assert_eq!(code, 0, "{out}");
        let printed = skarn_e2e::session::json_lines(&out);
        assert_eq!(printed.len(), 1, "{out}");
        assert_eq!(printed[0], s.ipc().request("version", Value::Null).unwrap(), "not the ok object: {out}");

        let (code, out) = msg(
            &s,
            &["--json", "request", r#"{"method":"window","params":{"id":"no-such-window-id"}}"#],
        );
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("no-such-window"), "the error's code is not printed: {out}");

        let nowhere = s.dirs().run.join("nowhere.sock");
        let (code, out) = msg(
            &s,
            &["--socket", nowhere.to_str().unwrap(), "--json", "request", r#"{"method":"version"}"#],
        );
        assert_eq!(code, 3, "{out}");

        let skarn = s.skarn_path().to_str().unwrap().to_owned();
        let mut stream = s.spawn(&[&skarn, "msg", "--json", "event-stream"]);
        stream.wait_json(|line| line["event"] == "done" && line["snapshot"] == true);
        // The reply may never come: Skarn is gone by then.
        let _ = s.ipc().action(json!("exit"));
        let status = stream
            .wait_exit(PATIENCE)
            .unwrap_or_else(|| panic!("event-stream did not exit:\n{}", stream.log()));
        assert_eq!(status.code(), Some(0), "{}", stream.log());
        assert!(s.wait_skarn_exit(PATIENCE).is_some(), "Skarn did not exit");
        Ok(())
    }
}

/// What a bubblewrap sandbox needs to run `skarn msg` against the session: the system, the Skarn
/// binary's directory and the session's runtime directory; `extra` goes before the command.
fn bwrap_argv(s: &Session, extra: &[String]) -> Vec<String> {
    let skarn = s.skarn_path().to_str().unwrap().to_owned();
    let skarn_dir = s.skarn_path().parent().unwrap().to_str().unwrap().to_owned();
    let run = s.dirs().run.to_str().unwrap().to_owned();
    let mut argv: Vec<String> = [
        "bwrap",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/etc",
        "/etc",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/bin",
        "/sbin",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    argv.extend(["--ro-bind".into(), skarn_dir.clone(), skarn_dir]);
    argv.extend(["--bind".into(), run.clone(), run]);
    argv.extend(extra.iter().cloned());
    argv.extend(["--".into(), skarn, "msg".into(), "--json".into(), "request".into()]);
    argv.push(r#"{"method":"version"}"#.into());
    argv
}

/// Runs `argv` in the session to completion: its exit code and output.
fn run_argv(s: &Session, argv: &[String]) -> (Option<i32>, String) {
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let mut client: Client = s.spawn(&argv);
    let status = client
        .wait_exit(PATIENCE)
        .unwrap_or_else(|| panic!("{} did not finish:\n{}", argv[0], client.log()));
    (status.code(), client.log())
}

scenario! {
    /// IPC-7: a peer in another mount namespace with a Flatpak marker (`/.flatpak-info`) is
    /// refused with `sandboxed`; the same peer without the marker is admitted (02 §12.2).
    fn ipc7_sandboxed_peer_is_refused() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("bwrap")?;
        let s = SessionBuilder::new().start()?;

        // Without the marker: a private mount namespace alone is still the host.
        let (code, out) = run_argv(&s, &bwrap_argv(&s, &[]));
        if code != Some(0) && out.contains("bwrap:") {
            return Err(tools::skip(format!("bwrap cannot make a sandbox here: {}", out.trim())));
        }
        assert_eq!(code, Some(0), "a host peer in a private mount namespace was refused: {out}");

        let info = s.dirs().path().join("flatpak-info");
        std::fs::write(&info, "[Application]\nname=org.example.Sandboxed\n\n[Instance]\ninstance-id=42\n").unwrap();
        let marker = ["--ro-bind".to_owned(), info.to_str().unwrap().to_owned(), "/.flatpak-info".to_owned()];
        let (code, out) = run_argv(&s, &bwrap_argv(&s, &marker));
        assert_eq!(code, Some(3), "a sandboxed peer was not refused: {out}");
        assert!(out.contains("sandboxed"), "{out}");
        s.wait_log("org.example.Sandboxed");
        // Skarn serves everyone else as before.
        s.ipc().request("version", Value::Null).expect("the harness's own connection failed");
        Ok(())
    }
}

scenario! {
    /// IPC-8: a subscriber that stops reading has its state deltas coalesced (it gets the final
    /// state when it reads again) and is closed only after 30 s without progress, while Skarn
    /// keeps rendering.
    fn ipc8_slow_subscriber() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        s.ipc().require_events()?;
        let mut window = s.solid_window("chatty", [255, 0, 0]);
        let id = s.wait_window(|w| w.app_id == "chatty" && w.visible).id;

        // Two subscribers that stop reading after their snapshots: one reads again later, one
        // never does.
        let mut late = RawConn::connect(s.ipc().path());
        late.subscribe(Value::Null);
        let mut stalled = RawConn::connect(s.ipc().path());
        stalled.subscribe(Value::Null);

        // Far more deltas than the socket buffers and the 256 KiB soft limit hold: one title
        // change a loop turn.
        const TITLES: usize = 2500;
        for n in 0..TITLES {
            window.send_line(&format!("title chatty title number {n:05} {}", "x".repeat(200)));
            if n % 4 == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let last_title = format!("chatty title number {:05} {}", TITLES - 1, "x".repeat(200));
        s.wait_window(|w| w.id == id && w.title == last_title);
        let flooded = Instant::now();

        // Skarn keeps rendering while its subscribers stall.
        s.park_pointer();
        s.wait_idle();
        let before = s.ctl().frame_counters("HEADLESS-1");
        window.send_line("colour 0000ff");
        s.wait_idle();
        let after = s.ctl().frame_counters("HEADLESS-1");
        assert!(after.rendered > before.rendered, "{before:?} → {after:?}");

        // The late reader gets fewer title deltas than there were changes, ending with the
        // final title.
        let mut changes = 0;
        let mut final_title = None;
        let deadline = Instant::now() + PATIENCE;
        while final_title.as_deref() != Some(last_title.as_str()) {
            assert!(Instant::now() < deadline, "the late reader never got the final title");
            let event = late.next(PATIENCE).expect("Skarn closed the late reader");
            if event["event"] == "window-changed" && event["window"]["id"] == json!(id) {
                changes += 1;
                final_title = event["window"]["title"].as_str().map(str::to_owned);
            }
        }
        assert!(changes < TITLES / 2, "{changes} title deltas for {TITLES} changes: nothing was coalesced");
        late.send(json!({ "id": 2, "method": "version" }));
        let reply = loop {
            let line = late.next(PATIENCE).expect("Skarn closed the late reader");
            if line.get("id") == Some(&json!(2)) {
                break line;
            }
        };
        assert!(reply.get("ok").is_some(), "{reply}");

        // The stalled reader is still open 25 s after its last byte could have been written…
        const CLOSING: &str = "closing an IPC connection that stopped reading";
        let open_until = flooded + Duration::from_secs(25);
        std::thread::sleep(open_until.saturating_duration_since(Instant::now()));
        assert!(!s.log().contains(CLOSING), "a stalled reader was closed early");
        // …and closed within the next stall check after 30 s.
        wait_until("the stalled reader to be closed", Duration::from_secs(20), || {
            s.log().contains(CLOSING).then_some(())
        });
        let closed_after = flooded.elapsed();
        assert!(closed_after >= Duration::from_secs(25), "{closed_after:?}");
        // What it had not read is still there, then the end.
        while stalled.next(PATIENCE).is_some() {}
        // The late reader was not closed.
        late.send(json!({ "id": 3, "method": "version" }));
        let reply = loop {
            let line = late.next(PATIENCE).expect("Skarn closed the late reader");
            if line.get("id") == Some(&json!(3)) {
                break line;
            }
        };
        assert!(reply.get("ok").is_some(), "{reply}");
        Ok(())
    }
}

/// Whether an IPC input action was refused by the input gate.
fn input_blocked(result: Result<Value, skarn_ipc::ClientError>) -> bool {
    matches!(result, Err(skarn_ipc::ClientError::Server(body)) if body.code == skarn_ipc::ErrorCode::InputBlocked)
}

/// The keys `client` (a solid window or a lock probe) reported, as `(evdev code, state)`.
fn reported_keys(client: &Client) -> Vec<(u64, String)> {
    client
        .json_lines()
        .into_iter()
        .filter(|line| line["event"] == "key")
        .map(|line| {
            (
                line["key"].as_u64().unwrap_or_default(),
                line["state"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

scenario! {
    /// IPC-9 (S1.IPC.14): the input gate end to end. While the screenshot editor is up and while
    /// `e2e-probe lock` holds the session, IPC `key` and `type` answer `input-blocked` and reach
    /// nobody; keys on the test-socket keyboard, which is the headless seat's physical keyboard
    /// (contract A9), still reach the editor (Escape closes it) and the lock surface.
    fn ipc9_the_input_gate() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let ipc = s.require_ipc()?;
        let red = s.solid_window_with("gate", [255, 0, 0], &["--size", "600x400"]);
        let window = s.wait_window(|w| w.app_id == "gate" && w.visible && w.focused);
        s.park_pointer();
        s.wait_idle();
        const KEY_A: u64 = 30;
        const KEY_B: u64 = 48;

        // The gate is open: an IPC key reaches the focused window.
        ipc.action(json!({ "key": { "key": "a" } })).expect("key failed");
        red.wait_json(|line| line["event"] == "key" && line["key"] == KEY_A && line["state"] == "released");
        let before = reported_keys(&red).len();

        // The screenshot editor: the screen outside the empty selection is dimmed.
        let g = window.geometry;
        let middle = LogicalRect::new(g.x + g.width / 2 - 4, g.y + g.height / 2 - 4, 8, 8);
        s.ctl().tap("Print");
        wait_until("the screenshot editor", PATIENCE, || {
            (!s.readback("HEADLESS-1", Some(middle)).all_near(Rgb(255, 0, 0), 8)).then_some(())
        });
        assert!(input_blocked(ipc.action(json!({ "key": { "key": "a" } }))), "key under the editor");
        assert!(input_blocked(ipc.action(json!({ "type": "hi" }))), "type under the editor");
        // The test-socket keyboard reaches the editor: Escape cancels it.
        s.ctl().tap("Escape");
        wait_until("the editor gone", PATIENCE, || {
            s.readback("HEADLESS-1", Some(middle)).all_near(Rgb(255, 0, 0), 1).then_some(())
        });

        // The lock.
        let mut lock = probes::spawn(&s, &["lock", "--colour", "2040c0"]);
        lock.wait_json(|line| line["event"] == "locked");
        assert!(input_blocked(ipc.action(json!({ "key": { "key": "a" } }))), "key while locked");
        assert!(input_blocked(ipc.action(json!({ "type": "hi" }))), "type while locked");
        // The test-socket keyboard reaches the lock surface.
        s.ctl().tap("b");
        lock.wait_json(|line| line["event"] == "key" && line["key"] == KEY_B && line["state"] == "released");
        let locked_keys = reported_keys(&lock);
        assert!(
            !locked_keys.iter().any(|(key, _)| *key == KEY_A),
            "an IPC key reached the lock surface: {locked_keys:?}"
        );
        lock.send_line("unlock");
        lock.wait_json(|line| line["event"] == "unlocked");

        // Nothing the IPC sent while the gate was closed reached the window either.
        ipc.request("sync", Value::Null).expect("sync failed");
        let during: Vec<_> = reported_keys(&red).into_iter().skip(before).collect();
        assert!(!during.iter().any(|(key, _)| *key == KEY_A), "an IPC key got through the gate: {during:?}");        Ok(())
    }
}
