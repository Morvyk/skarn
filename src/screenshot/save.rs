//! Writing the screenshot's PNG (03 §10): to a new file from the `[screenshot] path` template
//! without ever replacing one, to exactly the path an IPC peer named, or to an fd it passed.
//!
//! Everything here blocks (the disk may have to spin up), so it runs on the worker only.
//!
//! **Never overwriting.** A template's file is written whole to a temporary file beside it
//! (`.<name>.skarn-<pid>-<n>.tmp`, `O_EXCL`), synced, and renamed into place with
//! `RENAME_NOREPLACE`, so a reader never sees half a PNG and an existing file is never touched:
//! a taken name moves on to `-2`, `-3`, … `-999`. Filesystems without that flag get a hard link
//! (which fails on a taken name the same way), and those without hard links either (exFAT, some
//! FUSE mounts) a direct `create_new` write, which is the one step that is not atomic.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags},
    fs::{OFlags, RenameFlags},
};

/// The directories a template names (defined with the template, contract L17).
pub use crate::screenshot::config::PathEnv;

/// The highest `-N` tried when a name is taken.
pub const MAX_SUFFIX: u32 = 999;

/// Counts temporary files, so two writes of one process never share a name.
static TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// How a temporary file is moved to its final name: the syscalls, injectable so the fallbacks can
/// be tested on a filesystem that has every feature.
pub(crate) trait Linker {
    /// `renameat2(RENAME_NOREPLACE)`: `EEXIST` when `to` exists, `EINVAL` when the filesystem
    /// cannot do it.
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// `link(2)`: `EEXIST` when `to` exists, `EPERM` or `EOPNOTSUPP` without hard links.
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()>;
}

/// The real syscalls.
pub(crate) struct System;

impl Linker for System {
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        rustix::fs::renameat_with(rustix::fs::CWD, from, rustix::fs::CWD, to, RenameFlags::NOREPLACE)
            .map_err(io::Error::from)
    }

    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)
    }
}

/// `err` with the path it concerns in its message ("cannot write /…/x.png: No space left on
/// device"), keeping its kind so the caller can tell `file-exists` from `write-failed`.
fn context(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("cannot write {}: {err}", path.display()))
}

/// Writes `bytes` to a new file at `path` or, when that is taken, at `stem-N.ext` (N = 2 ..=
/// [`MAX_SUFFIX`]), making the missing directories; returns the path written. Never opens an
/// existing file.
#[allow(dead_code)] // The worker stages and commits in two steps; kept as the one-call form.
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    Staged::write(path, bytes)?.commit()
}

/// A PNG written whole to its temporary file, not yet under its final name. Dropping it removes
/// the temporary file: that is how a job cancelled between the two steps leaves nothing behind.
pub struct Staged<'a> {
    path: PathBuf,
    temporary: PathBuf,
    bytes: &'a [u8],
    linker: &'a dyn Linker,
}

impl<'a> Staged<'a> {
    /// The first step of [`write_new`]: makes the directories and writes the temporary file.
    pub fn write(path: &Path, bytes: &'a [u8]) -> io::Result<Staged<'a>> {
        Staged::write_with(path, bytes, &System)
    }

    pub(crate) fn write_with(path: &Path, bytes: &'a [u8], linker: &'a dyn Linker) -> io::Result<Staged<'a>> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(context(
                path,
                io::Error::new(io::ErrorKind::InvalidInput, "not a file path"),
            ));
        };
        fs::create_dir_all(dir).map_err(|err| context(path, err))?;
        let mut temporary_name = OsString::from(".");
        temporary_name.push(name);
        temporary_name.push(format!(
            ".skarn-{}-{}.tmp",
            std::process::id(),
            TEMPORARY.fetch_add(1, Ordering::Relaxed)
        ));
        let temporary = dir.join(temporary_name);
        let staged = Staged {
            path: path.to_owned(),
            temporary,
            bytes,
            linker,
        };
        // From here on, dropping `staged` removes whatever was created.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&staged.temporary)
            .map_err(|err| context(path, err))?;
        write_whole(&mut file, bytes).map_err(|err| context(path, err))?;
        Ok(staged)
    }

    /// The temporary file's path.
    #[allow(dead_code)] // Read by the tests.
    pub fn temporary(&self) -> &Path {
        &self.temporary
    }

    /// The second step: moves the file to the first free name and returns it.
    pub fn commit(self) -> io::Result<PathBuf> {
        let mut mode = Mode::Rename;
        for n in 1..=MAX_SUFFIX {
            let candidate = if n == 1 {
                self.path.clone()
            } else {
                suffixed(&self.path, n)
            };
            match self.place(&candidate, &mut mode) {
                Ok(()) => return Ok(candidate),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(context(&candidate, err)),
            }
        }
        Err(context(
            &self.path,
            io::Error::other(format!("it and its {} numbered names are taken", MAX_SUFFIX - 1)),
        ))
    }

    /// Puts the file at `candidate` in the current `mode`, falling back as the filesystem
    /// requires (and remembering it for the next name).
    fn place(&self, candidate: &Path, mode: &mut Mode) -> io::Result<()> {
        if *mode == Mode::Rename {
            match self.linker.rename_noreplace(&self.temporary, candidate) {
                Err(err) if err.raw_os_error() == Some(libc::EINVAL) => *mode = Mode::Link,
                result => return result,
            }
        }
        if *mode == Mode::Link {
            match self.linker.hard_link(&self.temporary, candidate) {
                Err(err) if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP)) => *mode = Mode::Direct,
                // The temporary file goes when `self` is dropped.
                result => return result,
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(candidate)?;
        if let Err(err) = write_whole(&mut file, self.bytes) {
            // Not written whole: nothing is left under the final name.
            let _ = fs::remove_file(candidate);
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        // After a rename there is nothing left to remove; after a link or a direct write the
        // temporary file is still there.
        let _ = fs::remove_file(&self.temporary);
    }
}

/// How [`Staged::commit`] places the file on this filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Rename,
    Link,
    Direct,
}

/// `dir/stem-N.ext` for `dir/stem.ext`.
fn suffixed(path: &Path, n: u32) -> PathBuf {
    let stem = path.file_stem().map(OsStrExt::as_bytes).unwrap_or_default();
    let mut name = OsString::from(std::ffi::OsStr::from_bytes(stem));
    name.push(format!("-{n}"));
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

/// Where the HDR picture of the screenshot saved at `path` goes (`[screenshot] hdr`): next to
/// it, as `stem-hdr.ext`.
pub fn hdr_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().map(OsStrExt::as_bytes).unwrap_or_default();
    let mut name = OsString::from(std::ffi::OsStr::from_bytes(stem));
    name.push("-hdr");
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

/// Writes all of `bytes` and syncs the data, so the rename that follows never exposes a file
/// whose contents are still only in the page cache.
fn write_whole(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_data()
}

/// Writes `bytes` to exactly `path` (an IPC peer's `save.path`, 03 §15): `O_CREAT|O_EXCL`, or
/// `O_TRUNC` with `overwrite`; `O_NOFOLLOW`, so a symlink planted at the name is refused rather
/// than followed. No directories are made. A file that could not be written whole is removed.
pub fn write_path(path: &Path, bytes: &[u8], overwrite: bool) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    if overwrite {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path).map_err(|err| context(path, err))?;
    if let Err(err) = write_whole(&mut file, bytes) {
        let _ = fs::remove_file(path);
        return Err(context(path, err));
    }
    Ok(())
}

/// Writes `bytes` to `fd` (a pipe, a socket or a regular file an IPC peer passed) and closes it.
/// The fd is made non-blocking and waited on with `poll`; a reader that takes nothing for
/// `stall` fails the write (`TimedOut`) instead of holding the worker forever.
pub fn write_fd(fd: OwnedFd, bytes: &[u8], stall: Duration) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
    let mut rest = bytes;
    while !rest.is_empty() {
        match rustix::io::write(&fd, rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => rest = &rest[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::AGAIN) => wait_writable(&fd, stall)?,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Waits until `fd` takes more bytes, at most `stall`.
fn wait_writable(fd: &OwnedFd, stall: Duration) -> io::Result<()> {
    let deadline = Instant::now() + stall;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the reader took nothing for {} ms", stall.as_millis()),
            ));
        }
        let timeout = rustix::event::Timespec {
            tv_sec: left.as_secs() as _,
            tv_nsec: left.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(fd, PollFlags::OUT)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            // Writable, or POLLERR/POLLHUP: the next write says which (EPIPE).
            Ok(_) => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        io::Read,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    use chrono::{Local, TimeZone};

    use super::*;
    use crate::screenshot::config::PathTemplate;

    #[test]
    fn the_hdr_picture_goes_next_to_the_file_under_its_name() {
        for (file, picture) in [
            ("/a/b/Screenshot_20261205_101500.png", "/a/b/Screenshot_20261205_101500-hdr.png"),
            // A numbered file's picture has its number.
            ("/a/shot-2.png", "/a/shot-2-hdr.png"),
            ("/a/shot.PNG", "/a/shot-hdr.PNG"),
            ("/a/b.c/shot", "/a/b.c/shot-hdr"),
        ] {
            assert_eq!(hdr_path(Path::new(file)), Path::new(picture));
        }
    }

    /// A fresh directory under the system's temporary directory, removed at the end.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "skarn-save-{name}-{}-{}",
                std::process::id(),
                TEMPORARY.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_users_template_renders() {
        let template =
            PathTemplate::try_from("/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png".to_owned()).unwrap();
        let env = PathEnv {
            home: "/home/morvyk".into(),
            pictures: "/home/morvyk/Bilder".into(),
            ..PathEnv::sample()
        };
        let time = Local.with_ymd_and_hms(2026, 9, 25, 14, 15, 3).unwrap();
        assert_eq!(
            template.render(&time, &env).unwrap(),
            Path::new("/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png")
        );
        let pictures = PathTemplate::try_from("$XDG_PICTURES_DIR/Shots/%Y.png".to_owned()).unwrap();
        assert_eq!(
            pictures.render(&time, &env).unwrap(),
            Path::new("/home/morvyk/Bilder/Shots/2026.png")
        );
        let home = PathTemplate::try_from("~/s/%d.png".to_owned()).unwrap();
        assert_eq!(home.render(&time, &env).unwrap(), Path::new("/home/morvyk/s/25.png"));
    }

    #[test]
    fn write_new_never_overwrites() {
        let dir = TempDir::new("new");
        let path = dir.0.join("a/b/Screenshot.png");
        // Makes the directories.
        assert_eq!(write_new(&path, b"one").unwrap(), path);
        let first_meta = fs::metadata(&path).unwrap();
        assert_eq!(write_new(&path, b"two").unwrap(), dir.0.join("a/b/Screenshot-2.png"));
        assert_eq!(write_new(&path, b"three").unwrap(), dir.0.join("a/b/Screenshot-3.png"));
        // The existing files keep their content and mtime; no temporary file is left.
        assert_eq!(fs::read(&path).unwrap(), b"one");
        assert_eq!(fs::read(dir.0.join("a/b/Screenshot-2.png")).unwrap(), b"two");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(
            (meta.mtime(), meta.mtime_nsec(), meta.ino()),
            (first_meta.mtime(), first_meta.mtime_nsec(), first_meta.ino())
        );
        assert_eq!(
            names(&dir.0.join("a/b")),
            ["Screenshot-2.png", "Screenshot-3.png", "Screenshot.png"]
        );
    }

    #[test]
    fn suffixes_keep_the_extension() {
        assert_eq!(suffixed(Path::new("/x/Shot.PNG"), 2), Path::new("/x/Shot-2.PNG"));
        assert_eq!(suffixed(Path::new("/x/a.b.png"), 999), Path::new("/x/a.b-999.png"));
    }

    #[test]
    fn every_name_taken_fails() {
        let dir = TempDir::new("taken");
        let path = dir.0.join("s.png");
        fs::write(&path, b"x").unwrap();
        for n in 2..=MAX_SUFFIX {
            fs::write(suffixed(&path, n), b"x").unwrap();
        }
        let err = write_new(&path, b"new").unwrap_err();
        assert!(err.to_string().contains(&path.display().to_string()), "{err}");
        assert_eq!(names(&dir.0).len(), MAX_SUFFIX as usize);
    }

    /// Fails the syscalls the way a filesystem without them does, counting the calls.
    struct Lacking {
        rename: bool,
        link: bool,
        renames: Cell<u32>,
        links: Cell<u32>,
    }

    impl Linker for Lacking {
        fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.renames.set(self.renames.get() + 1);
            if self.rename {
                System.rename_noreplace(from, to)
            } else {
                Err(io::Error::from_raw_os_error(libc::EINVAL))
            }
        }

        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.links.set(self.links.get() + 1);
            if self.link {
                System.hard_link(from, to)
            } else {
                Err(io::Error::from_raw_os_error(libc::EPERM))
            }
        }
    }

    fn lacking(rename: bool, link: bool) -> Lacking {
        Lacking {
            rename,
            link,
            renames: Cell::new(0),
            links: Cell::new(0),
        }
    }

    #[test]
    fn falls_back_to_hard_links() {
        let dir = TempDir::new("link");
        let path = dir.0.join("s.png");
        fs::write(&path, b"old").unwrap();
        let linker = lacking(false, true);
        let written = Staged::write_with(&path, b"new", &linker).unwrap().commit().unwrap();
        assert_eq!(written, dir.0.join("s-2.png"));
        assert_eq!(fs::read(&written).unwrap(), b"new");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        // The mode is remembered: one failed rename, then links for both names.
        assert_eq!((linker.renames.get(), linker.links.get()), (1, 2));
        assert_eq!(names(&dir.0), ["s-2.png", "s.png"]);
    }

    #[test]
    fn falls_back_to_a_direct_write() {
        let dir = TempDir::new("direct");
        let path = dir.0.join("s.png");
        fs::write(&path, b"old").unwrap();
        let linker = lacking(false, false);
        let written = Staged::write_with(&path, b"new", &linker).unwrap().commit().unwrap();
        assert_eq!(written, dir.0.join("s-2.png"));
        assert_eq!(fs::read(&written).unwrap(), b"new");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!((linker.renames.get(), linker.links.get()), (1, 1));
        assert_eq!(names(&dir.0), ["s-2.png", "s.png"]);
    }

    #[test]
    fn dropping_a_staged_file_removes_it() {
        let dir = TempDir::new("drop");
        let path = dir.0.join("s.png");
        let staged = Staged::write(&path, b"data").unwrap();
        let temporary = staged.temporary().to_owned();
        let name = temporary.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".s.png.skarn-") && name.ends_with(".tmp"), "{name}");
        assert_eq!(fs::read(&temporary).unwrap(), b"data");
        drop(staged);
        assert!(names(&dir.0).is_empty());
    }

    #[test]
    fn write_path_refuses_existing_files_and_symlinks() {
        let dir = TempDir::new("path");
        let path = dir.0.join("out.png");
        write_path(&path, b"one", false).unwrap();
        let err = write_path(&path, b"two", false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(err.to_string().contains("out.png"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"one");
        write_path(&path, b"2", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"2");
        // A symlink at the name is refused, with or without overwrite, and its target untouched.
        let target = dir.0.join("target");
        fs::write(&target, b"secret").unwrap();
        let link = dir.0.join("link.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_path(&link, b"x", true).is_err());
        assert!(write_path(&link, b"x", false).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"secret");
        // No directories are made for an IPC path.
        assert!(write_path(&dir.0.join("missing/out.png"), b"x", false).is_err());
    }

    #[test]
    fn write_fd_to_a_pipe() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let bytes: Vec<u8> = (0..1_000_000u32).map(|i| (i % 253) as u8).collect();
        let read = std::thread::spawn(move || {
            let mut file = File::from(reader);
            let mut out = Vec::new();
            file.read_to_end(&mut out).unwrap();
            out
        });
        write_fd(writer, &bytes, Duration::from_secs(10)).unwrap();
        // The fd was closed: the reader saw the end.
        assert_eq!(read.join().unwrap(), bytes);
    }

    #[test]
    fn a_stalled_pipe_fails() {
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let start = Instant::now();
        let err = write_fd(writer, &vec![0; 4 << 20], Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(reader);
    }

    #[test]
    fn write_fd_to_a_file() {
        let dir = TempDir::new("fd");
        let path = dir.0.join("fd.png");
        let file = File::create(&path).unwrap();
        write_fd(file.into(), b"png bytes", Duration::from_secs(1)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"png bytes");
        // The umask decides the mode of written files; write_new adds no permissions of its own.
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0);
    }
}
