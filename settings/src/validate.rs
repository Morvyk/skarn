//! Validate using the compositor parser, with bounded diagnostics and child lifetime.
use std::{path::Path, process::Command, time::Duration};
pub fn run(executable: &Path, path: &Path) -> Result<String, String> {
    crate::process::output(
        Command::new(executable).arg("--check-config").arg(path),
        Duration::from_secs(15),
    )
}
