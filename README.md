# Skarn

Skarn is a Wayland compositor written in Rust on top of [Smithay](https://github.com/Smithay/smithay) 0.7
with its own Vulkan renderer. It runs on KMS/DRM only: there is no nested (winit/X11) mode and no EGL or
OpenGL anywhere in the process.

Design priorities, in order:

1. **Direct scanout first.** Every buffer the compositor touches is a dma-buf. Client buffers are put on
   KMS planes (primary, overlay, cursor) whenever the hardware accepts them; the compositor only draws
   what cannot be scanned out directly.
2. **Zero copy.** The compositor's own render target is a GBM-allocated scanout buffer imported into
   Vulkan as a colour attachment; the render fence is exported as a `sync_file` and handed to the atomic
   commit as `IN_FENCE_FD`, so the CPU never waits for the GPU.
3. **CPU only when unavoidable.** The only pixel work on the CPU is uploading `wl_shm` buffers, and even
   that is damage-tracked.

Current milestone: the renderer works, keyboard and pointer are wired through Smithay, xdg-shell windows
open with server-side decorations, and `Super+Shift+E` exits. See `docs/ARCHITECTURE.md` for the design
and `docs/apimaps/` for the verified Smithay 0.7 API notes the code follows.

## Requirements

* Linux with a KMS driver. Developed and tested on an NVIDIA RTX 5090 with the open kernel module 610.57
  (`nvidia_drm.modeset=1 nvidia_drm.fbdev=1` on the kernel command line).
* Vulkan 1.3+ with `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`,
  `VK_KHR_external_{memory,semaphore,fence}_fd`, `VK_EXT_queue_family_foreign` and
  `VK_EXT_physical_device_drm`.
* A seat: systemd-logind or seatd (via libseat), plus libinput, libudev, libgbm, libdrm, libxkbcommon.
* Rust 1.80+ and `glslc` (shaderc) to compile the GLSL shaders. Prebuilt SPIR-V is committed under
  `shaders/prebuilt/` and used automatically when `glslc` is missing.

## Building

```sh
cargo build --release
```

## Running

Switch to a text console (for example `Ctrl+Alt+F3`), log in, and run:

```sh
cargo run --release
# or
./target/release/skarn
```

Skarn takes the seat through libseat, opens the primary GPU, enables every connected output at its
preferred mode and creates a Wayland socket (the name is logged and exported as `WAYLAND_DISPLAY`).
Clients started from another console can connect with that `WAYLAND_DISPLAY` and the same
`XDG_RUNTIME_DIR`.

Keybindings:

| Chord | Action |
|-------|--------|
| `Super+Shift+E` | Exit the compositor (works with either keysym case; the release is swallowed too) |
| `Ctrl+Alt+F1`..`F12` | Switch virtual terminal |

Pointer: click focuses and raises a window; wheel, finger and continuous scroll are forwarded with
v120 information. Cursor images come from the Xcursor theme (`XCURSOR_THEME`, `XCURSOR_SIZE`) or a
built-in arrow, and go to the hardware cursor plane.

### Renderer self test (no TTY needed)

```sh
cargo run -- --test-renderer            # uses /dev/dri/renderD128
cargo run -- --test-renderer /dev/dri/renderD129
```

This can run inside any existing session. It allocates GBM buffers on the render node, imports them
into Vulkan, renders clears, solid rectangles, textured quads with blending and every output transform,
waits on the exported `sync_file`, reads the pixels back and checks them. It also CPU-maps a linear
buffer to prove the GPU wrote straight into the dma-buf.

### Environment variables

| Variable | Effect |
|----------|--------|
| `RUST_LOG` | Log filter (default `info,skarn=debug`); plane assignment results are logged at debug level when they change |
| `SKARN_DRM_DEVICE` | Path of the DRM device to use instead of udev's primary GPU |
| `SKARN_DISABLE_DIRECT_SCANOUT=1` | Always composite; never put client buffers on planes |
| `SKARN_NO_OVERLAY_PLANES=1` | Ignore overlay planes (anvil and cosmic-comp do this on NVIDIA by default; Skarn keeps them on) |
| `SKARN_PRIMARY_SCANOUT_ANY=1` | Allow primary-plane scanout of client buffers whose format differs from the swapchain format |
| `SKARN_DISABLE_10BIT=1` | Do not try 10-bit swapchain formats |
| `SKARN_VK_VALIDATION=1` | Enable the Khronos validation layer (if installed) and log its messages |
| `XKB_DEFAULT_LAYOUT` etc. | Keyboard layout (standard xkbcommon variables) |

## Layout

```
src/main.rs          CLI entry
src/state.rs         Skarn state and all Wayland protocol handlers
src/shell.rs         xdg-shell, decorations, grabs, window placement, focus
src/input.rs         libinput -> seat dispatch, keybindings
src/cursor.rs        Xcursor loading, fallback arrow
src/backend/         libseat session, udev, DRM devices, outputs, frame scheduling, dma-buf feedback
src/render/          Vulkan renderer (Smithay renderer traits), shaders live in shaders/
docs/ARCHITECTURE.md Design contract between the modules
docs/apimaps/        Verified Smithay 0.7 API notes
```

## Roadmap

HDR (10/16-bit swapchains, `Colorspace`/`HDR_OUTPUT_METADATA`, color management), VRR, rounded
corners, blur, transparency, borders, multi-GPU.
