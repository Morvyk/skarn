//! `skarn-panel-proto`: the private protocol between Skarn and its two panel helpers,
//! `skarn-panel-helper` and `skarn-auth` (docs/design/panel/01-architecture-helpers.md §3.4, §4–§6).
//!
//! Each helper talks to Skarn over one `SOCK_SEQPACKET` socketpair made at the spawn. A message is
//! postcard bytes carried in one or more frames of at most [`wire::MAX_FRAME`] bytes, with its file
//! descriptors (memfds, pipes) on the last frame. Both ends link this same crate: the build script
//! hashes its sources into [`BUILD_ID`], and the handshake refuses a peer built from another tree,
//! so no compatibility code exists anywhere.
//!
//! * [`wire`]: framing, reassembly, the limits, sending and receiving with fds, encoding and
//!   decoding; every violation of the framing rules is an error, never a panic.
//! * [`common`]: the types both links share (ids, services and their states, domains, images,
//!   failures), and the bounds of 01 §5.7 with [`Validate`], which every receiver calls on each
//!   decoded message: a broken bound is a protocol error like a broken frame.
//! * `panel` (feature `panel`): the panel link's envelopes `ToSkarn` and `ToHelper` and the
//!   domains' types (01 §6.2–§6.3).
//! * `auth` (feature `auth`): the auth link's `ToAuth` and `FromAuth` (01 §6.5).
//! * [`config`]: what each helper is told of Skarn's configuration (`PanelHelperConfig` with
//!   `panel`, `AuthHelperConfig` with `auth`).
//! * [`secret`]: `Secret` and the locked page (`SecretPage`) it keeps its bytes in.
//! * [`testing`]: `Peer`, a blocking end of a link for tests and fakes.
//! * `AsyncLink` (feature `tokio`): the helpers' end of a link.
//!
//! skarn-auth enables only `auth`, so it compiles none of the panel link's types; Skarn enables
//! both.

pub mod common;
pub mod config;
pub mod secret;
pub mod testing;
pub mod wire;

#[cfg(feature = "panel")]
pub mod panel;

#[cfg(feature = "auth")]
pub mod auth;

#[cfg(feature = "tokio")]
pub mod async_link;

#[cfg(feature = "panel")]
#[doc(hidden)]
pub mod fuzzing;

use std::fmt;

use serde::{Deserialize, Serialize};

#[cfg(feature = "tokio")]
pub use async_link::{AsyncLink, Incoming, Outgoing};
pub use common::{BoundError, Validate};
pub use secret::{MAX_SECRET, Secret, SecretError, SecretPage};
pub use wire::{FdCount, WireError, WireMessage};

/// Bumped by hand for a change of meaning that changes no type (a new rule for an existing field,
/// say): it is part of the hashed sources, so it changes [`BUILD_ID`] like any other edit here.
pub const PROTO_REVISION: u32 = 1;

/// Identifies the tree a binary was built from: the first 16 bytes of SHA-256 over this crate's
/// version and every file under its `src/` (01 §3.4). Two ends of a link talk only when theirs are
/// equal.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BuildId(pub [u8; 16]);

impl BuildId {
    /// Lower-case hex, as `--build-info` prints it and the mismatch message names it.
    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Debug for BuildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BuildId({})", self.hex())
    }
}

impl fmt::Display for BuildId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

/// This build's id, computed by `build.rs`.
pub const BUILD_ID: BuildId = BuildId(parse_hex(env!("SKARN_PANEL_BUILD_ID")));

/// Parses the build script's 32 hex digits at compile time; anything else fails the build.
const fn parse_hex(hex: &str) -> [u8; 16] {
    const fn digit(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            _ => panic!("SKARN_PANEL_BUILD_ID is not lower-case hex"),
        }
    }
    let bytes = hex.as_bytes();
    assert!(bytes.len() == 32, "SKARN_PANEL_BUILD_ID is not 32 hex digits");
    let mut out = [0u8; 16];
    let mut i = 0;
    while i < 16 {
        out[i] = digit(bytes[2 * i]) << 4 | digit(bytes[2 * i + 1]);
        i += 1;
    }
    out
}

#[cfg(test)]
#[path = "../build/build_id.rs"]
mod build_id;

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn build_id_is_the_build_scripts_hash_of_this_crate() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let id = build_id::compute(env!("CARGO_PKG_VERSION"), &src).unwrap();
        assert_eq!(BUILD_ID, BuildId(id));
        assert_eq!(BUILD_ID.hex(), env!("SKARN_PANEL_BUILD_ID"));
    }

    /// 01 §14.2: the id changes when a file under `src/` changes, is added or is renamed, and
    /// with the version; it does not depend on where the tree is.
    #[test]
    fn build_id_follows_every_file_under_src() {
        let make = |root: &std::path::Path| {
            fs::create_dir_all(root.join("src/sub")).unwrap();
            fs::write(root.join("src/lib.rs"), "pub mod a;").unwrap();
            fs::write(root.join("src/a.rs"), "pub const X: u8 = 1;").unwrap();
            fs::write(root.join("src/sub/b.rs"), "// b").unwrap();
            root.join("src")
        };
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let (src, other) = (make(one.path()), make(two.path()));
        let base = build_id::compute("0.1.0", &src).unwrap();
        assert_eq!(
            base,
            build_id::compute("0.1.0", &other).unwrap(),
            "the location is not hashed"
        );
        assert_eq!(
            base,
            build_id::compute("0.1.0", &src).unwrap(),
            "the hash is deterministic"
        );
        assert_ne!(base, build_id::compute("0.1.1", &src).unwrap(), "the version is hashed");

        fs::write(src.join("sub/b.rs"), "// b, edited").unwrap();
        let edited = build_id::compute("0.1.0", &src).unwrap();
        assert_ne!(base, edited, "an edit in a subdirectory changes the id");

        fs::write(src.join("c.rs"), "").unwrap();
        let added = build_id::compute("0.1.0", &src).unwrap();
        assert_ne!(edited, added, "a new, empty file changes the id");

        fs::rename(src.join("c.rs"), src.join("d.rs")).unwrap();
        assert_ne!(
            added,
            build_id::compute("0.1.0", &src).unwrap(),
            "a rename changes the id"
        );
    }

    #[test]
    fn build_id_hex_round_trips() {
        let id = BuildId([0x3f, 0, 0xa9, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0xff]);
        assert_eq!(id.hex(), "3f00a90102030405060708090a0b0cff");
        assert_eq!(BuildId(parse_hex(&id.hex())), id);
        assert_eq!(format!("{id:?}"), format!("BuildId({})", id.hex()));
    }
}
