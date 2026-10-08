//! The event stream (02 §10): topics, and the events a subscribed connection receives.
//!
//! After `subscribe`, a connection gets one snapshot of its new topics (one consistent cut of the
//! state) closed by `done {snapshot: true}`, then batches of deltas carrying whole objects, each
//! closed by `done`. Within a batch the order of 02 §10.3 holds, so at every `done` each reference
//! resolves.

use std::fmt;

use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

use crate::action::KeyState;
use crate::class::Class;
use crate::model::{
    Bind, CaptureSession, ClipboardEntry, ConfigInfo, Cursor, Focus, InputDevice, Keyboard, Layer, Output, Peer, ScreenshotInfo,
    SessionState, Window, WindowIcon, Workspace,
};
use crate::{BindId, LayerId, OutputName, WindowId, WorkspaceId};

/// What a connection subscribes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Topic {
    Windows,
    Workspaces,
    Outputs,
    Focus,
    Keyboard,
    Layers,
    Binds,
    Config,
    Capture,
    Session,
    Input,
    /// Opt-in: at most one `cursor-changed` per 16 ms; needs the `cursor` class.
    Cursor,
    /// Opt-in: `emit-event` notifications.
    Custom,
    /// Opt-in: the clipboard history's entries (metadata only); needs the `clipboard` class.
    Clipboard,
}

impl Topic {
    /// Every topic, in wire order.
    pub const ALL: [Topic; 14] = [
        Topic::Windows,
        Topic::Workspaces,
        Topic::Outputs,
        Topic::Focus,
        Topic::Keyboard,
        Topic::Layers,
        Topic::Binds,
        Topic::Config,
        Topic::Capture,
        Topic::Session,
        Topic::Input,
        Topic::Cursor,
        Topic::Custom,
        Topic::Clipboard,
    ];

    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Topic::Windows => "windows",
            Topic::Workspaces => "workspaces",
            Topic::Outputs => "outputs",
            Topic::Focus => "focus",
            Topic::Keyboard => "keyboard",
            Topic::Layers => "layers",
            Topic::Binds => "binds",
            Topic::Config => "config",
            Topic::Capture => "capture",
            Topic::Session => "session",
            Topic::Input => "input",
            Topic::Cursor => "cursor",
            Topic::Custom => "custom",
            Topic::Clipboard => "clipboard",
        }
    }

    /// The class a connection needs to subscribe.
    pub fn class(self) -> Class {
        match self {
            Topic::Cursor => Class::Cursor,
            Topic::Clipboard => Class::Clipboard,
            _ => Class::Read,
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

impl fmt::Display for Topic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of topics, serialised as a list of their names in wire order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct TopicSet(u16);

impl TopicSet {
    pub const NONE: TopicSet = TopicSet(0);
    pub const ALL: TopicSet = TopicSet((1 << Topic::ALL.len()) - 1);
    /// What `subscribe` without `topics` subscribes to: every topic but `cursor`, `custom` and
    /// `clipboard`.
    pub const DEFAULT: TopicSet = TopicSet(
        Self::ALL.0 & !(1 << Topic::Cursor as u16) & !(1 << Topic::Custom as u16) & !(1 << Topic::Clipboard as u16),
    );

    pub fn contains(self, topic: Topic) -> bool {
        self.0 & topic.bit() != 0
    }

    pub fn insert(&mut self, topic: Topic) {
        self.0 |= topic.bit();
    }

    pub fn remove(&mut self, topic: Topic) {
        self.0 &= !topic.bit();
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn union(self, other: TopicSet) -> TopicSet {
        TopicSet(self.0 | other.0)
    }

    pub fn intersection(self, other: TopicSet) -> TopicSet {
        TopicSet(self.0 & other.0)
    }

    pub fn difference(self, other: TopicSet) -> TopicSet {
        TopicSet(self.0 & !other.0)
    }

    /// The topics in wire order.
    pub fn iter(self) -> impl Iterator<Item = Topic> {
        Topic::ALL.into_iter().filter(move |topic| self.contains(*topic))
    }
}

impl From<Topic> for TopicSet {
    fn from(topic: Topic) -> TopicSet {
        TopicSet(topic.bit())
    }
}

impl FromIterator<Topic> for TopicSet {
    fn from_iter<I: IntoIterator<Item = Topic>>(iter: I) -> TopicSet {
        let mut set = TopicSet::NONE;
        for topic in iter {
            set.insert(topic);
        }
        set
    }
}

impl Serialize for TopicSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for topic in self.iter() {
            seq.serialize_element(&topic)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for TopicSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<TopicSet, D::Error> {
        struct SetVisitor;
        impl<'de> Visitor<'de> for SetVisitor {
            type Value = TopicSet;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of topics")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TopicSet, A::Error> {
                let mut set = TopicSet::NONE;
                while let Some(topic) = seq.next_element::<Topic>()? {
                    set.insert(topic);
                }
                Ok(set)
            }
        }
        deserializer.deserialize_seq(SetVisitor)
    }
}

/// What happened to the clipboard history in a `clipboard-changed` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardChange {
    Added,
    Removed,
    Cleared,
    /// A change added later.
    #[serde(other)]
    Unknown,
}

/// An event line: `{"event":"window-changed","window":{…},"changed":["title"]}`.
///
/// A client ignores events it does not know (`Unknown`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Event {
    WindowsSnapshot {
        windows: Vec<Window>,
    },
    WindowOpened {
        window: Window,
    },
    /// `changed` names the top-level fields that differ from the version this connection got last.
    WindowChanged {
        window: Window,
        changed: Vec<String>,
    },
    WindowClosed {
        id: WindowId,
    },
    /// Sent with `window-changed` (`"icon"` in `changed`) for icon caches.
    WindowIconChanged {
        id: WindowId,
        icon: WindowIcon,
    },
    WorkspacesSnapshot {
        workspaces: Vec<Workspace>,
    },
    WorkspaceCreated {
        workspace: Workspace,
    },
    WorkspaceChanged {
        workspace: Workspace,
        changed: Vec<String>,
    },
    WorkspaceRemoved {
        id: WorkspaceId,
    },
    OutputsSnapshot {
        outputs: Vec<Output>,
    },
    OutputAdded {
        output: Output,
    },
    OutputChanged {
        output: Output,
        changed: Vec<String>,
    },
    OutputRemoved {
        name: OutputName,
    },
    /// Physical connector inventory changed, including disabled monitors. Query output-settings.
    OutputSettingsChanged {},
    /// Held modifiers during an owner-only physical chord capture.
    ChordCaptureProgress { modifiers: String },
    FocusChanged {
        focus: Focus,
    },
    KeyboardChanged {
        keyboard: Keyboard,
    },
    CursorChanged {
        cursor: Cursor,
    },
    LayersSnapshot {
        layers: Vec<Layer>,
    },
    LayerAdded {
        layer: Layer,
    },
    LayerChanged {
        layer: Layer,
        changed: Vec<String>,
    },
    LayerRemoved {
        id: LayerId,
    },
    BindsSnapshot {
        binds: Vec<Bind>,
    },
    BindAdded {
        bind: Bind,
    },
    BindRemoved {
        id: BindId,
    },
    /// A notification: a bind was pressed or released (`press` or `release`).
    BindTriggered {
        id: BindId,
        state: KeyState,
    },
    /// A runtime bind was taken away (`reason`: `"config"`).
    BindRevoked {
        id: BindId,
        reason: String,
    },
    ConfigChanged {
        config: ConfigInfo,
    },
    /// The whole, small list of capture sessions.
    CaptureChanged {
        sessions: Vec<CaptureSession>,
    },
    /// A notification: a screenshot was delivered (`text` is always `null` here).
    ScreenshotTaken {
        screenshot: ScreenshotInfo,
    },
    SessionChanged {
        session: SessionState,
    },
    InputDevicesChanged {
        devices: Vec<InputDevice>,
    },
    /// The clipboard history, without contents: what the `clipboard` topic's subscribers start
    /// from.
    ClipboardSnapshot {
        entries: Vec<ClipboardEntry>,
    },
    /// An entry came (`added`, with the entry), went (`removed`, with its `id`) or every entry
    /// went (`cleared`, after the removals). Metadata only: no preview and no paths.
    ClipboardChanged {
        change: ClipboardChange,
        id: u64,
        #[serde(default)]
        entry: Option<ClipboardEntry>,
    },
    /// A notification from `emit-event`.
    Custom {
        name: String,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        from: Option<Peer>,
    },
    /// Ends a snapshot (`snapshot: true`) or a batch of deltas.
    Done {
        seq: u64,
        snapshot: bool,
        time_ms: u64,
    },
    /// Notifications (not state) were dropped for this connection.
    EventsLost {
        count: u64,
    },
    /// Topics this connection may no longer read (`reason`: `"permission"`).
    Unsubscribed {
        topics: Vec<Topic>,
        reason: String,
    },
    /// Skarn is exiting (`"exit"`) or the IPC was switched off (`"disabled"`).
    Shutdown {
        reason: String,
    },
    /// An event this version of the crate does not know.
    #[serde(other)]
    Unknown,
}

impl Event {
    /// Every event name but that of `Unknown`, for tests and documentation.
    pub const NAMES: &'static [&'static str] = &[
        "windows-snapshot",
        "window-opened",
        "window-changed",
        "window-closed",
        "window-icon-changed",
        "workspaces-snapshot",
        "workspace-created",
        "workspace-changed",
        "workspace-removed",
        "outputs-snapshot",
        "output-added",
        "output-changed",
        "output-removed",
        "output-settings-changed",
        "chord-capture-progress",
        "focus-changed",
        "keyboard-changed",
        "cursor-changed",
        "layers-snapshot",
        "layer-added",
        "layer-changed",
        "layer-removed",
        "binds-snapshot",
        "bind-added",
        "bind-removed",
        "bind-triggered",
        "bind-revoked",
        "config-changed",
        "capture-changed",
        "screenshot-taken",
        "session-changed",
        "input-devices-changed",
        "clipboard-snapshot",
        "clipboard-changed",
        "custom",
        "done",
        "events-lost",
        "unsubscribed",
        "shutdown",
    ];

    /// The wire name (`"window-changed"`); `"unknown"` for `Unknown`.
    pub fn name(&self) -> &'static str {
        match self {
            Event::WindowsSnapshot { .. } => "windows-snapshot",
            Event::WindowOpened { .. } => "window-opened",
            Event::WindowChanged { .. } => "window-changed",
            Event::WindowClosed { .. } => "window-closed",
            Event::WindowIconChanged { .. } => "window-icon-changed",
            Event::WorkspacesSnapshot { .. } => "workspaces-snapshot",
            Event::WorkspaceCreated { .. } => "workspace-created",
            Event::WorkspaceChanged { .. } => "workspace-changed",
            Event::WorkspaceRemoved { .. } => "workspace-removed",
            Event::OutputsSnapshot { .. } => "outputs-snapshot",
            Event::OutputAdded { .. } => "output-added",
            Event::OutputChanged { .. } => "output-changed",
            Event::OutputRemoved { .. } => "output-removed",
            Event::OutputSettingsChanged {} => "output-settings-changed",
            Event::ChordCaptureProgress { .. } => "chord-capture-progress",
            Event::FocusChanged { .. } => "focus-changed",
            Event::KeyboardChanged { .. } => "keyboard-changed",
            Event::CursorChanged { .. } => "cursor-changed",
            Event::LayersSnapshot { .. } => "layers-snapshot",
            Event::LayerAdded { .. } => "layer-added",
            Event::LayerChanged { .. } => "layer-changed",
            Event::LayerRemoved { .. } => "layer-removed",
            Event::BindsSnapshot { .. } => "binds-snapshot",
            Event::BindAdded { .. } => "bind-added",
            Event::BindRemoved { .. } => "bind-removed",
            Event::BindTriggered { .. } => "bind-triggered",
            Event::BindRevoked { .. } => "bind-revoked",
            Event::ConfigChanged { .. } => "config-changed",
            Event::CaptureChanged { .. } => "capture-changed",
            Event::ScreenshotTaken { .. } => "screenshot-taken",
            Event::SessionChanged { .. } => "session-changed",
            Event::InputDevicesChanged { .. } => "input-devices-changed",
            Event::ClipboardSnapshot { .. } => "clipboard-snapshot",
            Event::ClipboardChanged { .. } => "clipboard-changed",
            Event::Custom { .. } => "custom",
            Event::Done { .. } => "done",
            Event::EventsLost { .. } => "events-lost",
            Event::Unsubscribed { .. } => "unsubscribed",
            Event::Shutdown { .. } => "shutdown",
            Event::Unknown => "unknown",
        }
    }

    /// The topic the event belongs to; `None` for the events every subscribed connection gets
    /// (`done`, `events-lost`, `unsubscribed`, `shutdown`) and for `Unknown`. `bind-triggered`
    /// and `bind-revoked` also reach the owner of a runtime bind whatever it subscribed to.
    pub fn topic(&self) -> Option<Topic> {
        Some(match self {
            Event::WindowsSnapshot { .. }
            | Event::WindowOpened { .. }
            | Event::WindowChanged { .. }
            | Event::WindowClosed { .. }
            | Event::WindowIconChanged { .. } => Topic::Windows,
            Event::WorkspacesSnapshot { .. }
            | Event::WorkspaceCreated { .. }
            | Event::WorkspaceChanged { .. }
            | Event::WorkspaceRemoved { .. } => Topic::Workspaces,
            Event::OutputsSnapshot { .. }
            | Event::OutputAdded { .. }
            | Event::OutputChanged { .. }
            | Event::OutputRemoved { .. } | Event::OutputSettingsChanged {} => Topic::Outputs,
            Event::FocusChanged { .. } => Topic::Focus,
            Event::KeyboardChanged { .. } => Topic::Keyboard,
            Event::CursorChanged { .. } => Topic::Cursor,
            Event::LayersSnapshot { .. }
            | Event::LayerAdded { .. }
            | Event::LayerChanged { .. }
            | Event::LayerRemoved { .. } => Topic::Layers,
            Event::BindsSnapshot { .. }
            | Event::BindAdded { .. }
            | Event::BindRemoved { .. }
            | Event::BindTriggered { .. }
            | Event::BindRevoked { .. } => Topic::Binds,
            Event::ConfigChanged { .. } => Topic::Config,
            Event::CaptureChanged { .. } | Event::ScreenshotTaken { .. } => Topic::Capture,
            Event::SessionChanged { .. } => Topic::Session,
            Event::InputDevicesChanged { .. } => Topic::Input,
            Event::Custom { .. } => Topic::Custom,
            Event::ClipboardSnapshot { .. } | Event::ClipboardChanged { .. } => Topic::Clipboard,
            Event::Done { .. }
            | Event::EventsLost { .. }
            | Event::Unsubscribed { .. }
            | Event::Shutdown { .. }
            | Event::ChordCaptureProgress { .. } | Event::Unknown => return None,
        })
    }

    /// A notification, not state: dropped (with `events-lost`) rather than coalesced when a
    /// reader falls behind (02 §10.5).
    pub fn is_notification(&self) -> bool {
        matches!(
            self,
            Event::BindTriggered { .. } | Event::ScreenshotTaken { .. } | Event::Custom { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_sets() {
        assert!(!TopicSet::DEFAULT.contains(Topic::Cursor) && !TopicSet::DEFAULT.contains(Topic::Custom));
        assert!(!TopicSet::DEFAULT.contains(Topic::Clipboard), "the history is opt-in");
        assert_eq!(TopicSet::DEFAULT.iter().count(), 11);
        assert_eq!(Topic::Clipboard.class(), Class::Clipboard);
        assert_eq!(TopicSet::ALL.iter().count(), Topic::ALL.len());
        let set: TopicSet = serde_json::from_str(r#"["focus","windows"]"#).unwrap();
        assert_eq!(serde_json::to_string(&set).unwrap(), r#"["windows","focus"]"#);
        assert_eq!(set.difference(Topic::Focus.into()), Topic::Windows.into());
        assert_eq!(Topic::Cursor.class(), Class::Cursor);
        assert!(serde_json::from_str::<TopicSet>(r#"["nope"]"#).is_err());
        for topic in Topic::ALL {
            assert_eq!(serde_json::to_value(topic).unwrap(), topic.as_str());
        }
    }
}
