//! The build id's hash, shared by the build script (`build.rs`) and the crate's unit tests, which
//! run it on a temporary tree (01 §3.4). It lives outside `src/` so that it is not itself part of
//! what it hashes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The first 16 bytes of SHA-256 over `version`, then every file under `src` in sorted path order
/// (the path relative to `src`, a NUL, the contents). No clock, git or absolute path goes in, so
/// two builds of the same tree agree wherever it is checked out.
pub fn compute(version: &str, src: &Path) -> io::Result<[u8; 16]> {
    let mut files = Vec::new();
    collect(src, &mut files)?;
    files.sort();
    let mut hash = Sha256::new();
    hash.update(version.as_bytes());
    for file in &files {
        let relative = file.strip_prefix(src).unwrap_or(file);
        hash.update(relative.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(fs::read(file)?);
    }
    let digest = hash.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    Ok(id)
}

/// Every regular file beneath `dir`, recursively (symbolic links followed as `fs::metadata` does).
fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = fs::metadata(&path)?;
        if meta.is_dir() {
            collect(&path, files)?;
        } else if meta.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

/// Lower-case hex, as `SKARN_PANEL_BUILD_ID` and `--build-info` print it.
#[allow(dead_code)] // Only the build script prints; the tests use `compute` alone.
pub fn hex(id: &[u8; 16]) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}
