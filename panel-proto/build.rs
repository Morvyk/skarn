//! Computes `BUILD_ID` (01 §3.4): Skarn and both helpers link this crate, so a helper built from
//! another tree (another version, another message type, another limit, another `PROTO_REVISION`)
//! has another id and the handshake refuses it.

#[path = "build/build_id.rs"]
mod build_id;

use std::path::Path;

fn main() {
    let src = Path::new("src");
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let id = build_id::compute(&version, src).expect("hash the sources of skarn-panel-proto");
    println!("cargo:rustc-env=SKARN_PANEL_BUILD_ID={}", build_id::hex(&id));
    // A directory is scanned as a whole: any file added, removed or edited beneath it reruns this.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=build/build_id.rs");
    println!("cargo:rerun-if-changed=build.rs");
}
