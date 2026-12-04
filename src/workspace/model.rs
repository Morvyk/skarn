//! The workspace model: which workspaces exist, which output each is on, what every output
//! shows, and where the windows of the hidden ones are parked (01 §3.2–§3.9).
//!
//! It is written without Smithay objects (only the value types [`Point`] and [`Rectangle`]) and
//! generic over its window type, like `ToplevelTracker<W>`, so that every operation is tested
//! over a model window. The compositor keeps one [`WorkspaceSet`] of its windows in
//! [`super::WorkspaceState`].
//!
//! Operations change the model and return the [`Change`]s the compositor must apply, in order:
//! [`Change::Hide`] parks and unmaps what an output stops showing ([`WorkspaceSet::park`] for
//! each window), [`Change::Show`] maps what [`WorkspaceSet::unpark`] hands back. Between an
//! operation and those calls the parked offsets of the windows being hidden or shown are not
//! recorded yet; [`WorkspaceSet::check`] holds again once the compositor has applied the batch.
//!
//! Parked offsets are relative to the origin of the workspace's output, so a workspace shown on
//! another output keeps its layout (the compositor re-bases and clamps it).

use std::collections::HashMap;

use smithay::utils::{Logical, Point, Rectangle};
use tracing::warn;

use super::config::{OtherOutput, WorkspaceKey, WorkspaceRule};
use super::reference::{Resolved, WorkspaceTarget};

/// The largest workspace number.
pub const MAX_NUMBER: u32 = skarn_ipc::WorkspaceRef::MAX_NUMBER;

/// A workspace's identity inside Skarn: never reused while Skarn runs. It never reaches the IPC,
/// whose workspace ids are reference strings (contract A4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspaceId(pub u64);

/// Numbered or special.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceKind {
    /// 1…[`MAX_NUMBER`], unique among regular workspaces.
    Regular { number: u32 },
    /// A scratchpad, unique by name among special workspaces.
    Special { name: String },
}

impl WorkspaceKind {
    /// The key its rule is found under.
    pub fn key(&self) -> WorkspaceKey {
        match self {
            WorkspaceKind::Regular { number } => WorkspaceKey::Regular(*number),
            WorkspaceKind::Special { name } => WorkspaceKey::Special(name.clone()),
        }
    }
}

/// A window of a workspace.
#[derive(Clone, Debug, PartialEq)]
pub struct Member<W> {
    pub window: W,
    /// The window geometry's top-left corner relative to the origin of the workspace's output.
    /// `Some` while the window is not in the space (workspace hidden, or window minimized);
    /// `None` while the space holds its position.
    pub parked: Option<Point<i32, Logical>>,
    /// Minimized: it stays a member, parked, and a shown workspace does not map it.
    pub minimized: bool,
}

/// A workspace.
#[derive(Clone, Debug)]
pub struct Workspace<W> {
    pub id: WorkspaceId,
    pub kind: WorkspaceKind,
    /// Regular workspaces only; unique; valid as [`validate_name`] says.
    pub name: Option<String>,
    /// The output it is on (connector name). `None` only while no output is connected.
    pub output: Option<String>,
    /// Where it goes back to when that output returns: the rule's `output`, else the output it was
    /// created on; `move-workspace-to-output` sets it.
    pub home: Option<String>,
    /// Exists even when empty and hidden (its rule says so).
    pub persistent: bool,
    /// Bottom → top: the stacking order when it was last hidden; new members go on top.
    pub members: Vec<Member<W>>,
    /// The member that had the keyboard focus last.
    pub last_focus: Option<W>,
    /// Its fullscreen window.
    pub fullscreen: Option<W>,
}

impl<W> Workspace<W> {
    /// Its number, for a regular workspace.
    pub fn number(&self) -> Option<u32> {
        match self.kind {
            WorkspaceKind::Regular { number } => Some(number),
            WorkspaceKind::Special { .. } => None,
        }
    }

    pub fn is_special(&self) -> bool {
        matches!(self.kind, WorkspaceKind::Special { .. })
    }

    /// What names it on the wire and in ext-workspace: `"3"` or `"special:magic"`.
    pub fn reference(&self) -> skarn_ipc::WorkspaceRef {
        match &self.kind {
            WorkspaceKind::Regular { number } => skarn_ipc::WorkspaceRef::Number(*number),
            WorkspaceKind::Special { name } => skarn_ipc::WorkspaceRef::Special(name.clone()),
        }
    }
}

/// A connected output, as the model knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputSlot {
    pub name: String,
    /// The output's rectangle in the global layout, as last reported to the model.
    pub area: Rectangle<i32, Logical>,
    /// The regular workspace it shows.
    pub active: WorkspaceId,
    /// The special workspace shown over it.
    pub special: Option<WorkspaceId>,
    /// The regular workspace that was active before `active` (for "previous" and
    /// back-and-forth).
    pub previous: Option<WorkspaceId>,
}

/// `[workspaces]` without its rules.
#[derive(Clone, Debug, PartialEq)]
pub struct Behaviour {
    pub on_other_output: OtherOutput,
    pub back_and_forth: bool,
    pub wrap: bool,
    pub hide_special_on_switch: bool,
    pub suspend_hidden: bool,
    pub focus_follows_pointer: bool,
}

impl Default for Behaviour {
    fn default() -> Self {
        super::config::WorkspacesConfig::default().behaviour()
    }
}

/// What the compositor must do after an operation, in the order given.
#[derive(Clone, Debug, PartialEq)]
pub enum Change<W> {
    /// Record the offset of each member the space holds (one whose `parked` is `None`) with
    /// `park` (bottom → top, the space's order), then unmap them. `output` is where the
    /// workspace was shown. Members parked already (minimized, or moved in by this batch) are
    /// left alone.
    Hide {
        workspace: WorkspaceId,
        output: String,
    },
    /// Map the members that are not minimized on `output`, bottom → top, from `unpark`.
    Show {
        workspace: WorkspaceId,
        output: String,
    },
    /// A visible workspace's output moved in the layout: translate its visible members by
    /// `delta`.
    Translate {
        workspace: WorkspaceId,
        delta: Point<i32, Logical>,
    },
    /// `window` changed workspace, parked in `to` with the offset it was moved with. If `to` is
    /// hidden the compositor unmaps it. If `to` is visible it maps it from
    /// [`WorkspaceSet::unpark_window`], unless a `Show` of `to` earlier in the batch mapped it
    /// already (`unpark_window` is then `None`). Moves come after the `Hide`s and `Show`s of
    /// the operation that made them.
    Moved {
        window: W,
        from: WorkspaceId,
        to: WorkspaceId,
    },
    /// Give the keyboard to this workspace (01 W9) when its output is the focused output.
    Focus {
        workspace: WorkspaceId,
    },
    /// The focused output changed.
    FocusOutput {
        output: String,
    },
    Created(WorkspaceId),
    Destroyed(WorkspaceId),
    /// Name, output, home, persistence or fullscreen changed.
    Updated(WorkspaceId),
}

/// Why a workspace operation failed; the IPC answers with [`WorkspaceError::code`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceError {
    #[error("no such workspace")]
    NoSuchWorkspace,
    #[error("no such output")]
    NoSuchOutput,
    #[error("no output is connected")]
    NoOutputs,
    #[error("invalid workspace name: {0}")]
    InvalidName(&'static str),
    #[error("another workspace has that name")]
    NameTaken,
    #[error("not a special workspace")]
    NotSpecial,
    #[error("special workspaces cannot be renamed")]
    NotRegular,
    #[error("workspace number outside 1…9999")]
    NumberOutOfRange,
    #[error("no window has the keyboard focus")]
    NoFocusedWindow,
    #[error("no such window")]
    NoSuchWindow,
}

impl WorkspaceError {
    /// The IPC's error code (01 §4.2).
    pub fn code(&self) -> skarn_ipc::ErrorCode {
        use skarn_ipc::ErrorCode;
        match self {
            WorkspaceError::NoSuchWorkspace => ErrorCode::NoSuchWorkspace,
            WorkspaceError::NoSuchOutput => ErrorCode::NoSuchOutput,
            WorkspaceError::NoOutputs => ErrorCode::NoOutputs,
            WorkspaceError::InvalidName(_) => ErrorCode::InvalidName,
            WorkspaceError::NameTaken => ErrorCode::NameTaken,
            WorkspaceError::NotSpecial | WorkspaceError::NotRegular => ErrorCode::WrongWorkspaceKind,
            WorkspaceError::NumberOutOfRange => ErrorCode::InvalidReference,
            WorkspaceError::NoFocusedWindow => ErrorCode::NoFocusedWindow,
            WorkspaceError::NoSuchWindow => ErrorCode::NoSuchWindow,
        }
    }
}

/// Whether `name` may name a numbered workspace (`rename-workspace`, rules): 1–64 bytes, no
/// control characters and no `:`, not only digits, no leading sign, and none of the words the
/// reference grammar reserves. A name that broke these could not be written as `"name:…"` or
/// would read as another reference.
pub fn validate_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > 64 {
        return Err("a name is 1 to 64 bytes long");
    }
    if name.chars().any(char::is_control) {
        return Err("a name holds no control characters");
    }
    if name.contains(':') {
        return Err("a name holds no `:`");
    }
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return Err("a name is not a number");
    }
    if name.starts_with(['+', '-']) {
        return Err("a name does not start with `+` or `-`");
    }
    if matches!(name, "previous" | "empty" | "special") {
        return Err("`previous`, `empty` and `special` are references, not names");
    }
    Ok(())
}

/// Whether `name` may name a special workspace: 1–64 bytes without control characters.
pub fn validate_special_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > 64 {
        return Err("a name is 1 to 64 bytes long");
    }
    if name.chars().any(char::is_control) {
        return Err("a name holds no control characters");
    }
    Ok(())
}

/// Every workspace, every output's view of them, and the focused output.
#[derive(Clone, Debug)]
pub struct WorkspaceSet<W> {
    /// Creation order.
    pub(super) workspaces: Vec<Workspace<W>>,
    /// Connected outputs in layout order: by `area.loc.x`, then `.y`.
    pub(super) outputs: Vec<OutputSlot>,
    /// Outputs removed whose `Hide`s the compositor has not applied yet: their areas are still
    /// needed to compute the parked offsets ([`WorkspaceSet::output_area`]).
    removed: Vec<OutputSlot>,
    /// Output name → the workspace it showed when it went away.
    departed: HashMap<String, WorkspaceId>,
    pub(super) focused_output: Option<String>,
    next_id: u64,
    pub(super) behaviour: Behaviour,
    rules: Vec<(WorkspaceKey, WorkspaceRule)>,
}

impl<W: Clone + PartialEq> WorkspaceSet<W> {
    /// An empty model with the persistent workspaces of `rules` (hidden, on no output yet).
    pub fn new(behaviour: Behaviour, rules: Vec<(WorkspaceKey, WorkspaceRule)>) -> Self {
        let mut set = WorkspaceSet {
            workspaces: Vec::new(),
            outputs: Vec::new(),
            removed: Vec::new(),
            departed: HashMap::new(),
            focused_output: None,
            next_id: 1,
            behaviour: behaviour.clone(),
            rules: Vec::new(),
        };
        set.apply_config(behaviour, rules);
        set
    }

    // -----------------------------------------------------------------------------------------
    // Queries

    pub fn get(&self, id: WorkspaceId) -> Option<&Workspace<W>> {
        self.workspaces.iter().find(|ws| ws.id == id)
    }

    /// Every workspace, in creation order.
    pub fn iter(&self) -> impl Iterator<Item = &Workspace<W>> {
        self.workspaces.iter()
    }

    /// The connected outputs in layout order.
    pub fn outputs(&self) -> &[OutputSlot] {
        &self.outputs
    }

    pub fn behaviour(&self) -> &Behaviour {
        &self.behaviour
    }

    pub fn focused_output(&self) -> Option<&str> {
        self.focused_output.as_deref()
    }

    /// The slot of a connected output.
    pub fn slot(&self, output: &str) -> Option<&OutputSlot> {
        self.outputs.iter().find(|slot| slot.name == output)
    }

    /// The area of `output` in the layout: of a connected output, or of one just removed whose
    /// `Hide`s are being applied.
    pub fn output_area(&self, output: &str) -> Option<Rectangle<i32, Logical>> {
        self.outputs
            .iter()
            .chain(&self.removed)
            .find(|slot| slot.name == output)
            .map(|slot| slot.area)
    }

    /// The workspace `window` is a member of.
    pub fn workspace_of(&self, window: &W) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find(|ws| ws.members.iter().any(|member| member.window == *window))
            .map(|ws| ws.id)
    }

    /// `window`'s membership.
    pub fn member(&self, window: &W) -> Option<&Member<W>> {
        self.workspaces
            .iter()
            .flat_map(|ws| &ws.members)
            .find(|member| member.window == *window)
    }

    /// The output showing workspace `id` (active or shown special).
    pub fn shown_on(&self, id: WorkspaceId) -> Option<&str> {
        self.outputs
            .iter()
            .find(|slot| slot.active == id || slot.special == Some(id))
            .map(|slot| slot.name.as_str())
    }

    /// Whether its windows are in the space.
    pub fn is_visible(&self, id: WorkspaceId) -> bool {
        self.shown_on(id).is_some()
    }

    /// Whether `window` is a member of a hidden workspace (not merely minimized): parked
    /// because of its workspace.
    pub fn is_hidden_member(&self, window: &W) -> bool {
        self.workspaces.iter().any(|ws| {
            ws.members
                .iter()
                .any(|member| member.window == *window && !member.minimized)
                && !self.is_visible(ws.id)
        })
    }

    fn regular(&self, number: u32) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find(|ws| ws.number() == Some(number))
            .map(|ws| ws.id)
    }

    pub(super) fn regular_named(&self, name: &str) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find(|ws| !ws.is_special() && ws.name.as_deref() == Some(name))
            .map(|ws| ws.id)
    }

    pub(super) fn special_named(&self, name: &str) -> Option<WorkspaceId> {
        self.workspaces
            .iter()
            .find(|ws| matches!(&ws.kind, WorkspaceKind::Special { name: n } if n == name))
            .map(|ws| ws.id)
    }

    pub(super) fn find(&self, key: &WorkspaceKey) -> Option<WorkspaceId> {
        match key {
            WorkspaceKey::Regular(number) => self.regular(*number),
            WorkspaceKey::Special(name) => self.special_named(name),
        }
    }

    /// The lowest number no regular workspace has.
    pub(super) fn lowest_free_number(&self) -> Option<u32> {
        (1..=MAX_NUMBER).find(|number| self.regular(*number).is_none())
    }

    fn ws_mut(&mut self, id: WorkspaceId) -> Option<&mut Workspace<W>> {
        self.workspaces.iter_mut().find(|ws| ws.id == id)
    }

    fn slot_mut(&mut self, output: &str) -> Option<&mut OutputSlot> {
        self.outputs.iter_mut().find(|slot| slot.name == output)
    }

    fn is_special(&self, id: WorkspaceId) -> bool {
        self.get(id).is_some_and(Workspace::is_special)
    }

    /// The target of a new window when nothing else decides (01 W7, the last cases): the
    /// focused output's shown special workspace, else its active one. With no output, the
    /// lowest-numbered workspace, created (dangling) if there is none.
    pub fn target_for_new_window(&mut self) -> (WorkspaceId, Vec<Change<W>>) {
        if let Some(slot) = self.focused_output.as_deref().and_then(|output| self.slot(output)) {
            return (slot.special.unwrap_or(slot.active), Vec::new());
        }
        let lowest = self
            .workspaces
            .iter()
            .filter_map(|ws| Some((ws.number()?, ws.id)))
            .min()
            .map(|(_, id)| id);
        match lowest {
            Some(id) => (id, Vec::new()),
            None => {
                let mut changes = Vec::new();
                let id = self.create_regular(None, None, &mut changes);
                (id, changes)
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Creation and configuration

    /// Creates a workspace (hidden) on `output`, with the name, home and persistence of its rule.
    fn create(
        &mut self,
        kind: WorkspaceKind,
        output: Option<String>,
        name: Option<String>,
        changes: &mut Vec<Change<W>>,
    ) -> WorkspaceId {
        let rule = self.rule(&kind.key()).cloned().unwrap_or_default();
        let name = match kind {
            WorkspaceKind::Special { .. } => None,
            WorkspaceKind::Regular { .. } => name.or_else(|| {
                let name = rule.name.clone()?;
                if self.regular_named(&name).is_some() {
                    warn!(
                        name,
                        "a workspace rule names a workspace with a name another has; ignoring it"
                    );
                    return None;
                }
                Some(name)
            }),
        };
        let id = WorkspaceId(self.next_id);
        self.next_id += 1;
        self.workspaces.push(Workspace {
            id,
            kind,
            name,
            home: rule.output.clone().or_else(|| output.clone()),
            output,
            persistent: rule.persistent,
            members: Vec::new(),
            last_focus: None,
            fullscreen: None,
        });
        changes.push(Change::Created(id));
        id
    }

    /// Creates the lowest free number (hidden) on `output`. Should all 9999 exist, it gives
    /// the lowest-numbered hidden one to `output` instead.
    fn create_regular(
        &mut self,
        output: Option<String>,
        name: Option<String>,
        changes: &mut Vec<Change<W>>,
    ) -> WorkspaceId {
        if let Some(number) = self.lowest_free_number() {
            return self.create(WorkspaceKind::Regular { number }, output, name, changes);
        }
        let hidden = self
            .workspaces
            .iter()
            .filter(|ws| !ws.is_special() && !self.is_visible(ws.id))
            .min_by_key(|ws| ws.number())
            .map(|ws| ws.id)
            .expect("9999 workspaces cannot all be shown");
        self.set_output(hidden, output, changes);
        hidden
    }

    /// Creates the workspace `key` names on `output`.
    pub(super) fn create_key(
        &mut self,
        key: WorkspaceKey,
        output: Option<String>,
        name: Option<String>,
        changes: &mut Vec<Change<W>>,
    ) -> WorkspaceId {
        let kind = match key {
            WorkspaceKey::Regular(number) => WorkspaceKind::Regular { number },
            WorkspaceKey::Special(name) => WorkspaceKind::Special { name },
        };
        self.create(kind, output, name, changes)
    }

    fn rule(&self, key: &WorkspaceKey) -> Option<&WorkspaceRule> {
        self.rules.iter().find(|(k, _)| k == key).map(|(_, rule)| rule)
    }

    /// Takes a new `[workspaces]`: rules update names (a rule's name wins over a runtime
    /// rename), homes and persistence, and create the persistent workspaces that do not exist.
    /// Nothing moves: workspaces go home at hotplug.
    pub fn apply_config(&mut self, behaviour: Behaviour, rules: Vec<(WorkspaceKey, WorkspaceRule)>) -> Vec<Change<W>> {
        self.behaviour = behaviour;
        self.rules = rules;
        let mut changes = Vec::new();
        for index in 0..self.workspaces.len() {
            let ws = &self.workspaces[index];
            let (id, key) = (ws.id, ws.kind.key());
            let rule = self.rule(&key).cloned().unwrap_or_default();
            let mut updated = false;
            let name = rule.name.filter(|name| {
                let taken = self.regular_named(name).is_some_and(|other| other != id);
                if taken {
                    warn!(
                        name,
                        "a workspace rule names a workspace with a name another has; ignoring it"
                    );
                }
                !taken
            });
            let ws = &mut self.workspaces[index];
            if ws.persistent != rule.persistent {
                ws.persistent = rule.persistent;
                updated = true;
            }
            if let Some(output) = rule.output.filter(|output| ws.home.as_ref() != Some(output)) {
                ws.home = Some(output);
                updated = true;
            }
            if let Some(name) = name.filter(|name| !ws.is_special() && ws.name.as_ref() != Some(name)) {
                ws.name = Some(name);
                updated = true;
            }
            if updated {
                changes.push(Change::Updated(id));
            }
        }
        let missing: Vec<WorkspaceKey> = self
            .rules
            .iter()
            .filter(|(key, rule)| rule.persistent && self.find(key).is_none())
            .map(|(key, _)| key.clone())
            .collect();
        for key in missing {
            let output = self
                .rule(&key)
                .and_then(|rule| rule.output.clone())
                .filter(|output| self.slot(output).is_some())
                .or_else(|| self.focused_output.clone())
                .or_else(|| self.outputs.first().map(|slot| slot.name.clone()));
            self.create_key(key, output, None, &mut changes);
        }
        changes
    }

    // -----------------------------------------------------------------------------------------
    // Outputs

    /// An output was connected (01 §3.9): its workspaces come back, and it shows the one it
    /// showed when it went away, else its lowest-numbered persistent one, else its lowest
    /// numbered one, else a new one. A second report of a known output only updates its area.
    pub fn output_added(&mut self, name: &str, area: Rectangle<i32, Logical>) -> Vec<Change<W>> {
        if self.slot(name).is_some() {
            return self.output_moved(name, area);
        }
        self.removed.retain(|slot| slot.name != name);
        let mut changes = Vec::new();
        let coming: Vec<WorkspaceId> = self
            .workspaces
            .iter()
            .filter(|ws| ws.home.as_deref() == Some(name) || ws.output.is_none())
            .map(|ws| ws.id)
            .collect();
        // Hidden ones first, so that no fallback below picks a workspace that is leaving.
        for &id in &coming {
            if !self.is_visible(id) {
                self.set_output(id, Some(name.to_owned()), &mut changes);
            }
        }
        for &id in &coming {
            let Some(other) = self.shown_on(id).map(str::to_owned) else {
                continue;
            };
            changes.push(Change::Hide {
                workspace: id,
                output: other.clone(),
            });
            self.set_output(id, Some(name.to_owned()), &mut changes);
            if self.is_special(id) {
                if let Some(slot) = self.slot_mut(&other) {
                    slot.special = None;
                }
            } else {
                let fallback = self.fallback(&other, &mut changes);
                if let Some(slot) = self.slot_mut(&other) {
                    slot.active = fallback;
                }
                changes.push(Change::Show {
                    workspace: fallback,
                    output: other,
                });
            }
        }
        let on_here = |ws: &&Workspace<W>| ws.output.as_deref() == Some(name) && !ws.is_special();
        let lowest = |persistent: bool| {
            self.workspaces
                .iter()
                .filter(on_here)
                .filter(|ws| ws.persistent || !persistent)
                .min_by_key(|ws| ws.number())
                .map(|ws| ws.id)
        };
        let departed = self
            .departed
            .remove(name)
            .filter(|id| self.get(*id).is_some_and(|ws| on_here(&ws)));
        let active = match departed.or_else(|| lowest(true)).or_else(|| lowest(false)) {
            Some(id) => id,
            None => self.create_regular(Some(name.to_owned()), None, &mut changes),
        };
        let slot = OutputSlot {
            name: name.to_owned(),
            area,
            active,
            special: None,
            previous: None,
        };
        let index = self.layout_index(&slot.area);
        self.outputs.insert(index, slot);
        changes.push(Change::Show {
            workspace: active,
            output: name.to_owned(),
        });
        if self.focused_output.is_none() {
            self.focused_output = Some(name.to_owned());
            changes.push(Change::FocusOutput {
                output: name.to_owned(),
            });
            changes.push(Change::Focus { workspace: active });
        }
        finish(changes)
    }

    fn layout_index(&self, area: &Rectangle<i32, Logical>) -> usize {
        self.outputs
            .iter()
            .position(|slot| (slot.area.loc.x, slot.area.loc.y) > (area.loc.x, area.loc.y))
            .unwrap_or(self.outputs.len())
    }

    /// An output is going away (01 §3.9): what it showed is hidden, and its workspaces go to the
    /// focused output (the first remaining one if it was focused), keeping their home. Its area
    /// stays known until [`WorkspaceSet::forget_output`], for the `Hide`s.
    pub fn output_removed(&mut self, name: &str) -> Vec<Change<W>> {
        let Some(index) = self.outputs.iter().position(|slot| slot.name == name) else {
            return Vec::new();
        };
        let slot = self.outputs.remove(index);
        let mut changes = Vec::new();
        self.departed.insert(name.to_owned(), slot.active);
        if let Some(special) = slot.special {
            changes.push(Change::Hide {
                workspace: special,
                output: name.to_owned(),
            });
        }
        changes.push(Change::Hide {
            workspace: slot.active,
            output: name.to_owned(),
        });
        self.removed.push(slot);
        let focused = self.focused_output.clone().filter(|focused| focused != name);
        let heir = focused
            .clone()
            .or_else(|| self.outputs.first().map(|slot| slot.name.clone()));
        let leaving: Vec<WorkspaceId> = self
            .workspaces
            .iter()
            .filter(|ws| ws.output.as_deref() == Some(name))
            .map(|ws| ws.id)
            .collect();
        for id in leaving {
            self.set_output(id, heir.clone(), &mut changes);
        }
        if focused.is_none() {
            self.focused_output = heir.clone();
            if let Some(heir) = heir.and_then(|heir| self.slot(&heir)) {
                let (output, shown) = (heir.name.clone(), heir.special.unwrap_or(heir.active));
                changes.push(Change::FocusOutput { output });
                changes.push(Change::Focus { workspace: shown });
            }
        }
        finish(changes)
    }

    /// Forgets the area of a removed output, once its `Hide`s were applied.
    pub fn forget_output(&mut self, name: &str) {
        self.removed.retain(|slot| slot.name != name);
    }

    /// An output's place in the layout changed: what it shows moves with it (01 W15).
    pub fn output_moved(&mut self, name: &str, area: Rectangle<i32, Logical>) -> Vec<Change<W>> {
        let Some(index) = self.outputs.iter().position(|slot| slot.name == name) else {
            return Vec::new();
        };
        let mut slot = self.outputs.remove(index);
        let delta = area.loc - slot.area.loc;
        slot.area = area;
        let mut changes = Vec::new();
        if delta != Point::from((0, 0)) {
            for workspace in [Some(slot.active), slot.special].into_iter().flatten() {
                changes.push(Change::Translate { workspace, delta });
            }
        }
        let index = self.layout_index(&slot.area);
        self.outputs.insert(index, slot);
        changes
    }

    /// The output the pointer crossed onto becomes the focused output, when
    /// `focus_follows_pointer` holds (01 W10).
    pub fn pointer_on(&mut self, output: &str) -> Vec<Change<W>> {
        if !self.behaviour.focus_follows_pointer {
            return Vec::new();
        }
        self.keyboard_on(output)
    }

    /// The keyboard focus moved to something on `output`: it becomes the focused output.
    pub fn keyboard_on(&mut self, output: &str) -> Vec<Change<W>> {
        if self.focused_output.as_deref() == Some(output) || self.slot(output).is_none() {
            return Vec::new();
        }
        self.focused_output = Some(output.to_owned());
        vec![Change::FocusOutput {
            output: output.to_owned(),
        }]
    }

    /// `focus-output`: `output` becomes the focused output, and what it shows gets the
    /// keyboard. The compositor warps the pointer there.
    pub fn focus_output(&mut self, output: &str) -> Result<Vec<Change<W>>, WorkspaceError> {
        if self.outputs.is_empty() {
            return Err(WorkspaceError::NoOutputs);
        }
        let slot = self.slot(output).ok_or(WorkspaceError::NoSuchOutput)?;
        let shown = slot.special.unwrap_or(slot.active);
        let mut changes = self.keyboard_on(output);
        changes.push(Change::Focus { workspace: shown });
        Ok(changes)
    }

    // -----------------------------------------------------------------------------------------
    // Workspace operations (01 §3.8)

    fn focused(&self) -> Result<String, WorkspaceError> {
        self.focused_output
            .clone()
            .filter(|output| self.slot(output).is_some())
            .ok_or(WorkspaceError::NoOutputs)
    }

    /// `focus-workspace`: show the workspace on the focused output and focus it, pulling or
    /// swapping one another output shows as `on_other_output` says. A reference to a workspace
    /// that does not exist creates it.
    pub fn focus(&mut self, target: &WorkspaceTarget) -> Result<Vec<Change<W>>, WorkspaceError> {
        let output = self.focused()?;
        let mut changes = Vec::new();
        let id = self.resolve_or_create(target, &output, &mut changes)?;
        if self.is_special(id) {
            self.special_on(id, &output, false, &mut changes);
        } else {
            self.focus_regular(id, &output, target.is_absolute(), &mut changes);
        }
        Ok(finish(changes))
    }

    fn resolve_or_create(
        &mut self,
        target: &WorkspaceTarget,
        output: &str,
        changes: &mut Vec<Change<W>>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        Ok(match self.resolve(target)? {
            Resolved::Existing(id) => id,
            Resolved::New(key, name) => self.create_key(key, Some(output.to_owned()), name, changes),
        })
    }

    /// 01 §3.8 `focus` steps 3–7 for the regular workspace `id` on `output`.
    fn focus_regular(&mut self, id: WorkspaceId, output: &str, absolute: bool, changes: &mut Vec<Change<W>>) {
        let Some(slot) = self.slot(output) else { return };
        let (current, previous) = (slot.active, slot.previous);
        let mut id = id;
        if id == current {
            let back = previous.filter(|previous| {
                absolute && self.behaviour.back_and_forth && *previous != id && self.get(*previous).is_some()
            });
            match back {
                Some(previous) => id = previous,
                None => {
                    changes.push(Change::Focus { workspace: id });
                    return;
                }
            }
        }
        if let Some(other) = self.shown_on(id).map(str::to_owned) {
            match self.behaviour.on_other_output {
                OtherOutput::Jump => {
                    changes.extend(self.keyboard_on(&other));
                    changes.push(Change::Focus { workspace: id });
                }
                OtherOutput::Swap => {
                    changes.push(Change::Hide {
                        workspace: current,
                        output: output.to_owned(),
                    });
                    changes.push(Change::Hide {
                        workspace: id,
                        output: other.clone(),
                    });
                    self.hide_special_for_switch(output, changes);
                    self.hide_special_for_switch(&other, changes);
                    self.set_output(id, Some(output.to_owned()), changes);
                    self.set_output(current, Some(other.clone()), changes);
                    if let Some(slot) = self.slot_mut(output) {
                        slot.active = id;
                        slot.previous = Some(current);
                    }
                    if let Some(slot) = self.slot_mut(&other) {
                        slot.active = current;
                        slot.previous = Some(id);
                    }
                    changes.push(Change::Show {
                        workspace: id,
                        output: output.to_owned(),
                    });
                    changes.push(Change::Show {
                        workspace: current,
                        output: other,
                    });
                    changes.push(Change::Focus { workspace: id });
                }
                OtherOutput::Pull => {
                    changes.push(Change::Hide {
                        workspace: current,
                        output: output.to_owned(),
                    });
                    changes.push(Change::Hide {
                        workspace: id,
                        output: other.clone(),
                    });
                    self.hide_special_for_switch(output, changes);
                    self.hide_special_for_switch(&other, changes);
                    self.set_output(id, Some(output.to_owned()), changes);
                    if let Some(slot) = self.slot_mut(output) {
                        slot.active = id;
                        slot.previous = Some(current);
                    }
                    let fallback = self.fallback(&other, changes);
                    if let Some(slot) = self.slot_mut(&other) {
                        slot.active = fallback;
                    }
                    changes.push(Change::Show {
                        workspace: fallback,
                        output: other,
                    });
                    changes.push(Change::Show {
                        workspace: id,
                        output: output.to_owned(),
                    });
                    changes.push(Change::Focus { workspace: id });
                }
            }
            return;
        }
        // Hidden, on this output or another.
        changes.push(Change::Hide {
            workspace: current,
            output: output.to_owned(),
        });
        self.hide_special_for_switch(output, changes);
        self.set_output(id, Some(output.to_owned()), changes);
        if let Some(slot) = self.slot_mut(output) {
            slot.previous = Some(current);
            slot.active = id;
        }
        changes.push(Change::Show {
            workspace: id,
            output: output.to_owned(),
        });
        changes.push(Change::Focus { workspace: id });
    }

    /// Hides the special workspace `output` shows, when switching its regular workspace does
    /// (`hide_special_on_switch`).
    fn hide_special_for_switch(&mut self, output: &str, changes: &mut Vec<Change<W>>) {
        if self.behaviour.hide_special_on_switch {
            self.hide_special_on(output, changes);
        }
    }

    fn hide_special_on(&mut self, output: &str, changes: &mut Vec<Change<W>>) {
        let Some(slot) = self.slot_mut(output) else { return };
        if let Some(special) = slot.special.take() {
            changes.push(Change::Hide {
                workspace: special,
                output: output.to_owned(),
            });
        }
    }

    /// What `output` falls back to when its active workspace leaves: its previous one if that is
    /// hidden and on it, else its lowest-numbered hidden workspace, else a new one.
    fn fallback(&mut self, output: &str, changes: &mut Vec<Change<W>>) -> WorkspaceId {
        let hidden_here = |set: &Self, id: WorkspaceId| {
            set.get(id)
                .is_some_and(|ws| !ws.is_special() && ws.output.as_deref() == Some(output) && !set.is_visible(id))
        };
        let previous = self.slot(output).and_then(|slot| slot.previous);
        if let Some(previous) = previous.filter(|id| hidden_here(self, *id)) {
            return previous;
        }
        let lowest = self
            .workspaces
            .iter()
            .filter(|ws| hidden_here(self, ws.id))
            .min_by_key(|ws| ws.number())
            .map(|ws| ws.id);
        match lowest {
            Some(id) => id,
            None => self.create_regular(Some(output.to_owned()), None, changes),
        }
    }

    fn set_output(&mut self, id: WorkspaceId, output: Option<String>, changes: &mut Vec<Change<W>>) {
        if let Some(ws) = self.ws_mut(id) {
            if ws.output != output {
                ws.output = output;
                changes.push(Change::Updated(id));
            }
        }
    }

    /// Shows the special workspace `id` over `output`, or with `toggle` hides it when it is
    /// shown there already (01 §3.8 `toggle_special`).
    fn special_on(&mut self, id: WorkspaceId, output: &str, toggle: bool, changes: &mut Vec<Change<W>>) {
        match self.shown_on(id).map(str::to_owned) {
            Some(shown) if shown == output => {
                if !toggle {
                    changes.push(Change::Focus { workspace: id });
                    return;
                }
                self.hide_special_on(output, changes);
                if let Some(slot) = self.slot(output) {
                    changes.push(Change::Focus { workspace: slot.active });
                }
            }
            shown => {
                if let Some(other) = shown {
                    self.hide_special_on(&other, changes);
                }
                self.hide_special_on(output, changes);
                self.set_output(id, Some(output.to_owned()), changes);
                if let Some(slot) = self.slot_mut(output) {
                    slot.special = Some(id);
                }
                changes.push(Change::Show {
                    workspace: id,
                    output: output.to_owned(),
                });
                changes.push(Change::Focus { workspace: id });
            }
        }
    }

    /// `toggle-special-workspace`: show the special workspace `name` over the focused output
    /// (created if needed), or hide it if it is shown there.
    pub fn toggle_special(&mut self, name: &str) -> Result<Vec<Change<W>>, WorkspaceError> {
        let output = self.focused()?;
        validate_special_name(name).map_err(WorkspaceError::InvalidName)?;
        let mut changes = Vec::new();
        let id = match self.special_named(name) {
            Some(id) => id,
            None => self.create_key(
                WorkspaceKey::Special(name.to_owned()),
                Some(output.clone()),
                None,
                &mut changes,
            ),
        };
        self.special_on(id, &output, true, &mut changes);
        Ok(finish(changes))
    }

    /// ext-workspace `activate`: show the workspace on its own output (a special one as that
    /// output's shown special workspace).
    pub fn show(&mut self, id: WorkspaceId) -> Vec<Change<W>> {
        let Some(output) = self.get(id).and_then(|ws| ws.output.clone()) else {
            return Vec::new();
        };
        if self.slot(&output).is_none() {
            return Vec::new();
        }
        let mut changes = Vec::new();
        if self.is_special(id) {
            self.special_on(id, &output, false, &mut changes);
        } else {
            self.focus_regular(id, &output, false, &mut changes);
        }
        finish(changes)
    }

    /// ext-workspace `deactivate` of a special workspace: hide it.
    pub fn hide_special(&mut self, id: WorkspaceId) -> Vec<Change<W>> {
        let mut changes = Vec::new();
        if !self.is_special(id) {
            return changes;
        }
        if let Some(output) = self.shown_on(id).map(str::to_owned) {
            self.hide_special_on(&output, &mut changes);
            if let Some(slot) = self.slot(&output) {
                changes.push(Change::Focus { workspace: slot.active });
            }
        }
        changes
    }

    /// `move-window-to-workspace`: `family` (a transient family, each member with its offset
    /// relative to its workspace's output) joins `target` on top of its windows. With `follow`
    /// the target is then shown and focused as `focus` would; without it, the source workspace
    /// gets the keyboard back if the family had it.
    pub fn move_family(
        &mut self,
        family: &[(W, Point<i32, Logical>)],
        target: &WorkspaceTarget,
        follow: bool,
    ) -> Result<Vec<Change<W>>, WorkspaceError> {
        let output = self.focused()?;
        let Some((first, _)) = family.first() else {
            return Ok(Vec::new());
        };
        let source = self.workspace_of(first).ok_or(WorkspaceError::NoSuchWindow)?;
        let mut changes = Vec::new();
        let to = self.resolve_or_create(target, &output, &mut changes)?;
        if to == source {
            return Ok(finish(changes));
        }
        let in_family = |window: &Option<W>| window.as_ref().is_some_and(|w| family.iter().any(|(f, _)| f == w));
        let had_focus = self.get(source).is_some_and(|ws| in_family(&ws.last_focus));
        let mut moved = Vec::new();
        for (window, offset) in family {
            let Some(from) = self.workspace_of(window) else {
                continue;
            };
            let Some(ws) = self.ws_mut(from) else { continue };
            let Some(index) = ws.members.iter().position(|member| member.window == *window) else {
                continue;
            };
            let member = ws.members.remove(index);
            if ws.last_focus.as_ref() == Some(window) {
                ws.last_focus = None;
            }
            let was_fullscreen = ws.fullscreen.as_ref() == Some(window);
            if was_fullscreen {
                ws.fullscreen = None;
                changes.push(Change::Updated(from));
            }
            if let Some(target) = self.ws_mut(to) {
                if was_fullscreen && target.fullscreen.is_none() {
                    target.fullscreen = Some(window.clone());
                    changes.push(Change::Updated(to));
                }
                target.members.push(Member {
                    window: window.clone(),
                    parked: Some(*offset),
                    minimized: member.minimized,
                });
            }
            moved.push(Change::Moved {
                window: window.clone(),
                from,
                to,
            });
        }
        // The moves come after the target is shown: a `Hide` or `Show` the target gets on the
        // way must find the moved windows parked, not already mapped where they end up.
        if follow {
            if self.is_special(to) {
                self.special_on(to, &output, false, &mut changes);
            } else {
                // Not back-and-forth: the window's new workspace is the one to show.
                self.focus_regular(to, &output, false, &mut changes);
            }
        } else if had_focus {
            changes.push(Change::Focus { workspace: source });
        }
        changes.extend(moved);
        Ok(finish(changes))
    }

    /// The members `windows` of `from` (each with its offset from the workspace's output, for one
    /// the space holds) join `to` on top of its windows, parked, without anything being shown,
    /// hidden or focused: the windows that are on every workspace of an output go along when it
    /// shows another ([`crate::placement`]). A fullscreen window stays: fullscreen is a
    /// workspace's. The moves, for the batch that shows `to`.
    pub fn carry(&mut self, windows: &[(W, Point<i32, Logical>)], from: WorkspaceId, to: WorkspaceId) -> Vec<Change<W>> {
        let mut changes = Vec::new();
        if from == to || self.get(to).is_none() {
            return changes;
        }
        for (window, offset) in windows {
            let Some(ws) = self.ws_mut(from) else {
                break;
            };
            if ws.fullscreen.as_ref() == Some(window) {
                continue;
            }
            let Some(index) = ws.members.iter().position(|member| member.window == *window) else {
                continue;
            };
            let member = ws.members.remove(index);
            if ws.last_focus.as_ref() == Some(window) {
                ws.last_focus = None;
            }
            if let Some(target) = self.ws_mut(to) {
                target.members.push(Member {
                    window: window.clone(),
                    parked: Some(member.parked.unwrap_or(*offset)),
                    minimized: member.minimized,
                });
            }
            changes.push(Change::Moved { window: window.clone(), from, to });
        }
        changes
    }

    /// `rename-workspace`: `None` or `""` removes the name.
    pub fn rename(&mut self, id: WorkspaceId, name: Option<String>) -> Result<Vec<Change<W>>, WorkspaceError> {
        let ws = self.get(id).ok_or(WorkspaceError::NoSuchWorkspace)?;
        if ws.is_special() {
            return Err(WorkspaceError::NotRegular);
        }
        let name = name.filter(|name| !name.is_empty());
        if let Some(name) = &name {
            validate_name(name).map_err(WorkspaceError::InvalidName)?;
            if self.regular_named(name).is_some_and(|other| other != id) {
                return Err(WorkspaceError::NameTaken);
            }
        }
        let Some(ws) = self.ws_mut(id) else {
            return Err(WorkspaceError::NoSuchWorkspace);
        };
        if ws.name == name {
            return Ok(Vec::new());
        }
        ws.name = name;
        Ok(vec![Change::Updated(id)])
    }

    /// `move-workspace-to-output` and ext-workspace `assign`: the workspace goes to `output`,
    /// which becomes its home; a shown one is shown there (and the output it left falls back),
    /// a hidden one stays hidden.
    pub fn move_to_output(&mut self, id: WorkspaceId, output: &str) -> Result<Vec<Change<W>>, WorkspaceError> {
        if self.outputs.is_empty() {
            return Err(WorkspaceError::NoOutputs);
        }
        if self.slot(output).is_none() {
            return Err(WorkspaceError::NoSuchOutput);
        }
        let ws = self.get(id).ok_or(WorkspaceError::NoSuchWorkspace)?;
        if ws.output.as_deref() == Some(output) {
            return Ok(Vec::new());
        }
        let special = ws.is_special();
        let mut changes = Vec::new();
        let shown = self.shown_on(id).map(str::to_owned);
        if let Some(other) = &shown {
            changes.push(Change::Hide {
                workspace: id,
                output: other.clone(),
            });
            if special {
                if let Some(slot) = self.slot_mut(other) {
                    slot.special = None;
                }
            } else {
                let fallback = self.fallback(other, &mut changes);
                if let Some(slot) = self.slot_mut(other) {
                    slot.active = fallback;
                }
                changes.push(Change::Show {
                    workspace: fallback,
                    output: other.clone(),
                });
            }
        }
        self.set_output(id, Some(output.to_owned()), &mut changes);
        if let Some(ws) = self.ws_mut(id) {
            ws.home = Some(output.to_owned());
        }
        changes.push(Change::Updated(id));
        if shown.is_some() {
            if special {
                self.special_on(id, output, false, &mut changes);
            } else {
                self.focus_regular(id, output, false, &mut changes);
                // `focus_regular` gave the keyboard to the workspace; the output follows.
                let focus = changes.pop();
                changes.extend(self.keyboard_on(output));
                changes.extend(focus);
            }
        }
        Ok(finish(changes))
    }

    // -----------------------------------------------------------------------------------------
    // Windows

    /// A managed window joins workspace `to`; `parked` is its offset when `to` is hidden.
    pub fn add_window(&mut self, window: W, to: WorkspaceId, parked: Option<Point<i32, Logical>>) {
        if let Some(ws) = self.ws_mut(to) {
            ws.members.push(Member {
                window,
                parked,
                minimized: false,
            });
        }
    }

    /// A window went away; returns the workspace it was a member of.
    pub fn remove_window(&mut self, window: &W) -> Option<WorkspaceId> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|ws| ws.members.iter().any(|member| member.window == *window))?;
        ws.members.retain(|member| member.window != *window);
        if ws.last_focus.as_ref() == Some(window) {
            ws.last_focus = None;
        }
        if ws.fullscreen.as_ref() == Some(window) {
            ws.fullscreen = None;
        }
        Some(ws.id)
    }

    /// `window` got the keyboard focus: it is its workspace's last focus.
    pub fn set_last_focus(&mut self, window: &W) {
        if let Some(ws) = self
            .workspaces
            .iter_mut()
            .find(|ws| ws.members.iter().any(|member| member.window == *window))
        {
            ws.last_focus = Some(window.clone());
        }
    }

    /// Records whether `window` is its workspace's fullscreen window; returns the window that
    /// was fullscreen before on that workspace and must be unfullscreened.
    pub fn set_fullscreen(&mut self, window: &W, on: bool) -> Option<W> {
        let ws = self
            .workspaces
            .iter_mut()
            .find(|ws| ws.members.iter().any(|member| member.window == *window))?;
        if on {
            ws.fullscreen
                .replace(window.clone())
                .filter(|previous| previous != window)
        } else {
            if ws.fullscreen.as_ref() == Some(window) {
                ws.fullscreen = None;
            }
            None
        }
    }

    /// Records the offset of `window`, a member of `id` leaving the space (for a `Hide`), or
    /// moving while parked.
    pub fn park(&mut self, id: WorkspaceId, window: &W, offset: Point<i32, Logical>) {
        if let Some(member) = self
            .ws_mut(id)
            .and_then(|ws| ws.members.iter_mut().find(|member| member.window == *window))
        {
            member.parked = Some(offset);
        }
    }

    /// Hands out the parked members of `id` that are not minimized, bottom → top, for a `Show`.
    pub fn unpark(&mut self, id: WorkspaceId) -> Vec<(W, Point<i32, Logical>)> {
        let Some(ws) = self.ws_mut(id) else { return Vec::new() };
        ws.members
            .iter_mut()
            .filter(|member| !member.minimized)
            .filter_map(|member| Some((member.window.clone(), member.parked.take()?)))
            .collect()
    }

    /// Hands out the parked offset of `window` if its workspace is shown and it is not
    /// minimized: where a window `Moved` to a shown workspace is mapped.
    pub fn unpark_window(&mut self, window: &W) -> Option<Point<i32, Logical>> {
        let id = self.workspace_of(window)?;
        if !self.is_visible(id) {
            return None;
        }
        let member = self
            .ws_mut(id)?
            .members
            .iter_mut()
            .find(|member| member.window == *window && !member.minimized)?;
        member.parked.take()
    }

    /// `window` was minimized at `offset` (relative to its workspace's output).
    pub fn minimize(&mut self, window: &W, offset: Point<i32, Logical>) {
        if let Some(member) = self
            .workspaces
            .iter_mut()
            .flat_map(|ws| &mut ws.members)
            .find(|member| member.window == *window)
        {
            member.parked = Some(offset);
            member.minimized = true;
        }
    }

    /// `window` is restored: returns its offset if its workspace is shown (the compositor maps
    /// it there); on a hidden workspace it stays parked until the workspace is shown.
    pub fn unminimize(&mut self, window: &W) -> Option<Point<i32, Logical>> {
        let member = self
            .workspaces
            .iter_mut()
            .flat_map(|ws| &mut ws.members)
            .find(|member| member.window == *window)?;
        member.minimized = false;
        self.unpark_window(window)
    }

    /// Destroys the workspaces that are hidden, empty and not persistent (01 W6).
    pub fn gc(&mut self) -> Vec<Change<W>> {
        let doomed: Vec<WorkspaceId> = self
            .workspaces
            .iter()
            .filter(|ws| ws.members.is_empty() && !ws.persistent && !self.is_visible(ws.id))
            .map(|ws| ws.id)
            .collect();
        if doomed.is_empty() {
            return Vec::new();
        }
        self.workspaces.retain(|ws| !doomed.contains(&ws.id));
        self.departed.retain(|_, id| !doomed.contains(id));
        for slot in &mut self.outputs {
            if slot.previous.is_some_and(|id| doomed.contains(&id)) {
                slot.previous = None;
            }
        }
        doomed.into_iter().map(Change::Destroyed).collect()
    }

    // -----------------------------------------------------------------------------------------
    // Invariants (01 §3.3)

    /// Checks the model's invariants (after the compositor applied a batch of changes).
    pub fn check(&self) -> Result<(), String> {
        let mut shown = Vec::new();
        for slot in &self.outputs {
            let active = self
                .get(slot.active)
                .ok_or(format!("{} shows a missing workspace", slot.name))?;
            if active.is_special() {
                return Err(format!("{}'s active workspace is special", slot.name));
            }
            shown.push(slot.active);
            if let Some(special) = slot.special {
                let ws = self
                    .get(special)
                    .ok_or(format!("{} shows a missing special workspace", slot.name))?;
                if !ws.is_special() {
                    return Err(format!("{}'s special workspace is regular", slot.name));
                }
                shown.push(special);
            }
            for id in [Some(slot.active), slot.special].into_iter().flatten() {
                if self.get(id).and_then(|ws| ws.output.as_deref()) != Some(&slot.name) {
                    return Err(format!("{:?} is shown on {} but is not on it", id, slot.name));
                }
            }
        }
        let mut sorted = shown.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != shown.len() {
            return Err("a workspace is shown on two outputs".into());
        }
        let mut windows: Vec<&W> = Vec::new();
        let mut numbers = Vec::new();
        let mut names = Vec::new();
        let mut specials = Vec::new();
        for ws in &self.workspaces {
            match &ws.output {
                Some(output) if self.slot(output).is_none() => {
                    return Err(format!("{:?} is on {output}, which is not connected", ws.id))
                }
                None if !self.outputs.is_empty() => return Err(format!("{:?} dangles next to outputs", ws.id)),
                _ => {}
            }
            match &ws.kind {
                WorkspaceKind::Regular { number } => {
                    if !(1..=MAX_NUMBER).contains(number) {
                        return Err(format!("{:?} has number {number}", ws.id));
                    }
                    numbers.push(*number);
                    if let Some(name) = &ws.name {
                        names.push(name.clone());
                    }
                }
                WorkspaceKind::Special { name } => {
                    if ws.name.is_some() {
                        return Err(format!("special {:?} has a name", ws.id));
                    }
                    specials.push(name.clone());
                }
            }
            let visible = self.is_visible(ws.id);
            for member in &ws.members {
                if windows.contains(&&member.window) {
                    return Err("a window is a member twice".into());
                }
                windows.push(&member.window);
                let in_space = visible && !member.minimized;
                if in_space == member.parked.is_some() {
                    return Err(format!(
                        "a member of {:?} (visible {visible}, minimized {}) is {}parked",
                        ws.id,
                        member.minimized,
                        if in_space { "" } else { "not " }
                    ));
                }
            }
            for window in [&ws.last_focus, &ws.fullscreen].into_iter().flatten() {
                if !ws.members.iter().any(|member| member.window == *window) {
                    return Err(format!("{:?} remembers a window that is not a member", ws.id));
                }
            }
        }
        if !unique(numbers) || !unique(specials) || !unique(names) {
            return Err("two workspaces share a number or a name".into());
        }
        if self.outputs.is_empty() != self.focused_output.is_none() {
            return Err("the focused output is wrong".into());
        }
        if let Some(focused) = &self.focused_output {
            if self.slot(focused).is_none() {
                return Err(format!("the focused output {focused} is not connected"));
            }
        }
        for pair in self.outputs.windows(2) {
            let (a, b) = (pair[0].area.loc, pair[1].area.loc);
            if (a.x, a.y) > (b.x, b.y) {
                return Err("the outputs are out of layout order".into());
            }
        }
        Ok(())
    }
}

/// Whether no two items are equal.
fn unique<T: Ord>(mut list: Vec<T>) -> bool {
    let len = list.len();
    list.sort();
    list.dedup();
    list.len() == len
}

/// Drops repeated `Updated`s, keeping the first.
fn finish<W: PartialEq>(changes: Vec<Change<W>>) -> Vec<Change<W>> {
    let mut out: Vec<Change<W>> = Vec::with_capacity(changes.len());
    for change in changes {
        if matches!(change, Change::Updated(_)) && out.contains(&change) {
            continue;
        }
        out.push(change);
    }
    out
}

#[cfg(test)]
mod tests {
    use skarn_ipc::WorkspaceRef;

    use super::*;
    use crate::workspace::reference::WorkspaceTarget;

    type Win = u32;

    fn area(x: i32, y: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (1000, 800).into())
    }

    fn at(x: i32, y: i32) -> Point<i32, Logical> {
        Point::from((x, y))
    }

    fn n(number: u32) -> WorkspaceTarget {
        WorkspaceTarget::Ref(WorkspaceRef::Number(number))
    }

    fn r(reference: &str) -> WorkspaceTarget {
        WorkspaceTarget::Ref(reference.parse().unwrap())
    }

    /// The model driven as the compositor drives it: a space of windows at global positions,
    /// with every change applied (parking on `Hide`, mapping on `Show`, …) and the invariants
    /// checked after every batch, from the model's side and from the space's.
    struct Sim {
        set: WorkspaceSet<Win>,
        /// Bottom → top, at global positions.
        space: Vec<(Win, Point<i32, Logical>)>,
        /// Every window that exists, with its offset in its workspace's output when it opened:
        /// nothing a workspace does moves a window within its output.
        windows: Vec<(Win, Point<i32, Logical>)>,
        /// Removed outputs to forget once their `Hide`s are applied.
        removed: Vec<String>,
        next_window: Win,
    }

    impl Sim {
        fn new(behaviour: Behaviour) -> Self {
            Sim::with_rules(behaviour, Vec::new())
        }

        fn with_rules(behaviour: Behaviour, rules: Vec<(WorkspaceKey, WorkspaceRule)>) -> Self {
            let sim = Sim {
                set: WorkspaceSet::new(behaviour, rules),
                space: Vec::new(),
                windows: Vec::new(),
                removed: Vec::new(),
                next_window: 1,
            };
            sim.verify();
            sim
        }

        /// Two outputs side by side: A (focused, showing 1) and B (showing 2).
        fn two(behaviour: Behaviour) -> Self {
            let mut sim = Sim::new(behaviour);
            sim.add_output("A", area(0, 0));
            sim.add_output("B", area(1000, 0));
            sim
        }

        fn origin(&self, output: &str) -> Point<i32, Logical> {
            self.set.output_area(output).expect("a known output").loc
        }

        fn members(&self, id: WorkspaceId) -> Vec<Win> {
            self.set
                .get(id)
                .map(|ws| ws.members.iter().map(|member| member.window).collect())
                .unwrap_or_default()
        }

        fn apply(&mut self, changes: Vec<Change<Win>>) -> Vec<Change<Win>> {
            for change in &changes {
                match change {
                    Change::Hide { workspace, output } => {
                        let origin = self.origin(output);
                        // The members the space holds: those not parked.
                        let members: Vec<Win> = self
                            .set
                            .get(*workspace)
                            .map(|ws| {
                                ws.members
                                    .iter()
                                    .filter(|m| m.parked.is_none())
                                    .map(|m| m.window)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut kept = Vec::new();
                        for (window, location) in std::mem::take(&mut self.space) {
                            if members.contains(&window) {
                                self.set.park(*workspace, &window, location - origin);
                            } else {
                                kept.push((window, location));
                            }
                        }
                        self.space = kept;
                    }
                    Change::Show { workspace, output } => {
                        let origin = self.origin(output);
                        for (window, offset) in self.set.unpark(*workspace) {
                            // Mapping a mapped window moves it (and raises it).
                            self.space.retain(|(w, _)| *w != window);
                            self.space.push((window, origin + offset));
                        }
                    }
                    Change::Translate { workspace, delta } => {
                        let members = self.members(*workspace);
                        for (window, location) in &mut self.space {
                            if members.contains(window) {
                                *location += *delta;
                            }
                        }
                    }
                    Change::Moved { window, to, .. } => {
                        if !self.set.is_visible(*to) {
                            self.space.retain(|(w, _)| w != window);
                        } else if let Some(offset) = self.set.unpark_window(window) {
                            self.space.retain(|(w, _)| w != window);
                            let output = self.set.get(*to).and_then(|ws| ws.output.clone()).unwrap();
                            let origin = self.origin(&output);
                            self.space.push((*window, origin + offset));
                        }
                    }
                    Change::Focus { .. }
                    | Change::FocusOutput { .. }
                    | Change::Created(_)
                    | Change::Destroyed(_)
                    | Change::Updated(_) => {}
                }
            }
            for name in std::mem::take(&mut self.removed) {
                self.set.forget_output(&name);
            }
            self.verify();
            changes
        }

        fn verify(&self) {
            if let Err(err) = self.set.check() {
                panic!("{err}\n{:#?}", self.set);
            }
            let mut expected: Vec<Win> = self
                .set
                .iter()
                .filter(|ws| self.set.is_visible(ws.id))
                .flat_map(|ws| &ws.members)
                .filter(|member| !member.minimized)
                .map(|member| member.window)
                .collect();
            expected.sort();
            let mut actual: Vec<Win> = self.space.iter().map(|(window, _)| *window).collect();
            actual.sort();
            assert_eq!(actual, expected, "the space holds exactly the shown windows");
            for (window, offset) in &self.windows {
                assert!(
                    self.set.workspace_of(window).is_some(),
                    "window {window} has no workspace"
                );
                assert_eq!(self.offset(*window), *offset, "window {window} moved within its output");
            }
        }

        fn add_output(&mut self, name: &str, area: Rectangle<i32, Logical>) -> Vec<Change<Win>> {
            let changes = self.set.output_added(name, area);
            self.apply(changes)
        }

        fn remove_output(&mut self, name: &str) -> Vec<Change<Win>> {
            let changes = self.set.output_removed(name);
            self.removed.push(name.to_owned());
            self.apply(changes)
        }

        /// Opens a window where a new window goes, at an offset of (10w, 5w) in its output.
        fn open(&mut self) -> Win {
            let window = self.next_window;
            self.next_window += 1;
            let (id, changes) = self.set.target_for_new_window();
            self.apply(changes);
            let offset = at(10 * window as i32 % 700, 5 * window as i32 % 500);
            let visible = self.set.shown_on(id).map(str::to_owned);
            match visible {
                Some(output) => {
                    self.set.add_window(window, id, None);
                    let origin = self.origin(&output);
                    self.space.push((window, origin + offset));
                }
                None => self.set.add_window(window, id, Some(offset)),
            }
            self.windows.push((window, offset));
            self.verify();
            window
        }

        fn close(&mut self, window: Win) {
            self.set.remove_window(&window);
            self.space.retain(|(w, _)| *w != window);
            self.windows.retain(|(w, _)| *w != window);
            self.verify();
        }

        fn location(&self, window: Win) -> Option<Point<i32, Logical>> {
            self.space
                .iter()
                .find(|(w, _)| *w == window)
                .map(|(_, location)| *location)
        }

        /// Its offset relative to its workspace's output: from the space, or parked.
        fn offset(&self, window: Win) -> Point<i32, Logical> {
            let id = self.set.workspace_of(&window).unwrap();
            match self.location(window) {
                Some(location) => {
                    let output = self.set.get(id).and_then(|ws| ws.output.clone()).unwrap();
                    location - self.origin(&output)
                }
                None => self.set.member(&window).and_then(|member| member.parked).unwrap(),
            }
        }

        fn focus(&mut self, target: WorkspaceTarget) -> Result<Vec<Change<Win>>, WorkspaceError> {
            let changes = self.set.focus(&target)?;
            Ok(self.apply(changes))
        }

        fn toggle(&mut self, name: &str) -> Result<Vec<Change<Win>>, WorkspaceError> {
            let changes = self.set.toggle_special(name)?;
            Ok(self.apply(changes))
        }

        fn move_window(
            &mut self,
            window: Win,
            target: WorkspaceTarget,
            follow: bool,
        ) -> Result<Vec<Change<Win>>, WorkspaceError> {
            let family = [(window, self.offset(window))];
            let changes = self.set.move_family(&family, &target, follow)?;
            Ok(self.apply(changes))
        }

        fn move_to_output(&mut self, id: WorkspaceId, output: &str) -> Result<Vec<Change<Win>>, WorkspaceError> {
            let changes = self.set.move_to_output(id, output)?;
            Ok(self.apply(changes))
        }

        fn minimize(&mut self, window: Win) {
            let offset = self.offset(window);
            self.set.minimize(&window, offset);
            self.space.retain(|(w, _)| *w != window);
            self.verify();
        }

        fn restore(&mut self, window: Win) {
            if let Some(offset) = self.set.unminimize(&window) {
                let id = self.set.workspace_of(&window).unwrap();
                let output = self.set.get(id).and_then(|ws| ws.output.clone()).unwrap();
                let origin = self.origin(&output);
                self.space.push((window, origin + offset));
            }
            self.verify();
        }

        fn gc(&mut self) -> Vec<Change<Win>> {
            let changes = self.set.gc();
            self.apply(changes)
        }

        fn id(&self, number: u32) -> WorkspaceId {
            self.set
                .iter()
                .find(|ws| ws.number() == Some(number))
                .map(|ws| ws.id)
                .unwrap()
        }

        fn special(&self, name: &str) -> WorkspaceId {
            self.set.special_named(name).unwrap()
        }

        fn active(&self, output: &str) -> u32 {
            let id = self.set.slot(output).unwrap().active;
            self.set.get(id).unwrap().number().unwrap()
        }

        fn shown_special(&self, output: &str) -> Option<WorkspaceId> {
            self.set.slot(output).unwrap().special
        }

        fn previous(&self, output: &str) -> Option<u32> {
            let id = self.set.slot(output).unwrap().previous?;
            self.set.get(id)?.number()
        }

        fn output_of(&self, id: WorkspaceId) -> Option<String> {
            self.set.get(id).unwrap().output.clone()
        }

        /// Opens a window on workspace `number` of the focused output and comes back.
        fn open_on(&mut self, number: u32) -> Win {
            let back = self
                .set
                .focused_output()
                .and_then(|output| self.set.slot(output))
                .unwrap()
                .active;
            self.focus(n(number)).unwrap();
            let window = self.open();
            self.focus(WorkspaceTarget::Id(back)).unwrap();
            window
        }
    }

    fn behaviour(on_other_output: OtherOutput) -> Behaviour {
        Behaviour {
            on_other_output,
            ..Behaviour::default()
        }
    }

    fn focuses(changes: &[Change<Win>]) -> Vec<WorkspaceId> {
        changes
            .iter()
            .filter_map(|change| match change {
                Change::Focus { workspace } => Some(*workspace),
                _ => None,
            })
            .collect()
    }

    // ---------------------------------------------------------------------------------------
    // focus (01 §3.8)

    #[test]
    fn carried_windows_join_the_workspace_their_output_shows() {
        let mut set = WorkspaceSet::<Win>::new(Behaviour::default(), Vec::new());
        set.output_added("A", area(0, 0));
        let one = set.slot("A").unwrap().active;
        for window in [1, 2, 3, 4] {
            set.add_window(window, one, None);
        }
        // 3 is fullscreen (it stays with its workspace) and 4 minimized (it goes as it is).
        set.set_fullscreen(&3, true);
        set.park(one, &4, at(7, 9));
        set.set_last_focus(&2);
        let changes = set.focus(&n(2)).unwrap();
        let two = set.slot("A").unwrap().active;
        assert_ne!(one, two);
        // What the compositor does before it applies the batch.
        let carried = set.carry(&[(2, at(40, 50)), (3, at(0, 0)), (4, at(1, 1)), (9, at(0, 0))], one, two);
        assert_eq!(
            carried,
            [
                Change::Moved { window: 2, from: one, to: two },
                Change::Moved { window: 4, from: one, to: two }
            ]
        );
        let members = |set: &WorkspaceSet<Win>, id| -> Vec<Win> {
            set.get(id).unwrap().members.iter().map(|member| member.window).collect()
        };
        assert_eq!(members(&set, one), [1, 3]);
        assert_eq!(members(&set, two), [2, 4]);
        assert_eq!(set.member(&2).unwrap().parked, Some(at(40, 50)), "where it is on the output");
        assert_eq!(set.member(&4).unwrap().parked, Some(at(7, 9)), "where it was parked already");
        assert_eq!(set.get(one).unwrap().last_focus, None, "the workspace it left does not remember it");
        // The batch, as the compositor applies it: what the hidden workspace still holds is
        // parked, what the shown one holds comes up.
        assert!(changes.contains(&Change::Hide { workspace: one, output: "A".into() }));
        for window in [1, 3] {
            set.park(one, &window, at(0, 0));
        }
        assert_eq!(set.unpark(two), [(2, at(40, 50)), (4, at(7, 9))]);
        // Nothing to carry to the workspace itself, or to one that is not there.
        assert!(set.carry(&[(2, at(0, 0))], two, two).is_empty());
        assert_eq!(members(&set, two), [2, 4]);
    }

    #[test]
    fn focusing_a_hidden_workspace_shows_it_and_parks_the_old_one() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        assert_eq!(sim.active("A"), 1);
        let window = sim.open();
        let before = sim.location(window).unwrap();
        let changes = sim.focus(n(2)).unwrap();
        let (one, two) = (sim.id(1), sim.id(2));
        assert_eq!(
            changes,
            vec![
                Change::Created(two),
                Change::Hide {
                    workspace: one,
                    output: "A".into()
                },
                Change::Show {
                    workspace: two,
                    output: "A".into()
                },
                Change::Focus { workspace: two },
            ]
        );
        assert_eq!(sim.active("A"), 2);
        assert_eq!(sim.previous("A"), Some(1));
        assert_eq!(sim.location(window), None);
        assert_eq!(sim.set.member(&window).unwrap().parked, Some(before));
        sim.focus(n(1)).unwrap();
        assert_eq!(sim.location(window), Some(before), "the window comes back where it was");
        // Focusing the shown workspace only focuses it.
        assert_eq!(sim.focus(n(1)).unwrap(), vec![Change::Focus { workspace: one }]);
        // So does a special reference to a special workspace shown here, and "name:".
        sim.set.rename(one, Some("web".into())).unwrap();
        assert_eq!(
            sim.focus(r("name:web")).unwrap(),
            vec![Change::Focus { workspace: one }]
        );
    }

    #[test]
    fn focusing_a_workspace_shown_elsewhere_swaps_by_default() {
        let mut sim = Sim::two(Behaviour::default());
        let a = sim.open();
        sim.set.keyboard_on("B");
        let b = sim.open();
        sim.set.keyboard_on("A");
        let (a_offset, b_offset) = (sim.offset(a), sim.offset(b));
        let changes = sim.focus(n(2)).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (2, 1));
        assert_eq!((sim.previous("A"), sim.previous("B")), (Some(1), Some(2)));
        assert_eq!(focuses(&changes), vec![sim.id(2)]);
        assert_eq!(sim.set.focused_output(), Some("A"));
        // Positions are kept relative to the output that shows them.
        assert_eq!(sim.location(b), Some(sim.origin("A") + b_offset));
        assert_eq!(sim.location(a), Some(sim.origin("B") + a_offset));
        assert_eq!(sim.output_of(sim.id(1)).as_deref(), Some("B"));
        assert!(changes.contains(&Change::Updated(sim.id(1))) && changes.contains(&Change::Updated(sim.id(2))));
    }

    #[test]
    fn pulling_leaves_the_other_output_its_previous_or_a_hidden_or_a_new_workspace() {
        // B has no previous and nothing hidden: it gets a new workspace.
        let mut sim = Sim::two(behaviour(OtherOutput::Pull));
        sim.focus(n(2)).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (2, 3));
        assert_eq!(sim.previous("A"), Some(1));
        assert_eq!(sim.output_of(sim.id(1)).as_deref(), Some("A"), "1 stays on A, hidden");

        // B's previous, hidden on B, comes back.
        let mut sim = Sim::two(behaviour(OtherOutput::Pull));
        sim.set.keyboard_on("B");
        sim.focus(n(5)).unwrap();
        sim.open();
        sim.focus(n(4)).unwrap();
        sim.open();
        sim.set.keyboard_on("A");
        assert_eq!((sim.active("B"), sim.previous("B")), (4, Some(5)));
        sim.focus(n(4)).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (4, 5));

        // B's previous is on another output now: B's lowest-numbered hidden workspace.
        let mut sim = Sim::two(behaviour(OtherOutput::Pull));
        sim.set.keyboard_on("B");
        for number in [9, 7, 6, 8] {
            sim.focus(n(number)).unwrap();
            sim.open();
        }
        sim.gc();
        assert_eq!((sim.active("B"), sim.previous("B")), (8, Some(6)));
        sim.move_to_output(sim.id(6), "A").unwrap();
        sim.set.keyboard_on("A");
        sim.focus(n(8)).unwrap();
        assert_eq!(sim.active("B"), 7, "7 and 9 are hidden on B");
    }

    #[test]
    fn jumping_moves_the_focus_and_nothing_else() {
        let mut sim = Sim::two(behaviour(OtherOutput::Jump));
        let changes = sim.focus(n(2)).unwrap();
        assert_eq!(
            changes,
            vec![
                Change::FocusOutput { output: "B".into() },
                Change::Focus { workspace: sim.id(2) }
            ]
        );
        assert_eq!((sim.active("A"), sim.active("B")), (1, 2));
        assert_eq!(sim.set.focused_output(), Some("B"));
    }

    #[test]
    fn back_and_forth_goes_to_the_previous_workspace_on_an_absolute_reference_only() {
        let mut sim = Sim::new(Behaviour {
            back_and_forth: true,
            ..Behaviour::default()
        });
        sim.add_output("A", area(0, 0));
        // No previous yet: focusing the shown workspace only focuses it.
        assert_eq!(sim.focus(n(1)).unwrap(), vec![Change::Focus { workspace: sim.id(1) }]);
        sim.focus(n(2)).unwrap();
        sim.focus(n(2)).unwrap();
        assert_eq!(sim.active("A"), 1, "back to 1");
        sim.focus(n(1)).unwrap();
        assert_eq!(sim.active("A"), 2, "and forth to 2");
        // "+1" is not absolute: from 2 (the only other is 1) it wraps to 1 and does not bounce.
        sim.focus(r("+1")).unwrap();
        assert_eq!(sim.active("A"), 1);
        // Without back_and_forth, the shown workspace stays.
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        sim.focus(n(2)).unwrap();
        sim.focus(n(2)).unwrap();
        assert_eq!(sim.active("A"), 2);
    }

    #[test]
    fn relative_references_count_existing_workspaces_and_wrap() {
        let mut sim = Sim::two(Behaviour::default());
        // A: 1, 3, 5 (each with a window, so they stay); B: 2, 4.
        sim.open_on(3);
        sim.open_on(5);
        sim.set.keyboard_on("B");
        sim.open_on(4);
        sim.set.keyboard_on("A");
        sim.focus(n(5)).unwrap();
        sim.focus(r("+1")).unwrap();
        assert_eq!(sim.active("A"), 1, "wraps");
        sim.focus(r("-1")).unwrap();
        assert_eq!(sim.active("A"), 5, "wraps back");
        sim.focus(r("-2")).unwrap();
        assert_eq!(sim.active("A"), 1);
        // "e+1": every output's workspaces, by number: 1 → 2 (shown on B: swapped here).
        sim.focus(r("e+1")).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (2, 1));
        // "r+N": numbers, existing or not, clamped.
        sim.focus(r("r+5")).unwrap();
        assert_eq!(sim.active("A"), 7);
        sim.focus(r("r-9999")).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (1, 7), "1 was shown on B: swapped");
        // Without wrap, "+N" stops at the ends.
        let mut sim = Sim::new(Behaviour {
            wrap: false,
            ..Behaviour::default()
        });
        sim.add_output("A", area(0, 0));
        sim.open_on(2);
        sim.focus(r("-1")).unwrap();
        assert_eq!(sim.active("A"), 1);
        sim.focus(r("+5")).unwrap();
        assert_eq!(sim.active("A"), 2);
        sim.focus(r("+1")).unwrap();
        assert_eq!(sim.active("A"), 2);
    }

    #[test]
    fn previous_and_empty() {
        let mut sim = Sim::new(Behaviour::default());
        assert_eq!(sim.focus(r("previous")), Err(WorkspaceError::NoOutputs));
        sim.add_output("A", area(0, 0));
        assert_eq!(sim.focus(r("previous")), Err(WorkspaceError::NoSuchWorkspace));
        sim.open();
        sim.focus(n(3)).unwrap();
        sim.focus(r("previous")).unwrap();
        assert_eq!(sim.active("A"), 1);
        sim.focus(r("previous")).unwrap();
        assert_eq!(sim.active("A"), 3, "previous is the one shown before");
        // 3 is empty and shown here: "empty" is it. Once it has a window: 2, the lowest free.
        sim.focus(r("empty")).unwrap();
        assert_eq!(sim.active("A"), 3);
        sim.open();
        sim.focus(r("empty")).unwrap();
        assert_eq!(sim.active("A"), 2);
        // An empty workspace shown on another output does not count.
        sim.add_output("B", area(1000, 0));
        assert_eq!(sim.active("B"), 4);
        sim.focus(n(1)).unwrap();
        sim.gc();
        sim.focus(r("empty")).unwrap();
        assert_eq!(sim.active("A"), 2, "2 was destroyed; 2 is the lowest free number again");
        assert_eq!(sim.active("B"), 4);
    }

    // ---------------------------------------------------------------------------------------
    // Special workspaces

    #[test]
    fn toggling_a_special_workspace_here_shows_and_hides_it() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        let below = sim.open();
        let changes = sim.toggle("magic").unwrap();
        let magic = sim.special("magic");
        assert_eq!(sim.shown_special("A"), Some(magic));
        assert_eq!(focuses(&changes), vec![magic]);
        assert!(
            sim.location(below).is_some(),
            "the regular workspace stays shown under it"
        );
        let scratch = sim.open();
        assert_eq!(
            sim.set.workspace_of(&scratch),
            Some(magic),
            "new windows join the shown special workspace"
        );
        let changes = sim.toggle("magic").unwrap();
        assert_eq!(sim.shown_special("A"), None);
        assert_eq!(focuses(&changes), vec![sim.id(1)]);
        assert_eq!(sim.location(scratch), None);
        // `focus-workspace = "special:magic"` shows it and never hides it.
        sim.focus(r("special:magic")).unwrap();
        assert_eq!(
            sim.focus(r("special:magic")).unwrap(),
            vec![Change::Focus { workspace: magic }]
        );
        assert_eq!(sim.shown_special("A"), Some(magic));
        // Another special workspace replaces it; "special" is "special:special".
        sim.toggle("special").unwrap();
        assert_eq!(sim.shown_special("A"), Some(sim.special("special")));
        assert!(!sim.set.is_visible(magic));
        assert_eq!(
            sim.toggle(""),
            Err(WorkspaceError::InvalidName("a name is 1 to 64 bytes long"))
        );
    }

    #[test]
    fn toggling_a_special_workspace_shown_elsewhere_pulls_it() {
        let mut sim = Sim::two(Behaviour::default());
        sim.set.keyboard_on("B");
        sim.toggle("magic").unwrap();
        let window = sim.open();
        let offset = sim.offset(window);
        sim.set.keyboard_on("A");
        let changes = sim.toggle("magic").unwrap();
        let magic = sim.special("magic");
        assert_eq!((sim.shown_special("A"), sim.shown_special("B")), (Some(magic), None));
        assert_eq!(
            changes[0],
            Change::Hide {
                workspace: magic,
                output: "B".into()
            }
        );
        assert_eq!(sim.location(window), Some(sim.origin("A") + offset));
        // Hidden again, it is shown where it is asked for.
        sim.toggle("magic").unwrap();
        sim.set.keyboard_on("B");
        sim.toggle("magic").unwrap();
        assert_eq!(sim.shown_special("B"), Some(magic));
    }

    #[test]
    fn switching_workspaces_hides_the_special_workspace_unless_told_not_to() {
        for hide in [true, false] {
            let mut sim = Sim::new(Behaviour {
                hide_special_on_switch: hide,
                ..Behaviour::default()
            });
            sim.add_output("A", area(0, 0));
            sim.toggle("magic").unwrap();
            let changes = sim.focus(n(2)).unwrap();
            let magic = sim.special("magic");
            assert_eq!(sim.shown_special("A").is_some(), !hide);
            let hid = changes.iter().position(|c| {
                *c == Change::Hide {
                    workspace: magic,
                    output: "A".into(),
                }
            });
            let shown = changes.iter().position(|c| matches!(c, Change::Show { .. }));
            assert_eq!(hid.is_some(), hide);
            if let Some(hid) = hid {
                assert!(hid < shown.unwrap(), "hidden before the new workspace is shown");
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // move_family

    #[test]
    fn moving_a_window_with_follow_shows_its_new_workspace() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        let window = sim.open();
        let stays = sim.open();
        let offset = sim.offset(window);
        let changes = sim.move_window(window, n(3), true).unwrap();
        let (one, three) = (sim.id(1), sim.id(3));
        assert!(changes.contains(&Change::Moved {
            window,
            from: one,
            to: three
        }));
        assert_eq!(sim.active("A"), 3);
        assert_eq!(sim.location(window), Some(sim.origin("A") + offset), "offset kept");
        assert_eq!(sim.location(stays), None);
        assert_eq!(focuses(&changes).last(), Some(&three));
        // Moving to its own workspace changes nothing.
        assert_eq!(sim.move_window(window, n(3), true).unwrap(), vec![]);
    }

    #[test]
    fn moving_a_window_without_follow_parks_it_and_refocuses_the_source() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        let other = sim.open();
        let window = sim.open();
        sim.set.set_last_focus(&window);
        let changes = sim.move_window(window, n(2), false).unwrap();
        let (one, two) = (sim.id(1), sim.id(2));
        assert_eq!(sim.active("A"), 1);
        assert_eq!(sim.location(window), None);
        assert_eq!(sim.set.workspace_of(&window), Some(two));
        assert_eq!(focuses(&changes), vec![one], "the focus was in the family");
        assert_eq!(sim.set.get(one).unwrap().last_focus, None);
        // A window that did not have the focus moves without a focus change.
        let changes = sim.move_window(other, n(2), false).unwrap();
        assert!(focuses(&changes).is_empty());
        // Into a special workspace, and a minimized window stays minimized.
        let third = sim.open();
        sim.minimize(third);
        sim.move_window(third, r("special:magic"), true).unwrap();
        assert_eq!(sim.shown_special("A"), Some(sim.special("magic")));
        assert!(sim.set.member(&third).unwrap().minimized);
        assert_eq!(sim.location(third), None);
        sim.restore(third);
        assert!(sim.location(third).is_some());
    }

    #[test]
    fn a_fullscreen_window_takes_its_fullscreen_along_when_the_target_has_none() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        let first = sim.open();
        let second = sim.open();
        assert_eq!(sim.set.set_fullscreen(&first, true), None);
        assert_eq!(
            sim.set.set_fullscreen(&second, true),
            Some(first),
            "one fullscreen window per workspace"
        );
        sim.move_window(second, n(2), false).unwrap();
        let (one, two) = (sim.id(1), sim.id(2));
        assert_eq!(sim.set.get(one).unwrap().fullscreen, None);
        assert_eq!(sim.set.get(two).unwrap().fullscreen, Some(second));
        // The target has one already: the moved window is not the target's fullscreen window.
        sim.set.set_fullscreen(&first, true);
        sim.move_window(first, n(2), false).unwrap();
        assert_eq!(sim.set.get(two).unwrap().fullscreen, Some(second));
        assert!(sim.set.get(one).is_some_and(|ws| ws.fullscreen.is_none()));
        sim.set.set_fullscreen(&second, false);
        assert_eq!(sim.set.get(two).unwrap().fullscreen, None);
    }

    #[test]
    fn moving_a_window_to_a_workspace_on_another_output_rebases_it() {
        let mut sim = Sim::two(Behaviour::default());
        let window = sim.open();
        let offset = sim.offset(window);
        sim.move_window(window, n(2), false).unwrap();
        assert_eq!(sim.location(window), Some(sim.origin("B") + offset));
        assert_eq!((sim.active("A"), sim.active("B")), (1, 2));
        // With follow, 2 is shown on B: it is swapped here.
        sim.move_window(window, n(1), false).unwrap();
        sim.move_window(window, n(2), true).unwrap();
        assert_eq!((sim.active("A"), sim.active("B")), (2, 1));
        assert_eq!(sim.location(window), Some(sim.origin("A") + offset));
    }

    // ---------------------------------------------------------------------------------------
    // rename, move_to_output, focus_output

    #[test]
    fn renaming_validates_and_keeps_names_unique() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        sim.open_on(2);
        let (one, two) = (sim.id(1), sim.id(2));
        assert_eq!(sim.set.rename(one, Some("web".into())), Ok(vec![Change::Updated(one)]));
        assert_eq!(sim.set.rename(one, Some("web".into())), Ok(vec![]));
        assert_eq!(sim.set.rename(two, Some("web".into())), Err(WorkspaceError::NameTaken));
        for bad in ["12", "+a", "-a", "a:b", "previous", "empty", "special", "tab\t"] {
            assert!(
                matches!(
                    sim.set.rename(two, Some(bad.into())),
                    Err(WorkspaceError::InvalidName(_))
                ),
                "{bad}"
            );
        }
        assert!(sim.set.rename(two, Some("x".repeat(65))).is_err());
        assert!(sim.set.rename(two, Some("é".repeat(32))).is_ok(), "64 bytes of UTF-8");
        assert_eq!(sim.set.rename(one, Some(String::new())), Ok(vec![Change::Updated(one)]));
        assert_eq!(sim.set.get(one).unwrap().name, None);
        sim.set.rename(two, Some("web".into())).unwrap();
        sim.set.rename(two, None).unwrap();
        assert_eq!(sim.set.get(two).unwrap().name, None);
        sim.toggle("magic").unwrap();
        assert_eq!(
            sim.set.rename(sim.special("magic"), Some("x".into())),
            Err(WorkspaceError::NotRegular)
        );
        assert_eq!(
            sim.set.rename(WorkspaceId(999), None),
            Err(WorkspaceError::NoSuchWorkspace)
        );
        // "name:" creates a workspace with that name on the lowest free number.
        sim.focus(r("name:mail")).unwrap();
        assert_eq!(sim.active("A"), 3);
        assert_eq!(sim.set.get(sim.id(3)).unwrap().name.as_deref(), Some("mail"));
    }

    #[test]
    fn moving_a_shown_workspace_to_another_output_shows_it_there() {
        let mut sim = Sim::two(Behaviour::default());
        let window = sim.open();
        let offset = sim.offset(window);
        let one = sim.id(1);
        let changes = sim.move_to_output(one, "B").unwrap();
        assert_eq!(
            (sim.active("A"), sim.active("B")),
            (3, 1),
            "A falls back to a new workspace"
        );
        assert_eq!(sim.previous("B"), Some(2));
        assert_eq!(sim.set.focused_output(), Some("B"));
        assert!(changes.contains(&Change::FocusOutput { output: "B".into() }));
        assert_eq!(focuses(&changes), vec![one]);
        assert_eq!(sim.set.get(one).unwrap().home.as_deref(), Some("B"));
        assert_eq!(sim.location(window), Some(sim.origin("B") + offset));
        // To its own output: nothing; to an unknown one: an error.
        assert_eq!(sim.move_to_output(one, "B").unwrap(), vec![]);
        assert_eq!(sim.move_to_output(one, "C"), Err(WorkspaceError::NoSuchOutput));
        assert_eq!(
            sim.move_to_output(WorkspaceId(999), "A"),
            Err(WorkspaceError::NoSuchWorkspace)
        );
    }

    #[test]
    fn moving_a_hidden_or_special_workspace_to_another_output() {
        let mut sim = Sim::two(Behaviour::default());
        sim.open_on(5);
        let five = sim.id(5);
        let changes = sim.move_to_output(five, "B").unwrap();
        assert_eq!(
            changes,
            vec![Change::Updated(five)],
            "hidden: only its output and home change"
        );
        assert_eq!(sim.output_of(five).as_deref(), Some("B"));
        assert_eq!((sim.active("A"), sim.active("B")), (1, 2));

        sim.toggle("magic").unwrap();
        let window = sim.open();
        let magic = sim.special("magic");
        sim.set.keyboard_on("B");
        sim.toggle("other").unwrap();
        sim.move_to_output(magic, "B").unwrap();
        assert_eq!((sim.shown_special("A"), sim.shown_special("B")), (None, Some(magic)));
        assert!(
            !sim.set.is_visible(sim.special("other")),
            "B's special workspace is replaced"
        );
        assert!(sim.location(window).is_some());
    }

    #[test]
    fn focusing_an_output() {
        let mut sim = Sim::two(Behaviour::default());
        let changes = sim.set.focus_output("B").unwrap();
        assert_eq!(
            changes,
            vec![
                Change::FocusOutput { output: "B".into() },
                Change::Focus { workspace: sim.id(2) }
            ]
        );
        assert_eq!(sim.set.focus_output("C"), Err(WorkspaceError::NoSuchOutput));
        // The pointer only moves the focus with focus_follows_pointer.
        assert_eq!(
            sim.set.pointer_on("A"),
            vec![Change::FocusOutput { output: "A".into() }]
        );
        assert_eq!(sim.set.pointer_on("A"), vec![]);
        sim.set.apply_config(
            Behaviour {
                focus_follows_pointer: false,
                ..Behaviour::default()
            },
            Vec::new(),
        );
        assert_eq!(sim.set.pointer_on("B"), vec![]);
        assert_eq!(
            sim.set.keyboard_on("B"),
            vec![Change::FocusOutput { output: "B".into() }]
        );
        let mut empty = Sim::new(Behaviour::default());
        assert_eq!(empty.set.focus_output("A"), Err(WorkspaceError::NoOutputs));
        assert_eq!(empty.toggle("magic"), Err(WorkspaceError::NoOutputs));
        assert_eq!(empty.focus(n(1)), Err(WorkspaceError::NoOutputs));
    }

    // ---------------------------------------------------------------------------------------
    // Hotplug and layout (01 §3.9)

    #[test]
    fn an_unfocused_output_going_away_leaves_its_workspaces_hidden_and_comes_back_to_them() {
        let mut sim = Sim::two(Behaviour::default());
        sim.set.keyboard_on("B");
        let on_two = sim.open();
        sim.focus(n(4)).unwrap();
        let on_four = sim.open();
        sim.set.keyboard_on("A");
        let offset = sim.offset(on_four);
        let (two, four) = (sim.id(2), sim.id(4));
        let changes = sim.remove_output("B");
        assert_eq!(
            changes[0],
            Change::Hide {
                workspace: four,
                output: "B".into()
            }
        );
        assert_eq!(sim.set.outputs().len(), 1);
        assert_eq!(sim.set.focused_output(), Some("A"));
        assert_eq!(sim.active("A"), 1, "A keeps what it shows");
        for id in [two, four] {
            assert_eq!(sim.output_of(id).as_deref(), Some("A"));
            assert_eq!(sim.set.get(id).unwrap().home.as_deref(), Some("B"));
        }
        assert_eq!(sim.location(on_four), None);
        assert_eq!(sim.set.member(&on_four).unwrap().parked, Some(offset));
        // B returns: its workspaces come back, and it shows the one it showed.
        sim.add_output("B", area(1000, 0));
        assert_eq!(sim.active("B"), 4);
        assert_eq!(sim.output_of(two).as_deref(), Some("B"));
        assert_eq!(sim.location(on_four), Some(sim.origin("B") + offset));
        assert_eq!(sim.location(on_two), None);
    }

    #[test]
    fn the_focused_output_going_away_hands_the_focus_on() {
        let mut sim = Sim::two(Behaviour::default());
        sim.toggle("magic").unwrap();
        let magic = sim.special("magic");
        let changes = sim.remove_output("A");
        assert_eq!(sim.set.focused_output(), Some("B"));
        assert!(changes.contains(&Change::FocusOutput { output: "B".into() }));
        assert_eq!(focuses(&changes), vec![sim.id(2)]);
        assert_eq!(sim.output_of(magic).as_deref(), Some("B"));
        assert!(!sim.set.is_visible(magic));
        // While A is away, a workspace of A shown on B goes back with A.
        sim.focus(n(1)).unwrap();
        assert_eq!(sim.active("B"), 1);
        sim.add_output("A", area(0, 0));
        assert_eq!(
            (sim.active("A"), sim.active("B")),
            (1, 2),
            "1 goes home; B falls back to its previous"
        );
    }

    #[test]
    fn the_last_output_going_away_leaves_everything_dangling_until_one_returns() {
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        let window = sim.open();
        let offset = sim.offset(window);
        sim.remove_output("A");
        assert!(sim.set.outputs().is_empty());
        assert_eq!(sim.set.focused_output(), None);
        assert_eq!(sim.output_of(sim.id(1)), None);
        assert_eq!(sim.location(window), None);
        // New windows wait, parked, on the lowest workspace.
        let waiting = sim.open();
        assert_eq!(sim.set.workspace_of(&waiting), Some(sim.id(1)));
        // Another output appears: the dangling workspaces go to it, and it shows 1.
        sim.add_output("B", area(0, 0));
        assert_eq!(sim.active("B"), 1);
        assert_eq!(sim.location(window), Some(offset));
        assert!(sim.location(waiting).is_some());
        assert_eq!(sim.set.get(sim.id(1)).unwrap().home.as_deref(), Some("A"));
        // A returns: 1 goes home, B gets a new one.
        sim.add_output("A", area(1000, 0));
        assert_eq!((sim.active("A"), sim.active("B")), (1, 2));
        assert_eq!(sim.location(window), Some(sim.origin("A") + offset));

        // With no output ever, a new window gets a new dangling workspace.
        let mut sim = Sim::new(Behaviour::default());
        let window = sim.open();
        assert_eq!(sim.set.get(sim.id(1)).unwrap().output, None);
        sim.add_output("A", area(0, 0));
        assert!(sim.location(window).is_some());
    }

    #[test]
    fn moving_an_output_moves_what_it_shows() {
        let mut sim = Sim::two(Behaviour::default());
        let window = sim.open();
        sim.toggle("magic").unwrap();
        let scratch = sim.open();
        let (before, scratch_before) = (sim.location(window).unwrap(), sim.location(scratch).unwrap());
        let changes = sim.set.output_moved("A", area(2000, 0));
        assert_eq!(changes.len(), 2);
        sim.apply(changes);
        assert_eq!(sim.location(window), Some(before + at(2000, 0)));
        assert_eq!(sim.location(scratch), Some(scratch_before + at(2000, 0)));
        assert_eq!(sim.set.outputs()[0].name, "B", "layout order follows");
        assert_eq!(sim.set.output_moved("A", area(2000, 0)), vec![]);
        // A second report of a connected output is a move.
        assert_eq!(sim.add_output("B", area(1000, 0)), vec![]);
    }

    // ---------------------------------------------------------------------------------------
    // Lifetime and rules

    #[test]
    fn gc_destroys_hidden_empty_workspaces_that_no_rule_keeps() {
        let rules = vec![(
            WorkspaceKey::Regular(9),
            WorkspaceRule {
                persistent: true,
                ..WorkspaceRule::default()
            },
        )];
        let mut sim = Sim::with_rules(Behaviour::default(), rules);
        assert_eq!(
            sim.set.iter().count(),
            1,
            "the persistent workspace exists from the start"
        );
        sim.add_output("A", area(0, 0));
        assert_eq!(sim.active("A"), 9, "the persistent workspace is shown first");
        sim.focus(n(2)).unwrap();
        let kept = sim.open();
        sim.focus(n(3)).unwrap();
        sim.focus(n(4)).unwrap();
        let three = sim.id(3);
        assert_eq!(sim.gc(), vec![Change::Destroyed(three)]);
        let numbers: Vec<u32> = sim.set.iter().filter_map(Workspace::number).collect();
        assert_eq!(numbers, [9, 2, 4], "persistent, with a window, shown");
        assert!(sim.set.workspace_of(&kept).is_some());
        // Destroyed workspaces are no one's previous.
        sim.focus(n(5)).unwrap();
        sim.gc();
        assert_eq!(sim.focus(r("previous")), Err(WorkspaceError::NoSuchWorkspace));
        assert_eq!(sim.gc(), vec![]);
    }

    #[test]
    fn rules_name_home_and_keep_workspaces() {
        let rule = |name: Option<&str>, output: Option<&str>, persistent| WorkspaceRule {
            name: name.map(str::to_owned),
            output: output.map(str::to_owned),
            persistent,
        };
        let mut sim = Sim::new(Behaviour::default());
        sim.add_output("A", area(0, 0));
        sim.add_output("B", area(1000, 0));
        sim.open_on(3);
        let three = sim.id(3);
        sim.set.rename(three, Some("mine".into())).unwrap();
        let changes = sim.set.apply_config(
            Behaviour::default(),
            vec![
                (WorkspaceKey::Regular(3), rule(Some("web"), Some("B"), false)),
                (WorkspaceKey::Regular(6), rule(Some("chat"), Some("B"), true)),
                (WorkspaceKey::Regular(7), rule(Some("web"), None, true)),
                (WorkspaceKey::Special("magic".into()), rule(None, None, true)),
            ],
        );
        sim.apply(changes);
        let ws = sim.set.get(three).unwrap();
        assert_eq!(ws.name.as_deref(), Some("web"), "the rule's name wins over a rename");
        assert_eq!(
            (ws.home.as_deref(), ws.output.as_deref()),
            (Some("B"), Some("A")),
            "nothing moves on reload"
        );
        let six = sim.id(6);
        let ws = sim.set.get(six).unwrap();
        assert_eq!(
            (ws.name.as_deref(), ws.output.as_deref(), ws.persistent),
            (Some("chat"), Some("B"), true)
        );
        assert!(!sim.set.is_visible(six));
        assert_eq!(
            sim.set.get(sim.id(7)).unwrap().name,
            None,
            "a name another workspace has is ignored"
        );
        assert!(sim.set.special_named("magic").is_some());
        // At the next hotplug of B, 3 goes home.
        sim.remove_output("B");
        sim.add_output("B", area(1000, 0));
        assert_eq!(sim.output_of(three).as_deref(), Some("B"));
        // Dropping the rules ends persistence; gc then collects the empty ones.
        let changes = sim.set.apply_config(Behaviour::default(), Vec::new());
        sim.apply(changes);
        sim.gc();
        assert!(sim.set.iter().all(|ws| !ws.persistent));
        assert!(sim.set.special_named("magic").is_none());
    }

    #[test]
    fn errors_map_to_the_ipc_codes() {
        use skarn_ipc::ErrorCode;
        assert_eq!(WorkspaceError::NotRegular.code(), ErrorCode::WrongWorkspaceKind);
        assert_eq!(WorkspaceError::NotSpecial.code(), ErrorCode::WrongWorkspaceKind);
        assert_eq!(WorkspaceError::NumberOutOfRange.code(), ErrorCode::InvalidReference);
        assert_eq!(WorkspaceError::InvalidName("x").code(), ErrorCode::InvalidName);
        assert_eq!(WorkspaceError::NoOutputs.code(), ErrorCode::NoOutputs);
        assert_eq!(WorkspaceError::NameTaken.code().as_str(), "name-taken");
    }

    // ---------------------------------------------------------------------------------------
    // A long random run

    /// xorshift64*, seeded: the run is the same every time.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
            if items.is_empty() {
                None
            } else {
                Some(&items[self.below(items.len())])
            }
        }
    }

    #[test]
    fn ten_thousand_random_operations_keep_the_invariants() {
        let names = ["A", "B", "C"];
        let references = [
            "1",
            "2",
            "3",
            "4",
            "7",
            "name:web",
            "name:code",
            "special",
            "special:a",
            "+1",
            "-1",
            "+2",
            "e+1",
            "e-1",
            "r+1",
            "r-2",
            "previous",
            "empty",
        ];
        let modes = [OtherOutput::Swap, OtherOutput::Pull, OtherOutput::Jump];
        let mut rng = Rng(0x5eed_0f5c_a51e);
        let mut sim = Sim::new(Behaviour::default());
        let mut counts = [0usize; 20];
        for _ in 0..10_000 {
            let connected: Vec<String> = sim.set.outputs().iter().map(|slot| slot.name.clone()).collect();
            let workspaces: Vec<WorkspaceId> = sim.set.iter().map(|ws| ws.id).collect();
            let windows: Vec<Win> = sim.windows.iter().map(|(window, _)| *window).collect();
            let op = rng.below(20);
            counts[op] += 1;
            let reference = r(rng.pick(&references).unwrap());
            match op {
                0 => {
                    let name = *rng.pick(&names).unwrap();
                    let (x, y) = (rng.below(4) as i32 * 1000, rng.below(2) as i32 * 800);
                    sim.add_output(name, area(x, y));
                }
                1 if rng.below(2) == 0 => {
                    if let Some(name) = rng.pick(&connected).cloned() {
                        sim.remove_output(&name);
                    }
                }
                2 => {
                    if let Some(name) = rng.pick(&connected).cloned() {
                        let changes = sim.set.output_moved(&name, area(rng.below(4) as i32 * 1000, 0));
                        sim.apply(changes);
                    }
                }
                3..=5 => {
                    let _ = sim.focus(reference);
                }
                6 => {
                    let _ = sim.toggle(["a", "b", "special"][rng.below(3)]);
                }
                7 | 8 => {
                    sim.open();
                }
                9 => {
                    if let Some(&window) = rng.pick(&windows) {
                        sim.close(window);
                    }
                }
                10 => {
                    if let Some(&window) = rng.pick(&windows) {
                        let follow = rng.below(2) == 0;
                        let _ = sim.move_window(window, reference, follow);
                    }
                }
                11 => {
                    if let Some(&id) = rng.pick(&workspaces) {
                        let name = ["web", "code", "", "1"][rng.below(4)];
                        let _ = sim.set.rename(id, Some(name.to_owned()));
                        sim.verify();
                    }
                }
                12 => {
                    if let (Some(&id), Some(output)) = (rng.pick(&workspaces), rng.pick(&names)) {
                        let _ = sim.move_to_output(id, output);
                    }
                }
                13 => {
                    if let Some(output) = rng.pick(&names) {
                        if let Ok(changes) = sim.set.focus_output(output) {
                            sim.apply(changes);
                        }
                    }
                }
                14 => {
                    if let Some(&window) = rng.pick(&windows) {
                        if sim.set.member(&window).unwrap().minimized {
                            sim.restore(window);
                        } else if sim.location(window).is_some() {
                            sim.minimize(window);
                        }
                    }
                }
                15 => {
                    if let Some(&window) = rng.pick(&windows) {
                        sim.set.set_fullscreen(&window, rng.below(3) != 0);
                        sim.verify();
                    }
                }
                16 => {
                    if let Some(&window) = rng.pick(&windows) {
                        sim.set.set_last_focus(&window);
                        sim.verify();
                    }
                }
                17 => {
                    sim.gc();
                }
                18 => {
                    let behaviour = Behaviour {
                        on_other_output: *rng.pick(&modes).unwrap(),
                        back_and_forth: rng.below(2) == 0,
                        wrap: rng.below(2) == 0,
                        hide_special_on_switch: rng.below(2) == 0,
                        suspend_hidden: true,
                        focus_follows_pointer: rng.below(2) == 0,
                    };
                    let rules = match rng.below(3) {
                        0 => Vec::new(),
                        _ => vec![(
                            WorkspaceKey::Regular(4),
                            WorkspaceRule {
                                name: Some("four".into()),
                                output: Some("C".into()),
                                persistent: rng.below(2) == 0,
                            },
                        )],
                    };
                    let changes = sim.set.apply_config(behaviour, rules);
                    sim.apply(changes);
                }
                _ => {
                    if let Some(output) = rng.pick(&names) {
                        let changes = if rng.below(2) == 0 {
                            sim.set.pointer_on(output)
                        } else {
                            sim.set.keyboard_on(output)
                        };
                        sim.apply(changes);
                    }
                }
            }
        }
        assert!(
            counts.iter().all(|count| *count > 300),
            "every operation ran: {counts:?}"
        );
    }
}
