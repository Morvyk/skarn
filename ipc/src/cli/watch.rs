//! `skarn msg watch`: a query's reply recomputed from a [`Replica`] of the event stream, printed
//! again only when it changed (for eww's `deflisten` and similar, [CONS] L10).
//!
//! The projection has the shape of the query's `ok` object and its order (02 §8.2), so
//! `watch windows` prints what `windows --json` would at that moment.

use serde_json::{Value, json};

use super::parse::WatchQuery;
use crate::event::{Topic, TopicSet};
use crate::model::{BindSource, Output, Workspace};
use crate::replica::Replica;

impl WatchQuery {
    /// The topics the projection is made of.
    pub fn topics(&self) -> TopicSet {
        match self {
            WatchQuery::Windows | WatchQuery::Window(_) => Topic::Windows.into(),
            WatchQuery::Workspaces(_) | WatchQuery::Workspace(_) => Topic::Workspaces.into(),
            WatchQuery::Outputs | WatchQuery::Output(_) => Topic::Outputs.into(),
            WatchQuery::Focus => Topic::Focus.into(),
            WatchQuery::Keyboard => Topic::Keyboard.into(),
            WatchQuery::Layers(_) => Topic::Layers.into(),
            WatchQuery::Binds => Topic::Binds.into(),
            WatchQuery::Session => Topic::Session.into(),
            WatchQuery::Cursor => Topic::Cursor.into(),
        }
    }

    /// The query's reply as the replica has it.
    pub fn project(&self, replica: &Replica) -> Value {
        match self {
            WatchQuery::Windows => {
                let mut windows: Vec<_> = replica.windows.values().collect();
                windows.sort_by_key(|window| window.created_seq);
                json!({ "windows": windows })
            }
            WatchQuery::Window(id) => {
                let window = match id {
                    Some(id) => replica.windows.get(id),
                    None => replica.windows.values().find(|window| window.focused),
                };
                json!({ "window": window })
            }
            WatchQuery::Workspaces(output) => {
                let mut workspaces: Vec<&Workspace> = replica
                    .workspaces
                    .values()
                    .filter(|workspace| output.is_none() || workspace.output == *output)
                    .collect();
                // Numbered by number, then special by name (02 §8.2).
                workspaces
                    .sort_by(|a, b| (a.special, a.number, &a.name, &a.id).cmp(&(b.special, b.number, &b.name, &b.id)));
                json!({ "workspaces": workspaces })
            }
            WatchQuery::Workspace(id) => {
                let workspace = match id {
                    Some(id) => replica.workspaces.get(id),
                    None => replica.workspaces.values().find(|workspace| workspace.focused),
                };
                json!({ "workspace": workspace })
            }
            WatchQuery::Outputs => {
                let mut outputs: Vec<&Output> = replica.outputs.values().collect();
                // By position: x, then y.
                outputs.sort_by_key(|output| (output.logical.x, output.logical.y, output.name.clone()));
                json!({ "outputs": outputs })
            }
            WatchQuery::Output(name) => {
                let output = match name {
                    Some(name) => replica.outputs.get(name),
                    None => replica.outputs.values().find(|output| output.focused),
                };
                json!({ "output": output })
            }
            WatchQuery::Focus => json!({ "focus": replica.focus }),
            WatchQuery::Keyboard => json!({ "keyboard": replica.keyboard }),
            WatchQuery::Layers(output) => {
                let rank = |layer: &str| match layer {
                    "background" => 0,
                    "bottom" => 1,
                    "top" => 2,
                    "overlay" => 3,
                    _ => 4,
                };
                let mut layers: Vec<_> = replica
                    .layers
                    .values()
                    .filter(|layer| output.is_none() || layer.output == *output)
                    .collect();
                // Bottom to top per output; within a layer the replica does not know the stacking,
                // so creation order stands in for it.
                layers.sort_by_key(|layer| (layer.output.clone(), rank(&layer.layer), layer.id));
                json!({ "layers": layers })
            }
            WatchQuery::Binds => {
                let rank = |source: BindSource| match source {
                    BindSource::Config => 0,
                    BindSource::Client => 1,
                    BindSource::Portal => 2,
                    _ => 3,
                };
                let mut binds: Vec<_> = replica.binds.values().collect();
                binds.sort_by(|a, b| (rank(a.source), &a.id).cmp(&(rank(b.source), &b.id)));
                json!({ "binds": binds })
            }
            WatchQuery::Session => json!({ "session": replica.session }),
            WatchQuery::Cursor => json!({ "cursor": replica.cursor }),
        }
    }
}

/// Follows a replica batch by batch and says when the projection should be printed.
pub struct Watcher {
    query: WatchQuery,
    replica: Replica,
    /// Topics changed since the last `done`.
    changed: TopicSet,
    last: Option<Value>,
}

impl Watcher {
    pub fn new(query: WatchQuery) -> Watcher {
        Watcher {
            query,
            replica: Replica::new(),
            changed: TopicSet::NONE,
            last: None,
        }
    }

    /// Applies one event. At the `done` that closes a batch, returns the projection when it
    /// differs from the one printed last (the first time: once the snapshot is complete).
    pub fn apply(&mut self, event: &crate::event::Event) -> Option<Value> {
        self.changed = self.changed.union(self.replica.apply(event));
        if !matches!(event, crate::event::Event::Done { .. }) || !self.replica.synced {
            return None;
        }
        let changed = std::mem::replace(&mut self.changed, TopicSet::NONE);
        if self.last.is_some() && changed.intersection(self.query.topics()).is_empty() {
            return None;
        }
        let projection = self.query.project(&self.replica);
        if self.last.as_ref() == Some(&projection) {
            return None;
        }
        self.last = Some(projection.clone());
        Some(projection)
    }
}
