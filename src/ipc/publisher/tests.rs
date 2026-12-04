//! The event stream against a fake world (02 §21.2 S1.IPC.5): random histories read by random
//! readers must leave every reader's [`Replica`] equal to the world at each `done`.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Value};
use skarn_ipc::{
    model::{
        Anchor, BindOn, ClipboardEntry, BindSource, BlurSource, DecorationMode, Effects, HdrInfo, IconSourceKind, KeyboardHolder, Mode,
        Peer, PidSource, Power, Rect, SandboxInfo, Size, VrrInfo, WindowIcon, X11Info,
    },
    Action, Replica,
};

use super::*;

/// A deterministic generator (xorshift64*), so a failing history can be replayed from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    /// True `percent` times in a hundred.
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// A connection's output as the tests see it: lines queued, not yet read.
#[derive(Debug, Default)]
struct Buffer {
    lines: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl Sink for Buffer {
    fn out_bytes(&self) -> usize {
        self.bytes
    }

    fn push(&mut self, line: Vec<u8>, _reply: bool, _now: Instant) {
        self.bytes += line.len();
        self.lines.push_back(line);
    }
}

impl Buffer {
    fn read(&mut self) -> Option<Value> {
        let line = self.lines.pop_front()?;
        self.bytes -= line.len();
        Some(serde_json::from_slice(&line).unwrap())
    }
}

/// The state of the world at a sequence number, per topic.
#[derive(Clone, Debug, PartialEq)]
struct Truth {
    windows: BTreeMap<String, Window>,
    workspaces: BTreeMap<String, Workspace>,
    outputs: BTreeMap<String, Output>,
    focus: Focus,
}

/// A small compositor: outputs, workspaces on them, windows on the workspaces, a focus.
struct World {
    outputs: Vec<Output>,
    unplugged: Vec<Output>,
    workspaces: Vec<Workspace>,
    windows: Vec<Window>,
    focus: Focus,
    serial: u64,
    /// Windows changed this turn; `None`: all of them are built again.
    dirty: Option<Vec<String>>,
    /// Padding that makes objects big enough for readers to fall behind.
    padding: String,
}

impl World {
    fn new() -> World {
        let output = |name: &str, x| Output {
            name: name.into(),
            logical: Rect {
                x,
                y: 0,
                width: 100,
                height: 100,
            },
            scale: 1.0,
            ..Output::default()
        };
        let workspace = |id: &str, output: &str| Workspace {
            id: id.into(),
            label: id.into(),
            output: Some(output.into()),
            ..Workspace::default()
        };
        World {
            outputs: vec![output("DP-1", 0), output("DP-2", 100), output("HDMI-A-1", 200)],
            unplugged: Vec::new(),
            workspaces: vec![
                workspace("1", "DP-1"),
                workspace("2", "DP-2"),
                workspace("3", "HDMI-A-1"),
            ],
            windows: Vec::new(),
            focus: Focus::default(),
            serial: 0,
            dirty: Some(Vec::new()),
            padding: "x".repeat(1500),
        }
    }

    fn truth(&self) -> Truth {
        Truth {
            windows: self.windows.iter().map(|w| (w.id.clone(), w.clone())).collect(),
            workspaces: self.workspaces.iter().map(|w| (w.id.clone(), w.clone())).collect(),
            outputs: self.outputs.iter().map(|o| (o.name.clone(), o.clone())).collect(),
            focus: self.focus.clone(),
        }
    }

    fn touch(&mut self, id: &str) {
        if let Some(dirty) = &mut self.dirty {
            dirty.push(id.to_owned());
        }
    }

    fn structural(&mut self) {
        self.dirty = None;
    }

    /// One random change.
    fn step(&mut self, rng: &mut Rng, publisher: &mut Publisher) {
        match rng.below(12) {
            0 | 1 => {
                let ws = &self.workspaces[rng.below(self.workspaces.len())];
                self.serial += 1;
                let window = Window {
                    id: format!("w{}", self.serial),
                    created_seq: self.serial,
                    title: format!("new {}", self.padding),
                    workspace: Some(ws.id.clone()),
                    output: ws.output.clone(),
                    ..Window::default()
                };
                self.touch(&window.id);
                self.windows.push(window);
            }
            2 | 3 if !self.windows.is_empty() => {
                let index = rng.below(self.windows.len());
                self.windows[index].title = format!("{} {}", rng.next(), self.padding);
                let id = self.windows[index].id.clone();
                self.touch(&id);
            }
            4 if !self.windows.is_empty() => {
                let index = rng.below(self.windows.len());
                self.windows[index].geometry.x = rng.below(1000) as i32;
                let id = self.windows[index].id.clone();
                self.touch(&id);
            }
            5 if !self.windows.is_empty() => {
                let index = rng.below(self.windows.len());
                let ws = self.workspaces[rng.below(self.workspaces.len())].clone();
                self.windows[index].workspace = Some(ws.id.clone());
                self.windows[index].output = ws.output.clone();
                let id = self.windows[index].id.clone();
                self.touch(&id);
            }
            6 if !self.windows.is_empty() => {
                let window = self.windows.remove(rng.below(self.windows.len()));
                if self.focus.window.as_ref() == Some(&window.id) {
                    self.focus.window = None;
                }
                self.structural();
            }
            7 if self.outputs.len() > 1 => {
                // Unplugged: its workspaces go to the first output left.
                let output = self.outputs.remove(rng.below(self.outputs.len()));
                let to = self.outputs[0].name.clone();
                for ws in self
                    .workspaces
                    .iter_mut()
                    .filter(|ws| ws.output.as_ref() == Some(&output.name))
                {
                    ws.output = Some(to.clone());
                }
                for window in self
                    .windows
                    .iter_mut()
                    .filter(|w| w.output.as_ref() == Some(&output.name))
                {
                    window.output = Some(to.clone());
                }
                if self.focus.output.as_ref() == Some(&output.name) {
                    self.focus.output = Some(to);
                }
                self.unplugged.push(output);
                self.structural();
            }
            8 if !self.unplugged.is_empty() => {
                // The same monitor comes back, with the same name.
                let mut output = self.unplugged.remove(0);
                output.description = format!("back {}", rng.next());
                self.outputs.push(output);
            }
            9 => {
                self.serial += 1;
                let output = self.outputs[rng.below(self.outputs.len())].name.clone();
                self.workspaces.push(Workspace {
                    id: format!("special:{}", self.serial % 5),
                    label: "special".into(),
                    special: true,
                    output: Some(output),
                    ..Workspace::default()
                });
                // A name may exist already: keep one of each.
                let mut seen = Vec::new();
                self.workspaces.retain(|ws| {
                    let new = !seen.contains(&ws.id);
                    seen.push(ws.id.clone());
                    new
                });
            }
            10 if self.workspaces.len() > 1 => {
                // Removed; its windows go to the first workspace.
                let index = 1 + rng.below(self.workspaces.len() - 1);
                let gone = self.workspaces.remove(index);
                let first = self.workspaces[0].clone();
                for window in self
                    .windows
                    .iter_mut()
                    .filter(|w| w.workspace.as_ref() == Some(&gone.id))
                {
                    window.workspace = Some(first.id.clone());
                    window.output = first.output.clone();
                }
                if self.focus.workspace.as_ref() == Some(&gone.id) {
                    self.focus.workspace = Some(first.id.clone());
                }
                self.structural();
            }
            11 if !self.windows.is_empty() => {
                let window = &self.windows[rng.below(self.windows.len())];
                self.focus = Focus {
                    window: Some(window.id.clone()),
                    output: window.output.clone(),
                    workspace: window.workspace.clone(),
                    keyboard: KeyboardHolder::Window,
                    layer: None,
                };
            }
            _ => publisher.notify(&Event::Custom {
                name: format!("n{}", rng.next()),
                data: Value::Null,
                from: None,
            }),
        }
        for ws in &mut self.workspaces {
            ws.windows = 0;
        }
        for window in &self.windows {
            if let Some(ws) = self
                .workspaces
                .iter_mut()
                .find(|ws| window.workspace.as_ref() == Some(&ws.id))
            {
                ws.windows += 1;
            }
        }
    }

    /// What the host would build at the end of the turn.
    fn update(&mut self, rng: &mut Rng) -> Update {
        let windows = match self.dirty.replace(Vec::new()) {
            // Every window, also when a mark would have done (a full rebuild must work too).
            Some(_) | None if rng.chance(20) => Windows::All(self.windows.clone()),
            None => Windows::All(self.windows.clone()),
            Some(dirty) => Windows::Some(self.windows.iter().filter(|w| dirty.contains(&w.id)).cloned().collect()),
        };
        Update {
            windows: Some(windows),
            workspaces: Some(self.workspaces.clone()),
            outputs: Some(self.outputs.clone()),
            focus: Some(self.focus.clone()),
            ..Update::default()
        }
    }
}

/// Where an event may come in a batch (02 §10.3), and in a snapshot.
fn order(event: &str) -> (u8, u8) {
    match event {
        "outputs-snapshot" | "output-added" | "output-changed" => (1, 0),
        "workspaces-snapshot" | "workspace-created" | "workspace-changed" => (2, 0),
        "windows-snapshot" | "window-opened" | "window-changed" | "window-icon-changed" => (3, 0),
        "layers-snapshot" | "layer-added" | "layer-changed" => (4, 0),
        "binds-snapshot" | "bind-added" => (4, 1),
        "focus-changed" => (5, 0),
        "keyboard-changed" => (5, 1),
        "cursor-changed" => (5, 2),
        "config-changed" => (5, 3),
        "capture-changed" => (5, 4),
        "session-changed" => (5, 5),
        "input-devices-changed" => (5, 6),
        "window-closed" => (6, 0),
        "layer-removed" => (6, 1),
        "bind-removed" => (6, 2),
        "workspace-removed" => (6, 3),
        "output-removed" => (6, 4),
        "custom" | "bind-triggered" | "screenshot-taken" => (7, 0),
        "events-lost" => (7, 1),
        "done" => (8, 0),
        other => panic!("unexpected event {other}"),
    }
}

/// A subscriber reading at its own pace.
struct Reader {
    conn: ConnId,
    topics: TopicSet,
    replica: Replica,
    /// The furthest event of the batch being read (its order).
    at: (u8, u8),
    /// Turns it reads nothing for.
    stalled: usize,
    /// How fast it reads, in lines per turn when it reads.
    pace: usize,
    dones: usize,
    subscribed: bool,
}

impl Reader {
    fn new(conn: u64, topics: TopicSet, pace: usize) -> Reader {
        Reader {
            conn: ConnId(conn),
            topics,
            replica: Replica::new(),
            at: (0, 0),
            stalled: 0,
            pace,
            dones: 0,
            subscribed: false,
        }
    }

    /// Reads what its pace allows and checks each line.
    fn read(&mut self, buffer: &mut Buffer, rng: &mut Rng, history: &BTreeMap<u64, Truth>) {
        if self.stalled > 0 {
            self.stalled -= 1;
            return;
        }
        if rng.chance(5) {
            self.stalled = rng.below(40);
        }
        for _ in 0..self.pace {
            let Some(line) = buffer.read() else {
                return;
            };
            if line.get("event").is_none() {
                // The subscribe reply.
                assert!(line["ok"]["seq"].is_u64(), "{line}");
                self.subscribed = true;
                continue;
            }
            self.check(line, history);
        }
    }

    fn check(&mut self, line: Value, history: &BTreeMap<u64, Truth>) {
        let name = line["event"].as_str().unwrap().to_owned();
        let at = order(&name);
        assert!(at >= self.at, "{name} after an event of order {:?}", self.at);
        self.at = at;
        let event: Event = serde_json::from_value(line.clone()).unwrap();
        // Never the removal of an object the client has not seen.
        match &event {
            Event::WindowClosed { id } => assert!(self.replica.windows.contains_key(id), "closed unseen {id}"),
            Event::WorkspaceRemoved { id } => assert!(self.replica.workspaces.contains_key(id), "removed unseen {id}"),
            Event::OutputRemoved { name } => assert!(self.replica.outputs.contains_key(name), "removed unseen {name}"),
            _ => {}
        }
        if let Some(topic) = event.topic() {
            assert!(self.topics.contains(topic), "{name} is not of {:?}", self.topics);
        }
        self.replica.apply(&event);
        if let Event::Done { seq, .. } = event {
            self.at = (0, 0);
            self.dones += 1;
            self.compare(&history[&seq], seq);
        }
    }

    /// At `done`, the replica is the world as of `seq`, and every reference resolves.
    fn compare(&self, truth: &Truth, seq: u64) {
        let replica = &self.replica;
        if self.topics.contains(Topic::Windows) {
            assert_eq!(replica.windows, truth.windows, "windows at {seq}");
        }
        if self.topics.contains(Topic::Workspaces) {
            assert_eq!(replica.workspaces, truth.workspaces, "workspaces at {seq}");
        }
        if self.topics.contains(Topic::Outputs) {
            assert_eq!(replica.outputs, truth.outputs, "outputs at {seq}");
        }
        if self.topics.contains(Topic::Focus) {
            assert_eq!(replica.focus.as_ref(), Some(&truth.focus), "focus at {seq}");
        }
        let outputs = self.topics.contains(Topic::Outputs);
        let workspaces = self.topics.contains(Topic::Workspaces);
        for window in replica.windows.values() {
            if workspaces {
                let ws = window.workspace.as_ref().unwrap();
                assert!(replica.workspaces.contains_key(ws), "{} names {ws}", window.id);
            }
            if outputs {
                let output = window.output.as_ref().unwrap();
                assert!(replica.outputs.contains_key(output), "{} names {output}", window.id);
            }
        }
        if outputs {
            for ws in replica.workspaces.values() {
                assert!(
                    replica.outputs.contains_key(ws.output.as_ref().unwrap()),
                    "{} dangles",
                    ws.id
                );
            }
        }
        if let Some(focus) = &replica.focus {
            if let Some(window) = focus.window.as_ref().filter(|_| self.topics.contains(Topic::Windows)) {
                assert!(replica.windows.contains_key(window), "focus names {window}");
            }
        }
    }
}

/// The end of a turn, as `server::publish` does it.
fn end_turn(publisher: &mut Publisher, update: Update, sinks: &mut BTreeMap<ConnId, Buffer>, now: Instant) {
    if let Some(batch) = publisher.apply(update, now, 7) {
        publisher.fan_out(&batch, sinks, now);
    }
    publisher.answer_subscribes(sinks, now, 7);
    publisher.flush_drained(sinks, now, 7);
}

fn run_history(seed: u64, turns: usize) {
    let mut rng = Rng(seed);
    let mut world = World::new();
    let mut publisher = Publisher::default();
    let mut sinks: BTreeMap<ConnId, Buffer> = BTreeMap::new();
    let all: TopicSet = [
        Topic::Windows,
        Topic::Workspaces,
        Topic::Outputs,
        Topic::Focus,
        Topic::Custom,
    ]
    .into_iter()
    .collect();
    let mut readers = vec![
        Reader::new(1, all, 400),
        Reader::new(2, [Topic::Windows, Topic::Outputs].into_iter().collect(), 30),
        Reader::new(
            3,
            [Topic::Workspaces, Topic::Focus, Topic::Custom].into_iter().collect(),
            5,
        ),
    ];
    let joins = [0, rng.below(turns / 2), rng.below(turns)];
    let mut history = BTreeMap::new();
    history.insert(0, world.truth());
    let mut pending_seen = false;
    for turn in 0..turns {
        let now = Instant::now();
        for (reader, join) in readers.iter().zip(joins) {
            if turn == join {
                sinks.insert(reader.conn, Buffer::default());
                publisher.subscribe(reader.conn, Some(RequestId::Number(1)), reader.topics, true);
            }
        }
        for _ in 0..rng.below(6) {
            world.step(&mut rng, &mut publisher);
        }
        let update = world.update(&mut rng);
        end_turn(&mut publisher, update, &mut sinks, now);
        assert_eq!(publisher.model().windows, world.windows, "the model follows the world");
        history.insert(publisher.seq(), world.truth());
        pending_seen |= readers.iter().any(|reader| publisher.in_pending(reader.conn));
        for reader in &mut readers {
            if let Some(buffer) = sinks.get_mut(&reader.conn) {
                reader.read(buffer, &mut rng, &history);
            }
        }
    }
    // Everyone catches up in the end.
    for _ in 0..200 {
        end_turn(&mut publisher, Update::default(), &mut sinks, Instant::now());
        for reader in &mut readers {
            reader.stalled = 0;
            if let Some(buffer) = sinks.get_mut(&reader.conn) {
                while let Some(line) = buffer.read() {
                    if line.get("event").is_some() {
                        reader.check(line, &history);
                    }
                }
            }
        }
    }
    for reader in &readers {
        assert!(
            reader.subscribed && reader.dones > 0,
            "reader {} got nothing",
            reader.conn
        );
        assert!(!publisher.in_pending(reader.conn));
    }
    let last = publisher.seq();
    for reader in &readers {
        reader.compare(&history[&last], last);
    }
    assert!(
        pending_seen,
        "seed {seed}: no reader fell behind; the test is too gentle"
    );
}

#[test]
fn replicas_equal_the_world_after_every_done() {
    for seed in [1, 2, 3, 0xdead_beef, 0x5eed_5eed_5eed] {
        run_history(seed, 600);
    }
}

#[test]
fn a_topic_is_kept_only_while_someone_follows_it() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Windows.into(), true);
    assert_eq!(publisher.uninstalled(), Topic::Windows.into());
    let window = Window {
        id: "a".into(),
        created_seq: 1,
        ..Window::default()
    };
    let update = Update {
        windows: Some(Windows::All(vec![window.clone()])),
        ..Update::default()
    };
    end_turn(&mut publisher, update, &mut sinks, now);
    // The first subscriber's topic is taken whole: a snapshot, no deltas.
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    assert_eq!(
        buffer.read().unwrap(),
        json!({"id": null, "ok": {"topics": ["windows"], "seq": 0}})
    );
    assert_eq!(buffer.read().unwrap()["event"], "windows-snapshot");
    assert_eq!(
        buffer.read().unwrap(),
        json!({"event": "done", "seq": 0, "snapshot": true, "time_ms": 7})
    );
    assert!(buffer.read().is_none());
    assert_eq!(publisher.uninstalled(), TopicSet::NONE);

    // Subscribing again to it: the reply and `done`, no second snapshot.
    publisher.subscribe(ConnId(1), None, Topic::Windows.into(), true);
    end_turn(&mut publisher, Update::default(), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    assert!(buffer.read().unwrap().get("ok").is_some());
    assert_eq!(buffer.read().unwrap()["snapshot"], true);
    assert!(buffer.read().is_none());

    assert_eq!(publisher.unsubscribe(ConnId(1), Topic::Windows.into()), TopicSet::NONE);
    assert!(publisher.model().windows.is_empty(), "nobody follows the windows");
    assert_eq!(publisher.wanted(), TopicSet::NONE);
    publisher.remove(ConnId(1));
    assert!(publisher.idle());
}

#[test]
fn notifications_that_overflow_the_fifo_are_counted_exactly() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Custom.into(), false);
    end_turn(&mut publisher, Update::default(), &mut sinks, now);
    // The reader stops reading with a full socket.
    sinks
        .get_mut(&ConnId(1))
        .unwrap()
        .push(vec![b' '; EVENT_SOFT_LIMIT], false, now);
    let sent = TRANSIENT_FIFO + 44;
    for turn in 0..sent {
        publisher.notify(&Event::Custom {
            name: format!("{turn}"),
            data: Value::Null,
            from: None,
        });
        end_turn(&mut publisher, Update::default(), &mut sinks, now);
    }
    assert!(publisher.in_pending(ConnId(1)));
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    buffer.lines.retain(|line| line.len() < EVENT_SOFT_LIMIT);
    buffer.bytes = buffer.lines.iter().map(Vec::len).sum();
    let _reply = buffer.read().unwrap();
    assert!(buffer.read().is_none(), "nothing was written while it was behind");
    end_turn(&mut publisher, Update::default(), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let lines: Vec<Value> = std::iter::from_fn(|| buffer.read()).collect();
    assert_eq!(lines.len(), TRANSIENT_FIFO + 2, "the FIFO, events-lost and done");
    assert_eq!(lines[0]["name"], "44", "the oldest went");
    assert_eq!(lines[TRANSIENT_FIFO - 1]["name"], format!("{}", sent - 1));
    assert_eq!(lines[TRANSIENT_FIFO], json!({"event": "events-lost", "count": 44}));
    assert_eq!(lines[TRANSIENT_FIFO + 1]["seq"], publisher.seq());
    assert!(!publisher.in_pending(ConnId(1)));
}

#[test]
fn pending_entries_follow_the_table() {
    let window = |id: &str| Window {
        id: id.into(),
        created_seq: 1,
        ..Window::default()
    };
    let output = |name: &str, x: i32| Output {
        name: name.into(),
        logical: Rect { x, ..Rect::default() },
        ..Output::default()
    };
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    let topics: TopicSet = [Topic::Windows, Topic::Outputs].into_iter().collect();
    publisher.subscribe(ConnId(1), None, topics, true);
    let update = |windows: Vec<Window>, outputs: Vec<Output>| Update {
        windows: Some(Windows::All(windows)),
        outputs: Some(outputs),
        ..Update::default()
    };
    end_turn(
        &mut publisher,
        update(vec![window("seen")], vec![output("DP-1", 0)]),
        &mut sinks,
        now,
    );
    let mut replica = Replica::new();
    let drain = |sinks: &mut BTreeMap<ConnId, Buffer>, replica: &mut Replica| -> Vec<String> {
        let buffer = sinks.get_mut(&ConnId(1)).unwrap();
        let mut names = Vec::new();
        while let Some(line) = buffer.read() {
            if line.get("event").is_some() {
                replica.apply(&serde_json::from_value(line.clone()).unwrap());
                names.push(line["event"].as_str().unwrap().to_owned());
            }
        }
        names
    };
    drain(&mut sinks, &mut replica);
    sinks
        .get_mut(&ConnId(1))
        .unwrap()
        .push(vec![b' '; EVENT_SOFT_LIMIT], false, now);

    // Behind: a window opened and closed (never seen: nothing), one seen and closed (its
    // removal), an output removed and back (sent whole), then removed again (its removal).
    end_turn(
        &mut publisher,
        update(vec![window("seen"), window("brief")], vec![]),
        &mut sinks,
        now,
    );
    end_turn(&mut publisher, update(vec![], vec![output("DP-1", 5)]), &mut sinks, now);
    assert!(publisher.in_pending(ConnId(1)));
    end_turn(&mut publisher, update(vec![], vec![]), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    buffer.lines.retain(|line| line.len() < EVENT_SOFT_LIMIT);
    buffer.bytes = 0;
    end_turn(&mut publisher, Update::default(), &mut sinks, now);
    assert_eq!(
        drain(&mut sinks, &mut replica),
        ["window-closed", "output-removed", "done"]
    );
    assert!(replica.windows.is_empty() && replica.outputs.is_empty());
}

#[test]
fn a_geometry_change_during_a_move_is_throttled() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let start = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Windows.into(), false);
    let at = |x: i32| Window {
        id: "w".into(),
        created_seq: 1,
        geometry: Rect { x, ..Rect::default() },
        ..Window::default()
    };
    let moved = |x: i32| Update {
        windows: Some(Windows::Some(vec![at(x)])),
        interactive: Some("w".into()),
        ..Update::default()
    };
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::All(vec![at(0)])),
            ..Update::default()
        },
        &mut sinks,
        start,
    );
    sinks.get_mut(&ConnId(1)).unwrap().lines.clear();
    end_turn(&mut publisher, moved(1), &mut sinks, start);
    let ms = |n| start + Duration::from_millis(n);
    end_turn(&mut publisher, moved(2), &mut sinks, ms(10));
    end_turn(&mut publisher, moved(3), &mut sinks, ms(20));
    assert_eq!(publisher.model().windows[0].geometry.x, 1, "held back");
    assert_eq!(publisher.take_wake(), Some(ms(50)));
    assert!(publisher.take_due_windows(ms(49)).is_empty());
    assert_eq!(publisher.take_due_windows(ms(50)), ["w"]);
    end_turn(&mut publisher, moved(3), &mut sinks, ms(50));
    assert_eq!(
        publisher.model().windows[0].geometry.x,
        3,
        "the last position, when due"
    );
    // Another field goes at once, and so does a move nobody drives.
    let mut titled = at(4);
    titled.title = "t".into();
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::Some(vec![titled])),
            interactive: Some("w".into()),
            ..Update::default()
        },
        &mut sinks,
        ms(51),
    );
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::Some(vec![at(5)])),
            ..Update::default()
        },
        &mut sinks,
        ms(52),
    );
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let changed: Vec<Value> = std::iter::from_fn(|| buffer.read())
        .filter(|line| line["event"] == "window-changed")
        .map(|line| line["changed"].clone())
        .collect();
    assert_eq!(
        changed,
        [
            json!(["geometry"]),
            json!(["geometry"]),
            json!(["title", "geometry"]),
            json!(["title", "geometry"])
        ]
    );
}

#[test]
fn an_effects_change_is_a_window_changed_naming_effects() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Windows.into(), false);
    let mut window = Window {
        id: "w".into(),
        created_seq: 1,
        ..Window::default()
    };
    let turn = |publisher: &mut Publisher, window: &Window, sinks: &mut BTreeMap<ConnId, Buffer>| {
        let update = Update {
            windows: Some(Windows::Some(vec![window.clone()])),
            ..Update::default()
        };
        end_turn(publisher, update, sinks, now);
    };
    turn(&mut publisher, &window, &mut sinks);
    sinks.get_mut(&ConnId(1)).unwrap().lines.clear();
    window.effects = Effects {
        opacity: 0.8,
        blur: BlurSource::Ipc,
        rules: vec![2],
    };
    turn(&mut publisher, &window, &mut sinks);
    // The same effects again change nothing.
    turn(&mut publisher, &window, &mut sinks);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let lines: Vec<Value> = std::iter::from_fn(|| buffer.read())
        .filter(|line| line["event"] == "window-changed")
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["changed"], json!(["effects"]));
    assert_eq!(
        lines[0]["window"]["effects"],
        json!({"opacity": 0.8, "blur": "ipc", "rules": [2]})
    );
}

#[test]
fn an_icon_change_also_sends_window_icon_changed() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Windows.into(), false);
    let mut window = Window {
        id: "w".into(),
        ..Window::default()
    };
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::All(vec![window.clone()])),
            ..Update::default()
        },
        &mut sinks,
        now,
    );
    window.icon.serial = 2;
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::Some(vec![window])),
            ..Update::default()
        },
        &mut sinks,
        now,
    );
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let names: Vec<Value> = std::iter::from_fn(|| buffer.read())
        .filter_map(|line| line.get("event").cloned())
        .collect();
    assert_eq!(names, ["window-changed", "window-icon-changed", "done"]);
}

/// Two versions of an object whose every top-level field differs, serialised.
fn opposite<T: Serialize + Default>(other: T) -> (Value, Value) {
    let base = serde_json::to_value(T::default()).unwrap();
    let other = serde_json::to_value(other).unwrap();
    for (key, value) in base.as_object().unwrap() {
        assert_ne!(
            Some(value),
            other.get(key),
            "the test object leaves `{key}` as the default"
        );
    }
    (base, other)
}

/// `changed_fields` of objects mixed from two versions field by field equals the fields a JSON
/// diff finds.
fn check_fields<T>(other: T)
where
    T: Serialize + serde::de::DeserializeOwned + Default + Fields,
{
    let (base, other) = opposite(other);
    let keys: Vec<String> = base.as_object().unwrap().keys().cloned().collect();
    let mut rng = Rng(0x1234_5678);
    for _ in 0..200 {
        let mut mixed = base.clone();
        let mut expected: Vec<String> = Vec::new();
        for key in &keys {
            if rng.chance(30) {
                mixed[key] = other[key].clone();
                expected.push(key.clone());
            }
        }
        let old: T = serde_json::from_value(base.clone()).unwrap();
        let new: T = serde_json::from_value(mixed.clone()).unwrap();
        let mut named: Vec<String> = T::changed_fields(&old, &new).into_iter().map(str::to_owned).collect();
        let mut diff: Vec<String> = keys.iter().filter(|key| base[*key] != mixed[*key]).cloned().collect();
        named.sort();
        diff.sort();
        expected.sort();
        assert_eq!(named, diff);
        assert_eq!(named, expected);
    }
}

#[test]
fn changed_fields_names_every_field() {
    let rect = Rect {
        x: 1,
        y: 2,
        width: 3,
        height: 4,
    };
    let size = Size { width: 5, height: 6 };
    check_fields(Window {
        id: "w".into(),
        created_seq: 1,
        title: "t".into(),
        app_id: "a".into(),
        initial_title: "it".into(),
        initial_app_id: "ia".into(),
        pid: Some(1),
        pid_source: Some(PidSource::Credentials),
        program: Some("p".into()),
        xwayland: true,
        x11: Some(X11Info::default()),
        sandbox: Some(SandboxInfo::default()),
        workspace: Some("1".into()),
        output: Some("DP-1".into()),
        geometry: rect,
        frame: rect,
        min_size: size,
        max_size: size,
        stack: Some(0),
        focused: true,
        focus_seq: 1,
        last_focused_ms: Some(1),
        minimized: true,
        maximized: true,
        fullscreen: true,
        urgent: true,
        visible: true,
        floating: true,
        decorations: DecorationMode::Client,
        transient_for: Some("v".into()),
        modal: true,
        idle_inhibiting: true,
        captured: true,
        no_screencast: true,
        always_on_top: true,
        pinned: true,
        tags: vec!["x".into()],
        icon: WindowIcon {
            source: IconSourceKind::X11,
            ..WindowIcon::default()
        },
        effects: Effects {
            opacity: 0.5,
            blur: BlurSource::Rule,
            rules: vec![1],
        },
    });
    check_fields(Workspace {
        id: "1".into(),
        number: Some(1),
        name: Some("n".into()),
        label: "l".into(),
        special: true,
        output: Some("DP-1".into()),
        home_output: Some("DP-1".into()),
        active: true,
        focused: true,
        urgent: true,
        persistent: true,
        windows: 1,
        has_fullscreen: true,
        last_window: Some("w".into()),
    });
    check_fields(Output {
        name: "DP-1".into(),
        description: "d".into(),
        make: "m".into(),
        model: "m".into(),
        serial: "s".into(),
        pnp_id: "p".into(),
        physical_size_mm: Some(size),
        logical: rect,
        scale: 2.0,
        transform: "90".into(),
        mode: Some(Mode::default()),
        modes: vec![Mode::default()],
        focused: true,
        power: Power::Off,
        vrr: VrrInfo {
            supported: true,
            ..VrrInfo::default()
        },
        brightness: 0.75,
        zoom: 2.0,
        hdr: HdrInfo {
            capable: true,
            ..HdrInfo::default()
        },
        work_area: rect,
        active_workspace: Some("1".into()),
        special_workspace: Some("special:s".into()),
        workspaces: vec!["1".into()],
        overridden: true,
    });
    check_fields(Layer {
        id: 1,
        namespace: "n".into(),
        output: Some("DP-1".into()),
        layer: "top".into(),
        geometry: rect,
        anchor: Anchor {
            top: true,
            ..Anchor::default()
        },
        exclusive_zone: 1,
        keyboard_interactivity: "none".into(),
        focused: true,
        pid: Some(1),
        program: Some("p".into()),
        effects: Effects {
            opacity: 0.5,
            blur: BlurSource::Rule,
            rules: vec![1],
        },
    });
    check_fields(Bind {
        origin: "config".into(), value: Some(skarn_ipc::bind::BindValue::Unbind), default_value: Some(skarn_ipc::bind::BindValue::Unbind),
        id: "config:Super+Q".into(),
        chord: "Super+Q".into(),
        description: "d".into(),
        source: BindSource::Portal,
        action: Some(Action::Exit {}),
        owner: Some(Peer::default()),
        app_id: Some("a".into()),
        on: Some(BindOn::Release),
    });
    check_fields(ClipboardEntry {
        id: 1,
        kind: skarn_ipc::model::ClipboardKind::Image,
        mime: "image/png".into(),
        bytes: 2,
        width: Some(3),
        height: Some(4),
        count: Some(5),
        app_id: Some("a".into()),
        copied_unix_ms: 6,
        preview: Some("p".into()),
        files: vec!["/f".into()],
    });
}

fn clip(id: u64) -> ClipboardEntry {
    ClipboardEntry {
        id,
        mime: "text/plain;charset=utf-8".into(),
        bytes: id,
        copied_unix_ms: 1000 + id as i64,
        ..ClipboardEntry::default()
    }
}

#[test]
fn the_clipboard_topic_sends_entries_removals_and_a_clear() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Clipboard.into(), true);
    let update = |entries: Vec<ClipboardEntry>| Update {
        clipboard: Some(entries),
        ..Update::default()
    };
    end_turn(&mut publisher, update(vec![clip(2), clip(1)]), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    assert!(buffer.read().unwrap().get("ok").is_some());
    let snapshot = buffer.read().unwrap();
    assert_eq!(snapshot["event"], "clipboard-snapshot");
    assert_eq!(snapshot["entries"].as_array().unwrap().len(), 2);
    assert_eq!(buffer.read().unwrap()["snapshot"], true);

    // A new entry, then the oldest removed.
    end_turn(&mut publisher, update(vec![clip(3), clip(2), clip(1)]), &mut sinks, now);
    end_turn(&mut publisher, update(vec![clip(3), clip(2)]), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let added = buffer.read().unwrap();
    assert_eq!((added["event"].as_str(), added["change"].as_str(), added["id"].as_u64()), (Some("clipboard-changed"), Some("added"), Some(3)));
    assert_eq!(added["entry"]["id"], 3);
    assert_eq!(buffer.read().unwrap()["event"], "done");
    let removed = buffer.read().unwrap();
    assert_eq!((removed["change"].as_str(), removed["id"].as_u64(), removed["entry"].clone()), (Some("removed"), Some(1), Value::Null));
    assert_eq!(buffer.read().unwrap()["event"], "done");

    // Everything gone at once: each removal, then one `cleared`.
    end_turn(&mut publisher, update(vec![]), &mut sinks, now);
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    let lines: Vec<Value> = std::iter::from_fn(|| buffer.read()).collect();
    let changes: Vec<&str> = lines.iter().filter_map(|line| line["change"].as_str()).collect();
    assert_eq!(changes, ["removed", "removed", "cleared"]);
    assert_eq!(lines.last().unwrap()["event"], "done");

    // Nobody follows the topic any more: nothing is kept.
    publisher.remove(ConnId(1));
    assert!(publisher.model().clipboard.is_empty());
}

#[test]
fn a_clipboard_reader_behind_gets_the_entries_it_missed_and_a_replica_agrees() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    let now = Instant::now();
    publisher.subscribe(ConnId(1), None, Topic::Clipboard.into(), true);
    let update = |entries: Vec<ClipboardEntry>| Update {
        clipboard: Some(entries),
        ..Update::default()
    };
    end_turn(&mut publisher, update(vec![clip(1)]), &mut sinks, now);
    let mut replica = Replica::new();
    let drain = |sinks: &mut BTreeMap<ConnId, Buffer>, replica: &mut Replica| {
        let buffer = sinks.get_mut(&ConnId(1)).unwrap();
        while let Some(line) = buffer.read() {
            if line.get("event").is_some() {
                replica.apply(&serde_json::from_value(line).unwrap());
            }
        }
    };
    drain(&mut sinks, &mut replica);
    assert_eq!(replica.clipboard.keys().copied().collect::<Vec<_>>(), [1]);
    sinks.get_mut(&ConnId(1)).unwrap().push(vec![b' '; EVENT_SOFT_LIMIT], false, now);

    // Behind: 2 and 3 arrive, 3 goes again, 1 goes.
    end_turn(&mut publisher, update(vec![clip(3), clip(2), clip(1)]), &mut sinks, now);
    end_turn(&mut publisher, update(vec![clip(2)]), &mut sinks, now);
    assert!(publisher.in_pending(ConnId(1)));
    let buffer = sinks.get_mut(&ConnId(1)).unwrap();
    buffer.lines.retain(|line| line.len() < EVENT_SOFT_LIMIT);
    buffer.bytes = 0;
    end_turn(&mut publisher, Update::default(), &mut sinks, now);
    drain(&mut sinks, &mut replica);
    assert_eq!(replica.clipboard.keys().copied().collect::<Vec<_>>(), [2]);
}

/// 02 §10.4's budget: with 100 windows and nothing changed, a turn costs at most 20 µs.
#[test]
#[ignore = "a benchmark; run with --ignored in release"]
fn a_quiet_turn_with_a_hundred_windows_is_cheap() {
    let mut publisher = Publisher::default();
    let mut sinks = BTreeMap::from([(ConnId(1), Buffer::default())]);
    publisher.subscribe(ConnId(1), None, TopicSet::DEFAULT, true);
    let windows: Vec<Window> = (0..100)
        .map(|n| Window {
            id: format!("w{n}"),
            created_seq: n,
            title: "a window".into(),
            ..Window::default()
        })
        .collect();
    let now = Instant::now();
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::All(windows)),
            ..Update::default()
        },
        &mut sinks,
        now,
    );
    let turns = 10_000u32;
    let start = Instant::now();
    for _ in 0..turns {
        end_turn(&mut publisher, Update::default(), &mut sinks, now);
    }
    let per_turn = start.elapsed() / turns;
    assert!(per_turn <= Duration::from_micros(20), "{per_turn:?} per turn");
    // A title change costs one window and one serialisation.
    let mut changed = publisher.model().windows[50].clone();
    changed.title = "changed".into();
    let start = Instant::now();
    end_turn(
        &mut publisher,
        Update {
            windows: Some(Windows::Some(vec![changed])),
            ..Update::default()
        },
        &mut sinks,
        now,
    );
    eprintln!("quiet turn {per_turn:?}, a title change {:?}", start.elapsed());
}
