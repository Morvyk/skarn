//! Resolving workspace references against the model (01 §3.4).
//!
//! The grammar ([`WorkspaceRef`]: `3`, `"name:web"`, `"special:magic"`, `"+1"`, `"e-1"`,
//! `"r+2"`, `"previous"`, `"empty"`) is `skarn-ipc`'s, shared by `[binds]`, the IPC and
//! `skarn msg` (contract A3). Skarn's own callers that already hold a workspace (window
//! activation, ext-workspace requests) name it by its [`WorkspaceId`] instead, through
//! [`WorkspaceTarget::Id`].
//!
//! A reference to a workspace that does not exist resolves to [`Resolved::New`]; only the
//! operations that may create one (`focus`, `move_family`, `toggle_special`) do so, every other
//! caller takes [`WorkspaceSet::resolve_existing`], for which it is `NoSuchWorkspace`.

use skarn_ipc::{action::RelScope, WorkspaceRef};

use super::config::WorkspaceKey;
use super::model::{validate_name, validate_special_name, WorkspaceError, WorkspaceId, WorkspaceSet, MAX_NUMBER};

/// A workspace named by a reference, or by its id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceTarget {
    Ref(WorkspaceRef),
    Id(WorkspaceId),
}

impl From<WorkspaceRef> for WorkspaceTarget {
    fn from(reference: WorkspaceRef) -> Self {
        WorkspaceTarget::Ref(reference)
    }
}

impl From<WorkspaceId> for WorkspaceTarget {
    fn from(id: WorkspaceId) -> Self {
        WorkspaceTarget::Id(id)
    }
}

impl WorkspaceTarget {
    /// Whether it names one workspace whatever is shown (a number, a name, a special workspace,
    /// an id), as opposed to one relative to what the focused output shows. Only an absolute
    /// reference to the workspace already shown goes back and forth.
    pub fn is_absolute(&self) -> bool {
        match self {
            WorkspaceTarget::Id(_) => true,
            WorkspaceTarget::Ref(reference) => matches!(
                reference,
                WorkspaceRef::Number(_) | WorkspaceRef::Name(_) | WorkspaceRef::Special(_)
            ),
        }
    }
}

/// What a reference names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolved {
    /// A workspace that exists.
    Existing(WorkspaceId),
    /// One that would be created: its key, and the name a `"name:…"` reference gives it.
    New(WorkspaceKey, Option<String>),
}

impl<W: Clone + PartialEq> WorkspaceSet<W> {
    /// What `target` names, relative to the focused output where it is relative.
    pub fn resolve(&self, target: &WorkspaceTarget) -> Result<Resolved, WorkspaceError> {
        let reference = match target {
            WorkspaceTarget::Id(id) => {
                return self
                    .get(*id)
                    .map(|_| Resolved::Existing(*id))
                    .ok_or(WorkspaceError::NoSuchWorkspace)
            }
            WorkspaceTarget::Ref(reference) => reference,
        };
        let key = |key: WorkspaceKey, name: Option<String>| match self.find(&key) {
            Some(id) => Resolved::Existing(id),
            None => Resolved::New(key, name),
        };
        match reference {
            WorkspaceRef::Number(number) => {
                if !(1..=MAX_NUMBER).contains(number) {
                    return Err(WorkspaceError::NumberOutOfRange);
                }
                Ok(key(WorkspaceKey::Regular(*number), None))
            }
            WorkspaceRef::Name(name) => {
                validate_name(name).map_err(WorkspaceError::InvalidName)?;
                if let Some(id) = self.regular_named(name) {
                    return Ok(Resolved::Existing(id));
                }
                let number = self.lowest_free_number().ok_or(WorkspaceError::NumberOutOfRange)?;
                Ok(Resolved::New(WorkspaceKey::Regular(number), Some(name.clone())))
            }
            WorkspaceRef::Special(name) => {
                validate_special_name(name).map_err(WorkspaceError::InvalidName)?;
                Ok(key(WorkspaceKey::Special(name.clone()), None))
            }
            WorkspaceRef::Relative { delta, scope } => self.resolve_relative(*delta, *scope),
            WorkspaceRef::Previous => {
                let slot = self.focused_slot()?;
                slot.previous
                    .filter(|id| self.get(*id).is_some())
                    .map(Resolved::Existing)
                    .ok_or(WorkspaceError::NoSuchWorkspace)
            }
            WorkspaceRef::Empty => {
                let slot = self.focused_slot()?;
                let empty = self
                    .workspaces
                    .iter()
                    .filter(|ws| !ws.is_special() && ws.members.is_empty())
                    .filter(|ws| self.shown_on(ws.id).map_or(true, |on| on == slot.name))
                    .min_by_key(|ws| ws.number())
                    .map(|ws| ws.id);
                match empty {
                    Some(id) => Ok(Resolved::Existing(id)),
                    None => {
                        let number = self.lowest_free_number().ok_or(WorkspaceError::NumberOutOfRange)?;
                        Ok(Resolved::New(WorkspaceKey::Regular(number), None))
                    }
                }
            }
        }
    }

    /// What `target` names, which must exist.
    pub fn resolve_existing(&self, target: &WorkspaceTarget) -> Result<WorkspaceId, WorkspaceError> {
        match self.resolve(target)? {
            Resolved::Existing(id) => Ok(id),
            Resolved::New(..) => Err(WorkspaceError::NoSuchWorkspace),
        }
    }

    fn focused_slot(&self) -> Result<&super::model::OutputSlot, WorkspaceError> {
        self.focused_output
            .as_deref()
            .and_then(|output| self.slot(output))
            .ok_or(WorkspaceError::NoOutputs)
    }

    /// `"+N"` (existing regular workspaces of the focused output), `"e+N"` (of every output),
    /// both ordered by number and wrapping with `wrap`; `"r+N"` (the active number ± N, clamped
    /// to 1…9999, existing or not).
    fn resolve_relative(&self, delta: i32, scope: RelScope) -> Result<Resolved, WorkspaceError> {
        let slot = self.focused_slot()?;
        let active = self
            .get(slot.active)
            .and_then(|ws| ws.number())
            .ok_or(WorkspaceError::NoSuchWorkspace)?;
        if scope == RelScope::Numbers {
            let number = (i64::from(active) + i64::from(delta)).clamp(1, i64::from(MAX_NUMBER)) as u32;
            return Ok(match self.find(&WorkspaceKey::Regular(number)) {
                Some(id) => Resolved::Existing(id),
                None => Resolved::New(WorkspaceKey::Regular(number), None),
            });
        }
        let mut candidates: Vec<(u32, WorkspaceId)> = self
            .workspaces
            .iter()
            .filter(|ws| scope == RelScope::Any || ws.output.as_deref() == Some(slot.name.as_str()))
            .filter(|ws| ws.output.is_some())
            .filter_map(|ws| Some((ws.number()?, ws.id)))
            .collect();
        candidates.sort();
        let len = candidates.len() as i64;
        let position = candidates
            .iter()
            .position(|(number, _)| *number == active)
            .ok_or(WorkspaceError::NoSuchWorkspace)? as i64;
        let index = if self.behaviour.wrap {
            (position + i64::from(delta)).rem_euclid(len)
        } else {
            (position + i64::from(delta)).clamp(0, len - 1)
        };
        Ok(Resolved::Existing(candidates[index as usize].1))
    }
}

#[cfg(test)]
mod tests {
    use smithay::utils::Rectangle;

    use super::*;
    use crate::workspace::model::Behaviour;

    fn target(reference: &str) -> WorkspaceTarget {
        WorkspaceTarget::Ref(reference.parse().unwrap())
    }

    /// One output showing 1, with 3 and 5 existing (hidden, each with a window).
    fn model() -> WorkspaceSet<u32> {
        let mut set = WorkspaceSet::new(Behaviour::default(), Vec::new());
        set.output_added("A", Rectangle::new((0, 0).into(), (1000, 800).into()));
        for number in [3, 5] {
            set.focus(&target(&number.to_string())).unwrap();
            let id = set.resolve_existing(&target(&number.to_string())).unwrap();
            set.add_window(number, id, None);
        }
        set.focus(&target("1")).unwrap();
        set
    }

    #[test]
    fn references_round_trip_through_their_text() {
        for text in [
            "3",
            "name:web",
            "special:magic",
            "+1",
            "-2",
            "e+1",
            "e-1",
            "r+2",
            "r-1",
            "previous",
            "empty",
        ] {
            let reference: WorkspaceRef = text.parse().unwrap();
            assert_eq!(reference.to_string(), text);
            assert_eq!(
                WorkspaceTarget::from(reference.clone()),
                WorkspaceTarget::Ref(reference)
            );
        }
        assert_eq!(
            "special".parse::<WorkspaceRef>().unwrap().to_string(),
            "special:special"
        );
        for bad in ["0", "10000", "id:3", "name:", "special:", "+0", "x"] {
            assert!(bad.parse::<WorkspaceRef>().is_err(), "{bad}");
        }
    }

    #[test]
    fn targets_resolve_to_existing_or_new_workspaces() {
        let set = model();
        let id = |number: u32| set.iter().find(|ws| ws.number() == Some(number)).unwrap().id;
        assert_eq!(set.resolve(&target("3")), Ok(Resolved::Existing(id(3))));
        assert_eq!(
            set.resolve(&target("4")),
            Ok(Resolved::New(WorkspaceKey::Regular(4), None))
        );
        assert_eq!(set.resolve(&WorkspaceTarget::Id(id(5))), Ok(Resolved::Existing(id(5))));
        assert_eq!(
            set.resolve(&WorkspaceTarget::Id(WorkspaceId(999))),
            Err(WorkspaceError::NoSuchWorkspace)
        );
        assert_eq!(
            set.resolve(&WorkspaceTarget::Ref(WorkspaceRef::Number(0))),
            Err(WorkspaceError::NumberOutOfRange)
        );
        // A new name takes the lowest free number.
        assert_eq!(
            set.resolve(&target("name:web")),
            Ok(Resolved::New(WorkspaceKey::Regular(2), Some("web".into())))
        );
        assert!(matches!(
            set.resolve(&target("name:12")),
            Err(WorkspaceError::InvalidName(_))
        ));
        assert_eq!(
            set.resolve(&target("special:magic")),
            Ok(Resolved::New(WorkspaceKey::Special("magic".into()), None))
        );
        // Relative references: the focused output's existing workspaces, wrapping.
        assert_eq!(set.resolve(&target("+1")), Ok(Resolved::Existing(id(3))));
        assert_eq!(set.resolve(&target("+2")), Ok(Resolved::Existing(id(5))));
        assert_eq!(set.resolve(&target("-1")), Ok(Resolved::Existing(id(5))));
        assert_eq!(set.resolve(&target("e+3")), Ok(Resolved::Existing(id(1))));
        assert_eq!(
            set.resolve(&target("r+1")),
            Ok(Resolved::New(WorkspaceKey::Regular(2), None))
        );
        assert_eq!(set.resolve(&target("r+2")), Ok(Resolved::Existing(id(3))));
        assert_eq!(
            set.resolve(&target("r-5")),
            Ok(Resolved::Existing(id(1))),
            "clamped at 1"
        );
        assert_eq!(set.resolve(&target("previous")), Ok(Resolved::Existing(id(5))));
        // 1 is empty and shown here, so it is the lowest empty workspace.
        assert_eq!(set.resolve(&target("empty")), Ok(Resolved::Existing(id(1))));
        // Only focus, moves and toggles create: everything else needs one that exists.
        assert_eq!(set.resolve_existing(&target("3")), Ok(id(3)));
        assert_eq!(set.resolve_existing(&target("4")), Err(WorkspaceError::NoSuchWorkspace));
        assert_eq!(
            set.resolve_existing(&target("name:web")),
            Err(WorkspaceError::NoSuchWorkspace)
        );
    }

    #[test]
    fn relative_targets_need_an_output() {
        let set = WorkspaceSet::<u32>::new(Behaviour::default(), Vec::new());
        for text in ["+1", "e-1", "r+1", "previous", "empty"] {
            assert_eq!(set.resolve(&target(text)), Err(WorkspaceError::NoOutputs), "{text}");
        }
        assert_eq!(
            set.resolve(&target("2")),
            Ok(Resolved::New(WorkspaceKey::Regular(2), None))
        );
    }

    #[test]
    fn absolute_targets_are_those_that_name_one_workspace() {
        for text in ["3", "name:web", "special:x"] {
            assert!(target(text).is_absolute(), "{text}");
        }
        for text in ["+1", "e+1", "r+1", "previous", "empty"] {
            assert!(!target(text).is_absolute(), "{text}");
        }
        assert!(WorkspaceTarget::Id(WorkspaceId(1)).is_absolute());
    }
}
