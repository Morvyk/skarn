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
3. **CPU only when unavoidable.** The pixel work on the CPU is uploading `wl_shm` buffers (damage
   tracked) and rasterising the titlebar text, icons and button glyphs, which happens once per
   change and is cached as a texture; every frame is composed on the GPU.

Current state: the Vulkan renderer, direct scanout on primary/overlay/cursor planes, keyboard and
pointer through Smithay, xdg-shell and XWayland windows with server-side decorations (titlebar with
icon, title and minimize/maximize/close buttons, resize borders, rounded corners, minimize,
`xdg_toplevel_icon_v1`), HDR output
modes (FP16 PQ swapchain, `Colorspace`/`HDR_OUTPUT_METADATA`, `hdr = "auto"`),
`wp_color_management_v1`, a live-reloaded config file (outputs, HDR, key bindings, decorations,
cursor, keyboard) and logging to stderr, journald and a rotated file. See `docs/ARCHITECTURE.md`
for the design, `docs/HDR.md` for the colour pipeline and `docs/apimaps/` for the verified Smithay
0.7 API notes the code follows.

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
cargo build --release --workspace
```

`--workspace` builds the programs Skarn starts next to it as well: `xdg-desktop-portal-skarn`
(screen sharing, global shortcuts, file dialogs) and `skarn-file-chooser`. A plain
`cargo build --release` builds Skarn alone, and Skarn then runs without its portal. `cargo run`
needs no flag: it starts Skarn through `tools/cargo-runner.sh`, which builds both first.

Applications reach the portal through xdg-desktop-portal, which routes to it only with two files
from `data/`: `skarn.portal` and `skarn-portals.conf`. `make install` installs them system-wide
with the programs (`PREFIX=/usr/local` by default), and packages do the same. A development build
needs nothing installed: when no system-wide installation provides both files, the portal writes
its own copies into `~/.local/share/xdg-desktop-portal` (`$XDG_DATA_HOME`) as it starts, and has
systemd restart an xdg-desktop-portal that started before they were there. `make install-user`
copies `data/` there by hand, and `SKARN_PORTAL_NO_ROUTING_INSTALL=1` keeps the portal from
writing. The portal replaces only copies it recognises as its own (one `make install-user` made,
or one that starts with its `# Installed by xdg-desktop-portal-skarn` line): to keep an edited
copy, delete that line.

The release profile is tuned for this machine: `opt-level = 3`, fat LTO, one codegen unit and
`-C target-cpu=native` (from `.cargo/config.toml`, so the binary is not portable to older CPUs;
delete that file for a generic build). Line tables are kept for readable backtraces.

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

Pointer: click focuses and raises a window; wheel, finger and continuous scroll are forwarded with
v120 information. `[input] accel_profile` picks libinput's acceleration (`"adaptive"`, its default,
or `"flat"` for raw 1:1 motion) and `accel_speed` the speed within it (-1 to 1, 0 being the
device's own rate); both apply to every pointing device, including one plugged in later, and are
re-applied on reload. Cursor images come from the Xcursor theme (`[general] cursor_theme`/`cursor_size`
in the config, else `XCURSOR_THEME`/`XCURSOR_SIZE`) or a built-in arrow, and go to the hardware
cursor plane.

### Cursor rules

The cursor has one source of truth: over a client surface it is exactly what that client asked
for, through `wl_pointer.set_cursor` (a custom surface, as Krita or a game's hidden cursor) or
`wp_cursor_shape_v1` (a named shape drawn from the Xcursor theme), and nothing else changes it.
The compositor only substitutes its own shape while the pointer is over a titlebar or resize
handle (resize arrows) and shows the arrow over the background. `zwp_pointer_constraints_v1` is
supported: a client can lock the pointer in place (it then only receives relative motion, which
is what games want) or confine it to a region; the constraint activates when the pointer is on
the surface and ends when it leaves, and a locked client's cursor position hint is honoured on
unlock.

Outputs can use fractional scales (`scale = 1.5`): clients supporting `wp_fractional_scale_v1`
render at that exact scale, others at the next integer and are scaled down, and the compositor
renders its titlebars, text and cursor at the exact physical resolution.

### Variable refresh rate

`vrr` per output is `"off"`, `"on"` or `"auto"`. `"auto"` turns adaptive sync on while a window
is fullscreen on that output and back off afterwards, which keeps the desktop at a steady rate
and gives games and video players adaptive sync. The connector's support is logged at startup;
on displays where switching needs a modeset it happens with the next frame after the change.

## Window management

Every window gets a server-side frame: a titlebar with the application icon on the left, the
title in the centre and minimize, maximize and close buttons on the right, inside a border
that surrounds the whole window. The outer corners are rounded (`corner_radius`), and so are
the titlebar's top corners and the client area's bottom ones, cut by the shader with an
antialiased edge; the border keeps its thickness around the curve.

* Drag the titlebar to move the window; double-click it to maximize or restore. Drag an edge or
  corner to resize (the cursor shows the direction). The resize handle is `resize_handle_width`
  wide, the border included: what the border does not cover is an invisible band outside it, so
  a thin border, or none at all (`border_width = 0`), still leaves an edge to grab.
* Maximized windows fill their output minus the titlebar and lose the border, the resize
  handle and the rounded corners; fullscreen windows (`toggle-fullscreen` or the client's request) have no frame at
  all. Both keep square edges so their buffers can still go straight onto a display plane.
  Rounding a window means compositing it instead, so set `corner_radius = 0` if you want
  direct scanout for every window.
* Minimized windows leave the screen (and are told they are suspended, so they stop rendering).
  Bring them back with `cycle-window` or `restore-window`; `cycle-window` also walks through the
  visible windows in least-recently-used order, like Alt+Tab without a switcher.
* The icon comes from `xdg_toplevel_icon_v1` (a themed name, or pixel buffers the client
  provides, copied out of the buffer as it arrives so a client that frees it early is not
  disconnected), else from the `Icon=` of the `.desktop` file matching the window's app id (looked
  up by file name, `StartupWMClass` and the last segment of reverse-DNS ids), resolved through
  the icon theme (`[decorations] icon_theme`, the GNOME setting or `hicolor`); PNG and SVG icons
  are supported.
* The title is shaped and rasterised with cosmic-text (fontconfig fonts, font fallback, emoji)
  when it changes and cached; long titles are shortened with an ellipsis. Colours, sizes, the
  font and the icon theme are in `[decorations]` and reload live.

Windows that draw their own decorations keep them. A window is only given a Skarn titlebar when
its client asks for server-side decorations, which is what `xdg-decoration` means by "if
compositor and client do not negotiate, clients continue to self-decorate": GTK and Electron
windows keep their header bars instead of getting a second titlebar, and their own buttons and
title drag work through the compositor's move, resize, maximize and close paths. X11 windows
follow their Motif hints the same way. They still get the border, rounded like every other
window's, and the resize handle, so they can be resized by dragging an edge; only the titlebar
is left to the client. With `border_width = 0` nothing is drawn around them and their corners
stay as they drew them, but the invisible handle remains.

## Panels, launchers and wallpapers (layer shell)

`zwlr_layer_shell_v1` surfaces are drawn around the windows: `overlay` (notifications, on-screen
displays) above everything, `top` (panels, launchers) above the windows, `bottom` and
`background` (docks, wallpapers) below them. What a panel reserves for itself with an exclusive
zone is taken out of the *work area*: maximized windows fill what is left, and new windows are
centred in it, so a bar is never covered. A fullscreen window covers every layer except the
overlay, and while nothing is on that layer it still goes straight to the display's plane.

Keyboard focus follows `keyboard_interactivity`: a surface asking for `exclusive` (a launcher,
a lock screen) is given the keyboard while it is mapped and cannot lose it to a click
elsewhere; `on_demand` takes it when clicked; `none` never receives keys. When the surface goes
away the focus returns to the topmost window.

## X11 applications (XWayland)

`[general] xwayland` (on by default) starts XWayland, and X11 windows then behave exactly like
Wayland ones: the same titlebar and border, the same buttons, the same key bindings, the same
move, resize, maximize, fullscreen and minimize paths. Menus and tooltips (override-redirect
windows) are left to place themselves and are never decorated or focused. The clipboard is
bridged both ways, so copy and paste works between X11 and Wayland clients. `DISPLAY` is
exported to everything Skarn spawns once the server is up.

X11 has one DPI for the whole screen, so Skarn runs XWayland at the scale of the first output and
tells X clients about it as a DPI: a scale of 1.5 becomes 144 dpi (96 × 1.5), published through
XSETTINGS, which GTK, Qt and Chromium read. The client draws 1.5× larger in pixels and the
compositor maps those pixels straight onto output pixels, so X11 windows are as sharp as native
ones and the same size as a Wayland window asking for the same logical size. Change `scale` and
save: the DPI follows and the X windows are reconfigured. With several outputs at different
scales, X clients still see the first one's DPI.

## Chromium-based browsers and Qt

A Chromium-based browser that uses Qt (the Qt appearance in its settings, or `--ui-toolkit=qt`)
chooses between its Qt 5 and Qt 6 shims at startup, and prefers Qt 6 only on KDE Plasma 6 or when
started with `--qt-version=6`. Everywhere else it loads Qt 5 and, on Wayland, passes it
`-platform wayland`, which wins over `QT_QPA_PLATFORM`, so without qt5-wayland installed Qt aborts
the browser before its first window. `[general] chromium_prefer_qt6` (on by default) therefore adds
`--qt-version=6` to `CHROME_EXTRA_FLAGS`, the variable Chromium reads extra switches from, for every
program Skarn starts and, with `export_environment`, for the programs D-Bus and systemd start while
Skarn runs. Chromium then tries Qt 6 first, and falls back to Qt 5 only when its Qt 6 shim or the Qt 6
libraries cannot be loaded. Once Qt 6 is loaded there is no going back: without its Wayland platform
plugin, which is the case with Qt older than 6.10 when qt6-wayland is not installed, Qt 6 aborts the
browser the same way. Install qt6-wayland then, or set `chromium_prefer_qt6 = false`.

* Only browsers that read `CHROME_EXTRA_FLAGS` are affected: Chrome, Chromium and Helium do (as
  their source shows, and for Helium 0.17 a run); Electron applications do not. Other Qt
  applications are built against one Qt version and are never affected.
* Under KDE Plasma 6 the switch changes nothing, since Chromium prefers Qt 6 there anyway. That
  matters because the exported value also reaches a Plasma session of the same user while Skarn
  runs.
* A `--qt-version` that Chromium acts on, 5 or 6 (`06` counts, as Chromium reads it), already in
  the `CHROME_EXTRA_FLAGS` Skarn inherited is kept. Chromium ignores any other value, logging an
  error (none, a blank instead of `=` as in `--qt-version 6`, `7`), so Skarn's switch goes after
  it, and the last one wins. One on a browser's command line is overridden: Chromium reads the
  variable after its command line.
* Switched off (a reload is enough), children get the `CHROME_EXTRA_FLAGS` Skarn inherited again,
  and so does the exported environment, where the variable is unset when Skarn inherited none. The
  alternatives are installing qt5-wayland, or putting `--qt-version=6` in a browser's flags file
  (`~/.config/helium-browser-flags.conf` for Helium's launcher).
* Switching it by a reload only reaches what starts afterwards: services already running keep the
  value they started with until they restart. That matters for xdg-desktop-portal in particular,
  which starts the browser for a link opened from another application: run
  `systemctl --user restart xdg-desktop-portal` after the reload.
* Skarn puts back what the shared environment held when it exits. After a crash its value stays in
  the systemd user environment until the user manager stops;
  `systemctl --user unset-environment CHROME_EXTRA_FLAGS` removes it.

## Configuration

Skarn reads `$XDG_CONFIG_HOME/skarn/config.toml` (usually `~/.config/skarn/config.toml`). The file is
optional: without it every output runs at its preferred mode in SDR and the only binding is
`Super+Shift+E` = exit. `config.example.toml` in this repository documents every key with its default;
copy it into place and edit it.

The config directory is watched with inotify, so every successful save is applied at once (outputs,
HDR mode and metadata, key bindings, cursor theme/size, keyboard repeat, all without restarting). A
file that does not parse is logged with its line and column and the previous configuration stays in
effect. `reload-config` can also be bound to a key. Unknown keys are errors, so typos are caught at
load time.

The tables, briefly (see the example file for details):

| Table | Keys |
|-------|------|
| `[general]` | `cursor_theme`, `cursor_size`, `repeat_delay` (600 ms), `repeat_rate` (25 Hz), `keyboard_layout`/`keyboard_variant`/`keyboard_model`/`keyboard_options`/`keyboard_rules` (the system's layout when unset), `xwayland` (true), `chromium_prefer_qt6` (true, see [Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)), `startup` (commands run once through `sh -c`) |
| `[outputs."DP-1"]` (or `"*"` for defaults) | `enabled`, `mode` (`"3840x2160@144"`, `"max"`), `position`, `scale` (`1.5`), `transform`, `hdr` (`"off"`/`"on"`/`"auto"`), `sdr_white` (203 cd/m²), `sdr_transfer`, `max_luminance`, `min_luminance`, `max_fall`, `auto_hdr_timeout`, `vrr` (`"off"`/`"on"`/`"auto"`) |
| `[input]` | `accel_profile` (`"adaptive"`/`"flat"`), `accel_speed` (-1 to 1, 0) |
| `[binds]` | `"Chord" = action` entries, see below |
| `[decorations]` | `titlebar_height` (30), `border_width` (4), `resize_handle_width` (8), `corner_radius` (10), `font`, `font_size` (13), `bold`, `icon_theme`, `active_background`, `active_text`, `inactive_background`, `inactive_text`, `active_border`, `inactive_border`, `button_hover`, `close_hover` (`"#rrggbb[aa]"`) |

### Key bindings

Chords are modifiers joined with `+` and one key: modifiers `Super` (`Logo`, `Mod4`, `Win`), `Shift`,
`Ctrl` (`Control`) and `Alt` (`Mod1`, `Meta`); the key is any xkb keysym name, case-insensitive
(`Return`, `e`, `F2`, `space`, `XF86AudioMute`). A binding matches on the layout-independent latin
keysym as well as the (lowered) modified keysym, so `Super+Shift+E` fires whether Shift produces `E`
or the layout is Cyrillic; the modifiers must match exactly (Caps/Num Lock are ignored). Intercepted
presses swallow their release too, so clients never see half a chord. Bindings are tried in the sorted
order of their chord strings (the table is a `BTreeMap`, not file order) and the first match wins, so
two chords that match the same press resolve to the one that sorts first.

```toml
[binds]
"Super+Shift+E" = "exit"
"Super+Return" = { spawn = "kitty" }                 # sh -c
"Super+D" = { spawn = ["fuzzel", "--no-icons"] }     # exec directly
"Super+Q" = "close-window"
"Super+H" = { toggle-hdr = "*" }                     # "*" = output under the pointer
"Super+Shift+R" = "reload-config"
"Super+M" = "toggle-maximize"
"Super+F" = "toggle-fullscreen"
"Super+N" = "minimize-window"
"Super+Shift+N" = "restore-window"
"Super+Tab" = "cycle-window"
"Super+F2" = { vt = 2 }
```

When `[binds]` has at least one entry it replaces the built-in `Super+Shift+E`, so keep an `exit`
binding; if none survives parsing the default one is added back and an error is logged.
`Ctrl+Alt+F1`..`F12` (virtual terminal switching) is built in and always available. Unknown keys
inside an action table (`{ spawn = "kitty", bogus = 1 }`) are parse errors.

Spawned processes are detached (own process group, stdio to `/dev/null`) and reaped by the
compositor once they exit, so they never become zombies; a program that cannot be started (a typo
in a bind) is logged and nothing else happens. They inherit `WAYLAND_DISPLAY` and get
`XDG_SESSION_TYPE=wayland` plus `XCURSOR_THEME`/`XCURSOR_SIZE` when the config sets a cursor theme or
size and `CHROME_EXTRA_FLAGS` with `--qt-version=6` (see
[Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)); `DISPLAY` is removed because there
is no X server.

## Logging

`tracing` output goes to three places, all filtered by `RUST_LOG` (default `info,skarn=debug`):

* stderr (the TTY Skarn was started from), compact format;
* journald with the syslog identifier `skarn`: `journalctl --user -t skarn` (or `journalctl -t skarn`
  when Skarn is not running under a user manager), skipped with a warning when the journal socket is
  unavailable;
* a daily-rotated file `$XDG_STATE_HOME/skarn/skarn.<date>.log` (`~/.local/state/skarn/`), with
  `skarn.log` linking to the current one; skipped with a warning when the directory cannot be created.

The config and log paths are logged at startup. `--test-renderer` logs to stderr only.

### Checking a config file

```sh
skarn --check-config                      # ~/.config/skarn/config.toml
skarn --check-config path/to/config.toml
```

Parses the file exactly as the compositor does and prints the outputs and bindings it
understood, or the error with its line and column. Exit status 1 on failure.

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
| `RUST_LOG` | Log filter for stderr, journald and the log file (default `info,skarn=debug`); plane assignment results are logged at debug level when they change |
| `XDG_CONFIG_HOME` | Config file location (`$XDG_CONFIG_HOME/skarn/config.toml`, default `~/.config/skarn/config.toml`) |
| `XDG_STATE_HOME` | Log file location (`$XDG_STATE_HOME/skarn/`, default `~/.local/state/skarn/`) |
| `SKARN_DRM_DEVICE` | Path of the DRM device to use instead of udev's primary GPU |
| `SKARN_DISABLE_DIRECT_SCANOUT=1` | Always composite; never put client buffers on planes |
| `SKARN_NO_OVERLAY_PLANES=1` | Ignore overlay planes (anvil and cosmic-comp do this on NVIDIA by default; Skarn keeps them on) |
| `SKARN_PRIMARY_SCANOUT_ANY=1` | Allow primary-plane scanout of client buffers whose format differs from the swapchain format |
| `SKARN_DISABLE_10BIT=1` | Do not try 10-bit swapchain formats |
| `SKARN_DISABLE_HDR=1` | Report every output as HDR-incapable and stay in SDR regardless of the config |
| `SKARN_VK_VALIDATION=1` | Enable the Khronos validation layer (if installed) and log its messages |
| `XKB_DEFAULT_LAYOUT` etc. | Keyboard layout (standard xkbcommon variables) |
| `CHROME_EXTRA_FLAGS` | Handed on to children; `[general] chromium_prefer_qt6` adds `--qt-version=6` unless it already holds a `--qt-version` of 5 or 6 |

## Layout

```
src/main.rs          CLI entry
src/state.rs         Skarn state and all Wayland protocol handlers
src/shell.rs         xdg-shell, decorations, grabs, window placement, focus
src/input.rs         libinput -> seat dispatch, key binding actions
src/config/          config file, key binding parsing, process spawning, inotify live reload
src/cursor.rs        Xcursor loading (arrow and resize shapes), fallback arrow
src/decor/           titlebars and borders: layout, hit testing, text (cosmic-text), icons
                     (xdg-toplevel-icon, .desktop files, icon themes, PNG/SVG), button glyphs
src/window.rs        the one place that knows whether a window is xdg-shell or X11
src/xwayland.rs      XWayland: the X11 window manager, DPI/scale, clipboard bridging
src/backend/         libseat session, udev, DRM devices, outputs, frame scheduling, dma-buf feedback
src/render/          Vulkan renderer (Smithay renderer traits), shaders live in shaders/
docs/ARCHITECTURE.md Design contract between the modules
docs/apimaps/        Verified Smithay 0.7 API notes
```

## Roadmap

Done: the Vulkan renderer with direct scanout, xdg-shell, XWayland, HDR (FP16/10-bit swapchains,
`Colorspace`/`HDR_OUTPUT_METADATA`, `hdr = "auto"`), `wp_color_management_v1`, the live-reloaded
config and logging, server-side decorations (titlebar, buttons, borders, rounded corners,
minimize, `xdg_toplevel_icon_v1`), fractional scaling, `wp_cursor_shape_v1`, pointer
constraints, variable refresh rate, client-side decoration support, `zwlr_layer_shell_v1`
(bars, launchers, wallpapers, notifications).

Remaining: blur, per-window transparency rules, a window switcher, keyboard-driven window
placement, linear-light compositing (blending currently happens in the encoded space), multi-GPU.
