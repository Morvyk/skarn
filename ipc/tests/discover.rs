//! `discover` with a fake environment: all four rules of 02 §3.4.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use skarn_ipc::socket::{DiscoverError, discover};

fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    let vars: HashMap<&str, &str> = vars.iter().copied().collect();
    move |name| vars.get(name).map(OsString::from)
}

/// A fresh runtime directory with an empty `skarn/` in it.
fn runtime_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("skarn-ipc-discover-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("skarn")).unwrap();
    dir
}

fn touch(path: &Path) {
    std::fs::write(path, b"").unwrap();
}

#[test]
fn skarn_socket_wins_and_must_be_absolute() {
    let found = discover(&env(&[
        ("SKARN_SOCKET", "/run/user/1000/skarn/wayland-9.sock"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("WAYLAND_DISPLAY", "wayland-1"),
    ]));
    assert_eq!(found, Ok(PathBuf::from("/run/user/1000/skarn/wayland-9.sock")));
    assert_eq!(
        discover(&env(&[("SKARN_SOCKET", "skarn.sock")])),
        Err(DiscoverError::RelativeSocket("skarn.sock".into()))
    );
    // An empty SKARN_SOCKET (what Skarn exports when the IPC is off) is unset.
    let found = discover(&env(&[
        ("SKARN_SOCKET", ""),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("WAYLAND_DISPLAY", "wayland-1"),
    ]));
    assert_eq!(found, Ok(PathBuf::from("/run/user/1000/skarn/wayland-1.sock")));
}

#[test]
fn the_wayland_display_names_the_socket() {
    let found = discover(&env(&[
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("WAYLAND_DISPLAY", "wayland-1"),
    ]));
    assert_eq!(found, Ok(PathBuf::from("/run/user/1000/skarn/wayland-1.sock")));
    // Without a runtime directory (or a relative one) nothing is found.
    assert_eq!(
        discover(&env(&[("WAYLAND_DISPLAY", "wayland-1")])),
        Err(DiscoverError::NotFound)
    );
    assert_eq!(
        discover(&env(&[("XDG_RUNTIME_DIR", "run"), ("WAYLAND_DISPLAY", "wayland-1")])),
        Err(DiscoverError::NotFound)
    );
}

#[test]
fn a_lone_socket_is_found_and_several_are_ambiguous() {
    let dir = runtime_dir("scan");
    let dir_str = dir.to_str().unwrap();
    // Nothing there.
    assert_eq!(
        discover(&env(&[("XDG_RUNTIME_DIR", dir_str)])),
        Err(DiscoverError::NotFound)
    );
    touch(&dir.join("skarn/notes.txt"));
    assert_eq!(
        discover(&env(&[("XDG_RUNTIME_DIR", dir_str)])),
        Err(DiscoverError::NotFound)
    );
    // One socket, found without WAYLAND_DISPLAY and with a WAYLAND_DISPLAY that is a path.
    touch(&dir.join("skarn/wayland-1.sock"));
    let lone = Ok(dir.join("skarn/wayland-1.sock"));
    assert_eq!(discover(&env(&[("XDG_RUNTIME_DIR", dir_str)])), lone);
    assert_eq!(
        discover(&env(&[
            ("XDG_RUNTIME_DIR", dir_str),
            ("WAYLAND_DISPLAY", "/tmp/wl.sock")
        ])),
        lone
    );
    // Two: ambiguous, listed in order.
    touch(&dir.join("skarn/wayland-0.sock"));
    assert_eq!(
        discover(&env(&[("XDG_RUNTIME_DIR", dir_str)])),
        Err(DiscoverError::Ambiguous(vec![
            dir.join("skarn/wayland-0.sock"),
            dir.join("skarn/wayland-1.sock")
        ]))
    );
    let message = discover(&env(&[("XDG_RUNTIME_DIR", dir_str)])).unwrap_err().to_string();
    assert!(
        message.contains("--socket") && message.contains("wayland-0.sock"),
        "{message}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
