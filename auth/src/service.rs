//! Which PAM stack the lock screen uses (01 §8.2, contract A10, 04 §1.4), checked at each use.
//!
//! 1. `[lock] pam_config_dir` when it is set: the service's file must be in it
//!    (`pam_start_confdir`), and the directory and the file must pass [`pam_dir_safe`]. A missing
//!    file is `NotInstalled` (PN-37), never a silent fallback to the system's stack: the user
//!    chose this directory.
//! 2. The system's `/etc/pam.d/<service>` or `/usr/lib/pam.d/<service>` (`pam_start`).
//! 3. **An uninstalled build** (A10): skarn-auth run from a cargo target directory, its canonical
//!    path `<tree>/target/<profile>/skarn-auth` with `<tree>/Cargo.toml` beside, uses the tree's
//!    `data/pam/` (`pam_start_confdir`), after the same safety check. An installed skarn-auth
//!    never falls back.
//! 4. Otherwise `Pam: Unavailable{NotInstalled}`, and Skarn refuses to lock (A11).
//!
//! Without step 1's check anyone who can write the directory (or the file) could make any
//! password unlock with a `pam_permit` line.

use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use skarn_panel_proto::auth::AuthHelperConfig;
use skarn_panel_proto::common::Unavailable;

/// Where the system keeps PAM service files: the admin's, then the vendor's.
pub const SYSTEM_DIRS: [&str; 2] = ["/etc/pam.d", "/usr/lib/pam.d"];

/// The owner and mode of a PAM directory or service file, as `stat` reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PamPathMeta {
    pub uid: u32,
    /// `st_mode` (only the permission bits are looked at).
    pub mode: u32,
}

impl PamPathMeta {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        PamPathMeta {
            uid: meta.uid(),
            mode: meta.mode(),
        }
    }
}

/// Why [`pam_dir_safe`] refused a directory or file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PamPathUnsafe {
    /// Owned by someone who is neither root nor the user.
    Owner(u32),
    GroupWritable,
    WorldWritable,
}

impl fmt::Display for PamPathUnsafe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PamPathUnsafe::Owner(uid) => write!(f, "it is owned by uid {uid}, neither root nor the user"),
            PamPathUnsafe::GroupWritable => f.write_str("its group may write to it"),
            PamPathUnsafe::WorldWritable => f.write_str("everyone may write to it"),
        }
    }
}

/// Whether a PAM directory (or a service file in it) may choose how the lock checks passwords:
/// it must belong to root or to `user` and be writable by neither its group nor others. skarn-auth's
/// own copy of Skarn's `--check-config` check (`src/lock.rs`, CFG.2), which it does not link.
pub fn pam_dir_safe(meta: PamPathMeta, user: u32) -> Result<(), PamPathUnsafe> {
    if meta.uid != 0 && meta.uid != user {
        Err(PamPathUnsafe::Owner(meta.uid))
    } else if meta.mode & 0o020 != 0 {
        Err(PamPathUnsafe::GroupWritable)
    } else if meta.mode & 0o002 != 0 {
        Err(PamPathUnsafe::WorldWritable)
    } else {
        Ok(())
    }
}

/// The PAM stack an attempt uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stack {
    /// `pam_start`: the system's directories.
    System { file: PathBuf },
    /// `pam_start_confdir(dir)`; `fallback` when `dir` is the development tree's `data/pam/`.
    ConfDir {
        dir: PathBuf,
        file: PathBuf,
        fallback: bool,
    },
}

impl Stack {
    /// The directory for `pam_start_confdir`, `None` for `pam_start`.
    pub fn confdir(&self) -> Option<&Path> {
        match self {
            Stack::System { .. } => None,
            Stack::ConfDir { dir, .. } => Some(dir),
        }
    }

    /// The service file PAM will read.
    pub fn file(&self) -> &Path {
        match self {
            Stack::System { file } | Stack::ConfDir { file, .. } => file,
        }
    }
}

/// Why no stack can be used: `Pam: Unavailable { reason, detail }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unusable {
    pub reason: Unavailable,
    pub detail: String,
}

impl Unusable {
    fn new(reason: Unavailable, detail: String) -> Self {
        Unusable { reason, detail }
    }
}

/// What [`choose`] looks at besides the config: the system's directories, the running binary's
/// canonical path, and the user's uid.
#[derive(Clone, Copy, Debug)]
pub struct Lookup<'a> {
    pub system_dirs: &'a [&'a Path],
    /// `None` when it cannot be known: no fallback then.
    pub exe: Option<&'a Path>,
    pub user: u32,
}

/// Chooses the stack for `config` (the steps in the module's documentation). Blocks on the file
/// system: the PAM thread's only.
pub fn choose(config: &AuthHelperConfig, lookup: &Lookup<'_>) -> Result<Stack, Unusable> {
    let service = config.pam_service.as_str();
    if !valid_service(service) {
        return Err(Unusable::new(
            Unavailable::Failed,
            format!("{service:?} is not a PAM service name"),
        ));
    }
    if let Some(dir) = &config.pam_config_dir {
        if !dir.is_absolute() {
            return Err(Unusable::new(
                Unavailable::Failed,
                format!("pam_config_dir {} is not absolute", dir.display()),
            ));
        }
        let file = checked(dir, service, lookup.user)?.ok_or_else(|| {
            Unusable::new(
                Unavailable::NotInstalled,
                format!("no PAM service file {service} in {}", dir.display()),
            )
        })?;
        return Ok(Stack::ConfDir {
            dir: dir.clone(),
            file,
            fallback: false,
        });
    }
    for dir in lookup.system_dirs {
        let file = dir.join(service);
        if file.exists() {
            return Ok(Stack::System { file });
        }
    }
    if let Some(dir) = lookup.exe.and_then(dev_tree_pam_dir) {
        if let Some(file) = checked(&dir, service, lookup.user)? {
            return Ok(Stack::ConfDir {
                dir,
                file,
                fallback: true,
            });
        }
    }
    let dirs: Vec<String> = lookup.system_dirs.iter().map(|dir| dir.display().to_string()).collect();
    Err(Unusable::new(
        Unavailable::NotInstalled,
        format!("no PAM service file {service} in {}", dirs.join(" or ")),
    ))
}

/// `dir/service` when `dir` is a safe directory and the file exists and is safe; `None` when the
/// directory or the file does not exist.
fn checked(dir: &Path, service: &str, user: u32) -> Result<Option<PathBuf>, Unusable> {
    let unsafe_path = |path: &Path, why: PamPathUnsafe| {
        Unusable::new(
            Unavailable::Denied,
            format!("refusing the PAM stack in {}: {why}", path.display()),
        )
    };
    let unreadable =
        |path: &Path, err: std::io::Error| Unusable::new(Unavailable::Failed, format!("{}: {err}", path.display()));
    let meta = match std::fs::metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable(dir, err)),
    };
    if !meta.is_dir() {
        return Err(Unusable::new(
            Unavailable::Failed,
            format!("{} is not a directory", dir.display()),
        ));
    }
    pam_dir_safe(PamPathMeta::of(&meta), user).map_err(|why| unsafe_path(dir, why))?;
    let file = dir.join(service);
    let meta = match std::fs::metadata(&file) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable(&file, err)),
    };
    if !meta.is_file() {
        return Err(Unusable::new(
            Unavailable::Failed,
            format!("{} is not a file", file.display()),
        ));
    }
    pam_dir_safe(PamPathMeta::of(&meta), user).map_err(|why| unsafe_path(&file, why))?;
    Ok(Some(file))
}

/// The development tree's `data/pam/` when `exe` (canonical) is `<tree>/target/<profile>/skarn-auth`
/// and `<tree>/Cargo.toml` exists: the layout `cargo build --workspace` and `cargo run` leave (04
/// §3.2). Any other place, an installed one above all, has none.
pub fn dev_tree_pam_dir(exe: &Path) -> Option<PathBuf> {
    if exe.file_name()? != "skarn-auth" || !exe.is_absolute() {
        return None;
    }
    let profile = exe.parent()?;
    let target = profile.parent()?;
    if target.file_name()? != "target" || profile.file_name()? == "target" {
        return None;
    }
    let tree = target.parent()?;
    tree.join("Cargo.toml").is_file().then(|| tree.join("data").join("pam"))
}

/// Skarn's `PamService` rule (`[A-Za-z0-9._-]{1,64}`, not `.` or `..`), checked again here: the
/// name becomes a path under a PAM directory.
pub fn valid_service(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const USER: u32 = 1000;

    /// The same cases as Skarn's check (`src/lock/tests.rs`).
    #[test]
    fn a_pam_directory_must_be_roots_or_the_users_and_writable_by_nobody_else() {
        let meta = |uid, mode| PamPathMeta { uid, mode };
        for kind in [0o040_000, 0o100_000] {
            assert_eq!(pam_dir_safe(meta(0, kind | 0o755), USER), Ok(()));
            assert_eq!(pam_dir_safe(meta(USER, kind | 0o700), USER), Ok(()));
            assert_eq!(pam_dir_safe(meta(USER, kind | 0o644), USER), Ok(()));
            assert_eq!(
                pam_dir_safe(meta(0, kind | 0o1755), USER),
                Ok(()),
                "sticky is no write bit"
            );
            assert_eq!(
                pam_dir_safe(meta(1001, kind | 0o700), USER),
                Err(PamPathUnsafe::Owner(1001))
            );
            assert_eq!(
                pam_dir_safe(meta(65534, kind | 0o755), USER),
                Err(PamPathUnsafe::Owner(65534))
            );
            assert_eq!(
                pam_dir_safe(meta(0, kind | 0o775), USER),
                Err(PamPathUnsafe::GroupWritable)
            );
            assert_eq!(
                pam_dir_safe(meta(USER, kind | 0o720), USER),
                Err(PamPathUnsafe::GroupWritable)
            );
            assert_eq!(
                pam_dir_safe(meta(0, kind | 0o757), USER),
                Err(PamPathUnsafe::WorldWritable)
            );
            assert_eq!(
                pam_dir_safe(meta(USER, kind | 0o1777), USER),
                Err(PamPathUnsafe::GroupWritable)
            );
            assert_eq!(
                pam_dir_safe(meta(USER, kind | 0o702), USER),
                Err(PamPathUnsafe::WorldWritable)
            );
        }
        assert_eq!(pam_dir_safe(meta(0, 0o040_755), 0), Ok(()));
        assert_eq!(pam_dir_safe(meta(USER, 0o040_755), 0), Err(PamPathUnsafe::Owner(USER)));
    }

    #[test]
    fn service_names_are_skarns() {
        for good in ["skarn-lock", "a", "a.b_c-d", &"x".repeat(64)] {
            assert!(valid_service(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "/etc/shadow",
            "a b",
            "a\nb",
            "\u{e5}",
            &"x".repeat(65),
        ] {
            assert!(!valid_service(bad), "{bad:?}");
        }
    }

    fn me() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn config(dir: Option<&Path>) -> AuthHelperConfig {
        AuthHelperConfig {
            pam_service: "skarn-lock".into(),
            pam_config_dir: dir.map(Path::to_path_buf),
            polkit_agent: false,
        }
    }

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A directory holding a service file, both of safe modes.
    fn stack_dir(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        fs::create_dir_all(&dir).unwrap();
        mode(&dir, 0o755);
        fs::write(dir.join("skarn-lock"), "auth required pam_permit.so\n").unwrap();
        mode(&dir.join("skarn-lock"), 0o644);
        dir
    }

    /// A development tree: `Cargo.toml`, `target/<profile>/skarn-auth` and `data/pam/skarn-lock`.
    fn dev_tree(root: &Path, profile: &str) -> PathBuf {
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let exe = root.join("target").join(profile).join("skarn-auth");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "").unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        stack_dir(&root.join("data"), "pam");
        exe
    }

    fn lookup<'a>(system: &'a [&'a Path], exe: Option<&'a Path>) -> Lookup<'a> {
        Lookup {
            system_dirs: system,
            exe,
            user: me(),
        }
    }

    #[test]
    fn a_configured_directory_is_used_when_safe_and_holding_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = stack_dir(tmp.path(), "pam");
        let system = stack_dir(tmp.path(), "system");
        let systems = [system.as_path()];
        assert_eq!(
            choose(&config(Some(&dir)), &lookup(&systems, None)),
            Ok(Stack::ConfDir {
                dir: dir.clone(),
                file: dir.join("skarn-lock"),
                fallback: false
            }),
            "the configured directory wins over the system's"
        );

        mode(&dir.join("skarn-lock"), 0o664);
        let err = choose(&config(Some(&dir)), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::Denied, "{}", err.detail);
        assert!(err.detail.contains("its group may write to it"), "{}", err.detail);
        mode(&dir.join("skarn-lock"), 0o644);

        mode(&dir, 0o757);
        let err = choose(&config(Some(&dir)), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::Denied, "{}", err.detail);
        mode(&dir, 0o755);

        // PN-37: without the file, unavailable, never the system's stack.
        fs::remove_file(dir.join("skarn-lock")).unwrap();
        let err = choose(&config(Some(&dir)), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::NotInstalled, "{}", err.detail);
        let missing = tmp.path().join("nowhere");
        let err = choose(&config(Some(&missing)), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::NotInstalled, "{}", err.detail);

        let err = choose(&config(Some(Path::new("relative"))), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::Failed);
    }

    #[test]
    fn the_system_directories_come_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let etc = tmp.path().join("etc");
        fs::create_dir(&etc).unwrap();
        let vendor = stack_dir(tmp.path(), "vendor");
        let tree = tmp.path().join("tree");
        fs::create_dir(&tree).unwrap();
        let exe = dev_tree(&tree, "debug");
        let systems = [etc.as_path(), vendor.as_path()];
        assert_eq!(
            choose(&config(None), &lookup(&systems, Some(&exe))),
            Ok(Stack::System {
                file: vendor.join("skarn-lock")
            }),
            "an installed service file wins over the development tree"
        );
        fs::write(etc.join("skarn-lock"), "").unwrap();
        assert_eq!(
            choose(&config(None), &lookup(&systems, Some(&exe))),
            Ok(Stack::System {
                file: etc.join("skarn-lock")
            })
        );
    }

    /// Contract §2 AUTH.1: the fallback is taken from a tree laid out as
    /// `target/<profile>/skarn-auth` with `data/pam/`, and not from any other path.
    #[test]
    fn an_uninstalled_build_falls_back_to_its_tree_and_nothing_else_does() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let systems = [empty.as_path()];
        let tree = tmp.path().join("tree");
        fs::create_dir(&tree).unwrap();
        for profile in ["debug", "release", "custom-profile"] {
            let exe = dev_tree(&tree, profile);
            assert_eq!(dev_tree_pam_dir(&exe), Some(tree.join("data/pam")));
            assert_eq!(
                choose(&config(None), &lookup(&systems, Some(&exe))),
                Ok(Stack::ConfDir {
                    dir: tree.join("data/pam"),
                    file: tree.join("data/pam/skarn-lock"),
                    fallback: true
                }),
                "{profile}"
            );
        }

        let not_installed = |exe: &Path| {
            assert_eq!(dev_tree_pam_dir(exe), None, "{}", exe.display());
            let err = choose(&config(None), &lookup(&systems, Some(exe))).unwrap_err();
            assert_eq!(err.reason, Unavailable::NotInstalled, "{}", exe.display());
        };
        // A target directory elsewhere (CARGO_TARGET_DIR), a deeper one, an installed binary,
        // another name, the tree without Cargo.toml, and a relative path.
        let lanes = tree.join("target/lanes/auth/debug/skarn-auth");
        fs::create_dir_all(lanes.parent().unwrap()).unwrap();
        fs::write(&lanes, "").unwrap();
        not_installed(&lanes);
        not_installed(&tree.join("target/debug/deps/skarn-auth"));
        not_installed(&tree.join("target/skarn-auth"));
        not_installed(Path::new("/usr/lib/skarn/skarn-auth"));
        not_installed(&tree.join("target/debug/skarn-auth-2"));
        not_installed(Path::new("target/debug/skarn-auth"));
        fs::remove_file(tree.join("Cargo.toml")).unwrap();
        not_installed(&tree.join("target/debug/skarn-auth"));
        fs::write(tree.join("Cargo.toml"), "").unwrap();

        // No exe known: no fallback.
        let err = choose(&config(None), &lookup(&systems, None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::NotInstalled);
        assert!(err.detail.contains("skarn-lock"), "{}", err.detail);

        // The tree's directory is checked like a configured one, and a tree without the file
        // gives nothing.
        let exe = tree.join("target/debug/skarn-auth");
        mode(&tree.join("data/pam"), 0o777);
        let err = choose(&config(None), &lookup(&systems, Some(&exe))).unwrap_err();
        assert_eq!(err.reason, Unavailable::Denied);
        mode(&tree.join("data/pam"), 0o755);
        fs::remove_file(tree.join("data/pam/skarn-lock")).unwrap();
        let err = choose(&config(None), &lookup(&systems, Some(&exe))).unwrap_err();
        assert_eq!(err.reason, Unavailable::NotInstalled);
    }

    #[test]
    fn a_bad_service_name_is_refused_before_any_path_is_made() {
        let mut config = config(None);
        config.pam_service = "../shadow".into();
        let err = choose(&config, &lookup(&[], None)).unwrap_err();
        assert_eq!(err.reason, Unavailable::Failed);
    }
}
