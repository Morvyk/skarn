//! Who holds which global shortcut: the sessions that bound each shortcut of each application,
//! and Skarn's grab of it.
//!
//! Skarn holds one grab per shortcut of an application (a [`ShortcutKey`]), however many
//! sessions of the application bound it: a key press is one `activated` event, which the portal
//! fans out to every session that bound the shortcut. The first session to bind it gets the
//! grab registered, the last one to close (or to bind another list) gets it released.
//!
//! Which trigger a grab should have is the store's business; the registry only compares. A
//! [`Plan`] brings the grabs in line with what is wanted, in the order C6 prescribes: first the
//! grabs whose trigger changed or was cleared are released, then the new triggers registered,
//! so that swapping the triggers of two shortcuts never finds a trigger still taken by the
//! other. A grab is pending until Skarn's first answer, then active (with Skarn's description of
//! the trigger) or rejected. A rejected grab stays recorded with its trigger, so that it is not
//! asked for again and again: only a new trigger, or a new first session, asks again.
//!
//! Every grab asked for gets a serial. Skarn's answer is applied only to the grab it answers:
//! one released or replaced in the meantime has nobody left to answer.
//!
//! The registry also knows which shortcuts are held down: activated, not deactivated since.
//! Skarn sends no `deactivated` for a grab the portal releases while its trigger is held (the
//! portal knows), so the portal tells the sessions itself: a grab released or replaced while
//! down (its trigger changed or was cleared, the last session bound another list), or a session
//! that stops binding a shortcut held down, leaves a [`Deactivation`] for each session that heard
//! `Activated`, which the owner takes ([`Registry::take_deactivations`]) and emits once it let go
//! of the lock. A session that closes hears nothing more, and whether a shortcut is down goes
//! with the last session holding it.
//!
//! The registry is plain data, locked by its owner for short synchronous work; the commands its
//! answers call for are sent by the owner while it holds the lock, so that they reach the media
//! thread in the order the registry changed.

use std::collections::HashMap;
use std::sync::Arc;

use crate::media::api::{Registration, RejectReason, SessionKey, ShortcutKey};

/// A shortcut a session bound, as the application described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub id: Arc<str>,
    pub description: String,
}

/// One shortcut as a session lists it (BindShortcuts, ListShortcuts, ShortcutsChanged): the
/// description, and how to press it while its grab is active, else "".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub description: String,
    pub trigger_description: String,
}

/// Where Skarn's grab of a shortcut stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrabState {
    /// Asked for; Skarn has not answered.
    Pending,
    /// Held: pressing the trigger activates the shortcut.
    Active { trigger_description: String },
    /// Refused, or taken back later. Skarn holds nothing.
    Rejected(RejectReason),
}

/// Skarn's grab of a shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grab {
    /// The trigger asked for; once registered, Skarn's canonical form of it.
    pub trigger: String,
    pub serial: u64,
    pub state: GrabState,
}

/// The sessions holding one shortcut, and its grab.
#[derive(Debug, Default)]
struct Holders {
    /// The sessions that bound it, in the order they did.
    sessions: Vec<SessionKey>,
    grab: Option<Grab>,
    /// The sessions heard `Activated`, and no `Deactivated` since: the trigger is held down.
    down: bool,
}

/// A session to tell that a shortcut it heard activated is no longer (`Deactivated`): the grab
/// went while its trigger was held down, or the session no longer binds the shortcut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deactivation {
    pub session: SessionKey,
    pub id: Arc<str>,
}

/// One session of the interface.
#[derive(Debug)]
struct SessionShortcuts {
    app_id: Arc<str>,
    /// What BindShortcuts bound, in the application's order; `None` before it ran.
    bound: Option<Vec<Bound>>,
}

/// What to ask of Skarn to bring the grabs in line: release these grabs first, then register
/// these (key, trigger, serial).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub unregister: Vec<ShortcutKey>,
    pub register: Vec<(ShortcutKey, String, u64)>,
}

/// The sessions, their bound shortcuts, and the grabs.
#[derive(Debug, Default)]
pub struct Registry {
    sessions: HashMap<SessionKey, SessionShortcuts>,
    registrations: HashMap<ShortcutKey, Holders>,
    last_serial: u64,
    /// The sessions to tell that a shortcut held down is no longer, since the owner last took
    /// them.
    deactivations: Vec<Deactivation>,
}

/// The keys in a stable order: by application, then shortcut.
fn sorted<'a>(keys: impl Iterator<Item = &'a ShortcutKey>) -> Vec<ShortcutKey> {
    let mut keys: Vec<ShortcutKey> = keys.cloned().collect();
    keys.sort_by(|a, b| (&a.app_id, &a.shortcut_id).cmp(&(&b.app_id, &b.shortcut_id)));
    keys
}

/// The grab of `key` went while its trigger was held down: every session of `holders` is to
/// hear that the shortcut is no longer.
fn release_down(holders: &mut Holders, key: &ShortcutKey, deactivations: &mut Vec<Deactivation>) {
    if !std::mem::take(&mut holders.down) {
        return;
    }
    deactivations.extend(holders.sessions.iter().map(|session| Deactivation {
        session: session.clone(),
        id: key.shortcut_id.clone(),
    }));
}

impl Registry {
    /// Adds the session `session` of `app_id`; false when it exists.
    pub fn open(&mut self, session: SessionKey, app_id: &str) -> bool {
        if self.sessions.contains_key(&session) {
            return false;
        }
        self.sessions.insert(
            session,
            SessionShortcuts {
                app_id: Arc::from(app_id),
                bound: None,
            },
        );
        true
    }

    /// The application of `session`, if it is a session of this interface.
    pub fn app_id(&self, session: &str) -> Option<Arc<str>> {
        self.sessions.get(session).map(|entry| entry.app_id.clone())
    }

    /// What `session` bound, if BindShortcuts ran.
    pub fn bound(&self, session: &str) -> Option<&[Bound]> {
        self.sessions.get(session)?.bound.as_deref()
    }

    /// Whether any session bound anything.
    pub fn has_bindings(&self) -> bool {
        !self.registrations.is_empty()
    }

    /// The keys `session` bound.
    pub fn keys(&self, session: &str) -> Vec<ShortcutKey> {
        let Some(entry) = self.sessions.get(session) else {
            return Vec::new();
        };
        entry
            .bound
            .iter()
            .flatten()
            .map(|bound| ShortcutKey {
                app_id: entry.app_id.clone(),
                shortcut_id: bound.id.clone(),
            })
            .collect()
    }

    /// Binds `shortcuts` to `session`, in place of what it bound before. Returns the grabs to
    /// release: those of shortcuts it no longer binds and no other session holds. The session
    /// is to hear that those of them held down are no longer.
    pub fn bind(&mut self, session: &str, shortcuts: Vec<Bound>) -> Vec<ShortcutKey> {
        let Some((session, entry)) = self.sessions.get_key_value(session) else {
            return Vec::new();
        };
        let session = session.clone();
        let app_id = entry.app_id.clone();
        let keys: Vec<ShortcutKey> = shortcuts
            .iter()
            .map(|bound| ShortcutKey {
                app_id: app_id.clone(),
                shortcut_id: bound.id.clone(),
            })
            .collect();
        let released = self
            .keys(&session)
            .into_iter()
            .filter(|key| !keys.contains(key))
            .filter_map(|key| self.leave(&session, key, true))
            .collect();
        for key in keys {
            let holders = self.registrations.entry(key).or_default();
            if !holders.sessions.contains(&session) {
                holders.sessions.push(session.clone());
            }
        }
        if let Some(entry) = self.sessions.get_mut(&session) {
            entry.bound = Some(shortcuts);
        }
        released
    }

    /// Forgets `session`. Returns the grabs to release: those of shortcuts no other session
    /// holds. The session, gone, hears nothing of those held down.
    pub fn close(&mut self, session: &str) -> Vec<ShortcutKey> {
        let released = self
            .keys(session)
            .into_iter()
            .filter_map(|key| self.leave(session, key, false))
            .collect();
        self.sessions.remove(session);
        released
    }

    /// Takes `session` out of the holders of `key`; a shortcut it held alone goes, and whether
    /// it was down with it. A session that stays on (`tell`) is to hear that the shortcut is no
    /// longer if it is held down: its release will not reach it. Returns the key when Skarn holds
    /// its grab, or may still grant it: the grab to release.
    fn leave(&mut self, session: &str, key: ShortcutKey, tell: bool) -> Option<ShortcutKey> {
        let holders = self.registrations.get_mut(&key)?;
        let index = holders.sessions.iter().position(|known| &**known == session)?;
        let session = holders.sessions.remove(index);
        if tell && holders.down {
            self.deactivations.push(Deactivation {
                session,
                id: key.shortcut_id.clone(),
            });
        }
        if !holders.sessions.is_empty() {
            return None;
        }
        let grab = self.registrations.remove(&key)?.grab?;
        (!matches!(grab.state, GrabState::Rejected(_))).then_some(key)
    }

    /// Compares every bound shortcut's grab with the trigger `wanted` gives it (`None`: no grab)
    /// and plans what to ask of Skarn (C6): a grab whose trigger changed or was cleared is
    /// released, and a wanted trigger without a grab registered. The new grabs are recorded as
    /// pending. A grab with the wanted trigger is kept, whatever its state. The sessions of one
    /// that goes while held down are to hear that it is no longer.
    pub fn plan(&mut self, wanted: impl Fn(&ShortcutKey) -> Option<String>) -> Plan {
        let mut plan = Plan::default();
        for key in sorted(self.registrations.keys()) {
            let wanted = wanted(&key);
            let Some(holders) = self.registrations.get_mut(&key) else {
                continue;
            };
            if let Some(grab) = &holders.grab {
                if Some(&grab.trigger) == wanted.as_ref() {
                    continue;
                }
                if !matches!(grab.state, GrabState::Rejected(_)) {
                    plan.unregister.push(key.clone());
                }
                holders.grab = None;
                // Skarn tells nothing of a grab released while its trigger is held.
                release_down(holders, &key, &mut self.deactivations);
            }
            if let Some(trigger) = wanted {
                self.last_serial += 1;
                holders.grab = Some(Grab {
                    trigger: trigger.clone(),
                    serial: self.last_serial,
                    state: GrabState::Pending,
                });
                plan.register.push((key, trigger, self.last_serial));
            }
        }
        plan
    }

    /// Applies Skarn's first answer to grab `serial` of `key`; `None` is no answer at all (the
    /// media thread went away). Returns the trigger the grab was asked for when the answer
    /// applied: the grab is still the one asked for, and still pending.
    pub fn answered(&mut self, key: &ShortcutKey, serial: u64, answer: Option<Registration>) -> Option<String> {
        let grab = self.registrations.get_mut(key)?.grab.as_mut()?;
        if grab.serial != serial || grab.state != GrabState::Pending {
            return None;
        }
        let asked = grab.trigger.clone();
        grab.state = match answer {
            Some(Registration::Registered {
                trigger,
                trigger_description,
            }) => {
                grab.trigger = trigger;
                GrabState::Active { trigger_description }
            }
            Some(Registration::Rejected(reason)) => GrabState::Rejected(reason),
            None => GrabState::Rejected(RejectReason::Unavailable),
        };
        Some(asked)
    }

    /// Skarn took the active grab of `key` back (a configuration reload gave its trigger to one
    /// of its bindings). Returns the grab's trigger when it applied. A rejection that finds the
    /// grab pending belongs to the grab it replaced, whose events may still have been on their
    /// way, and is ignored.
    pub fn rejected(&mut self, key: &ShortcutKey, reason: RejectReason) -> Option<String> {
        let holders = self.registrations.get_mut(key)?;
        let grab = holders.grab.as_mut()?;
        if !matches!(grab.state, GrabState::Active { .. }) {
            return None;
        }
        grab.state = GrabState::Rejected(reason);
        let trigger = grab.trigger.clone();
        // Skarn deactivates a trigger held down before it takes the grab back; should it not
        // have, the sessions still hear of it.
        release_down(holders, key, &mut self.deactivations);
        Some(trigger)
    }

    /// The grab of `key`, if one was asked for.
    pub fn grab(&self, key: &ShortcutKey) -> Option<&Grab> {
        self.registrations.get(key)?.grab.as_ref()
    }

    /// Whether Skarn still has to answer the grab of any of `keys`.
    pub fn is_pending(&self, keys: &[ShortcutKey]) -> bool {
        keys.iter()
            .any(|key| self.grab(key).is_some_and(|grab| grab.state == GrabState::Pending))
    }

    /// The sessions that bound `key`, to tell of its activation: none while Skarn holds no grab.
    /// A pending grab counts: its activation can overtake Skarn's answer, which travels apart.
    pub fn targets(&self, key: &ShortcutKey) -> Vec<SessionKey> {
        match self.registrations.get(key) {
            Some(holders)
                if holders
                    .grab
                    .as_ref()
                    .is_some_and(|grab| !matches!(grab.state, GrabState::Rejected(_))) =>
            {
                holders.sessions.clone()
            }
            _ => Vec::new(),
        }
    }

    /// Skarn activated (`down`) or deactivated `key`: records whether it is held down, and
    /// returns the sessions to tell ([`Registry::targets`]). A deactivation finds nobody when
    /// the shortcut is not down: its sessions heard of it when its grab went.
    pub fn activation(&mut self, key: &ShortcutKey, down: bool) -> Vec<SessionKey> {
        let sessions = self.targets(key);
        let Some(holders) = self.registrations.get_mut(key).filter(|_| !sessions.is_empty()) else {
            return sessions;
        };
        let was_down = std::mem::replace(&mut holders.down, down);
        if down || was_down { sessions } else { Vec::new() }
    }

    /// The sessions to tell that a shortcut held down is no longer, since the last call.
    pub fn take_deactivations(&mut self) -> Vec<Deactivation> {
        std::mem::take(&mut self.deactivations)
    }

    /// The shortcuts of `session` as it lists them, if BindShortcuts ran.
    pub fn listing(&self, session: &str) -> Option<Vec<Listed>> {
        let entry = self.sessions.get(session)?;
        let listed = entry
            .bound
            .as_ref()?
            .iter()
            .map(|bound| {
                let key = ShortcutKey {
                    app_id: entry.app_id.clone(),
                    shortcut_id: bound.id.clone(),
                };
                let trigger_description = match self.grab(&key).map(|grab| &grab.state) {
                    Some(GrabState::Active { trigger_description }) => trigger_description.clone(),
                    _ => String::new(),
                };
                Listed {
                    id: bound.id.to_string(),
                    description: bound.description.clone(),
                    trigger_description,
                }
            })
            .collect();
        Some(listed)
    }

    /// The listing of every session that bound something.
    pub fn listings(&self) -> HashMap<SessionKey, Vec<Listed>> {
        self.sessions
            .keys()
            .filter_map(|session| Some((session.clone(), self.listing(session)?)))
            .collect()
    }

    /// The listings of the sessions that bound `key`.
    pub fn listings_of(&self, key: &ShortcutKey) -> HashMap<SessionKey, Vec<Listed>> {
        let Some(holders) = self.registrations.get(key) else {
            return HashMap::new();
        };
        holders
            .sessions
            .iter()
            .filter_map(|session| Some((session.clone(), self.listing(session)?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "org.example.App";

    fn key(app_id: &str, id: &str) -> ShortcutKey {
        ShortcutKey {
            app_id: Arc::from(app_id),
            shortcut_id: Arc::from(id),
        }
    }

    fn bound(ids: &[&str]) -> Vec<Bound> {
        ids.iter()
            .map(|id| Bound {
                id: Arc::from(*id),
                description: format!("Do {id}"),
            })
            .collect()
    }

    fn session(name: &str) -> SessionKey {
        Arc::from(format!("/org/freedesktop/portal/desktop/session/1_42/{name}"))
    }

    fn registered(trigger: &str) -> Option<Registration> {
        Some(Registration::Registered {
            trigger: trigger.into(),
            trigger_description: trigger.to_uppercase(),
        })
    }

    /// The triggers of a store, "" unassigned.
    fn store(entries: &[(&str, &str)]) -> impl Fn(&ShortcutKey) -> Option<String> {
        let entries: HashMap<String, String> = entries
            .iter()
            .map(|(id, trigger)| (id.to_string(), trigger.to_string()))
            .collect();
        move |key| {
            entries
                .get(&*key.shortcut_id)
                .filter(|trigger| !trigger.is_empty())
                .cloned()
        }
    }

    #[test]
    fn sessions_bind_and_list() {
        let mut registry = Registry::default();
        let s1 = session("s1");
        assert!(registry.open(s1.clone(), APP));
        assert!(!registry.open(s1.clone(), APP), "a session opens once");
        assert_eq!(registry.app_id(&s1).as_deref(), Some(APP));
        assert_eq!(registry.listing(&s1), None, "nothing bound yet");
        assert!(registry.bind(&s1, bound(&["a", "b"])).is_empty());
        assert!(registry.has_bindings());
        let plan = registry.plan(store(&[("a", "Ctrl+a"), ("b", "")]));
        assert_eq!(
            plan,
            Plan {
                unregister: Vec::new(),
                register: vec![(key(APP, "a"), "Ctrl+a".into(), 1)],
            }
        );
        assert!(registry.is_pending(&[key(APP, "a"), key(APP, "b")]));
        assert_eq!(
            registry.answered(&key(APP, "a"), 1, registered("Ctrl+a")).as_deref(),
            Some("Ctrl+a")
        );
        assert!(!registry.is_pending(&[key(APP, "a"), key(APP, "b")]));
        assert_eq!(
            registry.listing(&s1).unwrap(),
            [
                Listed {
                    id: "a".into(),
                    description: "Do a".into(),
                    trigger_description: "CTRL+A".into(),
                },
                Listed {
                    id: "b".into(),
                    description: "Do b".into(),
                    trigger_description: String::new(),
                },
            ]
        );
        // Nothing changed: nothing to ask.
        assert_eq!(registry.plan(store(&[("a", "Ctrl+a")])), Plan::default());
    }

    /// Two sessions of an application share one grab and both hear of it; the grab goes with
    /// the last of them.
    #[test]
    fn a_grab_lives_while_a_session_holds_it() {
        let mut registry = Registry::default();
        let (s1, s2) = (session("s1"), session("s2"));
        registry.open(s1.clone(), APP);
        registry.open(s2.clone(), APP);
        registry.bind(&s1, bound(&["a"]));
        let plan = registry.plan(store(&[("a", "Ctrl+a")]));
        assert_eq!(plan.register.len(), 1);
        registry.bind(&s2, bound(&["a"]));
        assert_eq!(registry.plan(store(&[("a", "Ctrl+a")])), Plan::default(), "one grab");
        registry.answered(&key(APP, "a"), 1, registered("Ctrl+a"));
        assert_eq!(registry.targets(&key(APP, "a")), [s1.clone(), s2.clone()]);
        assert!(registry.close(&s1).is_empty());
        assert_eq!(registry.targets(&key(APP, "a")), std::slice::from_ref(&s2));
        assert_eq!(registry.close(&s2), [key(APP, "a")]);
        assert!(registry.targets(&key(APP, "a")).is_empty());
        assert!(!registry.has_bindings());
        assert_eq!(registry.app_id(&s2), None);
    }

    /// C6: changed and cleared triggers are released before new ones are registered, in one
    /// plan, so that two shortcuts can swap their triggers.
    #[test]
    fn changed_grabs_go_before_new_ones_come() {
        let mut registry = Registry::default();
        let s1 = session("s1");
        registry.open(s1.clone(), APP);
        registry.bind(&s1, bound(&["a", "b", "c"]));
        let plan = registry.plan(store(&[("a", "Ctrl+a"), ("b", "Ctrl+b"), ("c", "Ctrl+c")]));
        for (key, trigger, serial) in plan.register {
            registry.answered(&key, serial, registered(&trigger));
        }
        let plan = registry.plan(store(&[("a", "Ctrl+b"), ("b", "Ctrl+a"), ("c", "")]));
        assert_eq!(plan.unregister, [key(APP, "a"), key(APP, "b"), key(APP, "c")]);
        assert_eq!(
            plan.register,
            [(key(APP, "a"), "Ctrl+b".into(), 4), (key(APP, "b"), "Ctrl+a".into(), 5)]
        );
        assert_eq!(registry.grab(&key(APP, "c")), None);
    }

    /// An answer applies to the grab it answers only; a rejected grab is not asked for again
    /// until its trigger changes, and needs no release.
    #[test]
    fn answers_reach_their_own_grab() {
        let mut registry = Registry::default();
        let s1 = session("s1");
        registry.open(s1.clone(), APP);
        registry.bind(&s1, bound(&["a"]));
        registry.plan(store(&[("a", "CTRL+a")]));
        // The trigger changes before Skarn answered: the answer finds a newer grab.
        let plan = registry.plan(store(&[("a", "Ctrl+x")]));
        assert_eq!(plan.unregister, [key(APP, "a")]);
        assert_eq!(registry.answered(&key(APP, "a"), 1, registered("Ctrl+a")), None);
        assert_eq!(registry.grab(&key(APP, "a")).unwrap().state, GrabState::Pending);
        assert_eq!(
            registry
                .answered(&key(APP, "a"), 2, Some(Registration::Rejected(RejectReason::Taken)))
                .as_deref(),
            Some("Ctrl+x")
        );
        assert_eq!(
            registry.answered(&key(APP, "a"), 2, registered("Ctrl+x")),
            None,
            "answered once"
        );
        assert!(registry.targets(&key(APP, "a")).is_empty());
        assert_eq!(registry.plan(store(&[("a", "Ctrl+x")])), Plan::default());
        let plan = registry.plan(store(&[("a", "Ctrl+y")]));
        assert!(plan.unregister.is_empty(), "Skarn holds nothing");
        assert_eq!(plan.register, [(key(APP, "a"), "Ctrl+y".into(), 3)]);
        // No answer at all counts as unavailable.
        assert!(registry.answered(&key(APP, "a"), 3, None).is_some());
        assert_eq!(
            registry.grab(&key(APP, "a")).unwrap().state,
            GrabState::Rejected(RejectReason::Unavailable)
        );
        // The canonical form Skarn answers with is what the grab has from then on.
        let plan = registry.plan(store(&[("a", "CTRL+ALT+z")]));
        registry.answered(&key(APP, "a"), plan.register[0].2, registered("Ctrl+Alt+z"));
        assert_eq!(registry.plan(store(&[("a", "Ctrl+Alt+z")])), Plan::default());
    }

    /// A later rejection takes an active grab back; one that finds the grab pending was meant
    /// for the grab before.
    #[test]
    fn active_grabs_can_be_taken_back() {
        let mut registry = Registry::default();
        let s1 = session("s1");
        registry.open(s1.clone(), APP);
        registry.bind(&s1, bound(&["a"]));
        registry.plan(store(&[("a", "Ctrl+a")]));
        assert_eq!(registry.rejected(&key(APP, "a"), RejectReason::Reserved), None);
        registry.answered(&key(APP, "a"), 1, registered("Ctrl+a"));
        assert_eq!(
            registry.rejected(&key(APP, "a"), RejectReason::Reserved).as_deref(),
            Some("Ctrl+a")
        );
        assert_eq!(registry.listing(&s1).unwrap()[0].trigger_description, "");
        assert!(registry.targets(&key(APP, "a")).is_empty());
        assert_eq!(registry.rejected(&key(APP, "a"), RejectReason::Reserved), None);
        assert!(registry.close(&s1).is_empty(), "Skarn holds nothing to release");
    }

    /// Binding another list releases what the session alone held, keeps the rest.
    #[test]
    fn binding_again_replaces_the_list() {
        let mut registry = Registry::default();
        let (s1, s2) = (session("s1"), session("s2"));
        let other = "org.example.Other";
        registry.open(s1.clone(), APP);
        registry.open(s2.clone(), other);
        registry.bind(&s1, bound(&["a", "b"]));
        registry.bind(&s2, bound(&["a"]));
        let plan = registry.plan(|key| Some(format!("Ctrl+{}", key.shortcut_id)));
        assert_eq!(plan.register.len(), 3, "the other application's a is another shortcut");
        assert_eq!(registry.bind(&s1, bound(&["b", "c"])), [key(APP, "a")]);
        assert_eq!(registry.keys(&s1), [key(APP, "b"), key(APP, "c")]);
        // b stays as it was, pending.
        assert_eq!(registry.grab(&key(APP, "b")).unwrap().serial, 2);
        assert_eq!(
            registry.targets(&key(other, "a")),
            std::slice::from_ref(&s2),
            "pending counts"
        );
        assert!(registry.listings().contains_key(&s2));
        assert_eq!(registry.listings_of(&key(APP, "b")).len(), 1);
        assert_eq!(registry.bound(&s1).unwrap().len(), 2);
    }

    /// A grab that goes while its trigger is held down leaves a deactivation for each session
    /// that heard the press, and Skarn's release then reaches nobody; a session that binds a list
    /// without a shortcut held down gets one of its own, a session that closes none.
    #[test]
    fn a_grab_that_goes_while_held_down_is_deactivated() {
        let mut registry = Registry::default();
        let (s1, s2) = (session("s1"), session("s2"));
        registry.open(s1.clone(), APP);
        registry.open(s2.clone(), APP);
        registry.bind(&s1, bound(&["a", "b"]));
        registry.bind(&s2, bound(&["a"]));
        for (key, trigger, serial) in registry.plan(store(&[("a", "Ctrl+a"), ("b", "Ctrl+b")])).register {
            registry.answered(&key, serial, registered(&trigger));
        }
        let told = |session: &SessionKey, id: &str| Deactivation {
            session: session.clone(),
            id: Arc::from(id),
        };

        assert_eq!(registry.activation(&key(APP, "a"), true), [s1.clone(), s2.clone()]);
        assert!(registry.take_deactivations().is_empty());
        registry.plan(store(&[("a", "Ctrl+x"), ("b", "Ctrl+b")]));
        assert_eq!(registry.take_deactivations(), [told(&s1, "a"), told(&s2, "a")]);
        assert!(registry.activation(&key(APP, "a"), false).is_empty(), "told already");

        registry.activation(&key(APP, "b"), true);
        assert_eq!(registry.bind(&s1, bound(&["a"])), [key(APP, "b")]);
        assert_eq!(registry.take_deactivations(), [told(&s1, "b")]);
        assert!(registry.activation(&key(APP, "b"), false).is_empty(), "gone");

        // The pending grab of the new trigger counts.
        assert_eq!(registry.activation(&key(APP, "a"), true).len(), 2);
        registry.close(&s2);
        assert!(registry.take_deactivations().is_empty(), "closed, it hears nothing");
        assert_eq!(registry.activation(&key(APP, "a"), false), std::slice::from_ref(&s1));
        registry.activation(&key(APP, "a"), true);
        assert_eq!(registry.close(&s1), [key(APP, "a")]);
        assert!(registry.take_deactivations().is_empty());
        assert!(!registry.has_bindings(), "nothing is left of it");
    }
}
