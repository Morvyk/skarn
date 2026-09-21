//! Where the portal keeps its files and finds its helper.
//!
//! The portal shares Skarn's XDG directories (`skarn/` under the state and config homes), keeps
//! its runtime files in a directory of its own, and runs one helper, `skarn-file-chooser`,
//! which it looks for without ever searching `PATH`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The directory of Skarn's private helpers, baked in at build time: the Makefile builds with
/// `SKARN_LIBEXECDIR=$(LIBEXECDIR)/skarn`, a plain `cargo build` gets the Arch layout. Cargo
/// tracks `option_env!`, so changing the variable rebuilds without a build script.
pub const LIBEXECDIR: &str = match option_env!("SKARN_LIBEXECDIR") {
    Some(dir) => dir,
    None => "/usr/lib/skarn",
};

/// The file chooser's executable name, next to the portal and in [`LIBEXECDIR`].
// Looked up by the FileChooser backend, which does not exist yet.
#[cfg_attr(not(test), allow(dead_code))]
pub const FILE_CHOOSER: &str = "skarn-file-chooser";

/// The variable overriding where the file chooser is (an absolute path; for development).
// Read by the FileChooser backend, which does not exist yet.
#[allow(dead_code)]
pub const FILE_CHOOSER_ENV: &str = "SKARN_FILE_CHOOSER";

/// An XDG base directory: `value` (`$XDG_…_HOME`) when it is absolute, else `$HOME/fallback`.
/// The base directory spec has relative values ignored; a relative or empty `HOME` gives
/// nothing rather than a directory relative to wherever the portal was started.
fn xdg_home(value: Option<OsString>, home: Option<OsString>, fallback: &str) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute()).or_else(|| {
        home.map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .map(|home| home.join(fallback))
    })
}

/// Skarn's state directory, `$XDG_STATE_HOME/skarn` or `~/.local/state/skarn`. The portal's log
/// files go there next to Skarn's.
pub fn state_dir() -> Option<PathBuf> {
    xdg_home(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
        ".local/state",
    )
    .map(|base| base.join("skarn"))
}

/// Skarn's config directory, `$XDG_CONFIG_HOME/skarn` or `~/.config/skarn`. The portal keeps the
/// global shortcut assignments there (`global-shortcuts.toml`); Skarn's config watcher only
/// reacts to its own `config.toml`.
// Used by the GlobalShortcuts store, which does not exist yet.
#[allow(dead_code)]
pub fn config_dir() -> Option<PathBuf> {
    xdg_home(std::env::var_os("XDG_CONFIG_HOME"), std::env::var_os("HOME"), ".config").map(|base| base.join("skarn"))
}

/// The portal's runtime directory, `$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn`, where it records
/// its open sessions so that the next instance can close those a crashed one left behind. There
/// is no fallback without an absolute `XDG_RUNTIME_DIR`: the directory must be private to the
/// user and gone after logout, which only the runtime directory guarantees.
// Used by the session records, which do not exist yet.
#[allow(dead_code)]
pub fn runtime_dir() -> Option<PathBuf> {
    runtime_dir_in(std::env::var_os("XDG_RUNTIME_DIR"))
}

#[cfg_attr(not(test), allow(dead_code))]
fn runtime_dir_in(xdg_runtime_dir: Option<OsString>) -> Option<PathBuf> {
    xdg_runtime_dir
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|dir| dir.join("xdg-desktop-portal-skarn"))
}

/// Where the helper `name` is looked for, in order: the override (only an absolute path), the
/// directory of the running executable (a dev tree's `target/<profile>/`, or an installed
/// portal's own directory) and `libexecdir`. `PATH` is never searched: a program named like the
/// helper earlier in `PATH` would get the file chooser's powers (the dialog socket, the files
/// the user picks), and a relative override would be searched there too by `Command`.
#[cfg_attr(not(test), allow(dead_code))]
fn helper_candidates(
    name: &str,
    override_path: Option<&OsStr>,
    exe_dir: Option<&Path>,
    libexecdir: &Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    candidates.extend(override_path.map(PathBuf::from).filter(|path| path.is_absolute()));
    candidates.extend(exe_dir.map(|dir| dir.join(name)));
    candidates.push(libexecdir.join(name));
    candidates
}

/// The first of `candidates` that is an executable file.
#[cfg_attr(not(test), allow(dead_code))]
fn first_executable(candidates: Vec<PathBuf>) -> Option<PathBuf> {
    candidates.into_iter().find(|path| is_executable(path))
}

/// Whether `path` is a regular file (after symlinks) that someone may execute.
#[cfg_attr(not(test), allow(dead_code))]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The file chooser to spawn: `$SKARN_FILE_CHOOSER`, `skarn-file-chooser` next to this
/// executable, or the one in [`LIBEXECDIR`], whichever is found first. `None` when there is
/// none (the FileChooser request then fails).
// Called by the FileChooser backend, which does not exist yet.
#[allow(dead_code)]
pub fn file_chooser() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    first_executable(helper_candidates(
        FILE_CHOOSER,
        std::env::var_os(FILE_CHOOSER_ENV).as_deref(),
        exe_dir.as_deref(),
        Path::new(LIBEXECDIR),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Creates `dir/name` with the permission bits `mode`.
    fn file(dir: &Path, name: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn libexecdir_is_absolute() {
        assert!(Path::new(LIBEXECDIR).is_absolute(), "{LIBEXECDIR}");
        if option_env!("SKARN_LIBEXECDIR").is_none() {
            assert_eq!(LIBEXECDIR, "/usr/lib/skarn");
        }
    }

    #[test]
    fn xdg_homes_fall_back_to_home() {
        let home = Some(OsString::from("/home/u"));
        assert_eq!(
            xdg_home(Some("/state".into()), home.clone(), ".local/state"),
            Some(PathBuf::from("/state"))
        );
        assert_eq!(
            xdg_home(None, home.clone(), ".local/state"),
            Some(PathBuf::from("/home/u/.local/state"))
        );
        // Relative and empty values are ignored, as the spec says.
        assert_eq!(
            xdg_home(Some("state".into()), home.clone(), ".config"),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(
            xdg_home(Some("".into()), home, ".config"),
            Some(PathBuf::from("/home/u/.config"))
        );
        assert_eq!(xdg_home(None, None, ".config"), None);
        assert_eq!(xdg_home(None, Some("".into()), ".config"), None);
        assert_eq!(xdg_home(Some("rel".into()), Some("home".into()), ".config"), None);
    }

    #[test]
    fn runtime_dir_needs_an_absolute_xdg_runtime_dir() {
        assert_eq!(
            runtime_dir_in(Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000/xdg-desktop-portal-skarn"))
        );
        assert_eq!(runtime_dir_in(None), None);
        assert_eq!(runtime_dir_in(Some("".into())), None);
        assert_eq!(runtime_dir_in(Some("run".into())), None);
    }

    #[test]
    fn helper_candidates_in_order() {
        let exe_dir = Path::new("/src/skarn/target/debug");
        let libexec = Path::new("/usr/lib/skarn");
        assert_eq!(
            helper_candidates("h", Some(OsStr::new("/opt/h")), Some(exe_dir), libexec),
            [
                PathBuf::from("/opt/h"),
                PathBuf::from("/src/skarn/target/debug/h"),
                PathBuf::from("/usr/lib/skarn/h")
            ]
        );
        // A relative override would be searched in PATH by `Command`: never a candidate.
        assert_eq!(
            helper_candidates("h", Some(OsStr::new("h")), None, libexec),
            [PathBuf::from("/usr/lib/skarn/h")]
        );
        assert_eq!(
            helper_candidates("h", Some(OsStr::new("")), None, libexec),
            [PathBuf::from("/usr/lib/skarn/h")]
        );
    }

    #[test]
    fn file_chooser_lookup_takes_the_first_executable() {
        let root = tempfile::tempdir().unwrap();
        let exe_dir = root.path().join("target/debug");
        let libexec = root.path().join("lib/skarn");
        let elsewhere = root.path().join("elsewhere");
        for dir in [&exe_dir, &libexec, &elsewhere] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let lookup = |override_path: Option<&OsStr>| {
            first_executable(helper_candidates(FILE_CHOOSER, override_path, Some(&exe_dir), &libexec))
        };

        assert_eq!(lookup(None), None, "nothing installed");

        let installed = file(&libexec, FILE_CHOOSER, 0o755);
        assert_eq!(lookup(None), Some(installed.clone()));

        // A dev tree's sibling wins over the installed one, but only when it can run.
        let sibling = file(&exe_dir, FILE_CHOOSER, 0o644);
        assert_eq!(lookup(None), Some(installed.clone()));
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(lookup(None), Some(sibling.clone()));

        // The override wins when it is an executable; otherwise the search goes on.
        let custom = file(&elsewhere, "my-chooser", 0o700);
        assert_eq!(lookup(Some(custom.as_os_str())), Some(custom.clone()));
        let missing = elsewhere.join("missing");
        assert_eq!(lookup(Some(missing.as_os_str())), Some(sibling.clone()));
        assert_eq!(
            lookup(Some(elsewhere.as_os_str())),
            Some(sibling.clone()),
            "a directory"
        );

        // A symlink to an executable counts; a directory named like the helper does not.
        std::fs::remove_file(&sibling).unwrap();
        std::os::unix::fs::symlink(&custom, &sibling).unwrap();
        assert_eq!(lookup(None), Some(sibling.clone()));
        std::fs::remove_file(&sibling).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        assert_eq!(lookup(None), Some(installed));
    }
}
