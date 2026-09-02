# 07 — NVIDIA (open kernel module 610.57.04) + KMS + custom Vulkan renderer: research report for skarn

Scope: running a smithay 0.7.0 KMS-only compositor with a custom ash/Vulkan renderer on an RTX 5090 (GB202) with the
NVIDIA open kernel module 610.57.04, prioritising direct scanout / zero-copy and explicit sync.
Research date: 2026-09-02.

## 0. Method and sources

Local sources read (exact checkouts):

| Tree | Location | Revision |
|---|---|---|
| smithay 0.7.0 | `scratchpad/smithay-0.7` | `Cargo.toml` version = "0.7.0" |
| NVIDIA open-gpu-kernel-modules | `scratchpad/ext/open-gpu-kernel-modules` (sparse: `kernel-open/nvidia-drm`, `kernel-open/nvidia-modeset`, `src/nvidia-modeset`) | `version.mk`: `NVIDIA_VERSION = 610.57.04` (exact target driver) |
| niri | `scratchpad/ext/niri` | dd75865f, 2026-08-21 |
| cosmic-comp | `scratchpad/ext/cosmic-comp` | 9059873c, 2026-09-02 |
| wlroots | `scratchpad/ext/wlroots` | c686329b, 2026-09-01 |
| aquamarine (Hyprland backend) | `scratchpad/ext/aquamarine` | 4ea16335, 2026-08-31 |

Web sources are cited inline with URL and date. Where a claim comes from the 610.57.04 kernel-module source it is
marked "(610.57 src)" with file:line; that is the authoritative statement of what the *target* driver does.

Key correction up front: NVIDIA's shipped README (`.../610.57.04/README/kms.html`) still says "The NVIDIA DRM KMS
implementation does not yet register an overlay plane" and "Buffer allocation and submission to DRM KMS using gbm is
not currently supported". Both statements are stale relative to the 610.57.04 source: nvidia-drm creates one
`DRM_PLANE_TYPE_OVERLAY` plane per CRTC (see 1.3), and GBM scanout allocation is how every shipping Wayland compositor
(niri, cosmic-comp, sway, Hyprland, KWin, mutter) drives nvidia-drm today.

---

## 1. NVIDIA requirements for a KMS compositor

### 1.1 Kernel module parameters (610.57 src)

`kernel-open/nvidia-drm/nvidia-drm-linux.c:32-53` and `nvidia-drm-os-interface.c:45-48`:

| Module / param | Default in 610.57.04 | Effect |
|---|---|---|
| `nvidia_drm.modeset` | `true` (`nv_drm_modeset_module_param = true`) | Without it `DRIVER_MODESET \| DRIVER_ATOMIC` are never added (`nvidia-drm-drv.c:1998-2004`) -> no KMS at all. Default flipped to on in the 595 series ("nvidia-drm's modeset=1 parameter is now set by default", NVIDIA forum "Wayland support for the 595 release series", Apr 2026; Arch packages set it from 560.35.03-5). Still pass `nvidia_drm.modeset=1` explicitly. |
| `nvidia_drm.fbdev` | `true` | Registers a DRM fbdev console and grabs NVKMS modeset ownership at probe (`nvidia-drm-drv.c:770-778`). Needs a kernel where `NV_DRM_FBDEV_AVAILABLE` is defined (was broken on 6.13-rc1, open-gpu-kernel-modules #749, 2024-12). Harmless for a compositor; gives you a VT console. |
| `nvidia_drm.vblank` | `false` | Gates `drm_crtc_vblank_on/off/get` in the atomic path (`nvidia-drm-modeset.c:446-508`). With the default `false`, page-flip *events* still arrive (they come from NVKMS hardware flip events), but DRM vblank sequence counters are not maintained: `drmCrtcGetSequence` returns 0. aquamarine special-cases this (`DRM.cpp:1490`, `:3005` — "NVIDIA && seq == 0" -> drop the HW-clock presentation flag / skip vblank-based timing). cosmic-comp likewise disables its latency optimisation for vendor 0x10de because "Nvidia returns `page_flip`/`commit` early" (`surface/timings.rs:379`). |
| `nvidia_drm.color_pipeline` | `true` (0444) | Exposes the upstream per-plane `COLOR_PIPELINE` property (kernel >= 6.19 API) instead of NVIDIA's vendor color props (`nvidia-drm-crtc.c:2877`, `nvidia-drm-color-pipeline.c:520-586`). NVIDIA warns some compositors blank-screen on non-bypassable colorops; set `=0` if that happens (9to5linux, NVIDIA 610 series, 2026-05). |
| `nvidia_modeset.enable_overlay_layers` | `true` (`nvidia-modeset-linux.c:90-91`) | If false, nvkms assigns only one window per head -> no overlay planes (`src/nvidia-modeset/src/nvkms-rm.c:1138-1140`). |
| `nvidia_modeset.conceal_vrr_caps` | `false` | Hides `vrr_capable` (README: driver "forces all VRR capable displays into VRR mode by default"). |
| `nvidia_modeset.disable_vrr_memclk_switch`, `opportunistic_display_sync`, `hdmi_deepcolor`, `disable_hdmi_frl`, `force_frl_rate` | see `nvidia-modeset-linux.c:73-116` | Tuning knobs; not needed. |

Required kernel config: `CONFIG_DRM`, `CONFIG_DRM_KMS_HELPER` (README kms.html). Prefer a kernel >= 6.6 for
`DRM_IOCTL_SYNCOBJ_EVENTFD` (see 2.1) and >= 6.19 for `COLOR_PIPELINE`.

Userspace: `libnvidia-egl-wayland` is only needed for EGL clients; a Vulkan-only compositor needs `nvidia-drm_gbm.so`
(the GBM backend shipped with the driver) for `gbm_create_device()` on the nvidia render node.

### 1.2 Atomic modesetting, async flips, master handling

- `driver_features = DRIVER_PRIME | DRIVER_SYNCOBJ | DRIVER_SYNCOBJ_TIMELINE | DRIVER_GEM | DRIVER_RENDER`, plus
  `DRIVER_MODESET | DRIVER_ATOMIC` when `modeset=1` (`nvidia-drm-drv.c:1897-1904`, `:2004`). Atomic is the only path
  NVIDIA tests for Wayland (README: "Atomic Modeset ... used for display of non-X11 based desktop environments").
- `mode_config.async_page_flip = true` on kernels with `crtc_state->async_flip` (`nvidia-drm-drv.c:408-412`).
  An async flip is honoured only for the *primary* plane and maps to NVKMS `minPresentInterval = 0; tearing = TRUE`
  (`nvidia-drm-crtc.c:1558-1568`, `:1675-1685`). smithay 0.7 has no async-flip API (PR #1948 "async page flip v2" is
  still open, 2026-02-28).
- `allow_fb_modifiers = true`; `nv_drm_plane_format_mod_supported()` returns `true` for every (format, modifier)
  pair (`nvidia-drm-crtc.c:1694-1699`) — the plane's `IN_FORMATS` blob is the only real filter.
- `cursor_width/height = maxCursorSizeInPixels` from NVKMS caps (`nvidia-drm-drv.c:397-398`; 256 on desktop GPUs).
- Master/auth quirk: nvidia-drm marks every client as authenticated, so `drmDropMaster` on an fd that never held
  master fails with `EINVAL`; smithay handles this in 0.7-era fixes #1977 (2026-03-27) and #2057 (2026-06-09)
  ("drm: check for EINVAL when dropping master"). Verify the vendored 0.7.0 contains that check if you see EPERM/EINVAL
  floods on VT switch (smithay #2039 "propagate acquire_master_lock failure", 2026-05-23).
- Global head/bandwidth allocation: a modeset touching one connector can be rejected with EINVAL when the other heads
  stay pinned; aquamarine restates every enabled head's mode in the same atomic request as a workaround
  (`impl/Atomic.cpp:71-95`, "Drivers that allocate display bandwidth or head resources globally (nvidia, and i915
  ...) can reject a modeset that touches a single connector"). smithay 0.7 commits per `DrmSurface` (one CRTC per
  atomic request), so a 4K@240 + other heads configuration may need all outputs re-modeset together; niri's
  `force-disable-connectors-on-resume` and its "invalid modifier attempt" fallback exist for the same class of problem.

### 1.3 Planes: primary, cursor, and (yes) overlay

`nv_drm_enumerate_crtcs_and_planes()` (`nvidia-drm-crtc.c:3281-3370`, 610.57 src):

- For each head with `numLayers > NVKMS_KAPI_LAYER_PRIMARY_IDX`: create a PRIMARY plane (layer 0), a CURSOR plane,
  the CRTC, then **one OVERLAY plane per additional layer** (`for (layer = 0; layer < numLayers; layer++) { if
  (layer == PRIMARY) continue; ... DRM_PLANE_TYPE_OVERLAY ...}`), with `possible_crtcs = 1 << head` (overlay planes
  are pinned to their CRTC; `nvidia-drm-crtc.c:3066-3068`).
- Layer count per head comes from NVKMS window->head assignment: with "fully flexible" window mapping (all
  nvdisplay-class GPUs, Volta+) "assign WINDOWs (2N) and (2N + 1) to HEAD N" (`nvkms-rm.c:977-985`, `:1129-1134`),
  unless `enable_overlay_layers=0`, in which case only the first window per head is kept (`nvkms-rm.c:1138`). So on an
  RTX 5090 you get exactly **1 primary + 1 cursor + 1 overlay plane per CRTC**.
- Plane properties installed: `IN_FORMATS` (from `nv_dev->modifiers`, see 3.1; cursor gets `{LINEAR}` only —
  `nvidia-drm-crtc.c:2998-3001`, `:3070-3071`), `COLOR_ENCODING`/`COLOR_RANGE` (BT601/709/2020, full/limited;
  `:3078-3087`, added in 575 per GamingOnLinux 575.57.08 notes 2025-05), `alpha` + `pixel blend mode` from the
  layer's valid composition modes (`__nv_drm_plane_create_alpha_blending_properties`), `rotation` (from
  `validRRTransforms`; cursor gets none), vendor `NV_DRM_OUT_FENCE_PTR` (`nvidia-drm-drv.c:547-549`, `crtc.c:2792`),
  vendor colour props (`NV_INPUT_COLORSPACE`, degamma/TMO LUTs, ...) and `COLOR_PIPELINE` on kernel >= 6.19. I found no
  `zpos` property in the 610.57 source; smithay sorts overlays by `zpos.unwrap_or_default()` so ordering is trivially
  stable with one overlay plane.
- "Primary planes should always use OPAQUE mode, while overlay and cursor planes prefer PREMULT_ALPHA"
  (`nvidia-drm-crtc.c:3021-3032`): the primary plane's default blend is opaque — alpha in an XRGB/ARGB primary
  framebuffer is ignored, which is what you want.
- `COLOR_RANGE` on RGB planes is a no-op in the driver (NVIDIA engineer J. Cherry, open-gpu-kernel-modules discussion
  #1105, 2026-04-17); aquamarine still forces `Full_YCbCr` on NVIDIA for AUTO (`impl/Atomic.cpp:205-208`).

Compositor experience with NVIDIA overlay planes (all 2025-2026):

- cosmic-comp: `// QUIRK: Using an overlay plane on a nvidia card breaks the display controller (wtf...)` -> it empties
  `planes.overlay` before constructing `DrmCompositor` when the driver name contains "nvidia"
  (`src/backend/kms/mod.rs:1064-1072`). It also strips `ALLOW_OVERLAY_PLANE_SCANOUT` during fullscreen/animations
  everywhere (`surface/mod.rs:1053-1056`).
- niri: overlay planes are opt-in (`debug { enable-overlay-planes }`) because they "cause weird performance issues on
  my system" (`src/backend/tty.rs:1909-1922`).
- KWin 6.5 overlay offload stays disabled by default because of "slow atomic tests on AMD as well as display freezes
  on some AMD and NVidia GPUs" (Xaver Hugl, 2025-10-23, zamundaaa.github.io/wayland/2025/10/23/more-kms-offloading.html).

Cursor plane specifics:

- Accepts only `DRM_FORMAT_MOD_LINEAR` (see above) and only the NVKMS cursor formats (ARGB8888 class). Cursor planes
  are excluded from `IN_FENCE_FD` conversion (`nvidia-drm-modeset.c:204-207`) — never attach a fence to the cursor
  plane; smithay never does (cursor buffers are CPU-written).
- NVIDIA GPUs cannot *render* to LINEAR (EGL marks LINEAR "external only"; KWin MR !4649 "Enable HW cursors on Nvidia
  GPUs", 2023-11-15; aquamarine `GBM.cpp:156` "FIXME: Nvidia cannot render to linear buffers"; Hyprland #8390
  2024-11). The working approach, used by KWin, aquamarine and smithay, is CPU-rendering the cursor into a linear
  buffer. smithay 0.7 does exactly that: `GbmAllocator::new(gbm, GbmBufferFlags::CURSOR | GbmBufferFlags::WRITE)`
  (`compositor/mod.rs:1228-1229`), `create_buffer(..., Argb8888, &[DrmModifier::Linear])` (`:3207-3212`), then
  `bo.write()`/`bo.map_mut()` memcpy (`:4212-4226`), with an optional pixman path for non-trivial cursors.
- Failure mode seen on NVIDIA: `map_mut` -> `ENOMEM` ("[nvidia-drm] Failed to map NvKmsKapiMemory") after a client
  leaks VRAM; cosmic-comp panicked "Lost track of cursor device: Os { code: 12 }" (cosmic-epoch #1897, 565.77,
  2025-05-10). smithay PR #2033 (2026-05-14, still open as of this report) makes the compositor fall back to the primary
  plane for that frame instead of panicking. Skarn should wrap cursor-plane failures the same way.
- Dumb buffers (`nv_drm_dumb_create`, `nvidia-drm-gem-nvkms-memory.c:464-483`): pitch rounded to
  `nv_dev->pitchAlignment`, pitch layout, allocated in video memory when the GPU has VRAM; mmap goes through
  write-combined mapping (`nv_drm_write_combine_flush()` in the commit path, `nvidia-drm-modeset.c:497-505`).

### 1.4 VRR

- Connector `vrr_capable` is attached and set from NVKMS detection (`nvidia-drm-connector.c:175-177`), CRTC
  `VRR_ENABLED` is honoured (`req_config->modeSetConfig.vrrEnabled = crtc_state->vrr_enabled`,
  `nvidia-drm-crtc.c:2667-2668`).
- Timeline: VRR on Wayland since 560 (Ampere+ ... "VRR support for Wayland on pre-Volta GPUs" was the 560 addition;
  9to5linux 2024-07/08), multi-monitor VRR since 570.86.16 beta (UbuntuHandbook 2025-02). README caveat: driver forces
  VRR-capable panels into VRR mode by default; `conceal_vrr_caps` exists to stop that.
- 2026 status: "variable refresh rate on Wayland remains a persistent friction point, with reports of VRR being
  negatively impacted by early R610 builds" (9to5linux NVIDIA 610 coverage, 2026-05). niri #4412 (2026-08-09): VRR env
  vars must be in `/etc/environment`, i.e. affect the NVIDIA userspace, not the compositor.
- smithay 0.7 sets `VRR_ENABLED` through `DrmSurface::use_vrr()`; cosmic-comp only enables VRR for fullscreen content
  and uses `FrameFlags::SKIP_CURSOR_ONLY_UPDATES` while VRR is active (`surface/mod.rs:1079-1083`); niri has the same
  behind `skip-cursor-only-updates-during-vrr`. Adopt the same (cursor-only commits at VRR reset the refresh timer).

### 1.5 HDR / colorspace connector properties

610.57 src, `nvidia-drm-connector.c`:

- `HDR_OUTPUT_METADATA` and `Colorspace` are attached when the kernel has
  `drm_connector_attach_hdr_output_metadata_property` (kernel >= 5.14) — everything is under
  `#if defined(NV_DRM_CONNECTOR_ATTACH_HDR_OUTPUT_METADATA_PROPERTY_PRESENT)`.
- Supported colorspaces advertised: `BT2020_RGB | BT2020_YCC` (`:494-498`); the atomic check maps DEFAULT -> default,
  BT601_YCC/BT709_YCC -> BT601/BT709, BT2020_RGB/BT2020_YCC -> `NVKMS_OUTPUT_COLORIMETRY_BT2100` ("Ignore RGB/YCC"),
  anything else -> `-EINVAL` "Unsupported color space" (`:600-628`). A non-empty `HDR_OUTPUT_METADATA` blob turns on the
  HDR InfoFrame (`:555-570`). No `max_bpc` property is created by 610.57 (grep of nvidia-drm-connector.c).
- Field reports (NVIDIA forum "HDR_OUTPUT_METADATA not exposed in drm_info", 2026-03-21..04-22): the properties are
  present on real HDMI/DP links (Colorspace enum shows Default/BT2020_RGB/BT2020_YCC); virtual/EDID-forced connectors
  lack them; metadata reads back as zeros until the compositor commits a blob.
- Plane-level HDR/colour: vendor props (input colorspace, degamma/TMO/CSC, ICtCp) or upstream `COLOR_PIPELINE`
  (610.43.02+, kernel 6.19+; Phoronix 2026-05-26; vendor props and COLOR_PIPELINE are mutually exclusive per commit,
  `nvidia-drm-color-pipeline.c:575-586`). Vulkan side: `VK_EXT_hdr_metadata` since 580.94.11 (Arch wiki HDR).
- smithay 0.7 has no colour-management/HDR plane or connector helpers beyond raw property access via
  `DrmSurface`/`drm-rs`; skarn must set `Colorspace`/`HDR_OUTPUT_METADATA` itself (they are connector props, so use
  the atomic request that owns the connector).

---

## 2. Explicit sync on NVIDIA

### 2.1 What the 610.57.04 kernel module actually provides

| Mechanism | Status (610.57 src / kernel) | Notes for skarn |
|---|---|---|
| DRM syncobj (binary + timeline) | `DRIVER_SYNCOBJ \| DRIVER_SYNCOBJ_TIMELINE` (`nvidia-drm-drv.c:1901-1902`) -> `DRM_CAP_SYNCOBJ_TIMELINE == 1`. | This is core DRM code, not NVIDIA's; nvidia-drm just opts in. wlroots (`backend/drm/drm.c:126`) and aquamarine (`DRM.cpp:741`) gate explicit sync on this cap. |
| `DRM_IOCTL_SYNCOBJ_EVENTFD` | Core DRM since Linux 6.6-rc1 (Simon Ser; lists.openwall.net drm-for-6.6 pull, 2023-08-30). Works on any `DRIVER_SYNCOBJ` driver, i.e. nvidia-drm. | smithay's `supports_syncobj_eventfd()` (`src/wayland/drm_syncobj/mod.rs:69-76`) probes exactly this ioctl (expects `ENOENT` for a bogus handle rather than `ENOTTY`). cosmic-comp calls it before creating `DrmSyncobjState` (`kms/mod.rs:586-590`, `device.rs:461`). On kernel >= 6.6 + 610.57 this returns true. |
| `IN_FENCE_FD` (plane) | Core DRM creates the property for atomic drivers; nvidia-drm converts `plane_state->fence` into NVKMS display-semaphore pre-waits (`__nv_drm_convert_in_fences`, `nvidia-drm-modeset.c:181-260`; Tegra syncpts on Tegra). Cursor planes skipped. `-EINVAL` if syncpts and semaphores are mixed. | Bug: 550.x returned `EPERM` for any commit with `IN_FENCE_FD` (open-gpu-kernel-modules #622, 550.40.59, "Fixed, in test"). Fixed in 560 ("DRM-KMS explicit synchronization via the IN_FENCE_FD property", Phoronix/9to5linux 560 beta 2024-07). smithay 0.7 encodes the cut-off: `supports_fencing = !legacy && DRM_CAP_SYNCOBJ && plane has IN_FENCE_FD && !(is_nvidia && nvidia_drm_version() < (560,35,3))` (`compositor/mod.rs:1181-1204`, `:1364-1387`; version read from `/sys/module/nvidia_drm/version`, `:4405-4412`). On 610.57 fencing is therefore *enabled* by smithay. |
| `OUT_FENCE_PTR` (CRTC) | Core DRM (`drm_atomic_helper` creates the out-fence from the flip completion). aquamarine requires `crtc OUT_FENCE_PTR && primary IN_FENCE_FD && SYNCOBJ_TIMELINE` for "explicit supported" (`DRM.cpp:1990`). | smithay 0.7 does not use OUT_FENCE_PTR; it uses the page-flip event + buffer refcounts for release. |
| Vendor `NV_DRM_OUT_FENCE_PTR` plane property, `NVIDIA_SEMSURF_FENCE_*`, `NVIDIA_PRIME_FENCE_CONTEXT_CREATE`, `NVIDIA_GEM_PRIME_FENCE_ATTACH` ioctls | Present (`nvidia-drm-drv.c:1823-1841`); used by NVIDIA's own userspace to attach fences to GEM reservation objects (`__nv_drm_gem_attach_fence`, `nvidia-drm-fence.c:492-512`). | Do not use; documented only in the driver headers. |
| Implicit sync (`dma_resv`) on nvidia GEM/dma-bufs | GEM objects carry a `dma_resv`; `drm_gem_prime_export` shares it with the exported dma-buf. Atomic commit runs `drm_atomic_helper_prepare_planes`, which on NVIDIA "populate[s] the plane state's dma fence pointers with any implicit sync fences attached to the GEM objects ..., prefering explicit sync fences when appropriate" (`nvidia-drm-modeset.c:417-430`). | So *KMS* waits on resv fences if anything ever attached them. The problem is userspace: "The proprietary NVidia driver doesn't support implicit sync at all" (X. Hugl, 2024-04-05) — NVIDIA's EGL/Vulkan neither waits on nor (reliably) attaches resv fences for ordinary submissions. Treat client dma-bufs as fence-less unless the client used linux-drm-syncobj-v1. |
| `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE` | Core dma-buf ioctls, both in Linux 6.0 (kernelnewbies Linux_6.0 §1.9). They act on `dmabuf->resv`, so they *succeed* on nvidia dma-bufs (there is no per-driver hook). freebsd/drm-kmod #278 (2024-01-13) lists them as what "Affects performance of Vulkan-based compositors (e.g. WLR_RENDERER=vulkan sway) and Xwayland on nvidia-drm" — i.e. on Linux they are relied upon. | Useful for: (a) importing your Vulkan render-done sync_file into the *swapchain buffer's* resv so a non-Vulkan consumer (screencopy via GBM/EGL client, PipeWire) or KMS sees it; (b) exporting fences from buffers produced by drivers that do implicit sync (an Intel/AMD iGPU in a hybrid box). On a pure-NVIDIA client buffer EXPORT will typically return an already-signalled/empty fence — never rely on it for correctness. |

Driver-level explicit-sync bugs still open in 2026 (all on the target GPU class):

- RTX 5090 (GB202), 590.48.01 and 610.43.03: "Failed to register auto-value-update on pre-wait value for sync FD
  semaphore surface" followed by "Flip event timeout on head N" under GPU load and across suspend/resume with a
  session-lock client alive; NVIDIA bug 5981743 filed 2026-03-15, unresolved as of 2026-07 (NVIDIA forum thread
  361846). This is the semaphore-surface path that `IN_FENCE_FD` conversion uses.
- open-gpu-kernel-modules #1331 (2026-09-01): slab leak of `NvKmsKapiSemaphoreSurfaceCallback` (~3600 64-byte
  objects/s) under Wayland explicit sync on 595.84 and 610.43.02 — the system becomes unusable in ~2 days. Same code
  path (`nvidia-drm-fence.c` semaphore-surface waiters). Keep `IN_FENCE_FD` usage to one fence per commit and monitor
  `slabtop`.
- Hyprland #7230 (2024-08): screen freezes with explicit sync on 560.31.02 — fixed by later 560/565 drivers; the same
  class of bug led Hyprland to add `render:explicit_sync` toggle. Keep a runtime kill-switch for `IN_FENCE_FD`.
- Buffer-reuse flicker (smithay #1862, niri #2597, cosmic #2352 — 2025): "Flickering in bottom right of screen with
  NVIDIA GPUs and high refresh rates", "Gnome and hyprland work fine". PR #2151 (2026-09-02) adds a 3-buffer
  rotation option because "The nvidia driver appears to keep reading the buffer for a short while" after the flip
  event; a maintainer calls it a workaround for missing guarantees around flip completion. Practical reading: on
  NVIDIA, do not re-render into the buffer that was *just* released by a page-flip event; use >= 3 swapchain slots
  and prefer the least-recently-presented free slot, or wait on the `OUT_FENCE_PTR` fence before reuse.

### 2.2 What compositors do today

| Compositor | Client sync | KMS sync | NVIDIA-specific behaviour |
|---|---|---|---|
| smithay 0.7 / cosmic-comp | `linux-drm-syncobj-v1` via `DrmSyncobjState` when `supports_syncobj_eventfd`; acquire point becomes a calloop `DrmSyncPointBlocker` (eventfd) so the commit is only applied after the GPU work is done; release point signalled when all `Buffer` refs drop (`drm_syncobj/mod.rs:13-14`, `:267-275`). | `IN_FENCE_FD` carries the *renderer's* fence for the composited primary buffer (`build_planes`, `compositor/mod.rs:772-774`: `sync.export()` -> sync_file). For a directly scanned-out client buffer with an acquire point, `ScanoutBuffer::acquire_point` returns `SyncPoint::signaled()` + the pre-made signalled fence (`:225-236`) because the blocker already waited. | Fencing disabled for nvidia < 560.35.3 (see 2.1); cosmic-comp drops overlay planes and disables latency scheduling on vendor 0x10de. |
| niri (2026-08 HEAD) | **No `linux-drm-syncobj-v1`** (grep of `src/` finds no syncobj usage; issue #785 open since 2024-11). | Relies on smithay fencing; when `RenderFrameResult::needs_sync()` (`frame_result.rs:59-66`: `!supports_fencing \|\| !sync.is_exportable()`) or `debug.wait-for-frame-completion-before-queueing`, it CPU-waits on the GLES fence before `queue_frame` (`tty.rs:1945-1957`). | 10-bit format list ordered for NVIDIA cross-GPU copies (`tty.rs:73-76`); `disable-10bit-output`; hybrid NVIDIA DP-MST corruption unless waiting for completion (#4492, 2026-08-28). |
| wlroots (sway) | `wlr_linux_drm_syncobj_v1`; Vulkan renderer waits/signals timelines directly (`render/vulkan/renderer.c:1150-1175`, `vulkan_sync_render_pass_release`: `vkGetSemaphoreFdKHR(SYNC_FD)` -> `wlr_drm_syncobj_timeline_import_sync_file`). | `IN_FENCE_FD` from `wlr_drm_syncobj_timeline_export_sync_file(wait_timeline)` (`backend/drm/atomic.c:367-368`); release timelines signalled on flip completion (`drm.c:371-380`). | No "nvidia" string anywhere in `render/` or `backend/drm/`. Implicit-sync interop only if dmabuf sync_file ioctls + sync_fd semaphores work, otherwise it blocks with `poll()` on the dma-buf fd (`renderer.c:1085-1102`). |
| Hyprland / aquamarine | `linux-drm-syncobj-v1` (explicit sync always on since 0.42, `render:explicit_sync` to disable; eventfd-based waits since PR #9437, 2025). | `IN_FENCE_FD` when `supportsExplicit` (timeline cap + OUT_FENCE_PTR + IN_FENCE_FD); explicit in-fence replaced by the blit fence in multi-GPU (`DRM.cpp:2666-2678`). | Driver detected by name `"nvidia-drm"`; seq==0 handling; forces `COLOR_RANGE` Full; never makes NVIDIA swapchains linear ("nvidia would be mad", `DRM.cpp:2646`); cursor allocation falls back to `gbm_bo_create_with_modifiers` *without* usage flags for NVIDIA (`GBM.cpp:182-185`). |

### 2.3 smithay 0.7.0 API surface you will touch (exact)

- `pub fn supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool` — `src/wayland/drm_syncobj/mod.rs:69`.
- `DrmSyncobjState::new::<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self` (`mod.rs:132`),
  `new_with_filter` (`:143`), `update_device(&mut self, DrmDeviceFd)` (`:167`), `into_global(self) -> GlobalId` (`:180`).
- `DrmSyncobjHandler::drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>` (`:79-82`; `Option` is new in 0.7,
  CHANGELOG "0.7.0 / Breaking changes").
- `DrmTimeline::new(device: &DrmDeviceFd, fd: OwnedFd) -> io::Result<Self>` (`sync_point.rs:86`),
  `query_signalled_point() -> io::Result<u64>` (`:95`).
- `DrmSyncPoint::{eventfd() -> io::Result<Arc<OwnedFd>>, signal(), wait(timeout_nsec: i64), export_sync_file() ->
  io::Result<OwnedFd>, generate_blocker() -> io::Result<(DrmSyncPointBlocker, DrmSyncPointSource)>}` (`:117-187`).
  `export_sync_file` = create binary syncobj, `syncobj_timeline_transfer(timeline, point -> binary, 0)`, `syncobj_to_fd(..,
  export_sync_file=true)` (`:154-172`) — this is the fd you hand to `IN_FENCE_FD` or import into a `VkSemaphore`
  (`VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT`, temporary import).
- `impl Fence for DrmSyncPoint` (`:190-208`): `is_signaled`, `wait`, `is_exportable() -> true`, `export() -> Option<OwnedFd>`.
- **Gap in 0.7.0:** `DrmSyncPoint.timeline`/`.point` are `pub(super)` and there is no accessor for the raw timeline
  fd; PR #2004 "drm_syncobj: expose timeline fd and point accessors ... External renderers need access to syncobj fd,
  timeline value" was merged 2026-04-19, i.e. *after* the 0.7.0 API frozen here. For a custom Vulkan renderer that
  wants to wait on the client's acquire point on the GPU (instead of the CPU-side eventfd blocker), either patch
  smithay, or use `export_sync_file()` per point (extra syncobj + ioctls per frame, but works on 0.7.0), or import the
  timeline once into Vulkan via `VK_KHR_external_semaphore_fd` with `OPAQUE_FD` handle type *from your own dup of the
  client's `wp_linux_drm_syncobj_timeline_v1` fd* (you receive it in the protocol handler before smithay wraps it —
  requires your own `Dispatch` impl, not the delegate macro).
- `DrmCompositor::render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E], clear_color: impl
  Into<Color32F>, frame_flags: FrameFlags) -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>,
  RenderFrameErrorType<A, F, R>> where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture +
  'static` (`compositor/mod.rs:1684-1695`). Your renderer's `SyncPoint`/`Fence` must be *exportable* (`Fence::export`
  returning a sync_file from `vkGetSemaphoreFdKHR`/`vkGetFenceFdKHR` with `SYNC_FD`) or `needs_sync()` becomes true and
  you must CPU-wait before `queue_frame` — on NVIDIA that costs a full frame of latency.
- `FrameFlags` bits (`compositor/mod.rs:1019-1038`): `ALLOW_PRIMARY_PLANE_SCANOUT`, `ALLOW_PRIMARY_PLANE_SCANOUT_ANY`,
  `ALLOW_OVERLAY_PLANE_SCANOUT`, `ALLOW_CURSOR_PLANE_SCANOUT`, `SKIP_CURSOR_ONLY_UPDATES`, `ALLOW_SCANOUT`, `DEFAULT`.
- Bounds on the `DrmCompositor` impl (`:1086-1096`): `A: Allocator, A::Buffer: AsDmabuf, F:
  ExportFramebuffer<A::Buffer>, G: AsFd + Clone`.

---

## 3. Vulkan dma-buf import on NVIDIA

### 3.1 Modifiers nvidia-drm advertises for scanout (610.57 src, `nvidia-drm-drv.c:815-830`)

```c
for (i = 0; i <= 5; i++) {
    nv_dev->modifiers[i] = DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0, 1, gen, kind, 5 - i);
}
nv_dev->modifiers[i++] = DRM_FORMAT_MOD_LINEAR;
nv_dev->modifiers[i++] = DRM_FORMAT_MOD_INVALID;
```
with `gen = pageKindGeneration = (genericPageKind == 0x06) ? 2 : 0` ("Fermi-Volta use generation 0, Turing+ uses
generation 2"), `kind = genericPageKind`, and `sectorLayout = 1` hard-coded ("Desktop GPUs and mobile GPUs Xavier and
later use the same sector layout", `:796-799`). Macro (`nvidia-drm-helper.h:375-381`):
`fourcc_mod_code(NVIDIA, 0x10 | (h & 0xf) | ((k & 0xff) << 12) | ((g & 0x3) << 20) | ((s & 0x1) << 22) | ((c & 0x7) << 23))`.
So the six block-linear modifiers on a Turing+/Blackwell desktop GPU are `0x0300000000606015` (h=5, 32 GOBs/block)
down to `0x0300000000606010` (h=0), plus `LINEAR` (`0x0`). The NV12 example in the 2026-05 NVIDIA forum report
(`0x300000000606014`) confirms the exact encoding on shipping drivers.

Constraints derived from `nvidia-drm-fb.c:176-192`:
- Modifier bit 4 (`0x10`) selects block-linear vs pitch; `log2GobsPerBlockY = modifier & 0xf`.
- Any modifier with the compression field `c != 0` is rejected for framebuffers: "Cannot create FB from compressible
  surface allocation". So a scanout buffer must be allocated **uncompressed** — GBM with `GBM_BO_USE_SCANOUT` does that;
  for Vulkan-allocated images pass only the `c == 0` modifiers in `VkImageDrmFormatModifierListCreateInfoEXT` (query
  the list with `VkDrmFormatModifierPropertiesListEXT` and filter `drmFormatModifier & (0x7 << 23) == 0`).
- Minimum pitch 256 bytes; `pitchAlignment` from caps applies to dumb buffers.
- Blackwell (GB20x) changes the sector layout only for 8- and 16-bpp surfaces (new `s = 2/3` values, kernel patch
  "drm: define NVIDIA DRM format modifiers for GB20x", 2025-10-30, LKML); 32-bpp keeps `s = 1`, so ARGB8888/
  ABGR2101010 modifiers are unchanged on the RTX 5090. Single-plane 8/16-bit formats (R8, RG88, NV12 planes) would need
  the new modifiers and a kernel that defines them — irrelevant for RGB scanout.

### 3.2 What NVIDIA's Vulkan exposes and how to import (reference implementation: wlroots)

wlroots requires exactly the set skarn already plans: `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`,
`VK_EXT_queue_family_foreign`, `VK_EXT_image_drm_format_modifier`, `VK_KHR_image_format_list`,
`VK_KHR_timeline_semaphore`, `VK_KHR_synchronization2`, `VK_KHR_external_semaphore(_fd)` (`render/vulkan/vulkan.c:511-537`,
`:563-598`). It has **no NVIDIA-specific code at all**, and `WLR_RENDERER=vulkan sway` on nvidia-drm is an in-use
configuration (freebsd/drm-kmod #278), so the plain-spec path works on NVIDIA.

Import recipe as wlroots does it (`render/vulkan/texture.c:590-730`), applicable both to client dma-bufs (sampled)
and to GBM-allocated swapchain buffers (colour attachment; `create_render_buffer` -> `vulkan_import_dmabuf(..., true)`,
`renderer.c:1006-1030`):

1. `vkGetPhysicalDeviceFormatProperties2` + `VkDrmFormatModifierPropertiesListEXT` to enumerate modifiers and
   `drmFormatModifierTilingFeatures`; for each candidate call `vkGetPhysicalDeviceImageFormatProperties2` with
   `VkPhysicalDeviceImageDrmFormatModifierInfoEXT` + `VkPhysicalDeviceExternalImageFormatInfo{DMA_BUF}` and the intended
   usage (`pixel_format.c:395-480`). Split the result into a render set (needs `COLOR_ATTACHMENT[_BLEND]` features) and a
   texture set (`SAMPLED_IMAGE[_FILTER_LINEAR]`); advertise the texture set to clients via `wl_drm`/dmabuf feedback and
   intersect the render set with the plane's `IN_FORMATS` for the swapchain.
2. `VkImageCreateInfo{ tiling = VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT, initialLayout = UNDEFINED }` with pNext chain
   `VkExternalMemoryImageCreateInfo{DMA_BUF}` -> `VkImageDrmFormatModifierExplicitCreateInfoEXT{ drmFormatModifier,
   pPlaneLayouts[i] = {offset, rowPitch, size = 0} }` (-> `VkImageFormatListCreateInfo` for UNORM/sRGB views).
   `VK_IMAGE_CREATE_DISJOINT_BIT` only when the planes come from different fds.
3. `vkGetMemoryFdPropertiesKHR(DMA_BUF, fd)` -> `memoryTypeBits`, AND it with `vkGetImageMemoryRequirements2`.
4. **dup the fd** (`fcntl(F_DUPFD_CLOEXEC)`) — `VkImportMemoryFdInfoKHR` takes ownership and Vulkan closes it on
   `vkFreeMemory` — and always chain `VkMemoryDedicatedAllocateInfo{ image }` (wlroots comment: import transfers
   ownership; dedicated allocation is what every driver expects for dma-buf images).
5. `vkBindImageMemory2` (with `VkBindImagePlaneMemoryInfo` when disjoint).
6. Every use is bracketed by queue-family ownership transfers `VK_QUEUE_FAMILY_FOREIGN_EXT -> gfx` (acquire) and
   `gfx -> VK_QUEUE_FAMILY_FOREIGN_EXT` (release) with `oldLayout/newLayout = GENERAL` for the render target and
   `GENERAL -> SHADER_READ_ONLY_OPTIMAL` for textures (`pass.c:330-365`, `:455-490`). The FOREIGN release is what makes
   the contents visible to the display engine / other processes; do not skip it on NVIDIA.
7. Signal a `VkSemaphore` (binary, exportable as `SYNC_FD`) on the submit; export with `vkGetSemaphoreFdKHR` (note the
   spec semantic wlroots relies on: exporting a binary semaphore as SYNC_FD resets it) and give that fd to
   `IN_FENCE_FD` (via smithay's `Fence::export`) and/or to `DrmSyncPoint`-style release timelines
   (`drmSyncobjImportSyncFile` + `drmSyncobjTransfer`).

Known NVIDIA-specific behaviour to code around:

- Explicit-layout import rejects multi-planar YCbCr layouts that NVIDIA's own GBM produced:
  `vkCreateImage` -> `VK_ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT` for NV12 with `0x300000000606014` on
  595.71.05 (reproduces 555-580), while `VkImageDrmFormatModifierListCreateInfoEXT` with the same single modifier
  succeeds (NVIDIA forum 371199, 2026-05-24; libplacebo/mpv use the list path). RGB single-plane imports are not
  affected. Fallback: on that error, retry with the list form (one modifier) — safe only for NVIDIA-allocated buffers
  whose pitch/offset are what the driver would compute anyway.
- LINEAR is texture-only on NVIDIA: expect `drmFormatModifierTilingFeatures` for `DRM_FORMAT_MOD_LINEAR` to lack
  `COLOR_ATTACHMENT` (mirrors EGL's "external only"; `VK_NV_linear_color_attachment` is the separate, all-or-nothing
  linear-attachment path). Never plan to render into the cursor plane's buffer or into LINEAR display-only buffers;
  CPU-write or `vkCmdCopyImage`/blit from an optimal image (blit to LINEAR dst is allowed when
  `linearTilingFeatures & BLIT_DST`, which wlroots checks, `renderer.c:1351-1352`).
- Modifier-less (`DRM_FORMAT_MOD_INVALID`) client buffers: NVIDIA's own GBM/Vulkan always knows the modifier, so
  clients on this box will send explicit modifiers; if you must import an INVALID-modifier buffer you cannot use
  `VK_EXT_image_drm_format_modifier` (undefined layout) — reject it or route it through GBM `gbm_bo_import` +
  `gbm_bo_get_modifier` first.
- NVIDIA EGL's `eglQueryDmaBufModifiersEXT` returns `EGL_BAD_PARAMETER` for some of the formats it itself listed
  ("NVIDIA proprietary since 520", smithay `src/backend/egl/display.rs:918-928`). Not relevant to Vulkan, but the same
  team wrote the Vulkan format tables: query per format and tolerate `VK_ERROR_FORMAT_NOT_SUPPORTED` per modifier
  rather than aborting the whole enumeration.
- Memory type selection: pick a type from `memoryTypeBits ∩ fdProps.memoryTypeBits`; on NVIDIA that is a
  `DEVICE_LOCAL` heap for vidmem-backed GBM buffers. smithay's own `VulkanAllocator` leaves `memoryTypeIndex` at 0
  (`// TODO: Memory type index`, `src/backend/allocator/vulkan/mod.rs:745-750`) — works by luck on NVIDIA (type 0 is
  device-local) but is not spec-correct.
- Cross-device imports: importing a buffer allocated by another vendor's GPU into NVIDIA Vulkan/EGL fails
  ("NVIDIA refuses to import DMA-BUF buffers allocated by Intel GBM ... both via EGL and Vulkan", FreeBSD/Linux
  reports 2025-2026; niri #4374/#4378 and smithay #2119/#2122/#2123 on 10-bit cross-GPU copies). Single-GPU skarn is
  unaffected; keep the `render_node == primary_node` assumption explicit.

### 3.3 GBM on NVIDIA (nvidia-drm_gbm.so) — allocation facts

- `gbm_bo_create_with_modifiers2(dev, w, h, fmt, mods, n, GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT)` with the
  block-linear modifiers works (this is what niri, `tty.rs:898`, and cosmic-comp, `device.rs:775/1125/1176`, use for
  their swapchains on NVIDIA); the driver picks one of the `c == 0` block-linear modifiers.
- The same call with only `DRM_FORMAT_MOD_LINEAR` fails ("Currently, we can not render to a linear buffer", Hyprland
  #8390, 2024-11-09; aquamarine `GBM.cpp:156-158`). For cursor buffers aquamarine retries
  `gbm_bo_create_with_modifiers()` without usage flags (`GBM.cpp:182-185`). smithay 0.7's
  `GbmAllocator::create_buffer_with_flags` (`src/backend/allocator/gbm.rs:190-236`) tries `with_modifiers2(flags)`
  (feature `backend_gbm_has_create_with_modifiers2`) and, if `Linear`/`Invalid` was requested, falls back to
  `gbm_bo_create(flags)` (implicit modifier) — for `CURSOR | WRITE` this yields a linear cursor BO on NVIDIA, which is
  why smithay HW cursors work there.
- `gbm_surface_create()` with `SCANOUT | RENDERING` fails with `ENOSYS` on NVIDIA (545.29.06, NVIDIA forum 279951,
  2024-01) — only the bo API is usable; irrelevant for smithay (never uses gbm_surface).
- 610 series: "support for mmap on DMABUF file descriptors exported from discrete NVIDIA GPUs" and "DRM format
  modifiers for multiplanar YCbCr formats" (9to5linux/Phoronix, 610.43.02, 2026-05-26). `gbm_bo_map` on scanout bos
  therefore works on 610.57 (CPU cursor path, screenshots), on earlier drivers it could fail.

### 3.4 Extensions to require at device creation (superset of wlroots + smithay VulkanAllocator)

`VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`, `VK_KHR_external_memory_fd`,
`VK_EXT_queue_family_foreign`, `VK_KHR_external_semaphore_fd` (SYNC_FD import/export; check
`vkGetPhysicalDeviceExternalSemaphoreProperties` for `EXPORTABLE|IMPORTABLE` on `SYNC_FD_BIT` as wlroots does,
`vulkan.c:563-587`), `VK_KHR_external_fence_fd` (optional), `VK_EXT_physical_device_drm` (match
`VkPhysicalDeviceDrmPropertiesEXT.{primaryMajor/Minor, renderMajor/Minor}` against the nvidia-drm node you opened —
smithay's `PhysicalDevice` in `src/backend/vulkan/phd.rs` already exposes this). smithay's `VulkanAllocator::
required_extensions` (`allocator/vulkan/mod.rs:161-187`) requires the first three only.

---

## 4. How smithay compositors handle NVIDIA specifics (2025-2026)

### 4.1 niri (HEAD 2026-08-21)

- Frame flags: `ALLOW_PRIMARY_PLANE_SCANOUT_ANY | ALLOW_CURSOR_PLANE_SCANOUT` by default; `ALLOW_PRIMARY_PLANE_SCANOUT`
  (exact-format only) with `restrict-primary-scanout-to-matching-format`; `ALLOW_OVERLAY_PLANE_SCANOUT` only with
  `enable-overlay-planes`; `disable-direct-scanout`, `disable-cursor-plane`, `SKIP_CURSOR_ONLY_UPDATES` under
  `skip-cursor-only-updates-during-vrr` (`tty.rs:1909-1940`, wiki "Configuration: Debug Options").
- `wait-for-frame-completion-before-queueing` CPU-waits on the render fence before `queue_frame`; needed on hybrid
  NVIDIA DP-MST setups (#4492, 2026-08-28).
- Display-only nodes are restricted to `Modifier::Linear` render formats (`tty.rs:1405-1417`); CCS modifiers filtered
  (Intel); `disable-10bit-output` for Intel/NVIDIA 10-bit issues; 10-bit format list `[Abgr2101010, Argb8888,
  Abgr8888]` "When copying from rendering Nvidia dGPU to target iGPU, it only understands X/Abgr and not X/Argb".
- No `linux-drm-syncobj-v1`, no driver-name checks, no forced-linear or disabled-scanout on NVIDIA. Reported
  NVIDIA-tagged issues: flicker at high refresh (#2597, 2025), VRR env vars (#4412), fullscreen/tab issues (not
  NVIDIA), 4.5 GiB VRAM retained while outputs powered off (#4461, 2026-08-18 — release swapchain buffers on DPMS off).

### 4.2 cosmic-comp (HEAD 2026-09-02)

- `DrmSyncobjState` created iff `supports_syncobj_eventfd(&import_device)`; the global is removed again if a later
  primary device lacks it (`kms/mod.rs:586-590`, `device.rs:461-467`).
- NVIDIA quirks: overlay planes removed (`kms/mod.rs:1064-1072`); `timings.rs:379` vendor 0x10de -> no
  submit-latency estimation; 10-bit multigpu bugs tracked in smithay #2119/#2123.
- Frame flags: `FrameFlags::DEFAULT` minus overlay during fullscreen/animations; `SKIP_CURSOR_ONLY_UPDATES` with VRR
  when the fullscreen app drives the refresh rate; `ALLOW_SCANOUT` removed for screencopy/shader-effect frames
  (`surface/mod.rs:645-648`, `:717-720`, `:1053-1083`).
- Open NVIDIA issues (2026-08): Xid 32 storms freezing the session (#2769), multi-GPU NVIDIA texture import
  corruption (#2768), hard freezes on 580.173 (#2710), stutter despite VRR (#2747).

### 4.3 smithay itself — NVIDIA-relevant changes since / around 0.7.0

| PR/Issue | Date | Relevance |
|---|---|---|
| #1862 / #2151 buffer kept-in-use after flip, 3-buffer rotation option | 2025 / 2026-09-02 (open) | Direct cause of NVIDIA flicker; see 2.1. Skarn's own swapchain policy should avoid immediate reuse. |
| #2033 cursor `map_mut` ENOMEM fallback | 2026-05-14 (open) | Prevents session death on NVIDIA VRAM pressure. |
| #1977 / #2057 EINVAL on drop-master (NVIDIA marks clients authenticated) | 2026-03-27 / 2026-06-09 | Needed for clean VT switching. |
| #1933 clamp damage before `glTexSubImage2D` (NVIDIA 590.48.01+ strict validation) | 2026-02-14 | GLES only; for Vulkan the analogue is: never issue copies/blits outside the image extent — NVIDIA validates. |
| #2004 syncobj timeline fd/point accessors "External renderers need access" | 2026-04-19 | Not in 0.7.0; see 2.3. |
| #2112 `VK_KHR_wayland_surface` missing on secondary NVIDIA | 2026-07-27 | winit/Vulkan presentation; irrelevant for KMS-only. |
| #1948 async page flip v2 | 2026-02-28 (open) | Would let skarn use nvidia-drm's `async_page_flip` for tearing/low-latency fullscreen. |
| #1988 clients unable to recover from VRAM exhaustion | 2026-04-06 (open) | NVIDIA-typical failure; keep per-client buffer accounting. |

---

## 5. Render-target strategy: GBM-allocate + Vulkan-import vs Vulkan-allocate + KMS-import

| | A. GBM (`GBM_BO_USE_SCANOUT\|RENDERING`, explicit modifiers) then `VkImportMemoryFdInfoKHR` (wlroots, KWin, mutter) | B. `VulkanAllocator` (`VkImageDrmFormatModifierListCreateInfoEXT` + `ExportMemoryAllocateInfo{DMA_BUF}` + `vkGetMemoryFdKHR`), then `drmModeAddFB2WithModifiers` |
|---|---|---|
| Who chooses the modifier | nvidia-drm_gbm.so, from the driver's own scanout-aware heuristics; guaranteed `c == 0`, pitch/alignment valid for NVKMS. | The Vulkan driver picks from *your* list; you must pre-filter to the plane's `IN_FORMATS` and to `c == 0` (3.1). If the Vulkan driver reports a modifier the display engine cannot scan out, `AddFB2` or the atomic test fails late. |
| Plane layout knowledge | Exact per-plane offset/pitch from `gbm_bo_get_offset/stride`; you import with the explicit layout (robust on NVIDIA for RGB). | `vkGetImageSubresourceLayout(MEMORY_PLANE_i_EXT)` gives offset/rowPitch (smithay does this, `allocator/vulkan/mod.rs:462-490`). Fine for single-plane RGB. |
| smithay integration | `GbmAllocator` + `GbmFramebufferExporter` are the paths every smithay compositor ships (`DrmCompositor<GbmAllocator<..>, GbmFramebufferExporter<..>, ..>`, `compositor/mod.rs:4423`); `Bind<Dmabuf>` on your renderer receives the exported `Dmabuf` each frame and can cache the imported `VkImage` per `Dmabuf` (weak handle map). | `VulkanAllocator` implements `Allocator<Buffer = VulkanImage>` with `AsDmabuf`; `ExportFramebuffer` must then be `GbmFramebufferExporter` (imports the dma-buf into GBM again, `gbm_bo_import`) or a `DrmFramebufferExporter`-style `AddFB2` implementation. Extra dma-buf round trip; `DrmCompositor` was only tested with GBM buffers upstream. |
| NVIDIA-specific risk | Low: this is the configuration NVIDIA tests against KWin/mutter/wlroots. Only gotcha is the NV12 explicit-layout bug (RGB unaffected). | Medium: (1) `VulkanAllocator` leaves `memoryTypeIndex = 0` and does no dedicated allocation; (2) no usage/`c` filtering of modifiers; (3) memory exported from Vulkan then re-imported by nvidia-drm through `drm_gem_prime_import` works (same driver -> `prime_dup` fast path, `nvidia-drm-gem.c:148-176`), but foreign-import framebuffers are flagged `non_scanout_mem_backed` if not vidmem (`nvidia-drm-fb.c:167-169`) — always allocate `DEVICE_LOCAL`. |
| Explicit sync | Identical — the fence comes from the Vulkan submit either way. | Identical. |
| Mapping for CPU (cursor, screenshots) | `gbm_bo_map` (610+: mmap on exported dma-bufs) | `vkMapMemory` only on HOST_VISIBLE types; scanout memory is not. |
| Multi-GPU later | GBM device per node is the established model (smithay `GpuManager`). | Vulkan device per node also possible but no smithay multigpu glue. |

Recommendation for skarn: **A for the swapchain and cursor** (GBM allocation, Vulkan import with explicit layout,
dedicated allocation, FOREIGN queue transfers), which matches what nvidia-drm and NVIDIA's Vulkan are tested with and
lets `DrmCompositor`'s primary/overlay/cursor machinery work unchanged. Use `VulkanAllocator` (B) only for
non-scanout intermediates that never touch KMS (offscreen blend targets, screencast copies), where its lack of
`c == 0`/plane filtering does not matter — or fix its memory-type selection first.

---

## 6. Actionable checklist for skarn

Boot/kernel:
1. Kernel cmdline: `nvidia_drm.modeset=1 nvidia_drm.fbdev=1`; leave `nvidia_modeset.enable_overlay_layers=1` so you
   can test overlay scanout, keep `nvidia_drm.color_pipeline` default unless the connector blanks. Kernel >= 6.6
   (syncobj eventfd); >= 6.19 for `COLOR_PIPELINE`. Do not set `nvidia_drm.vblank=1` blindly — treat `drmCrtcGetSequence == 0`
   as "no vblank clock" and take presentation timestamps from the page-flip event only.
2. Read `/sys/module/nvidia_drm/version` at start-up (as smithay does) and log it; refuse `< 560.35.03` for explicit sync.

Device/plane setup:
3. Open the nvidia-drm primary node as `DrmDeviceFd`, create `DrmDevice`, enumerate planes with
   `DrmDevice::planes(crtc)`; expect 1 primary + 1 cursor + 1 overlay per CRTC. Start with
   `planes.overlay = vec![]` behind a config flag (cosmic-comp quirk) and enable overlay scanout only after testing on
   610.57; if you keep it, restrict it to unobstructed fullscreen-size or video surfaces and drop it during animations.
4. Cursor: keep `ALLOW_CURSOR_PLANE_SCANOUT`; smithay's CPU-copied `GbmBufferFlags::CURSOR|WRITE` linear buffer works
   on NVIDIA; catch `map_mut`/`write` ENOMEM and fall back to primary-plane compositing for that frame (#2033).
5. Swapchain: `GbmAllocator::new(gbm, RENDERING | SCANOUT)`, formats `[Argb8888, Abgr8888]` (+ `Abgr2101010` for
   10-bit; NVIDIA prefers Abgr), modifiers = intersection of Vulkan render-capable modifiers (query per 3.2 step 1) and
   the primary plane's `IN_FORMATS`, all with compression field 0. Use >= 3 slots and never reuse the slot released by
   the most recent flip until the next flip completes (NVIDIA keeps reading it — #1862/#2151); alternatively wait on
   `OUT_FENCE_PTR` per commit if you add that to your `DrmSurface` usage.
6. Import each swapchain `Dmabuf` once into a `VkImage` with `DRM_FORMAT_MODIFIER_EXT` tiling, explicit plane layout,
   dup'd fd, `VkMemoryDedicatedAllocateInfo`, usage `COLOR_ATTACHMENT | TRANSFER_SRC | SAMPLED` (only if the modifier's
   tiling features allow it); cache by `Dmabuf` weak handle; bracket every frame with FOREIGN acquire/release barriers.
7. Client dma-bufs: import with explicit layout; on `VK_ERROR_INVALID_DRM_FORMAT_MODIFIER_PLANE_LAYOUT_EXT` retry with
   the single-modifier list form (NVIDIA NV12 bug); reject `DRM_FORMAT_MOD_INVALID` buffers in dmabuf feedback (advertise
   only explicit modifiers in the render-node tranche plus a scanout tranche = plane `IN_FORMATS` ∩ Vulkan sampled set)
   so clients allocate directly-scannable buffers.

Sync:
8. Create `DrmSyncobjState` only if `supports_syncobj_eventfd(&device_fd)`; implement `DrmSyncobjHandler` returning
   `Option`. Expose `wp_linux_drm_syncobj_manager_v1` — on NVIDIA this is the *only* correct client sync path.
9. Renderer `SyncPoint`: back it with a binary `VkSemaphore` created with `VkExportSemaphoreCreateInfo{SYNC_FD}` signalled
   by the frame's `vkQueueSubmit2`; implement `Fence::export` via `vkGetSemaphoreFdKHR(SYNC_FD)` so smithay puts it in
   `IN_FENCE_FD` (`supports_fencing` will be true on 610.57). Verify `needs_sync()` is false in logs; if it is true you
   are CPU-waiting a frame.
10. For client acquire points, 0.7.0 forces the CPU-side eventfd blocker; GPU-side waiting needs either the #2004
    accessors (patch) or your own `Dispatch` for `wp_linux_drm_syncobj_surface_v1` to capture the timeline fd and import
    it as an `OPAQUE_FD` timeline semaphore. Release points: let smithay signal them on buffer drop (default), or signal
    from your render-done timeline via `drmSyncobjImportSyncFile` + `drmSyncobjTransfer` for zero CPU involvement.
11. Add a runtime kill-switch for `IN_FENCE_FD` (Hyprland `render:explicit_sync` precedent) and monitor
    `slabtop`/dmesg for "semaphore surface" / "Flip event timeout" (open NVIDIA bugs 5981743 and #1331 on 590-610 with
    RTX 50xx); on those errors fall back to CPU-wait + fence-less commits.
12. Use `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` to attach your render-done fence to buffers handed to non-Vulkan consumers
    (screencast via PipeWire/GBM), and `EXPORT_SYNC_FILE` only for buffers from drivers with implicit sync; never trust
    it for NVIDIA client buffers.

Output features:
13. VRR: set `VRR_ENABLED` via `DrmSurface::use_vrr`; when active, set `FrameFlags::SKIP_CURSOR_ONLY_UPDATES`; expose
    `conceal_vrr_caps` advice in docs for users whose panels are force-VRR'd.
14. HDR: on connectors that expose `Colorspace`/`HDR_OUTPUT_METADATA`, set `Colorspace = BT2020_RGB` + a metadata blob in
    the same atomic commit as the mode; the driver maps both BT2020 values to BT2100 output. Do not touch `COLOR_RANGE`
    on RGB planes (no-op) and prefer `COLOR_PIPELINE` over vendor props on 6.19+ kernels.
15. Modeset all heads together when adding a high-bandwidth mode (aquamarine `restateConnectors` precedent) —
    nvidia-drm can reject single-connector modesets that would pass as a full re-modeset.

Testing matrix to keep: `drm_info` dump of planes/props on 610.57; `WLR_RENDERER=vulkan sway` on the same box as a
known-good reference for the Vulkan-on-NVIDIA import path; cosmic-comp as the reference for smithay-on-NVIDIA.

---

## Source list

Local: smithay 0.7.0 (`src/backend/drm/compositor/mod.rs`, `src/backend/drm/compositor/frame_result.rs`,
`src/backend/drm/surface/atomic.rs`, `src/backend/drm/surface/gbm.rs`, `src/backend/allocator/{gbm,vulkan}/`,
`src/backend/egl/display.rs`, `src/wayland/drm_syncobj/{mod,sync_point}.rs`, `CHANGELOG.md`);
NVIDIA open-gpu-kernel-modules 610.57.04 (`kernel-open/nvidia-drm/{nvidia-drm-drv.c, nvidia-drm-crtc.c,
nvidia-drm-modeset.c, nvidia-drm-connector.c, nvidia-drm-fb.c, nvidia-drm-fence.c, nvidia-drm-gem.c,
nvidia-drm-gem-dma-buf.c, nvidia-drm-gem-nvkms-memory.c, nvidia-drm-linux.c, nvidia-drm-os-interface.c,
nvidia-drm-helper.h, nvidia-drm-color-pipeline.c}`, `kernel-open/nvidia-modeset/nvidia-modeset-linux.c`,
`src/nvidia-modeset/src/{nvkms-rm.c, nvkms-evo.c}`, `src/nvidia-modeset/kapi/src/nvkms-kapi.c`,
`kernel-open/common/inc/nvkms-kapi.h`); niri, cosmic-comp, wlroots, aquamarine checkouts listed in section 0.

Web (date accessed 2026-09-02):
- https://download.nvidia.com/XFree86/Linux-x86_64/610.57.04/README/kms.html (and 595.58.03)
- https://github.com/NVIDIA/open-gpu-kernel-modules/issues/622 (IN_FENCE_FD EPERM, 550.40.59)
- https://github.com/NVIDIA/open-gpu-kernel-modules/issues/1331 (semaphore-surface slab leak, 2026-09-01)
- https://github.com/NVIDIA/open-gpu-kernel-modules/issues/749 (fbdev on 6.13)
- https://github.com/NVIDIA/open-gpu-kernel-modules/discussions/1105 (COLOR_RANGE, 2026-04-17)
- https://forums.developer.nvidia.com/t/rtx-5090-gb202-flip-event-timeout-and-sync-fd-semaphore-failure-under-gpu-load-590-48-01/361846
- https://forums.developer.nvidia.com/t/nvidia-vulkan-vkimagedrmformatmodifierexplicitcreateinfoext-rejects-nv12-layouts-that-the-list-based-path-accepts/371199 (2026-05-24)
- https://forums.developer.nvidia.com/t/hdr-output-metadata-not-exposed-in-drm-info/364254 (2026-03/04)
- https://forums.developer.nvidia.com/t/wayland-support-for-the-595-release-series/365749 (2026-04)
- https://forums.developer.nvidia.com/t/gbm-surface-create-fails-if-flags-0/279951 (2024-01)
- https://www.phoronix.com/news/NVIDIA-610.43.02-Linux-Driver (2026-05-26), https://www.phoronix.com/news/NVIDIA-R575-Wayland-Plans (2025-05-21)
- https://9to5linux.com/nvidia-610-linux-graphics-driver-adds-vulkan-and-wayland-improvements ; https://www.gamingonlinux.com/2026/08/nvidia-stable-driver-595-91-07-and-new-feature-driver-610-57-04-released-for-linux/
- https://community.kde.org/Plasma/Wayland/Nvidia (updated 2025-12-20); https://wiki.archlinux.org/title/NVIDIA
- https://invent.kde.org/plasma/kwin/-/merge_requests/4649 (HW cursor on NVIDIA, 2023-11-15)
- https://zamundaaa.github.io/wayland/2024/04/05/explicit-sync.html ; https://zamundaaa.github.io/wayland/2025/10/23/more-kms-offloading.html
- https://github.com/Smithay/smithay/pull/2151 , /issues/1862 , /pull/2033 , /pull/2004 , issue search "nvidia" 2024-06..2026-09
- https://github.com/niri-wm/niri/issues/785 , /issues/2597 , /issues/4492 , /issues/4412 ; https://github.com/niri-wm/niri/wiki/Configuration:-Debug-Options
- https://github.com/pop-os/cosmic-epoch/issues/1897 ; cosmic-comp issue search "nvidia" 2025-2026
- https://github.com/hyprwm/Hyprland/issues/7230 , /issues/8390 , /pull/9437 ; https://wiki.hypr.land/Nvidia/
- https://github.com/freebsd/drm-kmod/issues/278 (sync_file ioctls and nvidia-drm Vulkan compositors)
- https://kernelnewbies.org/Linux_6.0 (dma-buf sync_file export/import) ; https://lists.openwall.net/linux-kernel/2023/08/30/41 (drm 6.6: SYNCOBJ_EVENTFD)
- https://lkml.iu.edu/hypermail/linux/kernel/2510.3/06153.html (GB20x modifiers, 2025-10-30)

---

## Critic corrections and additions

Spot-checked against `scratchpad/smithay-0.7` (`Cargo.toml` version = "0.7.0"), 2026-09-02. All `file:line`
references below are relative to `smithay-0.7/`.

### Errors found (with corrected signature / behaviour)

**E1. Checklist item 10 / section 2.3 — wrong protocol object for capturing the timeline fd.**
The report says to write "your own `Dispatch` for `wp_linux_drm_syncobj_surface_v1` to capture the timeline fd".
The fd never reaches the surface object. It arrives in
`wp_linux_drm_syncobj_manager_v1::Request::ImportTimeline { id, fd }`, handled by
`impl<D> Dispatch<WpLinuxDrmSyncobjManagerV1, (), D> for DrmSyncobjState` (`src/wayland/drm_syncobj/mod.rs:280-353`;
the fd is consumed by `DrmTimeline::new(&state.import_device, fd)` at `:330`). The surface object only receives
`SetAcquirePoint { timeline, point_hi, point_lo }` / `SetReleasePoint` referencing the already-created timeline
resource (`mod.rs:399-452`). Furthermore, replacing only the manager `Dispatch` is not viable on 0.7.0:
`DrmSyncobjTimelineData { timeline: DrmTimeline }` has a private field and no constructor (`mod.rs:459-462`) and
smithay's surface `Dispatch` does `timeline.data::<DrmSyncobjTimelineData>().unwrap()` (`mod.rs:412-417`);
`DrmSyncPoint { pub(super) timeline, pub(super) point }` (`sync_point.rs:110-113`) cannot be constructed outside the
module either, so a foreign implementation cannot feed `DrmSyncobjCachedState` / `Buffer::with_explicit`
(`src/backend/renderer/utils/wayland.rs:103`). Realistic options on 0.7.0: (a) `DrmSyncPoint::export_sync_file()`
per acquire point -> `VkImportSemaphoreFdInfoKHR{SYNC_FD, TEMPORARY}` (works unmodified); (b) vendor/patch
`src/wayland/drm_syncobj/` with `DrmTimeline::as_fd()` and `DrmSyncPoint::{timeline(), point()}` accessors (~10 lines,
equivalent to upstream #2004); (c) re-implement all four `Dispatch` impls and your own cached state, losing the
`Buffer` release-on-drop integration and `DrmCompositor`'s `ScanoutBuffer::acquire_point` shortcut.

**E2. Section 2.2 (smithay row) — the acquire-point blocker is NOT installed by smithay.**
"acquire point becomes a calloop `DrmSyncPointBlocker` (eventfd) so the commit is only applied after the GPU work is
done" reads as automatic. It is not: the module doc states "the implementation here assumes acquire fences are
already signalled when the surface transaction is ready. Use [`DrmSyncPointBlocker`]" (`mod.rs:6-7`), and the only
callers of `generate_blocker()` in the tree are in anvil. The compositor must wire it itself in
`CompositorHandler::new_surface` via `add_pre_commit_hook`: read
`states.cached_state.get::<DrmSyncobjCachedState>().pending().acquire_point`, call
`acquire_point.generate_blocker() -> io::Result<(DrmSyncPointBlocker, DrmSyncPointSource)>`, insert the
`DrmSyncPointSource` (`EventSource<Event=(), Metadata=(), Ret=Result<(), io::Error>>`, `sync_point.rs:213-254`) into
the calloop handle, `add_blocker(surface, blocker)`, and call `client_compositor_state(&client).blocker_cleared(..)`
from the source callback — exactly `anvil/src/shell/mod.rs:117-167`. Fallback for buffers without an acquire point is
`Dmabuf::generate_blocker(&self, interest: Interest) -> Result<(DmabufBlocker, DmabufSource), AlreadyReady>`
(`src/backend/allocator/dmabuf.rs:286-293`), which is `poll()`-based implicit sync (`DmabufSource::new`,
`dmabuf.rs:596-647`) — on NVIDIA that resolves immediately, i.e. it is not a correctness guard there. Add this to the
checklist (item 8).

**E3. Section 2.2 — wrong line cite for "release point signalled when all `Buffer` refs drop".**
`drm_syncobj/mod.rs:264-278` is `destruction_hook` (signals pending/current release points when the `wl_surface` is
destroyed). The on-drop signalling is `impl Drop for InnerBuffer` in `src/backend/renderer/utils/wayland.rs:68-80`
(`self.buffer.release(); release_point.signal()`); the points are moved from `DrmSyncobjCachedState` into the
`Buffer` in `on_commit_buffer_handler` (`utils/wayland.rs:169-177`). Other signal sites:
`DrmSyncobjCachedState::merge_into` signals the *previous* release point when a new acquire/release pair is merged
(`mod.rs:109-121`), and the surface `Destroy` request signals the pending release point (`mod.rs:377-396`).

**E4. Section 1.2 / 4.3 — "verify the vendored 0.7.0 contains the EINVAL drop-master check": it does not.**
There is no `EINVAL` handling anywhere in `src/backend/drm/` (grep). `release_master_lock()` failures are only
logged: `impl Drop for InternalDrmDeviceFd` (`src/backend/drm/device/fd.rs:22-30`, `error!("Failed to drop drm
master state...")`) and `DrmDevice::pause` (`device/mod.rs:418-427`); `acquire_master_lock()` failures in
`DrmDevice::activate` are likewise only logged (`device/mod.rs:434-440`). Practical effect on nvidia-drm (every
client authenticated): a spurious `error!` line on VT switch / device drop, not a functional failure. #1977/#2057
are post-0.7.0.

**E5. Section 3.2 — `PhysicalDevice` DRM/modifier helpers live in `src/backend/vulkan/mod.rs`, not `phd.rs`.**
`phd.rs` only has `pub(super) fn get_drm_properties` (`phd.rs:133`). Public API (`src/backend/vulkan/mod.rs`):
`PhysicalDevice::enumerate(instance: &Instance) -> VkResult<impl Iterator<Item = PhysicalDevice>>` (`:402`),
`primary_node(&self) -> Result<Option<DrmNode>, UnsupportedProperty>` (`:483`, from
`VkPhysicalDeviceDrmPropertiesEXT.primary{Major,Minor}` via `DrmNode::from_dev_id`), `render_node(&self)` (`:501`),
`get_format_modifier_properties(&self, format: vk::Format) -> Result<Vec<vk::DrmFormatModifierPropertiesEXT>,
UnsupportedProperty>` (`:550`), `has_device_extension(&self, &CStr) -> bool` (`:594`), `driver(&self) ->
Option<&DriverInfo>` (`:475`), `api_version()` (`:428`). `Instance::new(max_version: Version, app_info:
Option<AppInfo>)` (`:164`).

**E6. Section 3.3 — `GbmAllocator::create_buffer_with_flags` fallback described imprecisely.**
Actual logic (`src/backend/allocator/gbm.rs:190-233`): with cfg `backend_gbm_has_create_with_modifiers2` (auto-set by
`build.rs:100-124`, which compiles `test_gbm_bo_create_with_modifiers2.c` against the system libgbm; also a manual
Cargo feature, `Cargo.toml:94`) it calls `create_buffer_object_with_modifiers2(w, h, fourcc, modifiers, flags)` and,
*only on error and only if `modifiers` contains `Invalid` or `Linear`*, falls back to `create_buffer_object(w, h,
fourcc, flags)` with the buffer marked implicit (`GbmBuffer::from_bo_with_node(bo, true, ..)` -> `format().modifier
== Modifier::Invalid`, `gbm.rs:105-114`). Without the cfg: flags subset of `SCANOUT|RENDERING` ->
`create_buffer_object_with_modifiers` (flags dropped); else `Linear`/`Invalid` present -> `create_buffer_object(flags)`
directly; else `Err("unsupported combination of flags and modifiers")` (`gbm.rs:204-220`). Consequence for the NVIDIA
cursor path: a CPU-written cursor BO may end up with `Modifier::Invalid`, so its framebuffer is added without
modifiers — fine for nvidia-drm's LINEAR-only cursor plane, but do not assume `format().modifier == Linear` for it.

**E7. Section 5 table, column B — an additional con of `VulkanAllocator` not stated.**
`VulkanAllocator::new(phd: &PhysicalDevice, default_usage: ImageUsageFlags) -> Result<VulkanAllocator, Error>`
(`src/backend/allocator/vulkan/mod.rs:196`) creates its **own** `VkDevice` (`:241`, one transfer/graphics queue) and
**panics** if the instance API version is above `MAX_INSTANCE_VERSION = Version::VERSION_1_3` (`:154`, `:198-200`).
So its `VulkanImage`s live on a different logical device than skarn's renderer even in-process, and a Vulkan 1.4
instance cannot be shared with it. Path B therefore always costs a dma-buf export + re-import into the renderer's
device, on top of the `memoryTypeIndex = 0` / no-dedicated-allocation issues already noted (verified: only
`ExportMemoryAllocateInfo{DMA_BUF_EXT}` is chained, `:751-755`).

### Omissions (filled in from source)

**O1. `DrmCompositor::new` / `with_format` signatures (`src/backend/drm/compositor/mod.rs:1117-1128`, `:1302-1312`):**
```rust
pub fn new(
    output_mode_source: impl Into<OutputModeSource> + Debug,
    surface: DrmSurface,
    planes: Option<Planes>,                 // None => all planes from DrmSurface::planes()
    allocator: A,
    framebuffer_exporter: F,
    color_formats: impl IntoIterator<Item = DrmFourcc>,   // tested in order
    renderer_formats: impl IntoIterator<Item = DrmFormat>,// intersected with primary-plane IN_FORMATS
    cursor_size: Size<u32, BufferCoords>,   // DrmDevice::cursor_size() (device/mod.rs:295)
    gbm: Option<GbmDevice<G>>,              // None => cursor plane disabled entirely (doc :1116)
) -> FrameResult<Self, A, F>;
pub fn with_format(output_mode_source, surface, planes, allocator, framebuffer_exporter,
    code: DrmFourcc, modifiers: impl IntoIterator<Item = DrmModifier>, cursor_size, gbm) -> FrameResult<Self, A, F>;
```
`new` also creates the pre-signalled fence used by `ScanoutBuffer::acquire_point`: `surface.create_syncobj(true)` ->
`syncobj_to_fd(.., true)` (`:1129-1141`). `gbm: None` is the 0.7.0 way to "disable the cursor plane".

**O2. `GbmFramebufferExporter::new(gbm: gbm::Device<A>, import_node: Option<DrmNode>) -> Self`
(`src/backend/drm/exporter/gbm.rs:47`; breaking change in 0.7.0, `CHANGELOG.md:25-31`).** `import_node: None`
means **client dma-bufs are never considered for direct scanout** — only the swapchain/cursor get framebuffers. For
skarn pass `Some(DrmNode)` of the nvidia render node (or primary node if no render node) or direct scanout silently
never happens. This is the most important "disable direct scanout" knob in 0.7.0 and the report's section 4 does not
mention it. (The internal cursor exporter passes `None`, `compositor/mod.rs:1230`.)

**O3. `ExportFramebuffer` trait (`src/backend/drm/exporter/mod.rs:44-64`)** — required if skarn ever wants path B
with its own AddFB2 exporter:
```rust
pub trait ExportFramebuffer<B: Buffer> {
    type Framebuffer: Framebuffer;
    type Error: std::error::Error;
    fn add_framebuffer(&self, drm: &DrmDeviceFd, buffer: ExportBuffer<'_, B>, use_opaque: bool)
        -> Result<Option<Self::Framebuffer>, Self::Error>;
    fn can_add_framebuffer(&self, buffer: &ExportBuffer<'_, B>) -> bool;
}
```
`Allocator { type Buffer: Buffer; type Error; fn create_buffer(&mut self, width: u32, height: u32, fourcc: Fourcc,
modifiers: &[Modifier]) -> Result<Self::Buffer, Self::Error> }` (`src/backend/allocator/mod.rs:59-73`);
`AsDmabuf { type Error; fn export(&self) -> Result<Dmabuf, Self::Error> }` (`dmabuf.rs:466-472`).

**O4. Renderer-side traits a custom Vulkan renderer must implement for `render_frame`
(`src/backend/renderer/mod.rs`):**
- `RendererSuper { type Error: Error; type TextureId: Texture; type Framebuffer<'buffer>: Texture; type
  Frame<'frame, 'buffer>: Frame<Error = Self::Error, TextureId = Self::TextureId> }` (`:371-386`).
- `Renderer: RendererSuper { fn context_id(&self) -> ContextId<Self::TextureId>; fn downscale_filter(..);
  fn upscale_filter(..); fn set_debug_flags(&mut self, DebugFlags); fn debug_flags(&self) -> DebugFlags;
  fn render<'frame, 'buffer>(&'frame mut self, framebuffer: &'frame mut Self::Framebuffer<'buffer>, output_size:
  Size<i32, Physical>, dst_transform: Transform) -> Result<Self::Frame<'frame, 'buffer>, Self::Error>;
  fn wait(&mut self, sync: &SyncPoint) -> Result<(), Self::Error>; fn cleanup_texture_cache(..) (default) }`
  (`:388-433`). Note the 0.7 shape: `render` takes a `&mut Framebuffer<'_>` obtained from `Bind`.
- `Bind<Target>: Renderer { fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>,
  Self::Error>; fn supported_formats(&self) -> Option<FormatSet> (default None) }` (`:215-229`) — implement
  `Bind<Dmabuf>`; this is where the per-`Dmabuf` `VkImage` cache goes.
- `Frame { fn context_id; fn clear(&mut self, Color32F, at: &[Rectangle<i32, Physical>]); fn draw_solid(..);
  fn render_texture_at(..); fn render_texture_from_to(..); fn transformation(&self) -> Transform;
  fn wait(&mut self, &SyncPoint); fn finish(self) -> Result<SyncPoint, Self::Error> }` (`:269-359`) — `finish` is
  where the frame's `VkSemaphore`-backed `Fence` is returned; `SyncPoint: From<T: Fence + 'static>`
  (`sync/mod.rs:109`).
- `ImportDma: Renderer { fn dmabuf_formats(&self) -> FormatSet; fn has_dmabuf_format(..); fn import_dmabuf(&mut
  self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<Self::TextureId, Self::Error> }`
  (`:616-643`); `Texture { fn width(&self) -> u32; fn height(&self) -> u32; fn format(&self) -> Option<Fourcc>;
  fn size(..) (default) }` (`:232-250`).
- `Fence: Debug + Send + Sync + Downcast { fn is_signaled(&self) -> bool; fn wait(&self) -> Result<(), Interrupted>;
  fn is_exportable(&self) -> bool; fn export(&self) -> Option<OwnedFd> }` (`sync/mod.rs:24-37`; `Downcast` implies
  `'static`). Reference impl: `EGLFence` (`sync/egl.rs:8`).

**O5. `FrameFlags::ALLOW_SCANOUT`/`DEFAULT` exclude `ALLOW_PRIMARY_PLANE_SCANOUT_ANY`** (`compositor/mod.rs:1036-1038`:
`ALLOW_SCANOUT = PRIMARY | OVERLAY | CURSOR` = 13). niri's default therefore differs from `DEFAULT`; if skarn wants
format-mismatched primary scanout it must OR in `ALLOW_PRIMARY_PLANE_SCANOUT_ANY` explicitly.

**O6. `Swapchain` policy (`src/backend/allocator/swapchain.rs`):** `pub const SLOT_CAP: usize = 4` (`:17`);
`Swapchain::new(allocator, width, height, fourcc, modifiers: Vec<Modifier>)` (`:139`); `acquire()` returns the
**first** non-acquired slot (`:157-185`), not the least-recently-presented one, and there is no slot-count parameter.
The report's "use >= 3 slots, prefer LRU" advice (section 2.1, checklist 5) cannot be configured on 0.7.0's
`DrmCompositor`; it needs a patched swapchain (what upstream #2151 adds) or an external policy of holding the
just-flipped-out buffer alive one extra frame.

**O7. No dma-buf sync_file wrappers in smithay 0.7.0.** `Dmabuf::sync_plane(&self, idx: usize, flags:
DmabufSyncFlags)` (`dmabuf.rs:332`) is `DMA_BUF_IOCTL_SYNC` (CPU-access bracket), and `DmabufSource` is `poll()`
based; there is no `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` / `EXPORT_SYNC_FILE` helper (grep `sync_file` in
`src/backend/allocator/dmabuf.rs` -> none). Checklist item 12 requires raw ioctls (e.g. `rustix::ioctl` or `libc`
with the `dma_buf_import_sync_file { flags, fd }` struct, `_IOW('b', 3, ..)` / `EXPORT` `_IOWR('b', 2, ..)`).

**O8. `DrmSurface` atomic plumbing skarn will touch directly (`src/backend/drm/surface/mod.rs`):**
`PlaneState<'a> { handle: plane::Handle, config: Option<PlaneConfig<'a>> }` (`:132-139`);
`PlaneConfig<'a> { src: Rectangle<f64, Buffer>, dst: Rectangle<i32, Physical>, transform: Transform, alpha: f32,
damage_clips: Option<property::Value<'a>>, fb: framebuffer::Handle, fence: Option<BorrowedFd<'a>> }` (`:143-158`);
`test_state` (`:373`), `commit` (`:406`), `page_flip` (`:428`), `planes(&self) -> &Planes` (`:443`),
`claim_plane(&self, plane) -> Option<PlaneClaim>` (`:450`), `is_active` (`:478`), `reset_state` (`:470`).
`IN_FENCE_FD` is written from `PlaneConfig.fence` (`atomic.rs:1259-1270`, `-1` when absent; `Error::UnknownProperty`
if a fence is supplied but the plane has no `IN_FENCE_FD`). `VrrSupport { NotSupported, RequiresModeset, Supported }`
(`surface/mod.rs:162-169`). `DrmDeviceFd::new(fd: DeviceFd)` (`device/fd.rs:68`), `downgrade() -> WeakDrmDeviceFd`
(`:101`, new in 0.7.0, `CHANGELOG.md:36-44`). `DrmDevice::new(fd: DrmDeviceFd, disable_connectors: bool) ->
Result<(Self, DrmDeviceNotifier), Error>` (`device/mod.rs:185`), `is_atomic()` (`:266`), `crtcs()` (`:274`),
`create_surface(..)` (`:314`), `cursor_size(&self) -> Size<u32, Buffer>` (`:295`).

**O9. `VulkanAllocator::required_extensions` is not "the first three only"**: it also adds
`VK_KHR_image_format_list` when `phd.api_version() < 1.2` and optionally `VK_EXT_4444_formats` when `< 1.3` and
supported (`allocator/vulkan/mod.rs:161-187`).

**O10. 0.7.0 breaking changes relevant to section 2.3 (`CHANGELOG.md:7-31`)**: `DrmTimeline::new` now takes
`OwnedFd` (was `BorrowedFd`), `DrmSyncPoint::eventfd` now returns `Arc<OwnedFd>` (was `OwnedFd`),
`drm_syncobj_state` returns `Option`, `GbmFramebufferExporter::new` gained `import_node`. Code/snippets copied from
niri/cosmic-comp HEAD (which track smithay git) may use post-0.7.0 API (#2004 accessors, #2151 swapchain options).

### Verified OK (checked line-by-line)

1. `pub fn supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool` — `src/wayland/drm_syncobj/mod.rs:69-76`
   (`err.kind() == NotFound`, i.e. `ENOENT`).
2. `DrmSyncobjHandler::drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>` — `mod.rs:79-82`; `CHANGELOG.md:8-13`.
3. `DrmSyncobjState::new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self` — `mod.rs:132-138`;
   `new_with_filter<D, F>(display, import_device, filter: F)` — `:143-160`; `update_device(&mut self, import_device:
   DrmDeviceFd)` — `:167-174`; `into_global(self) -> GlobalId` — `:180-185`.
4. `DrmTimeline::new(device: &DrmDeviceFd, fd: OwnedFd) -> io::Result<Self>` — `sync_point.rs:86`;
   `query_signalled_point(&self) -> io::Result<u64>` — `:95`.
5. `DrmSyncPoint::eventfd(&self) -> io::Result<Arc<OwnedFd>>` `:117`; `signal(&self) -> io::Result<()>` `:135`;
   `wait(&self, timeout_nsec: i64) -> io::Result<()>` `:144`; `export_sync_file(&self) -> io::Result<OwnedFd>`
   `:154-170` (create binary syncobj -> `syncobj_timeline_transfer(timeline, binary, point, 0)` -> `syncobj_to_fd(..,
   true)`); `generate_blocker(&self) -> io::Result<(DrmSyncPointBlocker, DrmSyncPointSource)>` `:176`.
6. `impl Fence for DrmSyncPoint` — `sync_point.rs:190-209` (`is_exportable` = true, `export` = `export_sync_file().ok()`).
7. Gap confirmed: `DrmSyncPoint.{timeline, point}` are `pub(super)` (`:110-113`), `DrmTimeline(pub(super)
   Arc<DrmTimelineInner>)` (`:76`), `DrmTimelineInner.timeline_fd` private (`:19-22`) — no public fd/point accessor.
8. `DrmCompositor::render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E], clear_color: impl
   Into<Color32F>, frame_flags: FrameFlags) -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>,
   RenderFrameErrorType<A, F, R>> where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture +
   'static` — `compositor/mod.rs:1684-1695`.
9. `FrameFlags` bits 1/2/4/8/16, `ALLOW_SCANOUT`, `DEFAULT` — `:1019-1040`.
10. `impl<A, F, U, G> DrmCompositor<A, F, U, G>` bounds — `:1086-1096` (report's list is a correct subset; full
    bounds also require `A::Error: Error + Send + Sync`, `<A::Buffer as AsDmabuf>::Error: Error + Send + Sync +
    Debug`, `F::Error: Error + Send + Sync`, `F::Framebuffer: Debug + 'static`).
11. `supports_fencing = !surface.is_legacy() && DriverCapability::SyncObj != 0 && plane_has_property(.., "IN_FENCE_FD")
    && !(is_nvidia && nvidia_drm_version().unwrap_or((0,0,0)) < (560, 35, 3))` — `:1192-1204` and `:1375-1387`;
    `is_nvidia` from `driver.name()`/`driver.description()` lowercase contains "nvidia" — `:1183-1188`;
    `fn nvidia_drm_version() -> Option<(u32, u32, u32)>` reading `/sys/module/nvidia_drm/version` — `:4405-4412`.
12. `GbmAllocator::new(gbm.clone(), GbmBufferFlags::CURSOR | GbmBufferFlags::WRITE)` — `:1228-1229`; cursor
    `create_buffer(w, h, DrmFourcc::Argb8888, &[DrmModifier::Linear])` — `:3206-3211`; `bo.write()` /
    `bo.map_mut(..)` row copy — `:4210-4226`; pixman cursor renderer behind `renderer_pixman` — `:1219-1226`.
13. `RenderFrameResult::needs_sync(&self) -> bool` = `!supports_fencing || !element.sync.is_exportable()` for a
    swapchain primary element — `frame_result.rs:59-66`.
14. `ScanoutBuffer::acquire_point` returns `(SyncPoint::signaled(), signaled_fence)` when the Wayland buffer has an
    acquire point — `compositor/mod.rs:225-237`; `build_planes` sets `*fence = sync.export().map(Arc::new)` when
    `supports_fencing` — `:771-775`.
15. No `OUT_FENCE_PTR` usage anywhere in `src/` (grep) — confirmed.
16. No async page-flip API (grep `async_flip|ASYNC` in `src/backend/drm/` -> none) — confirmed.
17. One CRTC per atomic request: `build_request(mapping, crtc: crtc::Handle, blob, vrr, connectors,
    removed_connectors, planes)` — `atomic.rs:1615-1623`.
18. `DrmSurface::use_vrr(&self, vrr: bool) -> Result<(), Error>` — `surface/mod.rs:334`; sets `VRR_ENABLED` —
    `atomic.rs:621-640`, `:1172-1190`; `vrr_supported` reads `vrr_capable` — `atomic.rs:557-576`;
    `DrmCompositor::use_vrr(&mut self, vrr: bool)` — `compositor/mod.rs:2730`.
19. `DrmDevice::planes(&self, crtc: &crtc::Handle) -> Result<Planes, Error>` — `device/mod.rs:279`; `Planes {
    primary, cursor, overlay: Vec<PlaneInfo> }` — `src/backend/drm/mod.rs:128-135`; `PlaneInfo { handle, type_,
    zpos: Option<i32>, formats: FormatSet, size_hints }` — `:139-150`; overlay ordering by
    `Reverse(zpos.unwrap_or_default())` — `compositor/mod.rs:1172`, `:1355`.
20. `GbmAllocator::create_buffer_with_flags(&mut self, width, height, fourcc: Fourcc, modifiers: &[Modifier],
    flags: GbmBufferFlags) -> Result<GbmBuffer, io::Error>` — `gbm.rs:190-197` (behaviour corrected in E6).
21. `VulkanAllocator::required_extensions(phd: &PhysicalDevice) -> Vec<&'static CStr>` — `vulkan/mod.rs:161-187`;
    `// TODO: Memory type index` — `:750`; `get_image_subresource_layout` per `MEMORY_PLANE_{0..3}_EXT` —
    `:459-478`.
22. EGL `QueryDmaBufModifiersEXT` `EGL_BAD_PARAMETER` NVIDIA-since-520 workaround — `src/backend/egl/display.rs:920-929`.
23. `DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>` —
    `compositor/mod.rs:4424` (`drm_compositor_is_send` test).
24. anvil reference wiring: `supports_syncobj_eventfd(&import_device)` -> `DrmSyncobjState::new::<AnvilState<UdevData>>`
    — `anvil/src/udev.rs:472-485`; handler + `delegate_drm_syncobj!` — `:607-612`.
25. `delegate_drm_syncobj!` expands to `GlobalDispatch<WpLinuxDrmSyncobjManagerV1, DrmSyncobjGlobalData>` +
    `Dispatch` for manager `()`, surface `DrmSyncobjSurfaceData`, timeline `DrmSyncobjTimelineData` —
    `mod.rs:500-515`.

### Checklist amendments for skarn (delta to section 6)

- Item 3: pass `planes: Some(Planes { overlay: vec![], ..planes })` to `DrmCompositor::new` for the cosmic-comp quirk;
  `gbm: None` disables the cursor plane entirely if needed.
- Item 5: 0.7.0 `Swapchain` is first-free with `SLOT_CAP = 4`; the ">= 3 slots / LRU" policy needs a smithay patch.
- Item 7/O2: construct `GbmFramebufferExporter::new(gbm, Some(render_node))` — `None` disables client direct scanout.
- Item 8: add the pre-commit-hook + `generate_blocker()` + `add_blocker` wiring (E2) — smithay does not do it.
- Item 10: the fd is in `import_timeline` on the *manager* object; on 0.7.0 use `export_sync_file()` or patch (E1).
- Item 12: implement the two dma-buf sync_file ioctls yourself (O7).
