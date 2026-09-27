//! `no_new_privs` and Landlock for the panel helper (01 §9.3, contract A28).
//!
//! The helper parses everything untrusted the panel meets (images, markup, menus, network
//! responses, other clients' PipeWire properties), so it may write only beneath its own
//! directories and execute only the system's programs. Both restrictions are per thread and
//! inherited by the threads and children a thread creates afterwards (`landlock_restrict_self(2)`,
//! `PR_SET_NO_NEW_PRIVS`), so `main` applies them on the main thread before the runtime, the
//! blocking pool, the `panel-pw` thread or the logging thread exists; applied later, they would
//! leave those outside.
//!
//! **What is handled:** every write-type right (`WriteFile`, `Truncate`, `MakeReg`, `MakeDir`,
//! `MakeSym`, `MakeSock`, `MakeFifo`, `MakeChar`, `MakeBlock`, `RemoveFile`, `RemoveDir`, `Refer`)
//! and `Execute`. Reads are not restricted (desktop files, icons, wallpapers and `/proc` can be
//! anywhere), nor connecting to Unix sockets by path (the buses and PipeWire must keep working:
//! no `ResolveUnix`, no ABI 6 scopes), nor device ioctls (NVML).
//!
//! **Where writes are allowed:** `$XDG_STATE_HOME/skarn`, `$XDG_CACHE_HOME/skarn`,
//! `$XDG_CACHE_HOME/thumbnails`, `$XDG_DATA_HOME/qalculate`, the directory of
//! `[panel.launcher] favourites_file` (contract A17), `/dev/null` and the `/dev/nvidia*` devices.
//! **Where execution is allowed:** `/usr/bin`, `/usr/lib`, `/usr/lib64`, `/usr/libexec`, `/bin`,
//! `/lib`, `/lib64` (for `qalc`, `curl`, `sh` and their loaders), and the `SKARN_PANEL_QALC` binary
//! when that seam names one.
//!
//! The ruleset is best effort (`landlock` 0.4's default): an older kernel enforces less, a kernel
//! without Landlock nothing, and neither is an error; the log says which. `[panel] sandbox =
//! false` switches Landlock off; `no_new_privs` is set in any case (nothing the helper runs needs
//! to gain privileges).

use std::io;
use std::path::{Path, PathBuf};

use landlock::{
    ABI, Access, AccessFs, BitFlags, RulesetAttr, RulesetCreatedAttr, RulesetStatus, make_bitflags, path_beneath_rules,
};

use crate::{Dirs, Qalc, Seams};

/// The directories programs are executed from.
pub const EXECUTABLE: [&str; 7] = [
    "/usr/bin",
    "/usr/lib",
    "/usr/lib64",
    "/usr/libexec",
    "/bin",
    "/lib",
    "/lib64",
];

/// The rights the ruleset handles (01 §9.3): all the write-type ones and `Execute`.
fn handled() -> BitFlags<AccessFs> {
    make_bitflags!(AccessFs::{
        WriteFile | Truncate | MakeReg | MakeDir | MakeSym | MakeSock | MakeFifo | MakeChar | MakeBlock
            | RemoveFile | RemoveDir | Refer | Execute
    })
}

/// What the sandbox allows, decided before it is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Directories (and device files) beneath which every handled right but `Execute` is
    /// allowed.
    pub writable: Vec<PathBuf>,
    /// Directories (and files) beneath which `Execute` is allowed.
    pub executable: Vec<PathBuf>,
}

impl Plan {
    /// The plan for these directories, the favourites file Skarn's `Hello` named and the seams.
    pub fn new(dirs: &Dirs, favourites_file: &Path, seams: &Seams) -> Plan {
        let mut writable = vec![
            dirs.state_root.clone(),
            dirs.cache_root.clone(),
            dirs.thumbnails.clone(),
            dirs.qalculate.clone(),
        ];
        if let Some(parent) = favourites_file.parent().filter(|parent| parent.is_absolute()) {
            writable.push(parent.to_owned());
        }
        writable.push(PathBuf::from("/dev/null"));
        writable.extend(nvidia_devices(Path::new("/dev")));
        writable.dedup();
        let mut executable: Vec<PathBuf> = EXECUTABLE.iter().map(PathBuf::from).collect();
        if let Some(Qalc::Path(qalc)) = &seams.qalc {
            executable.push(qalc.clone());
        }
        Plan { writable, executable }
    }

    /// Creates the writable directories that do not exist yet (0700): a Landlock rule needs an
    /// open path, and a directory created later would otherwise be out of reach for good.
    pub fn create_dirs(&self) -> Vec<(PathBuf, io::Error)> {
        self.writable
            .iter()
            .filter(|path| !path.starts_with("/dev"))
            .filter_map(|dir| crate::persist::create_dir(dir).err().map(|err| (dir.clone(), err)))
            .collect()
    }
}

/// The `/dev/nvidia*` devices NVML opens read-write.
fn nvidia_devices(dev: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dev) else {
        return Vec::new();
    };
    let mut devices: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("nvidia"))
        .map(|entry| entry.path())
        .collect();
    devices.sort();
    devices
}

/// How the sandbox came out, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `[panel] sandbox = false`: `no_new_privs` only.
    Off,
    /// Every handled right is enforced.
    Full,
    /// This kernel's Landlock knows only some of the rights.
    Partial,
    /// This kernel has no Landlock.
    Unsupported,
}

/// Sets `no_new_privs` on the calling thread (and everything it starts afterwards).
pub fn no_new_privs() -> io::Result<()> {
    rustix::thread::set_no_new_privs(true)?;
    Ok(())
}

/// Restricts the calling thread (and everything it starts afterwards) to `plan`. Missing paths are
/// skipped; `no_new_privs` must be set already (the ruleset sets it again, harmlessly).
pub fn restrict(plan: &Plan) -> Result<Outcome, String> {
    let handled = handled();
    let write = handled & !AccessFs::Execute;
    let status = landlock::Ruleset::default()
        .handle_access(handled)
        .and_then(|ruleset| ruleset.create())
        .and_then(|ruleset| ruleset.add_rules(path_beneath_rules(&plan.writable, write)))
        .and_then(|ruleset| ruleset.add_rules(path_beneath_rules(&plan.executable, AccessFs::Execute)))
        .and_then(|ruleset| ruleset.restrict_self())
        .map_err(|err| format!("cannot apply the Landlock ruleset: {err}"))?;
    Ok(match status.ruleset {
        RulesetStatus::FullyEnforced => Outcome::Full,
        RulesetStatus::PartiallyEnforced => Outcome::Partial,
        RulesetStatus::NotEnforced => Outcome::Unsupported,
    })
}

/// Applies the sandbox as `main` does: `no_new_privs`, then, when `sandbox`, the writable
/// directories and Landlock. Returns the outcome and the directories that could not be created,
/// for the log once it exists (this runs before logging, whose file writer is a thread).
pub fn apply(sandbox: bool, plan: &Plan) -> Result<(Outcome, Vec<(PathBuf, io::Error)>), String> {
    no_new_privs().map_err(|err| format!("cannot set no_new_privs: {err}"))?;
    if !sandbox {
        return Ok((Outcome::Off, Vec::new()));
    }
    let failed = plan.create_dirs();
    Ok((restrict(plan)?, failed))
}

/// What [`restrict`] handles on a kernel of Landlock ABI `abi`.
pub fn handles(abi: ABI) -> BitFlags<AccessFs> {
    handled() & AccessFs::from_all(abi)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> Dirs {
        Dirs {
            state_root: "/s/skarn".into(),
            state: "/s/skarn/panel".into(),
            cache_root: "/c/skarn".into(),
            cache: "/c/skarn/panel".into(),
            thumbnails: "/c/thumbnails".into(),
            qalculate: "/d/qalculate".into(),
        }
    }

    #[test]
    fn the_plan_allows_the_helpers_dirs_and_the_favourites_directory() {
        let plan = Plan::new(&dirs(), Path::new("/f/sub/favourites.json"), &Seams::default());
        assert_eq!(
            plan.writable[..6],
            [
                PathBuf::from("/s/skarn"),
                "/c/skarn".into(),
                "/c/thumbnails".into(),
                "/d/qalculate".into(),
                "/f/sub".into(),
                "/dev/null".into()
            ]
        );
        assert!(plan.writable[6..].iter().all(|device| {
            device.parent() == Some(Path::new("/dev"))
                && device.file_name().unwrap().to_string_lossy().starts_with("nvidia")
        }));
        assert_eq!(plan.executable.len(), EXECUTABLE.len());

        let seams = Seams {
            qalc: Some(Qalc::Path("/opt/qalc".into())),
            ..Seams::default()
        };
        let plan = Plan::new(&dirs(), Path::new("relative.json"), &seams);
        assert!(
            !plan.writable.contains(&PathBuf::from("")),
            "a relative favourites file adds nothing"
        );
        assert_eq!(plan.executable.last(), Some(&PathBuf::from("/opt/qalc")));
    }

    /// The ruleset never handles connecting to Unix sockets (the buses, PipeWire) nor reading.
    #[test]
    fn sockets_and_reads_stay_open() {
        let v6 = handles(ABI::V6);
        assert!(!v6.contains(AccessFs::ReadFile));
        assert!(!v6.contains(AccessFs::ReadDir));
        assert!(!v6.contains(AccessFs::IoctlDev));
        assert!(v6.contains(AccessFs::Refer | AccessFs::Truncate | AccessFs::Execute));
        assert!(!handled().contains(AccessFs::ResolveUnix));
    }
}
