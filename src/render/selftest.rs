//! `skarn --test-renderer`: exercises the renderer without KMS.
//!
//! Allocates a GBM buffer on a render node, imports it as a render target, draws a
//! clear + solid rect + textured quad, waits on the exported sync_file, reads the
//! pixels back through `ExportMem` and checks them. Exits non-zero on mismatch.

/// Runs the self test. `node` is a DRM node path (defaults to the first render node).
pub fn run(node: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let _ = node;
    todo!("renderer self test")
}
