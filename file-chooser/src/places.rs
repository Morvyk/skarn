//! The sidebar's places (04 §11.6): Home and the user directories, the user's bookmarks, the
//! mounted volumes and the whole computer.
//!
//! The bookmarks are GTK's and KDE's both (contract D47): a GTK user keeps them in
//! `gtk-3.0/bookmarks`, a Plasma user in Dolphin's `user-places.xbel`, and the dialog should
//! show each of them the folders they use every day. Only local folders count, since the
//! dialog opens nothing else, and a bookmark of a folder the sidebar already shows is left out:
//! `xdg-user-dirs-gtk-update` writes every user directory into GTK's file, KDE's starts with
//! Home and the user directories, and users bookmark their disks' mount points, which the
//! Devices section lists as the volumes they are.
//!
//! Everything is read once, when the dialog starts, in well under a millisecond, and not
//! watched: the dialog lives for one request. Whether a bookmark's folder still exists is not
//! checked here, as the check can block on a sleeping disk or a dead network mount; the
//! sidebar dims those it finds missing later.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use skarn_file_chooser::uri;
use tracing::{debug, warn};

use crate::model::{entry, path};

/// One entry of the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// What the sidebar shows, as the list shows names ([`entry::display_name`]).
    pub label: String,
    /// The folder it opens.
    pub path: PathBuf,
    /// Its icon's freedesktop name.
    pub icon: &'static str,
}

impl Place {
    /// The place of `path`, shown as `label`. A label comes from a bookmark file or from a
    /// folder's name, the mount point's of a volume that may be labelled anyhow: its controls
    /// and bidi formatting characters are replaced, as in the list, so that no place reads
    /// otherwise in the sidebar or the breadcrumbs than where it leads.
    fn new(label: impl Into<String>, path: impl Into<PathBuf>, icon: &'static str) -> Place {
        let label = label.into();
        Place {
            label: entry::display_name(OsStr::new(&label)).into(),
            path: path.into(),
            icon,
        }
    }
}

/// The sidebar's three sections, each in display order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Places {
    /// Home, then the user directories that are folders of their own.
    pub places: Vec<Place>,
    /// The GTK bookmarks, then KDE's places, without the folders the sidebar shows elsewhere
    /// (a place, an earlier bookmark, a volume or Computer).
    pub bookmarks: Vec<Place>,
    /// The mounted volumes worth opening files on, then Computer (`/`), always last.
    pub devices: Vec<Place>,
}

/// Where `dirs` finds a user directory: in `user-dirs.dirs`.
type FindDir = fn() -> Option<PathBuf>;

/// The user directories of the Places section, after Home: label, icon, and where it is.
const USER_DIRS: [(&str, &str, FindDir); 6] = [
    ("Desktop", "user-desktop", dirs::desktop_dir),
    ("Documents", "folder-documents", dirs::document_dir),
    ("Downloads", "folder-download", dirs::download_dir),
    ("Pictures", "folder-pictures", dirs::picture_dir),
    ("Music", "folder-music", dirs::audio_dir),
    ("Videos", "folder-videos", dirs::video_dir),
];

/// The icon of every bookmark, GTK's or KDE's.
const BOOKMARK_ICON: &str = "user-bookmarks";

/// What KDE's `OnlyInApp` must say for a place to show here: the name KDE compares it with is
/// the application's, and this is ours.
const APP_NAME: &str = "skarn-file-chooser";

/// The owner of KDE's own metadata in an XBEL file (`KBookmark::metaDataItem`).
const KDE_METADATA: &str = "http://www.kde.org";

/// File systems no volume in the sidebar is made of: the kernel's, memory, containers' layers,
/// images, and the document portal's and GVfs's FUSE views of other places.
const HIDDEN_FSTYPES: [&str; 27] = [
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "tmpfs",
    "cgroup",
    "cgroup2",
    "securityfs",
    "pstore",
    "efivarfs",
    "bpf",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "nsfs",
    "ramfs",
    "rpc_pipefs",
    "squashfs",
    "overlay",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "fuse.gvfs-fuse-daemon",
];

/// File systems on another machine, which get the network folder's icon.
const REMOTE_FSTYPES: [&str; 5] = ["nfs", "nfs4", "cifs", "smb3", "fuse.sshfs"];

/// Where the system itself is mounted: a disk there is no volume the user opens files on.
const SYSTEM_MOUNTS: [&str; 7] = ["/", "/efi", "/home", "/opt", "/srv", "/tmp", "/root"];

/// The trees the system mounts its own file systems in (`/run/media` aside, where removable
/// media go). `/boot` is matched by prefix instead, to take `/boot/efi` and `/bootmgr` too.
const SYSTEM_TREES: [&str; 8] = [
    "/usr", "/var", "/proc", "/sys", "/dev", "/run", "/nix", "/snap",
];

impl Places {
    /// The places of this user and machine: the user directories from `user-dirs.dirs`, the
    /// bookmarks of GTK (the first of [`gtk_bookmark_files`] that exists) and KDE
    /// (`$XDG_DATA_HOME/user-places.xbel`), and the volumes of `/proc/self/mountinfo`.
    pub fn load() -> Places {
        let start = Instant::now();
        let home = dirs::home_dir();
        let config_home = std::env::var_os("XDG_CONFIG_HOME");
        let sources = Sources {
            user_dirs: USER_DIRS.map(|(_, _, dir)| dir()),
            gtk_bookmarks: gtk_bookmark_files(config_home, home.as_deref())
                .iter()
                .find_map(|file| read_file(file)),
            kde_places: dirs::data_dir().and_then(|dir| read_file(&dir.join("user-places.xbel"))),
            mountinfo: read_file(Path::new("/proc/self/mountinfo")),
            home,
        };
        let places = Places::build(&sources, Path::is_dir);
        debug!(
            places = places.places.len(),
            bookmarks = places.bookmarks.len(),
            devices = places.devices.len(),
            elapsed = ?start.elapsed(),
            "places loaded"
        );
        places
    }

    /// The places of `sources`; `is_dir` tells whether a user directory is a folder.
    fn build(sources: &Sources, is_dir: impl Fn(&Path) -> bool) -> Places {
        let home = sources.home.as_deref();
        let mut places: Vec<Place> = home
            .map(|home| Place::new("Home", home, "user-home"))
            .into_iter()
            .collect();
        for (&(label, icon, _), dir) in USER_DIRS.iter().zip(&sources.user_dirs) {
            // user-dirs.dirs names $HOME itself for a directory the user did without.
            match dir {
                Some(dir) if Some(dir.as_path()) != home && is_dir(dir) => {
                    places.push(Place::new(label, dir, icon));
                }
                _ => {}
            }
        }

        let mut devices = sources
            .mountinfo
            .as_deref()
            .map(devices)
            .unwrap_or_default();
        devices.push(Place::new("Computer", "/", "computer"));

        // A bookmark of a volume's own folder gives way to the volume, whose entry says what
        // it is (a disk, a stick, a network share) and which the breadcrumbs start at.
        let gtk = sources.gtk_bookmarks.as_deref().map(gtk_bookmarks);
        let kde = sources.kde_places.as_deref().map(kde_places);
        let mut bookmarks: Vec<Place> = Vec::new();
        for bookmark in gtk.into_iter().chain(kde).flatten() {
            let same = |place: &Place| place.path == bookmark.path;
            if places.iter().chain(&bookmarks).chain(&devices).any(same) {
                debug!(path = %bookmark.path.display(), "bookmark skipped: shown already");
                continue;
            }
            bookmarks.push(bookmark);
        }

        Places {
            places,
            bookmarks,
            devices,
        }
    }

    /// Every place in sidebar order: the places, the bookmarks, then the devices.
    pub fn iter(&self) -> impl Iterator<Item = &Place> {
        self.places
            .iter()
            .chain(&self.bookmarks)
            .chain(&self.devices)
    }
}

/// What the places are made of, as [`Places::load`] reads it; a file that is missing is `None`.
struct Sources {
    home: Option<PathBuf>,
    /// The directories of [`USER_DIRS`], in its order.
    user_dirs: [Option<PathBuf>; 6],
    gtk_bookmarks: Option<Vec<u8>>,
    kde_places: Option<Vec<u8>>,
    mountinfo: Option<Vec<u8>>,
}

/// Where GTK's bookmarks may be, the first that exists being GTK's: `gtk-3.0/bookmarks` in
/// `$XDG_CONFIG_HOME` (when absolute, as the base directory specification asks) and in
/// `~/.config`, then GTK 2's `~/.gtk-bookmarks`, which GTK 3 and 4 still read when the other is
/// missing. Each file once.
fn gtk_bookmark_files(config_home: Option<OsString>, home: Option<&Path>) -> Vec<PathBuf> {
    let config_home = config_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    let mut files: Vec<PathBuf> = Vec::new();
    let candidates = [
        config_home.map(|dir| dir.join("gtk-3.0/bookmarks")),
        home.map(|home| home.join(".config/gtk-3.0/bookmarks")),
        home.map(|home| home.join(".gtk-bookmarks")),
    ];
    for file in candidates.into_iter().flatten() {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// The bookmarks of a GTK bookmarks file: one per line, a URI, then optionally a space and a
/// label, which defaults to the folder's name. A line that is not UTF-8 is skipped, as GTK
/// skips it.
fn gtk_bookmarks(text: &[u8]) -> Vec<Place> {
    text.split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
            if line.is_empty() {
                return None;
            }
            let (uri, label) = line.split_once(' ').unwrap_or((line, ""));
            bookmark(uri, label)
        })
        .collect()
}

/// The places of KDE's `user-places.xbel` that are local folders, in file order, like
/// Dolphin's: a place the user hid (`IsHidden`) or that belongs to another application
/// (`OnlyInApp`) is left out, and so are KDE's other kinds of places (`trash:/`, `remote:/`,
/// searches, and devices, which have no URL). An unreadable file gives none, logged.
fn kde_places(text: &[u8]) -> Vec<Place> {
    let Ok(text) = std::str::from_utf8(text) else {
        warn!("KDE's places (user-places.xbel) are not UTF-8: ignored");
        return Vec::new();
    };
    // KDE writes `<!DOCTYPE xbel>`. roxmltree never loads an external DTD and guards against
    // entity expansion bombs; the file is the user's own anyway.
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let document = match roxmltree::Document::parse_with_options(text, options) {
        Ok(document) => document,
        Err(err) => {
            warn!("cannot read KDE's places (user-places.xbel): {err}");
            return Vec::new();
        }
    };
    document
        .descendants()
        .filter(|node| node.tag_name().namespace().is_none() && node.has_tag_name("bookmark"))
        .filter(|&node| {
            let hidden = kde_metadata(node, "IsHidden") == Some("true");
            let other_app = kde_metadata(node, "OnlyInApp")
                .is_some_and(|app| !app.is_empty() && app != APP_NAME);
            !hidden && !other_app
        })
        .filter_map(|node| {
            let title = node
                .children()
                .find(|child| child.has_tag_name("title"))
                .and_then(|title| title.text());
            bookmark(
                node.attribute("href").unwrap_or_default(),
                title.unwrap_or_default(),
            )
        })
        .collect()
}

/// The KDE metadata item `key` of an XBEL `<bookmark>`, trimmed, as `KBookmark::metaDataItem`
/// finds it: `<info><metadata owner="http://www.kde.org"><key>text</key>`.
fn kde_metadata<'a>(bookmark: roxmltree::Node<'a, '_>, key: &str) -> Option<&'a str> {
    bookmark
        .children()
        .filter(|node| node.has_tag_name("info"))
        .flat_map(|info| info.children())
        .filter(|node| {
            node.has_tag_name("metadata") && node.attribute("owner") == Some(KDE_METADATA)
        })
        .flat_map(|metadata| metadata.children())
        .find(|node| node.has_tag_name(key))
        .map(|item| item.text().unwrap_or_default().trim())
}

/// The bookmark of the folder `uri` names, shown as `label`, or as the folder's name when that
/// is blank; `None`, logged, when the URI names no local folder (another scheme, another host).
fn bookmark(uri: &str, label: &str) -> Option<Place> {
    let Some(path) = uri::decode_file_uri(uri) else {
        debug!(uri, "bookmark skipped: not a local folder");
        return None;
    };
    let path = path::normalize(&path);
    let label = match label.trim() {
        "" => name_of(&path),
        label => label.to_owned(),
    };
    Some(Place::new(label, path, BOOKMARK_ICON))
}

/// The name of `path` as a label: its last component, or the whole path for `/`.
fn name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// A mounted file system, from a line of `/proc/self/mountinfo`.
struct Mount {
    point: PathBuf,
    fstype: String,
    source: Vec<u8>,
}

/// The volumes of `/proc/self/mountinfo` the sidebar lists, in mount order, named after their
/// mount points.
fn devices(mountinfo: &[u8]) -> Vec<Place> {
    let mut devices: Vec<Place> = Vec::new();
    for mount in mountinfo
        .split(|&byte| byte == b'\n')
        .filter_map(parse_mount)
    {
        // A later mount on the same point hides what was mounted there before.
        devices.retain(|device| device.path != mount.point);
        if let Some(icon) = device_icon(&mount) {
            devices.push(Place::new(name_of(&mount.point), mount.point, icon));
        }
    }
    devices
}

/// A line of `/proc/self/mountinfo`: `id parent major:minor root point options [optional
/// fields…] - fstype source super-options`, where the kernel writes a space, tab, newline or
/// backslash in the mount point or source as an octal escape (`\040`).
fn parse_mount(line: &[u8]) -> Option<Mount> {
    let mut fields = line.split(|&byte| byte == b' ');
    let point = PathBuf::from(OsString::from_vec(unescape(fields.nth(4)?)));
    let mut rest = fields.skip_while(|field| *field != b"-").skip(1);
    let fstype = String::from_utf8_lossy(rest.next()?).into_owned();
    let source = unescape(rest.next()?);
    point.is_absolute().then_some(Mount {
        point,
        fstype,
        source,
    })
}

/// `field` with each `\ooo` octal escape replaced by its byte.
fn unescape(field: &[u8]) -> Vec<u8> {
    /// The three octal digits after a backslash at the start of `rest`, if they make a byte.
    fn escaped_byte(rest: &[u8]) -> Option<u8> {
        let digits = rest.strip_prefix(b"\\")?.get(..3)?;
        let octal = |digit: &u8| (b'0'..=b'7').contains(digit);
        (digits[0] <= b'3' && digits.iter().all(octal)).then(|| {
            digits
                .iter()
                .fold(0, |byte, digit| byte << 3 | (digit - b'0'))
        })
    }

    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        match escaped_byte(&field[i..]) {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(field[i]);
                i += 1;
            }
        }
    }
    out
}

/// The icon of a mount the sidebar lists, `None` for one it leaves out (04 §11.6).
///
/// The sidebar lists the mounts under `/run/media`, `/media` and `/mnt`, where removable media
/// and the user's own disks go, and the other mounts of a block device outside the system's own
/// places (`/`, `/boot`, `/usr`, …), unless their file system is one nobody keeps files on
/// ([`HIDDEN_FSTYPES`]). As in GIO, a mount on a hidden path is left out too: on a btrfs
/// system `/.snapshots` is a subvolume of the root disk, no volume of its own.
fn device_icon(mount: &Mount) -> Option<&'static str> {
    let point = mount.point.as_path();
    let hidden_path = point.components().any(|component| {
        matches!(component, Component::Normal(name) if name.as_bytes().starts_with(b"."))
    });
    if HIDDEN_FSTYPES.contains(&mount.fstype.as_str()) || hidden_path {
        return None;
    }
    let removable = is_under(point, "/run/media") || is_under(point, "/media");
    let listed = removable
        || is_under(point, "/mnt")
        || (mount.source.starts_with(b"/dev/") && !is_system_mount(point));
    if !listed {
        None
    } else if removable {
        Some("drive-removable-media")
    } else if REMOTE_FSTYPES.contains(&mount.fstype.as_str()) {
        Some("folder-remote")
    } else {
        Some("drive-harddisk")
    }
}

/// Whether `path` is inside `dir`, and not `dir` itself.
fn is_under(path: &Path, dir: &str) -> bool {
    path.starts_with(dir) && path != Path::new(dir)
}

/// Whether `point` is one of the places the system mounts itself on.
fn is_system_mount(point: &Path) -> bool {
    point.as_os_str().as_bytes().starts_with(b"/boot")
        || SYSTEM_MOUNTS
            .iter()
            .any(|system| point == Path::new(system))
        || SYSTEM_TREES.iter().any(|tree| point.starts_with(tree))
}

/// The bytes of the file at `path`, or `None` when it cannot be read. A missing file is normal
/// and not logged.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!(path = %path.display(), "cannot read the places: {err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user whose home is `/home/u`, with no files.
    fn sources() -> Sources {
        Sources {
            home: Some("/home/u".into()),
            user_dirs: Default::default(),
            gtk_bookmarks: None,
            kde_places: None,
            mountinfo: None,
        }
    }

    fn places(sources: &Sources) -> Places {
        Places::build(sources, |_| true)
    }

    fn paths(places: &[Place]) -> Vec<&Path> {
        places.iter().map(|place| place.path.as_path()).collect()
    }

    fn labels(places: &[Place]) -> Vec<&str> {
        places.iter().map(|place| place.label.as_str()).collect()
    }

    #[test]
    fn user_dirs_follow_home_unless_they_are_home_or_missing() {
        let mut sources = sources();
        sources.user_dirs = [
            Some("/home/u/Desktop".into()),
            Some("/mnt/data/Documents".into()),
            // user-dirs.dirs points directories the user did without at $HOME.
            Some("/home/u/".into()),
            Some("/mnt/data/Pictures".into()),
            None,
            Some("/mnt/data/Videos".into()),
        ];
        let places = Places::build(&sources, |dir| dir != Path::new("/mnt/data/Pictures"));
        assert_eq!(
            labels(&places.places),
            ["Home", "Desktop", "Documents", "Videos"]
        );
        assert_eq!(
            places.places[1],
            Place::new("Desktop", "/home/u/Desktop", "user-desktop")
        );
        assert_eq!(places.places[0].icon, "user-home");
        assert_eq!(places.places[3].icon, "folder-videos");
    }

    #[test]
    fn without_a_home_there_is_no_home_place() {
        let mut sources = sources();
        sources.home = None;
        sources.user_dirs[0] = Some("/srv/Desktop".into());
        assert_eq!(labels(&places(&sources).places), ["Desktop"]);
    }

    #[test]
    fn computer_is_the_last_place_even_without_mounts() {
        let places = places(&sources());
        assert_eq!(places.devices, [Place::new("Computer", "/", "computer")]);
        assert_eq!(
            places
                .iter()
                .map(|place| place.label.as_str())
                .collect::<Vec<_>>(),
            ["Home", "Computer"]
        );
    }

    #[test]
    fn gtk_bookmarks_are_parsed() {
        let file = b"file:///mnt/data/Projects\n\
            file:///mnt/data/My%20Photos%20%C3%A9t%C3%A9 Summer photos\n\
            \n\
            sftp://server/home/u Server\n\
            smb://nas/share\n\
            file://localhost/srv/music  Music  \r\n\
            file://server/srv/other Other host\n\
            file:///srv/a%2Fb escaped slash\n\
            file:///srv/lat\xe9 not UTF-8\n\
            file:///srv/x/../y Normalised\n\
            file:///";
        let bookmarks = gtk_bookmarks(file);
        assert_eq!(
            bookmarks,
            [
                Place::new("Projects", "/mnt/data/Projects", BOOKMARK_ICON),
                Place::new("Summer photos", "/mnt/data/My Photos été", BOOKMARK_ICON),
                Place::new("Music", "/srv/music", BOOKMARK_ICON),
                Place::new("Normalised", "/srv/y", BOOKMARK_ICON),
                Place::new("/", "/", BOOKMARK_ICON),
            ]
        );
    }

    #[test]
    fn gtk_bookmarks_come_from_the_first_file_there_is() {
        let files = |config: Option<&str>, home: Option<&str>| {
            gtk_bookmark_files(config.map(Into::into), home.map(Path::new))
        };
        let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            files(None, Some("/home/u")),
            paths(&[
                "/home/u/.config/gtk-3.0/bookmarks",
                "/home/u/.gtk-bookmarks"
            ])
        );
        assert_eq!(
            files(Some("/cfg"), Some("/home/u")),
            paths(&[
                "/cfg/gtk-3.0/bookmarks",
                "/home/u/.config/gtk-3.0/bookmarks",
                "/home/u/.gtk-bookmarks",
            ])
        );
        assert_eq!(
            files(Some("/home/u/.config"), Some("/home/u")),
            paths(&[
                "/home/u/.config/gtk-3.0/bookmarks",
                "/home/u/.gtk-bookmarks"
            ])
        );
        // A relative XDG_CONFIG_HOME is ignored.
        assert_eq!(
            files(Some("cfg"), Some("/home/u")),
            paths(&[
                "/home/u/.config/gtk-3.0/bookmarks",
                "/home/u/.gtk-bookmarks"
            ])
        );
        assert_eq!(files(None, None), paths(&[]));
    }

    #[test]
    fn a_missing_file_is_no_bookmarks() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/places");
        assert_eq!(read_file(&fixtures.join("bookmarks")), None);
        assert!(read_file(&fixtures.join("user-places.xbel")).is_some());
        assert!(places(&sources()).bookmarks.is_empty());
    }

    /// `tests/fixtures/places/user-places.xbel`: KDE's default places for `/home/u` plus
    /// entries of every kind the sidebar must drop or keep.
    const XBEL: &[u8] = include_bytes!("../tests/fixtures/places/user-places.xbel");

    #[test]
    fn kde_places_are_the_visible_local_ones() {
        assert_eq!(
            kde_places(XBEL),
            [
                Place::new("Home", "/home/u", BOOKMARK_ICON),
                Place::new("Desktop", "/home/u/Desktop", BOOKMARK_ICON),
                Place::new("Documents", "/mnt/data/Documents", BOOKMARK_ICON),
                Place::new("Projects", "/mnt/data/My Projects", BOOKMARK_ICON),
                Place::new("Shown", "/srv/shown", BOOKMARK_ICON),
                Place::new("Chooser only", "/srv/chooser-only", BOOKMARK_ICON),
                Place::new("Other owner", "/srv/other-owner", BOOKMARK_ICON),
                Place::new("Tunes", "/srv/music", BOOKMARK_ICON),
                Place::new("untitled", "/srv/untitled", BOOKMARK_ICON),
                Place::new("Nested", "/srv/nested", BOOKMARK_ICON),
                Place::new("R&D", "/srv/r&d", BOOKMARK_ICON),
                Place::new("Root", "/", BOOKMARK_ICON),
            ]
        );
    }

    #[test]
    fn bookmarks_already_shown_are_dropped() {
        let mut sources = sources();
        sources.user_dirs[0] = Some("/home/u/Desktop".into());
        sources.user_dirs[1] = Some("/mnt/data/Documents".into());
        sources.gtk_bookmarks = Some(
            b"file:///mnt/data/Documents\n\
              file:///srv/music Music\n\
              file:///mnt/data/Work\n\
              file:///srv/music Music again\n"
                .to_vec(),
        );
        sources.kde_places = Some(XBEL.to_vec());
        let places = places(&sources);
        // GTK's copy of Documents, its second Music, and KDE's Home, Desktop, Documents, Music
        // and Root: each folder is shown once, higher up.
        assert_eq!(
            places.bookmarks,
            [
                Place::new("Music", "/srv/music", BOOKMARK_ICON),
                Place::new("Work", "/mnt/data/Work", BOOKMARK_ICON),
                Place::new("Projects", "/mnt/data/My Projects", BOOKMARK_ICON),
                Place::new("Shown", "/srv/shown", BOOKMARK_ICON),
                Place::new("Chooser only", "/srv/chooser-only", BOOKMARK_ICON),
                Place::new("Other owner", "/srv/other-owner", BOOKMARK_ICON),
                Place::new("untitled", "/srv/untitled", BOOKMARK_ICON),
                Place::new("Nested", "/srv/nested", BOOKMARK_ICON),
                Place::new("R&D", "/srv/r&d", BOOKMARK_ICON),
            ]
        );
        assert_eq!(labels(&places.places), ["Home", "Desktop", "Documents"]);
    }

    /// A bookmark of a volume's mount point, or of the root, gives way to the device entry.
    #[test]
    fn devices_win_over_their_bookmarks() {
        let mut sources = sources();
        sources.mountinfo = Some(MOUNTINFO.to_vec());
        sources.gtk_bookmarks = Some(
            b"file:///mnt/HDD HDD bookmark\n\
              file:///mnt/HDD/Pictures\n\
              file:///run/media/u/USB%20STICK Stick\n\
              file:/// Everything\n"
                .to_vec(),
        );
        let places = places(&sources);
        assert_eq!(
            places.bookmarks,
            [Place::new("Pictures", "/mnt/HDD/Pictures", BOOKMARK_ICON)]
        );
        let devices = labels(&places.devices);
        assert!(devices.contains(&"HDD") && devices.contains(&"USB STICK"));
        assert_eq!(devices.last(), Some(&"Computer"));
    }

    #[test]
    fn a_broken_xbel_file_gives_no_kde_places() {
        assert!(kde_places(b"<xbel><bookmark href=\"file:///srv/a\">").is_empty());
        assert!(kde_places(b"\xff<xbel/>").is_empty());
        assert!(kde_places(b"").is_empty());
        // Well-formed without a DOCTYPE, and with an external one, both read.
        let bare = b"<xbel><bookmark href=\"file:///srv/a\"><title>A</title></bookmark></xbel>";
        assert_eq!(labels(&kde_places(bare)), ["A"]);
        let external = b"<?xml version=\"1.0\"?>\n\
            <!DOCTYPE xbel PUBLIC \"+//IDN python.org//DTD XML Bookmark Exchange Language 1.0//EN//XML\" \
            \"http://pyxml.sourceforge.net/topics/dtds/xbel.dtd\">\n\
            <xbel><bookmark href=\"file:///srv/b\"/></xbel>";
        assert_eq!(labels(&kde_places(external)), ["b"]);
    }

    /// Lines of this machine's kind (btrfs subvolumes, an ESP, two disks under /mnt) and of the
    /// other kinds the sidebar sorts.
    const MOUNTINFO: &[u8] = b"\
40 1 0:34 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/@
39 40 0:7 / /dev rw,nosuid shared:2 - devtmpfs devtmpfs rw
43 40 0:25 / /sys rw,nosuid shared:5 - sysfs sysfs rw
49 40 0:24 / /proc rw,nosuid shared:11 - proc proc rw
50 40 0:28 / /run rw,nosuid shared:12 - tmpfs tmpfs rw
58 40 0:34 /@snapshots /.snapshots rw,noatime shared:153 - btrfs /dev/nvme0n1p2 rw
59 40 0:34 /@home /home rw,noatime shared:158 - btrfs /dev/nvme0n1p2 rw
67 40 0:53 / /tmp rw,nosuid shared:163 - tmpfs tmpfs rw
73 40 0:34 /@log /var/log rw,noatime shared:173 - btrfs /dev/nvme0n1p2 rw
213 40 259:4 / /boot rw,relatime shared:178 - vfat /dev/nvme0n1p1 rw
214 213 259:5 / /boot/efi rw,relatime shared:179 - vfat /dev/nvme0n1p5 rw
218 40 252:0 / /mnt/LVM rw,relatime shared:183 - xfs /dev/mapper/vg-games rw
226 40 8:0 / /mnt/HDD rw,relatime shared:560 - xfs /dev/sda rw
545 50 0:80 / /run/user/1000 rw,nosuid shared:702 - tmpfs tmpfs rw
593 545 0:84 / /run/user/1000/doc rw,nosuid shared:758 - fuse.portal portal rw
600 50 8:17 / /run/media/u/USB\\040STICK rw,nosuid shared:800 master:3 - vfat /dev/sdb1 rw
601 40 8:33 / /media/cdrom ro shared:801 - iso9660 /dev/sr0 ro
602 40 0:90 / /mnt/nas rw shared:802 - autofs systemd-1 rw
603 602 0:91 / /mnt/nas rw shared:803 - nfs4 nas:/export rw
604 40 0:92 / /mnt/server rw shared:804 - fuse.sshfs u@server: rw
605 40 8:49 / /data rw shared:805 - ext4 /dev/sdd1 rw
606 59 8:50 / /home/u/Backup rw shared:806 - ext4 /dev/sdd2 rw
607 40 7:0 / /snap/core/1 ro shared:807 - squashfs /dev/loop0 ro
608 40 8:51 / /nix/store ro shared:808 - ext4 /dev/sdd3 ro
609 40 8:52 / /srv rw shared:809 - ext4 /dev/sdd4 rw
610 40 0:93 / /mnt/scratch rw shared:810 - tmpfs tmpfs rw
611 40 0:94 / /mnt/cow rw shared:811 - overlay overlay rw
612 40 8:53 / /mnt/old rw shared:812 - ext4 /dev/sdd5 rw
613 40 0:95 / /mnt/old rw shared:813 - tmpfs tmpfs rw
";

    #[test]
    fn mounted_volumes_are_classified() {
        let devices = devices(MOUNTINFO);
        assert_eq!(
            devices,
            [
                Place::new("LVM", "/mnt/LVM", "drive-harddisk"),
                Place::new("HDD", "/mnt/HDD", "drive-harddisk"),
                Place::new(
                    "USB STICK",
                    "/run/media/u/USB STICK",
                    "drive-removable-media"
                ),
                Place::new("cdrom", "/media/cdrom", "drive-removable-media"),
                Place::new("nas", "/mnt/nas", "folder-remote"),
                Place::new("server", "/mnt/server", "folder-remote"),
                Place::new("data", "/data", "drive-harddisk"),
                Place::new("Backup", "/home/u/Backup", "drive-harddisk"),
            ]
        );
    }

    #[test]
    fn devices_end_with_computer() {
        let mut sources = sources();
        sources.mountinfo = Some(MOUNTINFO.to_vec());
        let places = places(&sources);
        assert_eq!(paths(&places.devices).last(), Some(&Path::new("/")));
        assert_eq!(places.devices.len(), 9);
    }

    #[test]
    fn mountinfo_lines_are_parsed() {
        let mount = parse_mount(
            b"36 35 98:0 /mnt1 /mnt/a\\040b\\011c\\134d rw,noatime master:1 shared:2 - ext3 /dev/my\\040disk rw",
        )
        .unwrap();
        assert_eq!(mount.point, Path::new("/mnt/a b\tc\\d"));
        assert_eq!(mount.fstype, "ext3");
        assert_eq!(mount.source, b"/dev/my disk");
        // No optional fields.
        let mount = parse_mount(b"1 0 8:1 / /mnt/x rw - xfs /dev/sda rw").unwrap();
        assert_eq!(
            (mount.point.as_path(), mount.fstype.as_str()),
            (Path::new("/mnt/x"), "xfs")
        );
        // Truncated or odd lines.
        assert!(parse_mount(b"").is_none());
        assert!(parse_mount(b"1 0 8:1 / /mnt/x rw").is_none());
        assert!(parse_mount(b"1 0 8:1 / /mnt/x rw -").is_none());
        assert!(parse_mount(b"1 0 8:1 / relative rw - xfs /dev/sda rw").is_none());
    }

    #[test]
    fn octal_escapes_are_decoded() {
        assert_eq!(unescape(b"a\\040b"), b"a b");
        assert_eq!(unescape(b"\\134\\011\\012"), b"\\\t\n");
        assert_eq!(unescape(b"\\303\\251"), "é".as_bytes());
        // Not escapes: kept as written.
        assert_eq!(unescape(b"a\\04"), b"a\\04");
        assert_eq!(unescape(b"a\\089"), b"a\\089");
        assert_eq!(unescape(b"a\\400"), b"a\\400");
        assert_eq!(unescape(b"\\"), b"\\");
        assert_eq!(unescape(b"\xff\\040"), b"\xff ");
    }

    /// The real places of whoever runs the tests: whatever they are, Computer comes last and no
    /// bookmark repeats a place or a device.
    #[test]
    fn this_machine_s_places_load() {
        let places = Places::load();
        assert_eq!(
            places.devices.last(),
            Some(&Place::new("Computer", "/", "computer"))
        );
        for (i, bookmark) in places.bookmarks.iter().enumerate() {
            let others = places
                .places
                .iter()
                .chain(&places.bookmarks[..i])
                .chain(&places.devices);
            assert!(
                others.clone().all(|place| place.path != bookmark.path),
                "{} twice",
                bookmark.path.display()
            );
        }
    }

    /// A place shows its label as the list shows names: a bookmark's label, a folder's name or
    /// a volume's could otherwise hold a U+202E that makes it read backwards, or a newline.
    #[test]
    fn labels_are_shown_safely() {
        let file = "file:///srv/a Invoices\u{202E}fdp.exe\nfile:///srv/b%E2%80%AEc\n";
        assert_eq!(
            labels(&gtk_bookmarks(file.as_bytes())),
            ["Invoices\u{FFFD}fdp.exe", "b\u{FFFD}c"]
        );
        let xbel =
            "<xbel><bookmark href=\"file:///srv/d\"><title>two&#10;lines</title></bookmark></xbel>";
        assert_eq!(labels(&kde_places(xbel.as_bytes())), ["two\u{FFFD}lines"]);
        let mountinfo =
            b"600 50 8:17 / /run/media/u/USB\\012stick rw shared:800 - vfat /dev/sdb1 rw";
        let devices = devices(mountinfo);
        assert_eq!(labels(&devices), ["USB\u{FFFD}stick"]);
        assert_eq!(devices[0].path, Path::new("/run/media/u/USB\nstick"));
    }

    #[test]
    fn labels_of_paths() {
        assert_eq!(name_of(Path::new("/mnt/HDD")), "HDD");
        assert_eq!(name_of(Path::new("/")), "/");
        let not_utf8 = std::ffi::OsStr::from_bytes(b"/a\xffb");
        assert_eq!(name_of(Path::new(not_utf8)), "a\u{FFFD}b");
    }
}
