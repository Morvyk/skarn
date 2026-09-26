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
cursor, keyboard), screen capture for grim-style tools, its own xdg-desktop-portal backend (screen
sharing, screenshots, global shortcuts and file dialogs, with the consent dialogs drawn by the
compositor) and logging to stderr, journald and a rotated file. See `docs/ARCHITECTURE.md` for the
design, `docs/PORTAL.md` for the portal, `docs/HDR.md` for the colour pipeline and `docs/apimaps/`
for the verified Smithay 0.7 API notes the code follows.

## Requirements

* Linux with a KMS driver. Developed and tested on an NVIDIA RTX 5090 with the open kernel module 610.57
  (`nvidia_drm.modeset=1 nvidia_drm.fbdev=1` on the kernel command line).
* Vulkan 1.3+ with `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`,
  `VK_KHR_external_{memory,semaphore,fence}_fd`, `VK_EXT_queue_family_foreign` and
  `VK_EXT_physical_device_drm`.
* A seat: systemd-logind or seatd (via libseat), plus libinput, libudev, libgbm, libdrm, libxkbcommon.
* Rust 1.80+ and `glslc` (shaderc) to compile the GLSL shaders. Prebuilt SPIR-V is committed under
  `shaders/prebuilt/` and used automatically when `glslc` is missing.
* For the portal and its file dialog (the whole workspace): Rust 1.88+, libclang and the
  libpipewire-0.3 headers to build; PipeWire, xdg-desktop-portal and xdg-desktop-portal-gtk (which
  serves every portal Skarn does not) at run time. Developed with PipeWire 1.6 and
  xdg-desktop-portal 1.22.

## Building

```sh
cargo build --release --workspace
```

`--workspace` builds the programs Skarn starts next to it as well: `xdg-desktop-portal-skarn`
(screen sharing, screenshots, global shortcuts, file dialogs) and `skarn-file-chooser`. A plain
`cargo build --release` builds Skarn alone: Skarn then starts whatever portal an earlier build left next
to it (however old), else the installed one, and runs without one only when neither exists. `cargo run`
needs no flag: it starts Skarn through `tools/cargo-runner.sh` (the Cargo runner set in
`.cargo/config.toml`), which builds both first with the same profile.

`make` builds the workspace in release mode, and `make install` installs Skarn under
`$(PREFIX)/bin`, the portal and the chooser under `$(LIBEXECDIR)/skarn/` (a directory baked in at
build time), the portal's routing files, the session entry `skarn.desktop` and the chooser's
hidden desktop entry, `$(DATADIR)/applications/skarn-file-chooser.desktop` (`PREFIX=/usr/local` by
default; packages use `PREFIX=/usr LIBEXECDIR=/usr/lib` or `LIBEXECDIR=/usr/libexec`). A
development build needs nothing installed: see [The portal](#the-portal).

The release profile is tuned for this machine: `opt-level = 3`, fat LTO, one codegen unit and
`-C target-cpu=native` (from `.cargo/config.toml`, so the binary is not portable to older CPUs;
delete its `rustflags` line for a generic build, and keep the `runner` below it). Line tables are
kept for readable backtraces.

## Running

Switch to a text console (for example `Ctrl+Alt+F3`), log in, and run:

```sh
cargo run --release
# or, after cargo build --release --workspace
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

## Screen capture

Screenshot and recording tools capture through ext-image-copy-capture-v1 (with
ext-image-capture-source-v1 and ext-foreign-toplevel-list-v1): grim ≥ 1.5 (`grim`, `grim -o DP-1`,
`grim -T <window>`), wl-screenrec, OBS's wlrobs. wlr-screencopy is not implemented. An output is
captured as the screen shows it, a fullscreen window on a plane included; a window as its client
drew it, without Skarn's titlebar, border or rounded corners. Captures are 8-bit sRGB: HDR content
is clipped at SDR reference white. Skarn's own dialogs and indicator never appear in a capture, and
an idle screen costs a capturing client nothing: frames come when something changed.

`[capture] clients` decides who may capture directly. `"unsandboxed"` (the default) lets every
client that did not connect through a sandbox's security context capture, as on wlroots
compositors; `"portal"` leaves capturing to the portal, so every capture asks first. Sandboxed
(Flatpak) and X11 applications never see the capture protocols and go through the portal. While
anything captures the screen for more than half a second, `[capture] indicator` (on by default)
shows a "Sharing your screen" pill in the top-right corner of every output; the `stop-sharing`
action ends every capture at once.

## The portal

Browsers, OBS, Flatpak applications and most toolkits share the screen, take screenshots, bind
global shortcuts and open file dialogs through xdg-desktop-portal, which hands each request to a
backend. Skarn's backend is `xdg-desktop-portal-skarn`; everything it does not implement goes to
xdg-desktop-portal-gtk. `docs/PORTAL.md` describes it in full; in short:

* **Skarn starts it**, with `[general] portal = true` (the default), and restarts it when it
  dies. It gets its Wayland connection from Skarn as one end of a socket pair (`WAYLAND_SOCKET`),
  which is the whole of its privilege: nothing else can connect as the portal. That is also why
  there is **no D-Bus service file and no systemd unit** for it: a D-Bus-activated instance would
  have no privileged connection, and would race the real one for its bus name.
* **Routing.** The frontend routes to the portal only with two files from `data/`:
  `skarn.portal` (the interfaces it implements) and `skarn-portals.conf` (ScreenCast, Screenshot,
  GlobalShortcuts and FileChooser to Skarn, everything else to gtk), which it reads while
  `XDG_CURRENT_DESKTOP` names `skarn`, as Skarn sets it for its children and the session.
  `make install` installs them system-wide. Without a system-wide installation the portal writes its
  own copies into `~/.local/share/xdg-desktop-portal/` (`$XDG_DATA_HOME`) at startup, so a
  `cargo run` needs nothing installed; `make install-user` does the same by hand and is optional,
  and `SKARN_PORTAL_NO_ROUTING_INSTALL=1` keeps the portal from writing. It replaces only copies
  it recognises as its own; to keep an edited copy, delete its first two comment lines.
* **The session environment.** With `[general] export_environment = true` (the default) the
  portal exports `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP=skarn` and the rest of the
  session environment to D-Bus-activated services and the systemd user manager, and has systemd
  restart an xdg-desktop-portal that was started for another desktop, before the portal was
  there, or before its routing files were installed (`SKARN_PORTAL_NO_XDP_RESTART=1` turns the
  restart off). `DISPLAY` is exported empty, which unsets it, until XWayland is up, then as
  XWayland's; it stays empty while `[general] xwayland` is off or once XWayland is gone for good. Skarn puts back what it found
  there when it exits. Switched off while Skarn runs, the export only stops: what went out stays
  until the exit, so set it to `false` before starting Skarn next to another desktop of yours.
* **Screen sharing.** Skarn's picker asks which monitors, "All monitors" (every output as laid
  out, in one stream) or windows to share, with live thumbnails, a "Show cursor" switch and, when
  the application asks to keep the choice, a "Remember" switch (on by default): "Remember this
  selection" gives the application a restore token that shares the same monitors and windows again
  next time without asking, and "Remember while the app runs" (when it asks only for that) keeps
  the choice until it exits. Streams go through PipeWire as dma-bufs where the consumer takes them; the cursor
  can be embedded or sent as metadata.
* **Screenshots** show the same picker for one source; a request that is not interactive, from
  an application the user allowed in xdg-desktop-portal's Access dialog, takes every monitor
  without asking. They are saved to `Screenshots/` in the pictures directory. **PickColor** shows
  a crosshair colour picker.
* **Global shortcuts.** Skarn asks in its shortcuts dialog which keys an application gets, and
  the portal remembers the answer in `~/.config/skarn/global-shortcuts.toml`. A trigger needs
  Super, Ctrl or Alt, or a key that types nothing (F1–F24, `XF86` media and hardware keys, Print,
  Pause, Scroll Lock); Skarn's own `[binds]` and the VT switches always win.
* **File dialogs** are `skarn-file-chooser`, an iced dialog that Skarn places over the
  application's window. Its sidebar shows the user directories, the bookmarks of both GTK
  (`~/.config/gtk-3.0/bookmarks`) and KDE (Dolphin's places, `~/.local/share/user-places.xbel`)
  and the mounted volumes; it follows changes to the folder on show, takes its colours and font
  from `[decorations]`, and remembers each application's last folder. It is English only and has
  no screen reader support: to use GTK's dialog instead, route FileChooser to `gtk` in a
  `~/.config/xdg-desktop-portal/skarn-portals.conf` (see `docs/PORTAL.md`).
* **Consent.** Skarn's dialogs are system-modal and drawn over everything, so no application can
  cover or answer them; Esc cancels, and an application whose dialog the user just dismissed is
  not asked again for a few seconds. `xdg-desktop-portal-skarn permissions list` shows the
  remembered screencasts and shortcuts, and `permissions revoke APP_ID` takes them back (the
  portal is not in `PATH`: run `/usr/lib/skarn/xdg-desktop-portal-skarn`, or wherever
  `$(LIBEXECDIR)/skarn` is, or `target/release/xdg-desktop-portal-skarn` in a source tree).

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
HDR mode and metadata, key bindings, cursor theme/size, keyboard repeat, the capture policy, the
portal, all without restarting). A
file that does not parse is logged with its line and column and the previous configuration stays in
effect. `reload-config` can also be bound to a key. Unknown keys are errors, so typos are caught at
load time.

The tables, briefly (see the example file for details):

| Table | Keys |
|-------|------|
| `[general]` | `cursor_theme`, `cursor_size`, `repeat_delay` (600 ms), `repeat_rate` (25 Hz), `keyboard_layout`/`keyboard_variant`/`keyboard_model`/`keyboard_options`/`keyboard_rules` (the system's layout when unset), `xwayland` (true), `portal` (true: start xdg-desktop-portal-skarn, see [The portal](#the-portal)), `export_environment` (true: export the session environment to D-Bus and systemd), `chromium_prefer_qt6` (true, see [Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)), `startup` (commands run once through `sh -c`, once the portal is ready or after 2 s) |
| `[outputs."DP-1"]` (or `"*"` for defaults) | `enabled`, `mode` (`"3840x2160@144"`, `"max"`), `position`, `scale` (`1.5`), `transform`, `hdr` (`"off"`/`"on"`/`"auto"`), `sdr_white` (203 cd/m²), `sdr_transfer`, `max_luminance`, `min_luminance`, `max_fall`, `auto_hdr_timeout`, `vrr` (`"off"`/`"on"`/`"auto"`) |
| `[input]` | `accel_profile` (`"adaptive"`/`"flat"`), `accel_speed` (-1 to 1, 0) |
| `[binds]` | `"Chord" = action` entries, see below |
| `[decorations]` | `titlebar_height` (30), `border_width` (4), `resize_handle_width` (8), `corner_radius` (10), `font`, `font_size` (13), `bold`, `icon_theme`, `active_background`, `active_text`, `inactive_background`, `inactive_text`, `active_border`, `inactive_border`, `button_hover`, `close_hover` (`"#rrggbb[aa]"`); Skarn's dialogs and the file chooser use them too |
| `[capture]` | `clients` (`"unsandboxed"`/`"portal"`: who may capture without the portal, see [Screen capture](#screen-capture)), `indicator` (true: show the sharing indicator) |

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
"Super+Shift+Escape" = "stop-sharing"                # end every screen capture
"Super+F2" = { vt = 2 }
```

When `[binds]` has at least one entry it replaces the built-in `Super+Shift+E`, so keep an `exit`
binding; if none survives parsing the default one is added back and an error is logged.
`Ctrl+Alt+F1`..`F12` (virtual terminal switching) is built in and always available. Unknown keys
inside an action table (`{ spawn = "kitty", bogus = 1 }`) are parse errors.

Spawned processes are detached (own process group, stdio to `/dev/null`) and reaped by the
compositor once they exit, so they never become zombies; a program that cannot be started (a typo
in a bind) is logged and nothing else happens. They inherit `WAYLAND_DISPLAY` and get
`XDG_SESSION_TYPE=wayland`, `XDG_SESSION_DESKTOP=skarn` and `XDG_CURRENT_DESKTOP=skarn` (an inherited
value that lists `skarn`, like `skarn:wlroots`, is kept), `XCURSOR_THEME`/`XCURSOR_SIZE` when the
config sets a cursor theme or size, `CHROME_EXTRA_FLAGS` with `--qt-version=6` (see
[Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)) and XWayland's `DISPLAY` once it
is up; an inherited `DISPLAY` is removed.

## Logging

`tracing` output goes to three places, all filtered by `RUST_LOG` (default `info,skarn=debug`):

* stderr (the TTY Skarn was started from), compact format;
* journald with the syslog identifier `skarn`: `journalctl --user -t skarn` (or `journalctl -t skarn`
  when Skarn is not running under a user manager), skipped with a warning when the journal socket is
  unavailable;
* a daily-rotated file `$XDG_STATE_HOME/skarn/skarn.<date>.log` (`~/.local/state/skarn/`), with
  `skarn.log` linking to the current one; skipped with a warning when the directory cannot be created.

The config and log paths are logged at startup. `--test-renderer` logs to stderr only. The portal
logs to journald as `xdg-desktop-portal-skarn` and to `portal.<date>.log` in the same directory,
filtered by `SKARN_PORTAL_LOG`; what it and the file chooser write to stderr ends up in Skarn's
log. See `docs/PORTAL.md`.

### Checking a config file

```sh
skarn --check-config                      # ~/.config/skarn/config.toml
skarn --check-config path/to/config.toml
```

Parses the file exactly as the compositor does and prints what it understood (the general,
keyboard, input, capture and decoration settings, the outputs and the bindings), or the error with
its line and column. Exit status 1 on failure.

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
| `XDG_CURRENT_DESKTOP` | Kept for children and the exported environment when one of its entries is `skarn`, else replaced by `skarn` |
| `SKARN_PORTAL=/path` | The portal binary to start instead of `xdg-desktop-portal-skarn` next to `skarn` or in the helper directory (development) |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` | Development: regular clients may bind the portal protocol too (`xdg-desktop-portal-skarn --dev`); every such bind is logged as an error |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | Do not restart an xdg-desktop-portal still running with Skarn's environment when Skarn exits (the portal reads it too, see below) |
| `SKARN_DEBUG_THUMBNAILS=1` | Give every output, window and the workspace a live thumbnail and show them in a strip at the top-left of every output |
| `SKARN_LIBEXECDIR` (build time) | The directory of the portal and the file chooser baked into Skarn and the portal (default `/usr/lib/skarn`; the Makefile sets `$(LIBEXECDIR)/skarn`) |

The portal and the file chooser read variables of their own; `docs/PORTAL.md` has the details.
The portal's switches are on when set to anything but empty, `0`, `false` or `no`.

| Variable | Read by | Effect |
|----------|---------|--------|
| `WAYLAND_SOCKET` | portal | The privileged connection Skarn hands down; without it (and `--dev`) the portal exits 1 |
| `SKARN_PORTAL_LOG` | portal | Log filter in `RUST_LOG` syntax (default `info,xdg_desktop_portal_skarn=debug`); `RUST_LOG` is not read |
| `SKARN_PORTAL_LOG_STDERR=1` | portal | Log to stderr, i.e. Skarn's log, as well |
| `SKARN_PORTAL_NO_ROUTING_INSTALL=1` | portal | Never write the routing files into `$XDG_DATA_HOME/xdg-desktop-portal` |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | portal | Never restart a stale xdg-desktop-portal or xdg-desktop-portal-gtk |
| `SKARN_PORTAL_NO_METADATA=1` | portal | Never offer the Metadata cursor mode (the pointer beside the frames) |
| `SKARN_PORTAL_MAX_FPS=N` | portal | Offer streams at most N frames a second (default: the source's refresh, at most 240) |
| `SKARN_PORTAL_FORCE_SHM=1` | portal | Never offer dma-bufs to PipeWire consumers |
| `SKARN_PORTAL_TEST_FAIL_IMPORT=1` | portal | Test: fail every dma-buf import, to exercise the fallback to shm |
| `SKARN_PORTAL_AUTOPICK=DP-1` or `first` | portal | Development builds only: share that output without the picker |
| `SKARN_FILE_CHOOSER=/abs/path` | portal | The file chooser to run |
| `PIPEWIRE_DEBUG` | portal | libpipewire's own logging |
| `SKARN_FILE_CHOOSER_LOG` | chooser | Log filter in `RUST_LOG` syntax (default `warn,skarn_file_chooser=info`) |
| `SKARN_FC_TRACE_STARTUP=1` | chooser | Log the steps from its start to its first frame |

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
src/backend/         libseat session, udev, DRM devices, outputs, frame scheduling, dma-buf feedback,
                     overlays
src/render/          Vulkan renderer (Smithay renderer traits), shaders live in shaders/
src/client.rs        client roles (regular, portal, dialog, sandboxed), wp_security_context_v1
src/capture/         screen capture protocols, capture rendering, mirrors, thumbnails, policy
src/portal/          the portal's supervisor, session environment, skarn_portal_v1, shortcut grabs,
                     dialog clients
src/ui/              Skarn's own dialogs (picker, shortcuts dialog, colour picker), the sharing
                     indicator, the widget kit
src/foreign.rs       xdg-foreign v1 and v2 (parent windows for portal dialogs)
src/hooks.rs         notifications that cross subsystems
protocols/           skarn-protocols: the private skarn_portal_v1 protocol, portal-probe
portal/              xdg-desktop-portal-skarn, the portal backend
file-chooser/        skarn-file-chooser, the portal's file dialog (iced)
data/                routing files, session entry, the chooser's desktop file
tools/cargo-runner.sh builds the portal and the chooser before `cargo run` starts Skarn
docs/ARCHITECTURE.md Design contract between the modules
docs/PORTAL.md       The portal: setup, behaviour, configuration, troubleshooting, testing
docs/design/portal/  The portal's design and its contract
docs/apimaps/        Verified Smithay 0.7 API notes
```

## Roadmap

Done: the Vulkan renderer with direct scanout, xdg-shell, XWayland, HDR (FP16/10-bit swapchains,
`Colorspace`/`HDR_OUTPUT_METADATA`, `hdr = "auto"`), `wp_color_management_v1`, the live-reloaded
config and logging, server-side decorations (titlebar, buttons, borders, rounded corners,
minimize, `xdg_toplevel_icon_v1`), fractional scaling, `wp_cursor_shape_v1`, pointer
constraints, variable refresh rate, client-side decoration support, `zwlr_layer_shell_v1`
(bars, launchers, wallpapers, notifications), screen capture (ext-image-copy-capture-v1 with
cursor sessions, `wp_security_context_v1`, xdg-foreign) and the portal backend (ScreenCast with
restore tokens, Screenshot and PickColor, GlobalShortcuts, FileChooser, the sharing indicator).

Remaining: blur, per-window transparency rules, a window switcher, keyboard-driven window
placement, linear-light compositing (blending currently happens in the encoded space), multi-GPU.
