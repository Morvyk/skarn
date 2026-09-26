//! Finding Skarn's socket from a client (02 §3.4).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// The environment variable Skarn exports to everything it starts.
pub const SOCKET_ENV: &str = "SKARN_SOCKET";

/// Why no socket was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoverError {
    /// `SKARN_SOCKET` holds a relative path.
    RelativeSocket(PathBuf),
    /// No rule found a socket.
    NotFound,
    /// `$XDG_RUNTIME_DIR/skarn/` holds several sockets and nothing says which one: the CLI prints
    /// them and suggests `--socket` or `SKARN_SOCKET`.
    Ambiguous(Vec<PathBuf>),
}

impl fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiscoverError::RelativeSocket(path) => {
                write!(f, "{SOCKET_ENV}={} is not an absolute path", path.display())
            }
            DiscoverError::NotFound => write!(
                f,
                "no Skarn socket found: {SOCKET_ENV} is unset and $XDG_RUNTIME_DIR/skarn/ has none (is Skarn running?)"
            ),
            DiscoverError::Ambiguous(paths) => {
                write!(f, "several Skarn sockets, choose one with --socket or {SOCKET_ENV}:")?;
                for path in paths {
                    write!(f, " {}", path.display())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for DiscoverError {}

/// Where Skarn's socket is, from the environment `env` (`|name| std::env::var_os(name)` in a
/// real client), in this order:
///
/// 1. `SKARN_SOCKET` when set and non-empty (used as is; a relative path is refused);
/// 2. else `$XDG_RUNTIME_DIR/skarn/$WAYLAND_DISPLAY.sock` when both are set, the runtime
///    directory is absolute and `WAYLAND_DISPLAY` has no `/`;
/// 3. else the only `*.sock` in `$XDG_RUNTIME_DIR/skarn/`;
/// 4. else [`DiscoverError::NotFound`] (none) or [`DiscoverError::Ambiguous`] (several).
///
/// Rule 2 does not check that the socket exists: connecting says so, with the path.
pub fn discover(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, DiscoverError> {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(socket) = set(SOCKET_ENV) {
        let socket = PathBuf::from(socket);
        return if socket.is_absolute() {
            Ok(socket)
        } else {
            Err(DiscoverError::RelativeSocket(socket))
        };
    }
    let Some(runtime_dir) = set("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    else {
        return Err(DiscoverError::NotFound);
    };
    let dir = runtime_dir.join("skarn");
    if let Some(display) = set("WAYLAND_DISPLAY") {
        if !display.as_encoded_bytes().contains(&b'/') {
            let mut name = display;
            name.push(".sock");
            return Ok(dir.join(name));
        }
    }
    let mut sockets = sockets_in(&dir);
    match sockets.len() {
        0 => Err(DiscoverError::NotFound),
        1 => Ok(sockets.remove(0)),
        _ => Err(DiscoverError::Ambiguous(sockets)),
    }
}

/// The `*.sock` entries of `dir`, sorted; none when it cannot be read.
fn sockets_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sockets: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "sock"))
        .collect();
    sockets.sort();
    sockets
}
