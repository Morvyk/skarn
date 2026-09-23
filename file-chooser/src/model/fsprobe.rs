//! The few questions the model asks the file system itself (04 §7.1).
//!
//! What a folder holds comes from the scanner, off the UI thread. The model only needs to know,
//! when the user saves, types a location or makes a folder, whether a path is a folder, a file
//! or nothing, whether the user may write to it, and to make the folder: one call each, on a
//! path the user just named. They go through [`FsProbe`] so the model's tests run against a
//! scripted [`FakeFs`] instead of the disk.

use std::fs;
use std::io;
use std::path::Path;

use rustix::fs::Access;

/// What is at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Nothing, or nothing the user may look at.
    Missing,
    /// A folder, or a link to one.
    Dir,
    /// Anything else: a file, a fifo, a device, or a link to one; also a link whose target is
    /// missing, since writing through it would create a file somewhere else.
    File,
}

/// The file system as the model asks it.
pub trait FsProbe {
    /// What is at `path`, following symbolic links.
    fn probe(&self, path: &Path) -> Probe;

    /// Whether the user may write to `path`: replace the file, or create entries in the
    /// folder.
    fn writable(&self, path: &Path) -> bool;

    /// Creates the folder `path`, whose parent exists.
    fn mkdir(&self, path: &Path) -> io::Result<()>;
}

/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

impl FsProbe for RealFs {
    fn probe(&self, path: &Path) -> Probe {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Probe::Dir,
            Ok(_) => Probe::File,
            Err(_) if fs::symlink_metadata(path).is_ok() => Probe::File,
            Err(_) => Probe::Missing,
        }
    }

    /// `access(W_OK)`: the kernel's answer, ACLs and read-only mounts included, where the mode
    /// bits would tell only part of it.
    fn writable(&self, path: &Path) -> bool {
        rustix::fs::access(path, Access::WRITE_OK).is_ok()
    }

    /// Never `create_dir_all`: a typo in a folder name must not create a tree of folders.
    fn mkdir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }
}

#[cfg(test)]
pub use fake::FakeFs;

#[cfg(test)]
mod fake {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use super::{FsProbe, Probe};

    /// A file system of made-up paths for the model's tests. Clones share the paths, so a test
    /// keeps a handle on the one it gave the model.
    #[derive(Clone, Debug, Default)]
    pub struct FakeFs(Rc<RefCell<BTreeMap<PathBuf, Node>>>);

    #[derive(Clone, Copy, Debug)]
    struct Node {
        dir: bool,
        writable: bool,
    }

    impl FakeFs {
        pub fn new() -> FakeFs {
            FakeFs::default()
        }

        /// Adds the folder `path` and every folder above it, all writable.
        pub fn dir(&self, path: impl AsRef<Path>) -> &FakeFs {
            self.add(path.as_ref(), true)
        }

        /// Adds the writable file `path` and the folders above it.
        pub fn file(&self, path: impl AsRef<Path>) -> &FakeFs {
            self.add(path.as_ref(), false)
        }

        /// Removes `path` and everything below it.
        pub fn remove(&self, path: impl AsRef<Path>) -> &FakeFs {
            let path = path.as_ref();
            self.0
                .borrow_mut()
                .retain(|known, _| !known.starts_with(path));
            self
        }

        /// Makes `path`, which exists, read-only.
        pub fn read_only(&self, path: impl AsRef<Path>) -> &FakeFs {
            let mut nodes = self.0.borrow_mut();
            let node = nodes.get_mut(path.as_ref()).expect("a known path");
            node.writable = false;
            self
        }

        /// What the folder `dir` holds: each name, and whether it is a folder. What a scan of
        /// it finds, for the model's tests.
        pub fn list(&self, dir: &Path) -> Vec<(OsString, bool)> {
            let nodes = self.0.borrow();
            nodes
                .iter()
                .filter(|(path, _)| path.parent() == Some(dir))
                .map(|(path, node)| (path.file_name().unwrap().to_owned(), node.dir))
                .collect()
        }

        fn add(&self, path: &Path, dir: bool) -> &FakeFs {
            let mut nodes = self.0.borrow_mut();
            for ancestor in path.ancestors().skip(1) {
                nodes.entry(ancestor.to_owned()).or_insert(Node {
                    dir: true,
                    writable: true,
                });
            }
            nodes.insert(
                path.to_owned(),
                Node {
                    dir,
                    writable: true,
                },
            );
            self
        }
    }

    impl FsProbe for FakeFs {
        fn probe(&self, path: &Path) -> Probe {
            match self.0.borrow().get(path) {
                None => Probe::Missing,
                Some(node) if node.dir => Probe::Dir,
                Some(_) => Probe::File,
            }
        }

        fn writable(&self, path: &Path) -> bool {
            self.0.borrow().get(path).is_some_and(|node| node.writable)
        }

        fn mkdir(&self, path: &Path) -> io::Result<()> {
            let parent = path.parent().map(|parent| self.probe(parent));
            if self.probe(path) != Probe::Missing {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            if parent != Some(Probe::Dir) {
                return Err(io::ErrorKind::NotFound.into());
            }
            if !self.writable(path.parent().unwrap()) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.add(path, true);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn the_real_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("file"), "x").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        symlink("folder", root.join("to-folder")).unwrap();
        symlink("missing", root.join("dangling")).unwrap();

        let fs = RealFs;
        assert_eq!(fs.probe(&root.join("file")), Probe::File);
        assert_eq!(fs.probe(&root.join("folder")), Probe::Dir);
        assert_eq!(fs.probe(&root.join("to-folder")), Probe::Dir);
        assert_eq!(fs.probe(&root.join("dangling")), Probe::File);
        assert_eq!(fs.probe(&root.join("nothing")), Probe::Missing);
        assert_eq!(fs.probe(&root.join("file/below")), Probe::Missing);

        assert!(fs.writable(root));
        assert!(fs.writable(&root.join("file")));
        assert!(!fs.writable(&root.join("nothing")));

        fs.mkdir(&root.join("new")).unwrap();
        assert_eq!(fs.probe(&root.join("new")), Probe::Dir);
        assert_eq!(
            fs.mkdir(&root.join("new")).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        // No parents are made.
        assert_eq!(
            fs.mkdir(&root.join("a/b")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let locked = root.join("folder");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = fs.writable(&locked);
        let made = fs.mkdir(&locked.join("x"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if made.is_ok() {
            eprintln!("running with permission overrides (root?): chmod 555 tested nothing");
            return;
        }
        assert!(!writable);
        assert_eq!(made.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_fake_file_system() {
        let fs = FakeFs::new();
        fs.dir("/home/u/a")
            .file("/home/u/a/x.txt")
            .read_only("/home/u");
        assert_eq!(fs.probe(Path::new("/home")), Probe::Dir);
        assert_eq!(fs.probe(Path::new("/home/u/a/x.txt")), Probe::File);
        assert_eq!(fs.probe(Path::new("/home/u/b")), Probe::Missing);
        assert!(!fs.writable(Path::new("/home/u")));
        assert!(fs.writable(Path::new("/home/u/a")));
        assert_eq!(
            fs.mkdir(Path::new("/home/u/b")).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs.clone().mkdir(Path::new("/home/u/a/b")).unwrap();
        assert_eq!(fs.probe(Path::new("/home/u/a/b")), Probe::Dir);
        fs.file("/home/u/a/b/c").remove("/home/u/a/b");
        assert_eq!(fs.probe(Path::new("/home/u/a/b/c")), Probe::Missing);
        assert_eq!(fs.probe(Path::new("/home/u/a/b")), Probe::Missing);
        fs.mkdir(Path::new("/home/u/a/b")).unwrap();
        assert_eq!(
            fs.mkdir(Path::new("/home/u/a/x.txt")).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs.mkdir(Path::new("/nowhere/x")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
