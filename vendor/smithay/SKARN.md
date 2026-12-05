# Vendored Smithay

Skarn builds against this copy of [Smithay](https://github.com/Smithay/smithay) (MIT, see
`LICENSE.txt`), taken from git main at `cf43a02acd6b5863909665c67f289f6f3478823a` (2026-10-08, after
0.7.0). Only the crate itself is here: `src/`, `build.rs` and the two `test_gbm_*.c` probes it
compiles, the manifest, the licence, the README and the changelog. Anvil, smallvil, the examples,
the benches and the test clients are left out.

Every change Skarn made is marked in place: `// SKARN PATCH:` in Rust, `# SKARN PATCH:` in the
manifest. `grep -rn "SKARN PATCH" vendor/smithay` lists them all; nothing else differs from
upstream.

## The patches

| Where | What | Why |
|---|---|---|
| `Cargo.toml` | No `[workspace]`, `[dev-dependencies]`, `[[example]]`, `[[bench]]` or profile | The crate is a path dependency excluded from Skarn's workspace; the parts they name are not vendored. |
| `src/utils/geometry.rs`, `Rectangle::subtract_rects_many_in_place` | A rect that overlaps swaps places with the last unchecked one before it is removed, so the unchecked rects stay together ahead of the pieces | Upstream 049a272a (`swap_remove` instead of `remove`) let a piece take an unchecked rect's turn, so that rect was never subtracted from: `OutputDamageTracker` over-damaged outputs (an idle repaint redrew part of the screen). Regression test `subtract_rects_many_checks_every_rect`. Not reported upstream yet. |
| `src/xwayland/xwm/mod.rs`, `X11Wm::new_selection` | The connection is flushed after the selection owner changes | Left in the buffer, the ownership waited for some later flush, and meanwhile the X server sent requests for the selection to the X client that owned it before (e2e CL-4 listed that client's targets). |
| `src/xwayland/xwm/mod.rs` (`PropertyNotify`), `src/xwayland/xwm/selection.rs` (`write_selection_callback`) | An incoming INCR piece is read without deleting it and deleted once written (flushed); the empty last piece is deleted by the XWM | Deleting on reading and again after writing asked the owner for two pieces per piece: one could be deleted unread, and the event of a piece already read then found the property empty and ended the transfer (e2e CL-5 got 64 KiB of 600). |
| `src/backend/drm/surface/atomic.rs`, `AtomicDrmSurface::use_vrr` | When `vrr_supported` says no connector needs a modeset, the new value goes into the next frame's commit untested (the rest of upstream's `use_vrr` is `use_vrr_tested`) | The test committed a full-size XRGB8888 dumb buffer on the primary plane; on an RTX 5090 (4K@240 DisplayPort with DSC, FP16 HDR swapchain) the flip after a switch now and then stayed in flight for 5 s and the GPU was lost. KWin, which sets `VRR_ENABLED` in its frame commits without such a test, switches fine on the same machine. |
| `src/backend/drm/compositor/mod.rs`, `compositor/vrr.rs` | Track the last successfully submitted VRR value separately; force a full plane update for a VRR change even without damage. On NVIDIA, wait for the transition's per-plane sync points and clear its in-fences before both `submit` and `commit_frame`; keep the transition pending after an error. | The previous patch still lost the device on 2026-10-11: the VRR-off render was empty, and the next actual flip triggered GSP Xid 120. The installed KWin 6.7.5 checks buffer readiness and omits NVIDIA in-fences. The missing idle commit is fixed, but the 2026-10-13 HDR reproduction with `e53ddf0` still lost the device after a successful VRR-off submission. The synchronization workaround is insufficient; see `docs/ARCHITECTURE.md` in the Skarn root for the evidence and next comparisons. Ordinary frames retain asynchronous in-fences. |
| `src/wayland/input_method/input_method_keyboard_grab.rs` (`destroyed`), `input_method_handle.rs` (`GrabKeyboard`, `restore_keyboard_grab`) | An input method's keyboard grab is set only on a keyboard nothing else has grabbed, and its end unsets only itself; `InputMethodHandle::restore_keyboard_grab` sets it again on a free keyboard | Upstream replaces whatever grab holds the keyboard when the input method asks, and unsets whatever grab holds it when the input method lets go: a menu's grab or the compositor's own (the lock screen's dialogs) was lost to an input method that grabs on every text field. Skarn hands the keyboard back when it is free (`src/ime.rs`). |
| `src/backend/drm/surface/atomic.rs`, `legacy.rs`, `surface/mod.rs` (`page_flip_tearing`), `src/backend/drm/compositor/mod.rs` (`DrmCompositor::use_tearing`, `tore`, `tearing_refused`, `FrameState::page_flip_tearing`), `compositor/tearing.rs` | A page flip that does not wait for the vertical blank (`DRM_MODE_PAGE_FLIP_ASYNC`). When asked to (`use_tearing`), `submit` tries one for a frame that changes nothing but the primary plane's buffer, with that plane alone in the request, and presents the frame as usual when the kernel refuses; after three refusals in a row it tries none until asked anew | Upstream has no tearing. The kernel takes an asynchronous atomic flip only for a new buffer on the primary plane (Linux 6.8), so the decision is per frame and needs the frame's plane states. Never asked for unless an output is opted in (`[outputs] tearing`, off by default; `src/tearing.rs`): with it off `submit` is upstream's. Unit tests in `compositor/tearing.rs`; no frame has torn on hardware yet. |
| `src/wayland/drm_lease/mod.rs`, `DrmLeaseState::add_connector` | A connector announced to a lease device that is already bound gets its own `done` after its properties | Upstream sends it where a device is bound and where connectors come back after a lease or a suspend (`send_info`), and not here: a client that takes a connector's properties on `done`, as the protocol says to, never saw a headset that was plugged in while it ran. Test `backend::lease_tests` in Skarn. |

None of the patches is reported upstream yet.

## Running Smithay's tests

The crate is not a workspace member, so `cargo test --workspace` does not cover it:

```
cargo test --manifest-path vendor/smithay/Cargo.toml --target-dir target/smithay \
    --lib --no-default-features --features wayland_frontend utils::geometry

cargo test --manifest-path vendor/smithay/Cargo.toml --target-dir target/smithay \
    --lib --no-default-features --features backend_drm,backend_gbm,wayland_frontend \
    backend::drm::compositor
```

## Updating

1. Export the new revision over this directory (`git archive <rev> src build.rs Cargo.toml
   LICENSE.txt README.md CHANGELOG.md test_gbm_*.c`), after noting the patches above.
2. Re-apply each `SKARN PATCH` that upstream has not fixed, with its comment, and drop the rest
   from the table.
3. Update the revision here and in Skarn's `Cargo.toml`, then run the full verification (workspace
   tests, clippy, the GPU tests with `--ignored`, `make e2e`).
