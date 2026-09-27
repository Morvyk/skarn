//! `PrivatePipeWire` and `TestStream` against an in-process registry client.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pipewire as pw;
use pw::properties::properties;
use skarn_testkit::pipewire::{MIC, SINK_A, SINK_B};
use skarn_testkit::{PrivatePipeWire, TestStream};

/// A global as the registry announced it.
#[derive(Debug, Clone)]
struct Global {
    id: u32,
    kind: String,
    props: HashMap<String, String>,
}

/// What a client sees on the daemon: every global, the `default` metadata's properties, and the
/// full properties of every client and node (the registry's are a subset).
#[derive(Debug, Default)]
struct Snapshot {
    globals: Vec<Global>,
    defaults: Vec<(String, String)>,
    info: HashMap<u32, HashMap<String, String>>,
}

impl Snapshot {
    fn node(&self, name: &str) -> Option<&Global> {
        self.globals.iter().find(|global| {
            global.kind.ends_with("Node") && global.props.get("node.name").map(String::as_str) == Some(name)
        })
    }

    fn of_kind(&self, kind: &str) -> impl Iterator<Item = &Global> {
        self.globals.iter().filter(move |global| global.kind.ends_with(kind))
    }
}

fn dict(props: &pw::spa::utils::dict::DictRef) -> HashMap<String, String> {
    props
        .iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Connects to the daemon, lists its globals, binds the `default` metadata, every client and
/// every node, and reads them: two round trips, the second after the binds.
fn take_snapshot(pipewire: &PrivatePipeWire) -> Snapshot {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&mainloop, None).unwrap();
    let core = context
        .connect_rc(Some(properties! {
            *pw::keys::REMOTE_NAME => pipewire.socket().display().to_string(),
        }))
        .unwrap();
    let registry = core.get_registry_rc().unwrap();
    let snapshot = Rc::new(RefCell::new(Snapshot::default()));
    // The bound proxies and their listeners, alive until the round trips are over.
    let bound: Rc<RefCell<Vec<Box<dyn Any>>>> = Rc::default();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let snapshot = snapshot.clone();
            let bound = bound.clone();
            let registry = registry.clone();
            move |global| {
                let props = global.props.map(dict).unwrap_or_default();
                let (seen, id) = (snapshot.clone(), global.id);
                match global.type_ {
                    pw::types::ObjectType::Metadata
                        if props.get("metadata.name").map(String::as_str) == Some("default") =>
                    {
                        let metadata: pw::metadata::Metadata = registry.bind(global).unwrap();
                        let listener = metadata
                            .add_listener_local()
                            .property(move |_, key, _, value| {
                                if let (Some(key), Some(value)) = (key, value) {
                                    seen.borrow_mut().defaults.push((key.to_owned(), value.to_owned()));
                                }
                                0
                            })
                            .register();
                        bound.borrow_mut().push(Box::new((metadata, listener)));
                    }
                    pw::types::ObjectType::Client => {
                        let client: pw::client::Client = registry.bind(global).unwrap();
                        let listener = client
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(props) = info.props() {
                                    seen.borrow_mut().info.insert(id, dict(props));
                                }
                            })
                            .register();
                        bound.borrow_mut().push(Box::new((client, listener)));
                    }
                    pw::types::ObjectType::Node => {
                        let node: pw::node::Node = registry.bind(global).unwrap();
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(props) = info.props() {
                                    seen.borrow_mut().info.insert(id, dict(props));
                                }
                            })
                            .register();
                        bound.borrow_mut().push(Box::new((node, listener)));
                    }
                    _ => {}
                }
                snapshot.borrow_mut().globals.push(Global {
                    id: global.id,
                    kind: global.type_.to_str().to_owned(),
                    props,
                });
            }
        })
        .register();
    for _ in 0..2 {
        let pending = core.sync(0).unwrap();
        let done = Rc::new(RefCell::new(false));
        let _core_listener = core
            .add_listener_local()
            .done({
                let done = done.clone();
                let mainloop = mainloop.clone();
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        *done.borrow_mut() = true;
                        mainloop.quit();
                    }
                }
            })
            .register();
        while !*done.borrow() {
            mainloop.run();
        }
    }
    bound.borrow_mut().clear();
    std::mem::take(&mut *snapshot.borrow_mut())
}

#[test]
fn the_daemon_has_the_sinks_the_source_and_the_default() {
    let Ok(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let snapshot = take_snapshot(&pipewire);
    for (name, description, class) in [
        (SINK_A, "Test Sink A", "Audio/Sink"),
        (SINK_B, "Test Sink B", "Audio/Sink"),
        (MIC, "Test Mic", "Audio/Source/Virtual"),
    ] {
        let node = snapshot
            .node(name)
            .unwrap_or_else(|| panic!("no node {name}: {:?}", snapshot.globals));
        assert_eq!(node.props.get("media.class").map(String::as_str), Some(class), "{name}");
        assert_eq!(
            node.props.get("node.description").map(String::as_str),
            Some(description),
            "{name}"
        );
        assert!(node.props.contains_key("object.serial"), "{name}");
        // Its ports exist without a session manager (the adapter configures itself).
        let ports = snapshot
            .of_kind("Port")
            .filter(|port| port.props.get("node.id") == Some(&node.id.to_string()))
            .count();
        assert!(ports >= 2, "{name} has {ports} ports");
    }
    let default = snapshot
        .defaults
        .iter()
        .find(|(key, _)| key == "default.audio.sink")
        .map(|(_, value)| value.replace(' ', ""));
    assert_eq!(default.as_deref(), Some(r#"{"name":"test-sink-a"}"#));
}

#[test]
fn a_test_stream_plays_into_its_sink() {
    let Ok(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let mut stream = TestStream::play(&pipewire, "Fixture Player", 4242, SINK_B);
    let node = stream.node_id();
    let links = stream.wait_linked();
    assert_eq!(links, 2, "one link a channel");
    // The node's properties and its links reach the daemon a little after the stream saw its
    // own state: look again until they are all there.
    let mut snapshot = take_snapshot(&pipewire);
    let deadline = std::time::Instant::now() + skarn_testkit::PATIENCE;
    while std::time::Instant::now() < deadline
        && (snapshot.of_kind("Link").count() < links
            || !snapshot
                .info
                .get(&node)
                .is_some_and(|info| info.contains_key("application.process.id")))
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
        snapshot = take_snapshot(&pipewire);
    }
    let own = snapshot
        .globals
        .iter()
        .find(|global| global.id == node)
        .unwrap_or_else(|| panic!("no node {node}"));
    assert_eq!(
        own.props.get("media.class").map(String::as_str),
        Some("Stream/Output/Audio"),
        "{own:?}"
    );
    // The application's name and pid, on the node and on its client, where a mixer reads them
    // (A29).
    let node_info = &snapshot.info[&node];
    assert_eq!(
        node_info.get("application.process.id").map(String::as_str),
        Some("4242"),
        "{node_info:?}"
    );
    assert_eq!(node_info.get("target.object").map(String::as_str), Some(SINK_B));
    let client = node_info
        .get("client.id")
        .unwrap_or_else(|| panic!("no client.id: {node_info:?}"));
    let client = &snapshot.info[&client.parse::<u32>().unwrap()];
    assert_eq!(
        client.get("application.name").map(String::as_str),
        Some("Fixture Player"),
        "{client:?}"
    );
    assert_eq!(
        client.get("application.process.id").map(String::as_str),
        Some("4242"),
        "{client:?}"
    );
    let sink = snapshot.node(SINK_B).unwrap().id.to_string();
    let linked = snapshot
        .of_kind("Link")
        .filter(|link| {
            link.props.get("link.output.node") == Some(&node.to_string())
                && link.props.get("link.input.node") == Some(&sink)
        })
        .count();
    assert_eq!(linked, links, "{:?}", snapshot.of_kind("Link").collect::<Vec<_>>());
    drop(stream);
    // The stream's node goes with it.
    let after = take_snapshot(&pipewire);
    assert!(
        after
            .globals
            .iter()
            .all(|global| global.id != node || !global.kind.ends_with("Node"))
    );
}

#[test]
fn the_daemon_restarts_on_the_same_socket() {
    let Ok(mut pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let socket = pipewire.socket();
    let pid = pipewire.pid();
    pipewire.restart();
    assert_eq!(pipewire.socket(), socket);
    assert_ne!(pipewire.pid(), pid);
    assert!(take_snapshot(&pipewire).node(SINK_A).is_some());
    assert!(
        pipewire
            .env()
            .iter()
            .any(|(key, value)| key == "PIPEWIRE_REMOTE" && value == "pipewire-0")
    );
}
