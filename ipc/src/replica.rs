//! A client-side copy of Skarn's state, kept by applying events (02 §6.6): what `skarn msg watch`,
//! the S2 panel helper and the tests use. The event stream's central property is that a replica
//! fed a snapshot and every delta after it equals a fresh snapshot (S1.IPC.5).

use std::collections::BTreeMap;

use crate::event::{ClipboardChange, Event, Topic, TopicSet};
use crate::model::{
    Bind, CaptureSession, ClipboardEntry, ConfigInfo, Cursor, Focus, InputDevice, Keyboard, Layer, Output, SessionState, Window,
    Workspace,
};
use crate::{BindId, LayerId, OutputName, WindowId, WorkspaceId};

/// The state a subscribed connection has been told about.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Replica {
    pub windows: BTreeMap<WindowId, Window>,
    pub workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub outputs: BTreeMap<OutputName, Output>,
    pub layers: BTreeMap<LayerId, Layer>,
    pub binds: BTreeMap<BindId, Bind>,
    pub focus: Option<Focus>,
    pub keyboard: Option<Keyboard>,
    pub cursor: Option<Cursor>,
    pub config: Option<ConfigInfo>,
    pub capture: Vec<CaptureSession>,
    pub session: Option<SessionState>,
    pub input_devices: Vec<InputDevice>,
    /// The clipboard history's entries (metadata), by id.
    pub clipboard: BTreeMap<u64, ClipboardEntry>,
    /// True once the snapshot's `done` arrived.
    pub synced: bool,
    /// The `seq` of the last `done`.
    pub last_seq: u64,
}

impl Replica {
    pub fn new() -> Replica {
        Replica::default()
    }

    /// Applies one event and returns the topics whose state changed. Notifications
    /// (`bind-triggered`, `screenshot-taken`, `custom`) and unknown events change nothing;
    /// `unsubscribed` forgets the state of those topics.
    pub fn apply(&mut self, event: &Event) -> TopicSet {
        let topic = event.topic();
        let changed = match event {
            Event::WindowsSnapshot { windows } => {
                self.windows = windows
                    .iter()
                    .map(|window| (window.id.clone(), window.clone()))
                    .collect();
                true
            }
            Event::WindowOpened { window } | Event::WindowChanged { window, .. } => {
                self.windows.insert(window.id.clone(), window.clone()) != Some(window.clone())
            }
            Event::WindowClosed { id } => self.windows.remove(id).is_some(),
            Event::WindowIconChanged { id, icon } => match self.windows.get_mut(id) {
                Some(window) if window.icon != *icon => {
                    window.icon = icon.clone();
                    true
                }
                _ => false,
            },
            Event::WorkspacesSnapshot { workspaces } => {
                self.workspaces = workspaces
                    .iter()
                    .map(|workspace| (workspace.id.clone(), workspace.clone()))
                    .collect();
                true
            }
            Event::WorkspaceCreated { workspace } | Event::WorkspaceChanged { workspace, .. } => {
                self.workspaces.insert(workspace.id.clone(), workspace.clone()) != Some(workspace.clone())
            }
            Event::WorkspaceRemoved { id } => self.workspaces.remove(id).is_some(),
            Event::OutputsSnapshot { outputs } => {
                self.outputs = outputs
                    .iter()
                    .map(|output| (output.name.clone(), output.clone()))
                    .collect();
                true
            }
            Event::OutputAdded { output } | Event::OutputChanged { output, .. } => {
                self.outputs.insert(output.name.clone(), output.clone()) != Some(output.clone())
            }
            Event::OutputRemoved { name } => self.outputs.remove(name).is_some(),
            Event::FocusChanged { focus } => replace(&mut self.focus, focus),
            Event::KeyboardChanged { keyboard } => replace(&mut self.keyboard, keyboard),
            Event::CursorChanged { cursor } => replace(&mut self.cursor, cursor),
            Event::LayersSnapshot { layers } => {
                self.layers = layers.iter().map(|layer| (layer.id, layer.clone())).collect();
                true
            }
            Event::LayerAdded { layer } | Event::LayerChanged { layer, .. } => {
                self.layers.insert(layer.id, layer.clone()) != Some(layer.clone())
            }
            Event::LayerRemoved { id } => self.layers.remove(id).is_some(),
            Event::BindsSnapshot { binds } => {
                self.binds = binds.iter().map(|bind| (bind.id.clone(), bind.clone())).collect();
                true
            }
            Event::BindAdded { bind } => self.binds.insert(bind.id.clone(), bind.clone()) != Some(bind.clone()),
            Event::BindRemoved { id } => self.binds.remove(id).is_some(),
            Event::ConfigChanged { config } => replace(&mut self.config, config),
            Event::CaptureChanged { sessions } => {
                let changed = self.capture != *sessions;
                self.capture = sessions.clone();
                changed
            }
            Event::SessionChanged { session } => replace(&mut self.session, session),
            Event::InputDevicesChanged { devices } => {
                let changed = self.input_devices != *devices;
                self.input_devices = devices.clone();
                changed
            }
            Event::ClipboardSnapshot { entries } => {
                self.clipboard = entries.iter().map(|entry| (entry.id, entry.clone())).collect();
                true
            }
            Event::ClipboardChanged { change, id, entry } => match (change, entry) {
                (ClipboardChange::Added, Some(entry)) => {
                    self.clipboard.insert(*id, entry.clone()).as_ref() != Some(entry)
                }
                (ClipboardChange::Removed, _) => self.clipboard.remove(id).is_some(),
                (ClipboardChange::Cleared, _) => {
                    let had = !self.clipboard.is_empty();
                    self.clipboard.clear();
                    had
                }
                _ => false,
            },
            Event::Done { seq, snapshot, .. } => {
                self.last_seq = *seq;
                if *snapshot {
                    self.synced = true;
                }
                false
            }
            Event::Unsubscribed { topics, .. } => {
                let mut forgotten = TopicSet::NONE;
                for topic in topics {
                    if self.forget(*topic) {
                        forgotten.insert(*topic);
                    }
                }
                return forgotten;
            }
            Event::BindTriggered { .. }
            | Event::BindRevoked { .. }
            | Event::ScreenshotTaken { .. }
            | Event::Custom { .. }
            | Event::EventsLost { .. }
            | Event::Shutdown { .. }
            | Event::OutputSettingsChanged {} | Event::ChordCaptureProgress { .. } | Event::Unknown => false,
        };
        match topic {
            Some(topic) if changed => topic.into(),
            _ => TopicSet::NONE,
        }
    }

    /// Drops the state of `topic`; true when there was any.
    fn forget(&mut self, topic: Topic) -> bool {
        fn clear<K, V>(map: &mut BTreeMap<K, V>) -> bool {
            let had = !map.is_empty();
            map.clear();
            had
        }
        match topic {
            Topic::Windows => clear(&mut self.windows),
            Topic::Workspaces => clear(&mut self.workspaces),
            Topic::Outputs => clear(&mut self.outputs),
            Topic::Layers => clear(&mut self.layers),
            Topic::Binds => clear(&mut self.binds),
            Topic::Focus => self.focus.take().is_some(),
            Topic::Keyboard => self.keyboard.take().is_some(),
            Topic::Cursor => self.cursor.take().is_some(),
            Topic::Config => self.config.take().is_some(),
            Topic::Session => self.session.take().is_some(),
            Topic::Capture => !std::mem::take(&mut self.capture).is_empty(),
            Topic::Input => !std::mem::take(&mut self.input_devices).is_empty(),
            Topic::Custom => false,
            Topic::Clipboard => clear(&mut self.clipboard),
        }
    }
}

/// Sets a singleton; true when it differs from what was there.
fn replace<T: Clone + PartialEq>(slot: &mut Option<T>, value: &T) -> bool {
    if slot.as_ref() == Some(value) {
        return false;
    }
    *slot = Some(value.clone());
    true
}
