//! The replica applies a snapshot, then deltas, and ends where a fresh snapshot of the final state
//! would put it (the property S1.IPC.5 tests against the real publisher).

use skarn_ipc::event::{Event, Topic, TopicSet};
use skarn_ipc::model::{
    CaptureSession, ConfigInfo, Focus, KeyboardHolder, Layer, Output, SessionState, Window, WindowIcon, Workspace,
};
use skarn_ipc::replica::Replica;

fn window(id: &str, title: &str, workspace: &str) -> Window {
    Window {
        id: id.into(),
        title: title.into(),
        workspace: Some(workspace.into()),
        output: Some("DP-1".into()),
        ..Window::default()
    }
}

fn workspace(id: &str, active: bool) -> Workspace {
    Workspace {
        id: id.into(),
        label: id.into(),
        output: Some("DP-1".into()),
        active,
        ..Workspace::default()
    }
}

fn output(name: &str) -> Output {
    Output {
        name: name.into(),
        scale: 1.0,
        ..Output::default()
    }
}

fn focus(window: Option<&str>) -> Focus {
    Focus {
        window: window.map(Into::into),
        output: Some("DP-1".into()),
        workspace: Some("1".into()),
        keyboard: if window.is_some() {
            KeyboardHolder::Window
        } else {
            KeyboardHolder::None
        },
        layer: None,
    }
}

fn done(seq: u64, snapshot: bool) -> Event {
    Event::Done {
        seq,
        snapshot,
        time_ms: seq * 10,
    }
}

/// What a fresh `subscribe` sends for `replica`'s state.
fn snapshot_of(replica: &Replica, seq: u64) -> Vec<Event> {
    let mut events = vec![
        Event::OutputsSnapshot {
            outputs: replica.outputs.values().cloned().collect(),
        },
        Event::WorkspacesSnapshot {
            workspaces: replica.workspaces.values().cloned().collect(),
        },
        Event::WindowsSnapshot {
            windows: replica.windows.values().cloned().collect(),
        },
        Event::LayersSnapshot {
            layers: replica.layers.values().cloned().collect(),
        },
        Event::BindsSnapshot {
            binds: replica.binds.values().cloned().collect(),
        },
        Event::CaptureChanged {
            sessions: replica.capture.clone(),
        },
        Event::InputDevicesChanged {
            devices: replica.input_devices.clone(),
        },
    ];
    events.extend(replica.focus.clone().map(|focus| Event::FocusChanged { focus }));
    events.extend(
        replica
            .keyboard
            .clone()
            .map(|keyboard| Event::KeyboardChanged { keyboard }),
    );
    events.extend(replica.config.clone().map(|config| Event::ConfigChanged { config }));
    events.extend(replica.session.clone().map(|session| Event::SessionChanged { session }));
    events.push(done(seq, true));
    events
}

#[test]
fn a_snapshot_then_deltas_equals_a_fresh_snapshot() {
    let mut replica = Replica::new();
    let snapshot = [
        Event::OutputsSnapshot {
            outputs: vec![output("DP-1"), output("HDMI-A-1")],
        },
        Event::WorkspacesSnapshot {
            workspaces: vec![workspace("1", true), workspace("2", false)],
        },
        Event::WindowsSnapshot {
            windows: vec![window("a", "kitty", "1"), window("b", "firefox", "2")],
        },
        Event::FocusChanged {
            focus: focus(Some("a")),
        },
        Event::SessionChanged {
            session: SessionState::default(),
        },
        Event::ConfigChanged {
            config: ConfigInfo {
                ok: true,
                ..ConfigInfo::default()
            },
        },
    ];
    for event in &snapshot {
        assert!(!replica.apply(event).is_empty(), "{event:?}");
    }
    assert!(!replica.synced);
    assert!(replica.apply(&done(41, true)).is_empty());
    assert!(replica.synced);
    assert_eq!(replica.last_seq, 41);

    let deltas = [
        (
            Event::WindowChanged {
                window: window("a", "vim", "1"),
                changed: vec!["title".into()],
            },
            Some(Topic::Windows),
        ),
        (
            Event::WindowOpened {
                window: window("c", "mpv", "1"),
            },
            Some(Topic::Windows),
        ),
        (Event::WindowClosed { id: "b".into() }, Some(Topic::Windows)),
        (
            Event::WindowClosed {
                id: "never-seen".into(),
            },
            None,
        ),
        (
            Event::WindowIconChanged {
                id: "c".into(),
                icon: WindowIcon {
                    serial: 3,
                    ..WindowIcon::default()
                },
            },
            Some(Topic::Windows),
        ),
        (
            Event::WorkspaceCreated {
                workspace: workspace("special:magic", false),
            },
            Some(Topic::Workspaces),
        ),
        (Event::WorkspaceRemoved { id: "2".into() }, Some(Topic::Workspaces)),
        (
            Event::OutputRemoved {
                name: "HDMI-A-1".into(),
            },
            Some(Topic::Outputs),
        ),
        (
            Event::FocusChanged {
                focus: focus(Some("c")),
            },
            Some(Topic::Focus),
        ),
        (
            Event::FocusChanged {
                focus: focus(Some("c")),
            },
            None,
        ),
        (
            Event::LayerAdded {
                layer: Layer {
                    id: 3,
                    namespace: "bar".into(),
                    ..Layer::default()
                },
            },
            Some(Topic::Layers),
        ),
        (
            Event::CaptureChanged {
                sessions: vec![CaptureSession {
                    id: 7,
                    kind: "image".into(),
                    ..Default::default()
                }],
            },
            Some(Topic::Capture),
        ),
        (
            Event::SessionChanged {
                session: SessionState {
                    locked: true,
                    idle_inhibited: false,
                    lock_held_by: Vec::new(),
                    screen_off_held_by: Vec::new(),
                    last_activity_ms: Some(5),
                },
            },
            Some(Topic::Session),
        ),
        // Notifications and markers change no state.
        (
            Event::BindTriggered {
                id: "client:1".into(),
                state: skarn_ipc::action::KeyState::Press,
            },
            None,
        ),
        (Event::EventsLost { count: 2 }, None),
        (Event::Unknown, None),
        (done(42, false), None),
    ];
    for (event, topic) in &deltas {
        let expected = topic.map(TopicSet::from).unwrap_or_default();
        assert_eq!(replica.apply(event), expected, "{event:?}");
    }
    assert_eq!(replica.last_seq, 42);
    assert_eq!(replica.windows["a"].title, "vim");
    assert_eq!(replica.windows["c"].icon.serial, 3);
    assert!(!replica.windows.contains_key("b"));
    assert_eq!(replica.workspaces.keys().collect::<Vec<_>>(), ["1", "special:magic"]);
    assert_eq!(replica.outputs.len(), 1);
    assert_eq!(replica.focus.as_ref().unwrap().window.as_deref(), Some("c"));

    let mut fresh = Replica::new();
    for event in snapshot_of(&replica, 42) {
        fresh.apply(&event);
    }
    assert_eq!(fresh, replica);
}

#[test]
fn unsubscribing_forgets_a_topic() {
    let mut replica = Replica::new();
    replica.apply(&Event::WindowsSnapshot {
        windows: vec![window("a", "kitty", "1")],
    });
    replica.apply(&Event::FocusChanged { focus: focus(None) });
    let forgotten = replica.apply(&Event::Unsubscribed {
        topics: vec![Topic::Windows, Topic::Focus, Topic::Cursor],
        reason: "permission".into(),
    });
    assert_eq!(forgotten, [Topic::Windows, Topic::Focus].into_iter().collect());
    assert!(replica.windows.is_empty() && replica.focus.is_none());
}
