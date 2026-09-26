//! External tools and the skip rules (04 TD10): a scenario that needs a tool this machine lacks
//! prints `SKIP: <tool> not installed` and passes, unless `SKARN_E2E_STRICT=1` asks for every
//! skip to fail (a CI runner that is meant to have everything).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::Skip;

/// The variable that turns skips into failures.
pub const STRICT: &str = "SKARN_E2E_STRICT";

/// Whether skips fail.
pub fn strict() -> bool {
    std::env::var_os(STRICT).is_some_and(|value| value == "1")
}

/// Skips the test with `reason` (printed as `SKIP: <reason>`), or fails it under
/// `SKARN_E2E_STRICT=1`.
pub fn skip(reason: impl Into<String>) -> Skip {
    let reason = reason.into();
    if strict() {
        panic!("SKIP: {reason} ({STRICT}=1 makes skips fail)");
    }
    println!("SKIP: {reason}");
    Skip(reason)
}

/// The executable `name` in the harness's `PATH`, or `None`. A name with a slash is taken as a
/// path.
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, std::env::var_os("PATH").as_deref())
}

fn which_in(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    if name.contains('/') {
        let path = PathBuf::from(name);
        return is_executable(&path).then_some(path);
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The tool's path, or the skip of a test that needs it.
pub fn require_tool(name: &str) -> Result<PathBuf, Skip> {
    which(name).ok_or_else(|| skip(format!("{name} not installed")))
}

/// Requires every tool of `names`.
pub fn require_tools(names: &[&str]) -> Result<(), Skip> {
    for name in names {
        require_tool(name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_finds_executables_on_the_path_only() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(which_in("tool", Some(&path)), None, "not executable yet");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(which_in("tool", Some(&path)), Some(tool.clone()));
        assert_eq!(which_in("other", Some(&path)), None);
        assert_eq!(which_in(tool.to_str().unwrap(), None), Some(tool));
        assert_eq!(which_in("tool", None), None);
    }
}
