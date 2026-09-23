//! Where a save goes (04 §9.5): the path a typed name names, whether the file may be written
//! there, the names "Keep both" gives files that exist already, and the extension a name gets
//! when the user picks another filter (04 §9.2).
//!
//! Names are handled as bytes: a file the user picked in the list may have a name that is not
//! UTF-8, and it must come back as that very file.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use skarn_file_chooser::ipc::limits;

use super::filter::CompiledFilter;
use super::fsprobe::{FsProbe, Probe};
use super::path;

/// The extensions of two parts that "Keep both" keeps whole: `archive (1).tar.gz`, not
/// `archive.tar (1).gz`.
const COMPOUND_EXTENSIONS: [&[u8]; 4] = [b".tar.gz", b".tar.xz", b".tar.bz2", b".tar.zst"];

/// What a name typed into a Save dialog names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Absolute and normalised.
    pub path: PathBuf,
    /// The name ended in `/`: it names a folder, never a file to save.
    pub folder_only: bool,
}

/// The path the name `name` names in the folder `cwd` (04 §9.5): `~` and `~/…` in `home`, an
/// absolute path as it is, anything else inside `cwd`; normalised lexically, `..` included,
/// without following links, as GTK does.
pub fn resolve_target(cwd: &Path, name: &OsStr, home: &Path) -> Target {
    let bytes = name.as_bytes();
    let path = match bytes.strip_prefix(b"~") {
        Some(b"") => home.to_owned(),
        // `join` would put an absolute rest in place of `home`.
        Some(rest) if rest.starts_with(b"/") => {
            let rest = rest
                .iter()
                .position(|&byte| byte != b'/')
                .map_or(&[][..], |start| &rest[start..]);
            home.join(OsStr::from_bytes(rest))
        }
        _ => cwd.join(name),
    };
    Target {
        path: path::normalize(&path),
        folder_only: bytes.ends_with(b"/"),
    }
}

/// What saving to a target comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The name names a folder: the dialog goes there (and clears the name, as GTK does).
    Open(PathBuf),
    /// The folder to save in does not exist.
    NoFolder(PathBuf),
    /// The user may not create files in the folder.
    NotWritable(PathBuf),
    /// A file of that name exists: the user is asked whether to replace it, which is only
    /// offered when it is `writable`.
    Exists { writable: bool },
    /// Nothing is in the way.
    Save,
}

/// Checks `target` on `fs`, in the order of 04 §9.5: a folder is gone into, then the folder
/// the file would go in must exist and take new files, then an existing file needs the
/// user's word.
pub fn check(fs: &dyn FsProbe, target: &Target) -> Verdict {
    let probe = fs.probe(&target.path);
    if probe == Probe::Dir {
        return Verdict::Open(target.path.clone());
    }
    if target.folder_only {
        return Verdict::NoFolder(target.path.clone());
    }
    // Only `/` has no parent, and it is a folder.
    let folder = target.path.parent().unwrap_or(Path::new("/"));
    if fs.probe(folder) != Probe::Dir {
        return Verdict::NoFolder(folder.to_owned());
    }
    if !fs.writable(folder) {
        return Verdict::NotWritable(folder.to_owned());
    }
    match probe {
        Probe::File => Verdict::Exists {
            writable: fs.writable(&target.path),
        },
        _ => Verdict::Save,
    }
}

/// The length of `name` without its extension: up to the last `.`, or up to a compound
/// extension such as `.tar.gz`. A name without an extension, starting with its only dot
/// (`.bashrc`) or ending in one, is all stem.
pub fn stem_len(name: &[u8]) -> usize {
    for extension in COMPOUND_EXTENSIONS {
        if name.len() > extension.len() {
            let start = name.len() - extension.len();
            if name[start..].eq_ignore_ascii_case(extension) {
                return start;
            }
        }
    }
    match name.iter().rposition(|&byte| byte == b'.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => dot,
        _ => name.len(),
    }
}

/// A name for a copy of `name` that `taken` does not refuse (04 §9.5): ` (1)`, ` (2)`… before
/// the extension, so `a.txt` becomes `a (1).txt`, `archive.tar.gz` `archive (1).tar.gz` and
/// `.bashrc` `.bashrc (1)`. The stem is shortened where needed to stay within the 255 bytes a
/// file name may have, never inside a UTF-8 character.
pub fn unique_name(name: &OsStr, mut taken: impl FnMut(&OsStr) -> bool) -> OsString {
    let bytes = name.as_bytes();
    let (stem, extension) = bytes.split_at(stem_len(bytes));
    for n in 1u64.. {
        let number = format!(" ({n})");
        let room = limits::FILE_NAME.saturating_sub(extension.len() + number.len());
        let candidate =
            OsString::from_vec([cut(stem, room), number.as_bytes(), extension].concat());
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("a folder cannot hold every numbered name")
}

/// `bytes` cut to at most `len` bytes, not inside a UTF-8 character.
fn cut(bytes: &[u8], len: usize) -> &[u8] {
    if bytes.len() <= len {
        return bytes;
    }
    let mut end = len;
    // A continuation byte (10xxxxxx) is the middle of a character.
    while end > 0 && bytes[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    &bytes[..end]
}

/// The names SaveFiles returns after "Keep both" (04 §9.5): each name of `files` as it is,
/// unless it `exists` in the folder or an earlier file of the batch got it, then a
/// [`unique_name`]. The order is that of `files`.
pub fn keep_both(files: &[OsString], mut exists: impl FnMut(&OsStr) -> bool) -> Vec<OsString> {
    let mut chosen: HashSet<OsString> = HashSet::with_capacity(files.len());
    let mut names = Vec::with_capacity(files.len());
    for name in files {
        let mut taken = |candidate: &OsStr| chosen.contains(candidate) || exists(candidate);
        let name = if taken(name) {
            unique_name(name, taken)
        } else {
            name.clone()
        };
        chosen.insert(name.clone());
        names.push(name);
    }
    names
}

/// The name a Save dialog shows after the user switched from the filter `previous` to `next`
/// (04 §9.2): its extension replaced by `next`'s (`report.png` to `report.jpg`), but only when
/// `previous`'s globs matched the name, so an extension the user chose themselves stays.
/// `None` when the name stays as it is.
pub fn swap_extension(
    name: &str,
    previous: &CompiledFilter,
    next: &CompiledFilter,
) -> Option<String> {
    let extension = next.extension()?;
    if !previous.matches_glob(name) {
        return None;
    }
    // The previous filter's own extension goes whole, `.tar.gz` included.
    let stem = match previous.extension() {
        Some(old)
            if name.len() > old.len() + 1
                && name.ends_with(old)
                && name[..name.len() - old.len()].ends_with('.') =>
        {
            &name[..name.len() - old.len() - 1]
        }
        _ => {
            let len = stem_len(name.as_bytes());
            if len == name.len() {
                return None;
            }
            &name[..len]
        }
    };
    let swapped = format!("{stem}.{extension}");
    (swapped != name).then_some(swapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use crate::mime::MimeDb;
    use crate::model::fsprobe::FakeFs;

    const CWD: &str = "/home/u/Documents";
    const HOME: &str = "/home/u";

    fn target(name: &str) -> Target {
        resolve_target(Path::new(CWD), OsStr::new(name), Path::new(HOME))
    }

    fn at(path: &str, folder_only: bool) -> Target {
        Target {
            path: path.into(),
            folder_only,
        }
    }

    #[test]
    fn names_resolve_like_gtk() {
        assert_eq!(
            target("report.pdf"),
            at("/home/u/Documents/report.pdf", false)
        );
        assert_eq!(
            target("sub/new.txt"),
            at("/home/u/Documents/sub/new.txt", false)
        );
        assert_eq!(target("../x.txt"), at("/home/u/x.txt", false));
        assert_eq!(target("./a/../b"), at("/home/u/Documents/b", false));
        assert_eq!(target("/tmp//out.png"), at("/tmp/out.png", false));
        assert_eq!(target("~"), at(HOME, false));
        assert_eq!(target("~/"), at(HOME, true));
        assert_eq!(target("~/Music/a.ogg"), at("/home/u/Music/a.ogg", false));
        assert_eq!(target("~//etc/x"), at("/home/u/etc/x", false));
        // `~user` is a name, not another user's home.
        assert_eq!(target("~root/x"), at("/home/u/Documents/~root/x", false));
        assert_eq!(target("sub/"), at("/home/u/Documents/sub", true));
        assert_eq!(target("/"), at("/", true));
        // Bytes that are not UTF-8 stay.
        let name = OsStr::from_bytes(b"caf\xe9.txt");
        let resolved = resolve_target(Path::new(CWD), name, Path::new(HOME));
        assert_eq!(resolved.path, Path::new(CWD).join(name));
    }

    fn fake() -> FakeFs {
        let fs = FakeFs::new();
        fs.dir("/home/u/Documents/sub")
            .file("/home/u/Documents/report.pdf")
            .file("/home/u/Documents/locked.pdf")
            .read_only("/home/u/Documents/locked.pdf")
            .dir("/srv/share")
            .read_only("/srv/share")
            .file("/srv/share/old.txt");
        fs
    }

    fn check_name(name: &str) -> Verdict {
        check(&fake(), &target(name))
    }

    #[test]
    fn checks_before_saving() {
        assert_eq!(check_name("new.txt"), Verdict::Save);
        assert_eq!(check_name("sub/new.txt"), Verdict::Save);
        assert_eq!(check_name("report.pdf"), Verdict::Exists { writable: true });
        assert_eq!(
            check_name("locked.pdf"),
            Verdict::Exists { writable: false }
        );
        // Folders are gone into.
        assert_eq!(
            check_name("sub"),
            Verdict::Open("/home/u/Documents/sub".into())
        );
        assert_eq!(
            check_name("sub/"),
            Verdict::Open("/home/u/Documents/sub".into())
        );
        assert_eq!(check_name(".."), Verdict::Open(HOME.into()));
        // Missing folders.
        assert_eq!(
            check_name("nowhere/a.txt"),
            Verdict::NoFolder("/home/u/Documents/nowhere".into())
        );
        assert_eq!(
            check_name("new/"),
            Verdict::NoFolder("/home/u/Documents/new".into())
        );
        assert_eq!(
            check_name("report.pdf/"),
            Verdict::NoFolder("/home/u/Documents/report.pdf".into())
        );
        assert_eq!(
            check_name("report.pdf/x"),
            Verdict::NoFolder("/home/u/Documents/report.pdf".into())
        );
        // A folder the user may not write to, even over a file there.
        assert_eq!(
            check_name("/srv/share/new.txt"),
            Verdict::NotWritable("/srv/share".into())
        );
        assert_eq!(
            check_name("/srv/share/old.txt"),
            Verdict::NotWritable("/srv/share".into())
        );
    }

    fn unique(name: &[u8], taken: &[&[u8]]) -> Vec<u8> {
        let taken = |candidate: &OsStr| taken.contains(&candidate.as_bytes());
        unique_name(OsStr::from_bytes(name), taken).into_vec()
    }

    #[test]
    fn unique_names_number_the_stem() {
        let cases: [(&str, &str); 9] = [
            ("a.txt", "a (1).txt"),
            ("archive.tar.gz", "archive (1).tar.gz"),
            ("archive.tar.xz", "archive (1).tar.xz"),
            ("archive.TAR.BZ2", "archive (1).TAR.BZ2"),
            ("archive.tar.zst", "archive (1).tar.zst"),
            (".bashrc", ".bashrc (1)"),
            ("noext", "noext (1)"),
            ("trailing.", "trailing. (1)"),
            (".config.json", ".config (1).json"),
        ];
        for (name, unique_name) in cases {
            assert_eq!(
                unique(name.as_bytes(), &[]),
                unique_name.as_bytes(),
                "{name}"
            );
        }
        assert_eq!(unique(b"a.txt", &[b"a (1).txt"]), b"a (2).txt");
        assert_eq!(
            unique(b"a.txt", &[b"a (1).txt", b"a (2).txt"]),
            b"a (3).txt"
        );
        assert_eq!(unique(b"caf\xe9.txt", &[]), b"caf\xe9 (1).txt");
    }

    #[test]
    fn unique_names_fit_in_a_file_name() {
        // 252 bytes of two-byte characters and `.txt`: the number takes the stem's last
        // characters, whole.
        let long = "é".repeat(126) + ".txt";
        let numbered = unique(long.as_bytes(), &[]);
        assert!(numbered.len() <= limits::FILE_NAME);
        let numbered = String::from_utf8(numbered).expect("still UTF-8");
        assert!(numbered.ends_with("é (1).txt"), "{numbered}");
        assert_eq!(numbered.len(), 254);
        let long = vec![b'x'; 255];
        assert_eq!(unique(&long, &[]).len(), 255);
    }

    #[test]
    fn keep_both_numbers_what_is_taken_in_order() {
        let files: Vec<OsString> = ["a.txt", "b.txt", "c.txt", "a.txt", "a (1).txt"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let on_disk = ["a.txt", "c.txt", "c (1).txt"];
        let names = keep_both(&files, |name| {
            on_disk.iter().any(|disk| OsStr::new(disk) == name)
        });
        assert_eq!(
            names,
            [
                "a (1).txt",
                "b.txt",
                "c (2).txt",
                "a (2).txt",
                "a (1) (1).txt"
            ]
        );
        assert!(keep_both(&[], |_| true).is_empty());
    }

    #[test]
    fn stems() {
        fn stem(name: &str) -> &str {
            &name[..stem_len(name.as_bytes())]
        }
        assert_eq!(stem("report.pdf"), "report");
        assert_eq!(stem("archive.tar.gz"), "archive");
        assert_eq!(stem("a.b.c"), "a.b");
        assert_eq!(stem(".bashrc"), ".bashrc");
        assert_eq!(stem("Makefile"), "Makefile");
        assert_eq!(stem("a."), "a.");
        assert_eq!(stem(".tar.gz"), ".tar");
        assert_eq!(stem(""), "");
    }

    fn filter(name: &str, globs: &[&str]) -> CompiledFilter {
        let db = Arc::new(MimeDb::fixture());
        let patterns = globs.iter().map(|glob| (0, (*glob).to_owned())).collect();
        CompiledFilter::new(&(name.to_owned(), patterns), &db)
    }

    #[test]
    fn a_filter_change_swaps_the_extension_it_gave() {
        let png = filter("PNG", &["*.png"]);
        let jpeg = filter("JPEG", &["*.[jJ][pP][gG]", "*.jpg", "*.jpeg"]);
        let tar = filter("Tarball", &["*.tar.gz", "*.tgz"]);
        let zip = filter("Zip", &["*.zip"]);
        let all = filter("All files", &["*"]);
        let mime_only = filter("Images", &[]);
        let swap = |name, previous, next| swap_extension(name, previous, next);

        assert_eq!(
            swap("report.png", &png, &jpeg).as_deref(),
            Some("report.jpg")
        );
        assert_eq!(
            swap("report.jpg", &jpeg, &png).as_deref(),
            Some("report.png")
        );
        assert_eq!(
            swap("backup.tar.gz", &tar, &zip).as_deref(),
            Some("backup.zip")
        );
        assert_eq!(
            swap("backup.zip", &zip, &tar).as_deref(),
            Some("backup.tar.gz")
        );
        // An extension the previous filter did not give stays.
        assert_eq!(swap("report.pdf", &png, &jpeg), None);
        // "All files" matched it: the new filter's extension it is.
        assert_eq!(
            swap("report.pdf", &all, &jpeg).as_deref(),
            Some("report.jpg")
        );
        assert_eq!(
            swap("backup.tar.gz", &all, &zip).as_deref(),
            Some("backup.zip")
        );
        // No extension to replace, or none to put.
        assert_eq!(swap("Makefile", &all, &jpeg), None);
        assert_eq!(swap(".png", &png, &jpeg), None);
        assert_eq!(swap("report.png", &png, &all), None);
        assert_eq!(swap("report.png", &png, &mime_only), None);
        assert_eq!(swap("report.png", &png, &png), None);
    }
}
