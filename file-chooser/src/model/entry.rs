//! A folder's entries, as the scanner reads them and the list shows them (04 §11.1).
//!
//! An entry keeps its name as the bytes the file system has, which is what URIs and file calls
//! use, and derives from it once the text the list shows and the key it sorts by: a folder can
//! hold 100k of them, and the list sorts and draws them again and again.

use std::ffi::{OsStr, OsString};
use std::ops::BitOr;
use std::time::SystemTime;

use crate::mime::MimeId;

/// An entry of one scan. A scan numbers its entries 0, 1, 2… in the order it sends them, so an
/// id is also the entry's index among everything that scan has sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(pub u32);

impl EntryId {
    /// The entry's position among the entries of its scan.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// What an entry is; for a symbolic link, what it points to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A folder, or a link to one: the dialog can go into it.
    Dir,
    /// A regular file, a link to one, a broken link, or an entry of unknown type.
    File,
    /// A fifo, a socket or a device.
    Other,
}

/// What else is known about an entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EntryFlags(u8);

impl EntryFlags {
    /// A name starting with `.` or ending with `~`, or listed in the folder's `.hidden` file.
    /// The list shows it only with "Show hidden".
    pub const HIDDEN: EntryFlags = EntryFlags(1);
    /// A symbolic link; the other fields describe its target unless it is [`BROKEN`].
    ///
    /// [`BROKEN`]: EntryFlags::BROKEN
    pub const SYMLINK: EntryFlags = EntryFlags(2);
    /// A symbolic link whose target cannot be reached (missing, a loop, not permitted). It can
    /// still be chosen in Open, but not gone into.
    pub const BROKEN: EntryFlags = EntryFlags(4);
    /// An entry whose metadata could not be read: its size and time are unknown.
    pub const UNREADABLE: EntryFlags = EntryFlags(8);

    /// No flags.
    pub const fn empty() -> EntryFlags {
        EntryFlags(0)
    }

    /// Whether every flag of `other` is set.
    pub fn contains(self, other: EntryFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// Sets the flags of `other`.
    pub fn insert(&mut self, other: EntryFlags) {
        self.0 |= other.0;
    }
}

impl BitOr for EntryFlags {
    type Output = EntryFlags;

    fn bitor(self, other: EntryFlags) -> EntryFlags {
        EntryFlags(self.0 | other.0)
    }
}

/// One entry of a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: EntryId,
    /// The name as the file system has it: raw bytes, for URIs and file calls.
    pub name: Box<OsStr>,
    /// The name as the list shows it: its lossy text, with controls and bidi overrides
    /// replaced (see [`display_name`]).
    pub display: Box<str>,
    /// `display` in lower case, which the natural sort compares first and type-ahead matches.
    pub sort_key: Box<str>,
    pub kind: Kind,
    /// In bytes; 0 for folders and whatever is not a readable file (see
    /// [`shown_size`](Entry::shown_size)).
    pub size: u64,
    /// When the entry (a link's target) was last modified; `None` when unknown.
    pub mtime: Option<SystemTime>,
    /// The type guessed from the name; [`MimeId::DIRECTORY`] for folders.
    pub mime: MimeId,
    pub flags: EntryFlags,
}

impl Entry {
    /// An entry called `name`, with its display text and sort key, no size, no time and no
    /// flags yet.
    pub fn new(id: EntryId, name: OsString, kind: Kind, mime: MimeId) -> Entry {
        let display = display_name(&name);
        let sort_key = display.to_lowercase().into_boxed_str();
        Entry {
            id,
            name: name.into_boxed_os_str(),
            display,
            sort_key,
            kind,
            size: 0,
            mtime: None,
            mime,
            flags: EntryFlags::empty(),
        }
    }

    /// Whether the dialog can go into the entry: a folder or a link to one.
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    /// Whether the list leaves the entry out unless hidden files are shown.
    pub fn is_hidden(&self) -> bool {
        self.flags.contains(EntryFlags::HIDDEN)
    }

    /// The size the list shows: that of a file whose metadata was read. Folders, fifos,
    /// sockets, devices, broken links and unreadable entries show none.
    pub fn shown_size(&self) -> Option<u64> {
        let unknown =
            self.flags.contains(EntryFlags::BROKEN) || self.flags.contains(EntryFlags::UNREADABLE);
        (self.kind == Kind::File && !unknown).then_some(self.size)
    }
}

/// The text the list shows for a file called `name`: its lossy text (U+FFFD for bytes that
/// are not UTF-8), with the controls and bidi characters replaced by U+FFFD too.
///
/// A file name may hold any byte but `/` and NUL, and the file can come from anywhere (a
/// download, an archive, the requesting application itself). A newline would break the row,
/// and a U+202E (right-to-left override) before `fdp.exe` shows `exe.pdf`. The rule is that of
/// the request's display strings (`ipc`).
pub fn display_name(name: &OsStr) -> Box<str> {
    let text = name.to_string_lossy();
    if text.chars().any(is_unsafe_for_display) {
        text.replace(is_unsafe_for_display, "\u{FFFD}")
            .into_boxed_str()
    } else {
        text.into()
    }
}

/// A C0 or C1 control (DEL included), or a bidi embedding, override or isolate.
fn is_unsafe_for_display(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn names_are_shown_safely() {
        assert_eq!(&*display_name(OsStr::new("Holidays 2026")), "Holidays 2026");
        assert_eq!(
            &*display_name(OsStr::from_bytes(b"caf\xe9.png")),
            "caf\u{FFFD}.png"
        );
        assert_eq!(
            &*display_name(OsStr::new("invoice\u{202E}fdp.exe")),
            "invoice\u{FFFD}fdp.exe"
        );
        assert_eq!(
            &*display_name(OsStr::new("two\nlines\t\u{7F}\u{85}\u{2066}")),
            "two\u{FFFD}lines\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}"
        );
        // Right-to-left text itself is fine; only the formatting characters go.
        assert_eq!(&*display_name(OsStr::new("שלום.txt")), "שלום.txt");
    }

    #[test]
    fn entries_derive_their_texts_from_the_name() {
        let name = OsStr::from_bytes(b"R\xc9SUM\xc9 \xc9t\xe9.PDF").to_owned();
        let entry = Entry::new(EntryId(7), name.clone(), Kind::File, MimeId::OCTET_STREAM);
        assert_eq!(&*entry.name, &*name);
        assert_eq!(
            &*entry.display,
            "R\u{FFFD}SUM\u{FFFD} \u{FFFD}t\u{FFFD}.PDF"
        );
        assert_eq!(
            &*entry.sort_key,
            "r\u{FFFD}sum\u{FFFD} \u{FFFD}t\u{FFFD}.pdf"
        );
        let entry = Entry::new(
            EntryId(0),
            "Ärger.TXT".into(),
            Kind::File,
            MimeId::OCTET_STREAM,
        );
        assert_eq!(&*entry.sort_key, "ärger.txt");
        assert_eq!(entry.id.index(), 0);
        assert_eq!(
            (entry.size, entry.mtime, entry.flags),
            (0, None, EntryFlags::empty())
        );
    }

    #[test]
    fn flags() {
        let mut flags = EntryFlags::SYMLINK | EntryFlags::BROKEN;
        assert!(flags.contains(EntryFlags::SYMLINK));
        assert!(flags.contains(EntryFlags::SYMLINK | EntryFlags::BROKEN));
        assert!(!flags.contains(EntryFlags::HIDDEN));
        assert!(!flags.contains(EntryFlags::HIDDEN | EntryFlags::BROKEN));
        flags.insert(EntryFlags::HIDDEN);
        assert!(flags.contains(EntryFlags::HIDDEN));
        assert!(EntryFlags::empty().contains(EntryFlags::empty()));
    }

    #[test]
    fn only_readable_files_show_a_size() {
        let entry = |kind, flags| {
            let mut entry = Entry::new(EntryId(0), "x".into(), kind, MimeId::OCTET_STREAM);
            entry.size = 42;
            entry.flags = flags;
            entry
        };
        assert_eq!(
            entry(Kind::File, EntryFlags::empty()).shown_size(),
            Some(42)
        );
        assert_eq!(
            entry(Kind::File, EntryFlags::SYMLINK).shown_size(),
            Some(42)
        );
        assert_eq!(entry(Kind::File, EntryFlags::HIDDEN).shown_size(), Some(42));
        assert_eq!(entry(Kind::Dir, EntryFlags::empty()).shown_size(), None);
        assert_eq!(entry(Kind::Other, EntryFlags::empty()).shown_size(), None);
        assert_eq!(
            entry(Kind::File, EntryFlags::SYMLINK | EntryFlags::BROKEN).shown_size(),
            None
        );
        assert_eq!(entry(Kind::File, EntryFlags::UNREADABLE).shown_size(), None);
        assert!(entry(Kind::Dir, EntryFlags::empty()).is_dir());
        assert!(!entry(Kind::Other, EntryFlags::empty()).is_dir());
        assert!(entry(Kind::File, EntryFlags::HIDDEN).is_hidden());
    }
}
