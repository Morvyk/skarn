//! Capability classes (02 §12.3): every method and every action needs exactly one, and
//! `[ipc] allow` lists the ones programs may use.

use std::fmt;

use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::ser::{SerializeSeq, Serializer};
use serde::{Deserialize, Serialize};

/// What a request may do. Binds run with every class (they are the user's own config).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// Queries and the event stream (the exposure ext-foreign-toplevel-list already gives).
    Read,
    /// Where the pointer is and what is under it, continuously.
    Cursor,
    /// Rearranging the desktop: window, workspace and keyboard-layout actions.
    Window,
    /// Modesets and blanking screens.
    Output,
    /// Driving other applications' UI with synthetic input.
    Input,
    /// Pixels of other applications.
    Capture,
    /// Observing chords through runtime binds.
    Binds,
    /// Running programs and reloading the config.
    Exec,
    /// Ending or leaving the session.
    Session,
    /// The clipboard history: everything the user copied, and putting it back. Unlike the others,
    /// not a capability a sandboxed peer can be given.
    Clipboard,
}

impl Class {
    /// Every class, in wire order.
    pub const ALL: [Class; 10] = [
        Class::Read,
        Class::Cursor,
        Class::Window,
        Class::Output,
        Class::Input,
        Class::Capture,
        Class::Binds,
        Class::Exec,
        Class::Session,
        Class::Clipboard,
    ];

    /// The wire name (`"read"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Read => "read",
            Class::Cursor => "cursor",
            Class::Window => "window",
            Class::Output => "output",
            Class::Input => "input",
            Class::Capture => "capture",
            Class::Binds => "binds",
            Class::Exec => "exec",
            Class::Session => "session",
            Class::Clipboard => "clipboard",
        }
    }

    fn bit(self) -> u16 {
        1 << self as u16
    }
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of classes, serialised as a list of their names in wire order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ClassSet(u16);

impl ClassSet {
    /// No class: only the methods every admitted peer may use.
    pub const NONE: ClassSet = ClassSet(0);
    /// Every class: binds, and the default of `[ipc] allow`.
    pub const ALL: ClassSet = ClassSet((1 << Class::ALL.len()) - 1);

    pub fn contains(self, class: Class) -> bool {
        self.0 & class.bit() != 0
    }

    pub fn insert(&mut self, class: Class) {
        self.0 |= class.bit();
    }

    pub fn remove(&mut self, class: Class) {
        self.0 &= !class.bit();
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Every class of `other` is in `self`.
    pub fn contains_all(self, other: ClassSet) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn union(self, other: ClassSet) -> ClassSet {
        ClassSet(self.0 | other.0)
    }

    /// The classes of `self` that `other` lacks, in wire order: what a `permission-denied`
    /// names.
    pub fn missing_from(self, other: ClassSet) -> ClassSet {
        ClassSet(self.0 & !other.0)
    }

    /// The classes in wire order.
    pub fn iter(self) -> impl Iterator<Item = Class> {
        Class::ALL.into_iter().filter(move |class| self.contains(*class))
    }
}

impl From<Class> for ClassSet {
    fn from(class: Class) -> ClassSet {
        ClassSet(class.bit())
    }
}

impl FromIterator<Class> for ClassSet {
    fn from_iter<I: IntoIterator<Item = Class>>(iter: I) -> ClassSet {
        let mut set = ClassSet::NONE;
        for class in iter {
            set.insert(class);
        }
        set
    }
}

impl Serialize for ClassSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(None)?;
        for class in self.iter() {
            seq.serialize_element(&class)?;
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for ClassSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ClassSet, D::Error> {
        struct SetVisitor;
        impl<'de> Visitor<'de> for SetVisitor {
            type Value = ClassSet;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of capability classes")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<ClassSet, A::Error> {
                let mut set = ClassSet::NONE;
                while let Some(class) = seq.next_element::<Class>()? {
                    set.insert(class);
                }
                Ok(set)
            }
        }
        deserializer.deserialize_seq(SetVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_hold_what_was_put_in_them() {
        let mut set = ClassSet::NONE;
        assert!(set.is_empty());
        set.insert(Class::Session);
        set.insert(Class::Read);
        assert!(set.contains(Class::Read) && set.contains(Class::Session) && !set.contains(Class::Input));
        assert_eq!(set.iter().collect::<Vec<_>>(), [Class::Read, Class::Session]);
        assert_eq!(ClassSet::ALL.iter().count(), 10);
        assert!(ClassSet::ALL.contains_all(set));
        assert_eq!(set.missing_from(Class::Read.into()), Class::Session.into());
        set.remove(Class::Read);
        assert_eq!(set, ClassSet::from(Class::Session));
        assert_eq!(
            serde_json::to_string(&ClassSet::ALL).unwrap(),
            serde_json::to_string(&Class::ALL).unwrap()
        );
        let back: ClassSet = serde_json::from_str(r#"["exec","read","exec"]"#).unwrap();
        assert_eq!(back, [Class::Read, Class::Exec].into_iter().collect());
        assert!(serde_json::from_str::<ClassSet>(r#"["root"]"#).is_err());
    }
}
