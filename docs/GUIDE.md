# Skarn

Skarn is a floating Wayland compositor written in Rust on top of
[Smithay](https://github.com/Smithay/smithay) 0.7 with its own Vulkan renderer. It runs on KMS/DRM
only: there is no nested (winit/X11) mode and no EGL or OpenGL anywhere in the process. (For tests
it also runs headless, on offscreen outputs; see [Headless mode and the end-to-end tests](#headless-mode-and-the-end-to-end-tests).)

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

Current state:

* **The compositor**: the Vulkan renderer, direct scanout on primary/overlay/cursor planes, keyboard
  and pointer through Smithay, xdg-shell and XWayland windows with server-side decorations (titlebar
  with icon, title and minimize/maximize/close buttons, resize borders, rounded corners,
  `xdg_toplevel_icon_v1`), HDR output modes (FP16/10-bit PQ swapchain, `Colorspace`/`HDR_OUTPUT_METADATA`,
  `hdr = "auto"`), `wp_color_management_v1`, variable refresh rate, fractional scaling and a
  live-reloaded config file.
* **Window management**: numbered and special (scratchpad) workspaces, each on one output; a
  universal set of default key bindings that the config is merged over; `Super` + drag to move and
  resize windows; optional focus follows mouse.
* **What a desktop shell needs**: layer shell, ext-workspace, wlr-foreign-toplevel-management,
  live window previews (hyprland-toplevel-export), a session lock (ext-session-lock), idle
  notification and inhibition, switching the screens off (DPMS), xdg-activation, the primary
  selection and clipboard managers (data-control), keyboard-shortcuts-inhibit and virtual
  keyboards and pointers.
* **An IPC**: a JSON socket and the `skarn msg` command that query and drive everything above, with
  an event stream for bars and scripts.
* **A screenshot tool** of its own: the screen freezes, you select and annotate, and Skarn renders
  the image itself, with HDR content rolled off to SDR instead of clipped.
* **A native panel** (opt-in, `[general] panel = true`): a bar along the bottom with a launcher,
  workspaces, open applications with live previews, a system tray, notifications, a mixer, a control
  centre and a clock, plus the notification server, a lock screen checked by PAM, the polkit dialog,
  a clipboard history and the wallpaper with its picker, all drawn by Skarn itself, with two small
  sandboxed helper programs for D-Bus, PipeWire, the network and untrusted images.
* **Window, layer and panel effects**: `[[window_rule]]`, `[[layer_rule]]` and the panel's
  `[panel.effects]` give windows, layer-shell surfaces (rofi, a Quickshell bar) and the native panel an
  opacity and a blurred background, with `ext-background-effect-v1` and KDE's blur protocol for
  applications that ask; the blur is computed in linear light and only re-runs when something behind
  it changes (`docs/EFFECTS.md`).
* **Screen capture and the portal**: ext-image-copy-capture for grim-style tools, and its own
  xdg-desktop-portal backend (screen sharing, screenshots, global shortcuts and file dialogs, with the
  consent dialogs drawn by the compositor).
* Logging to stderr, journald and a rotated file.

The documents:

| Document | Describes |
|----------|-----------|
| `docs/WORKSPACES.md` | workspaces, the default bindings and how `[binds]` merges over them, pointer bindings, the shell protocols, the lock, idle, DPMS and selections |
| `docs/IPC.md` | the socket, every method, action and event, the security classes, `skarn msg`, using it from Quickshell and from Rust |
| `docs/SCREENSHOT.md` | the screenshot tool and its editor, `[screenshot]`, taking screenshots from programs |
| `docs/SWITCHER.md` | the Alt+Tab window switcher: keys, `[switcher]`, which windows and in which order, limitations |
| `docs/PORTAL.md` | the portal backend |
| `docs/PANEL.md` | the native panel: enabling it, every part, every `[panel]` key, the helpers and their sandbox, moving from the Quickshell port, troubleshooting |
| `docs/UI-KIT.md` | the widget kit and the panel host: for people who change what Skarn draws itself |
| `docs/EFFECTS.md` | window, layer and panel effects: every key of `[blur]`, the rule tables and `[panel.effects]`, matching, how opacity and blur work, recipes (the bar, kitty, rofi, a Quickshell bar), performance, troubleshooting |
| `docs/HDR.md` | the colour pipeline, HDR output, blending and blur in PQ, and the screenshot's tone curve |
| `docs/ARCHITECTURE.md` | the design: how the modules fit together |
| `e2e/README.md`, `docs/S1-TTY-CHECKLIST.md`, `docs/S2-TTY-CHECKLIST.md`, `docs/EFX-TTY-CHECKLIST.md`, `docs/ALT-TAB-TTY-CHECKLIST.md` | the headless end-to-end suite, and what only a real session can check (S1's shell, S2's panel, the effects, the window switcher) |
| `docs/design/` | the designs and contracts the code was built from; `docs/apimaps/` the verified Smithay 0.7 API notes |

## Requirements

* Linux with a KMS driver. Developed and tested on an NVIDIA RTX 5090 with the open kernel module 610.57
  (`nvidia_drm.modeset=1 nvidia_drm.fbdev=1` on the kernel command line).
* Vulkan 1.3+ with `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`,
  `VK_KHR_external_{memory,semaphore,fence}_fd`, `VK_EXT_queue_family_foreign` and
  `VK_EXT_physical_device_drm`.
* A seat: systemd-logind or seatd (via libseat), plus libinput, libudev, libgbm, libdrm, libxkbcommon.
* Rust 1.80+ and `glslc` (shaderc) to compile the GLSL shaders. Prebuilt SPIR-V is committed under
  `shaders/prebuilt/` and used automatically when `glslc` is missing.
* `mold` and `clang` to link: `.cargo/config.toml` links through clang with `-fuse-ld=mold` (see
  [Building](#building) to go without).
* For the portal and its file dialog (the whole workspace): Rust 1.88+, libclang and the
  libpipewire-0.3 headers to build; PipeWire, xdg-desktop-portal and xdg-desktop-portal-gtk (which
  serves every portal Skarn does not) at run time. Developed with PipeWire 1.6 and
  xdg-desktop-portal 1.22.
* For the native panel (`[general] panel = true`, see [The native panel](#the-native-panel)): a Nerd
  Font (`JetBrainsMono Nerd Font` by default; Arch: `ttf-jetbrains-mono-nerd`), PipeWire (with
  WirePlumber), polkit 126+ and PAM 1.4+ (`libpam`); optionally `libqalculate` (`qalc`), `curl`
  (weather, exchange rates), `xdg-utils` and `xdg-terminal-exec`.
* Optional at run time: `tesseract` for the screenshot editor's OCR, a notification server for
  screenshot notifications (they go through the portal), and a terminal for `{ spawn = "${TERMINAL:-kitty}" }`
  if you bind one.

## Building

**Arch Linux:** `packaging/arch/PKGBUILD` builds the latest commit from GitHub in release and installs
everything `make install` does (Skarn, the panel's helpers, skarn-auth and its PAM service, the
portal and its file chooser, skarn-settings, the session entry for display managers):

```sh
cd packaging/arch && makepkg -si
```

Its dependencies are the libraries the programs link and load and what the defaults run (XWayland,
xdg-desktop-portal, polkit, the panel's Nerd Font); the rest are optdepends.

```sh
cargo build --release --workspace
```

`--workspace` builds the programs Skarn starts next to it as well: `xdg-desktop-portal-skarn`
(screen sharing, screenshots, global shortcuts, file dialogs), `skarn-file-chooser` and the native
panel's helpers `skarn-panel-helper` and `skarn-auth`, besides the `skarn-ipc` library and the
end-to-end suite's test clients. A plain `cargo build --release` builds
Skarn alone (`skarn msg` is part of it): Skarn then starts whatever portal an earlier build left next
to it (however old), else the installed one, and runs without one only when neither exists. `cargo run`
needs no flag: it starts Skarn through `tools/cargo-runner.sh` (the Cargo runner set in
`.cargo/config.toml`), which builds both first with the same profile.

`make` builds the workspace in release mode, and `make install` installs Skarn under
`$(PREFIX)/bin`, the portal, the chooser and the two panel helpers under `$(LIBEXECDIR)/skarn/` (a
directory baked in at build time), the lock screen's PAM service `skarn-lock` under `$(PAMDIR)`
(`/etc/pam.d`, two `pam_unix` lines; it refuses a `skarn-auth` built with test seams), the portal's routing files, the session entry `skarn.desktop` and the chooser's
hidden desktop entry, `$(DATADIR)/applications/skarn-file-chooser.desktop` (`PREFIX=/usr/local` by
default; packages use `PREFIX=/usr LIBEXECDIR=/usr/lib` or `LIBEXECDIR=/usr/libexec`). A
development build needs nothing installed: see [The portal](#the-portal). `make check` runs
`cargo test --workspace` and `make e2e` the end-to-end suite
([below](#headless-mode-and-the-end-to-end-tests)).

The release profile is tuned for this machine: `opt-level = 3`, fat LTO, one codegen unit and
`-C target-cpu=native` (from `.cargo/config.toml`, so the binary is not portable to older CPUs;
delete the `"-C", "target-cpu=native"` pair from its `rustflags` for a generic build, and keep the
`runner` below it). Line tables are kept for readable backtraces.

Every profile links with mold through clang (`linker` and `-fuse-ld=mold` in the same
`[target.x86_64-unknown-linux-gnu]` table of `.cargo/config.toml`). Without mold or clang, delete
the `linker` line and the `"-C", "link-arg=-fuse-ld=mold"` pair: Rust's default linker then links
the same binaries, only more slowly.

For trying a change at full speed without the release profile's long fat-LTO link, the
`release-dev` profile is `release` with thin LTO, 16 codegen units and incremental compilation:

```sh
cargo run --profile release-dev    # target/release-dev/skarn and its helpers
cargo build --profile release-dev --workspace
```

Dev builds (`cargo build`, `cargo test`) keep line tables for Skarn's own crates, so backtraces
still name file and line, and no debug info for dependencies.

## Running

Switch to a text console (for example `Ctrl+Alt+F3`), log in, and run:

```sh
cargo run --release
# or, after cargo build --release --workspace
./target/release/skarn
```

Skarn takes the seat through libseat, opens the primary GPU, enables every connected output at its
preferred mode and creates a Wayland socket (the name is logged and exported as `WAYLAND_DISPLAY`)
and, next to it, the IPC socket (`$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`, exported as
`SKARN_SOCKET`). Clients started from another console can connect with that `WAYLAND_DISPLAY` and the
same `XDG_RUNTIME_DIR`. A tap of `Super` opens the panel's launcher and `Super+Shift+E` leaves; the other
keys are under [Key bindings](#key-bindings).

Pointer: click focuses and raises a window; `Super` + left drag moves the window under the pointer
and `Super` + right drag resizes it; wheel, finger and continuous scroll are forwarded with v120
information. `[input] focus_follows_mouse = true` gives the keyboard to the window the pointer moves
onto, without raising it. `[input] accel_profile` picks libinput's acceleration (`"flat"`, Skarn's
default, for raw 1:1 motion, or libinput's own `"adaptive"`) and `accel_speed` the speed within it (-1 to 1, 0 being the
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
is fullscreen on that output and back off two seconds after it stops covering the output, which
keeps the desktop at a steady rate and gives games and video players adaptive sync. (The delay
keeps the switch away from a quitting game's GPU teardown, which on NVIDIA could crash the GPU
firmware.) The connector's support is logged at startup;
on displays where switching needs a modeset it happens with the next frame after the change.

## Window management

Skarn is a floating compositor: windows sit where they are put, overlap, and are moved and resized
with the pointer. Every window gets a server-side frame: a titlebar with the application icon on the
left, the title in the centre and minimize, maximize and close buttons on the right, inside a border
that surrounds the whole window. The outer corners are rounded (`corner_radius`), and so are
the titlebar's top corners and the client area's bottom ones, cut by the shader with an
antialiased edge; the border keeps its thickness around the curve.

* Drag the titlebar to move the window, or hold `Super` and drag anywhere in it; double-click the
  titlebar to maximize or restore. Drag an edge or corner to resize (the cursor shows the
  direction), or hold `Super` and drag with the right button. The resize handle is
  `resize_handle_width` wide, the border included: what the border does not cover is an invisible
  band outside it, so a thin border, or none at all (`border_width = 0`), still leaves an edge to
  grab.
* Maximized windows fill their output's work area (what the panels leave) minus the titlebar and
  lose the border, the resize handle and the rounded corners; fullscreen windows
  (`toggle-fullscreen` or the client's request) have no frame at all. Both keep square edges so
  their buffers can still go straight onto a display plane. Rounding a window means compositing it
  instead, so set `corner_radius = 0` if you want direct scanout for every window.
* Minimized windows leave the screen (and are told they are suspended, so they stop rendering).
  Bring them back with `restore-window` (the minimize button's window list, or a bind) or `cycle-window`, which
  also walks through the windows of the focused output in least-recently-used order, like Alt+Tab
  without a switcher.
* The icon comes from `xdg_toplevel_icon_v1` (a themed name, or pixel buffers the client
  provides, copied out of the buffer as it arrives so a client that frees it early is not
  disconnected), else from the `Icon=` of the `.desktop` file matching the window's app id (looked
  up by file name, `StartupWMClass` and the last segment of reverse-DNS ids), resolved through
  the icon theme (`[decorations] icon_theme`, the GNOME setting or `hicolor`); PNG and SVG icons
  are supported. An X11 window without a desktop entry (a Wine or Proton game) shows its
  `_NET_WM_ICON`.
* The title is shaped and rasterised with cosmic-text (fontconfig fonts, font fallback, emoji)
  when it changes and cached; long titles are shortened with an ellipsis. Colours, sizes, the
  font and the icon theme are in `[decorations]` and reload live.
* A window that asks to be brought forward (xdg-activation: a link opened in a browser, a
  notification clicked) is activated only with a token the user gave it (a program Skarn started,
  or a client that had the keyboard focus); otherwise it is marked urgent, for a bar to show, and
  the focus stays where it is.

Windows that draw their own decorations keep them. A window is only given a Skarn titlebar when
its client asks for server-side decorations, which is what `xdg-decoration` means by "if
compositor and client do not negotiate, clients continue to self-decorate": GTK and Electron
windows keep their header bars instead of getting a second titlebar, and their own buttons and
title drag work through the compositor's move, resize, maximize and close paths. X11 windows
follow their Motif hints the same way. They still get the border, rounded like every other
window's, and the resize handle, so they can be resized by dragging an edge; only the titlebar
is left to the client. With `border_width = 0` nothing is drawn around them and their corners
stay as they drew them, but the invisible handle remains.

### Workspaces

Workspaces are numbered (1 … 9999, optionally named) or special (`special:NAME`, scratchpads shown
over an output's workspace). Every workspace is on one output at a time; every output shows one
numbered workspace and at most one special one, and the windows of the others are hidden where
they were left. `Super+1` … `Super+9` show a workspace on the focused output (the one the pointer is
on, by default) and `Super+Shift+1` … `Super+Shift+9` send the focused window there. A workspace
shown on another output is brought over and the two outputs swap (`[workspaces] on_other_output`).
Activating a window on a hidden workspace (a taskbar click, a notification) shows that workspace.
Rules give workspaces names, home outputs and persistence:

```toml
[workspaces.rules]
"1" = { name = "web", output = "DP-1", persistent = true }
"special:magic" = { output = "DP-1" }
```

Unplugging an output moves its workspaces to another one, and plugging it back brings home the ones
it was showing. `docs/WORKSPACES.md` has every rule, the reference syntax (`"+1"`, `"name:web"`,
`"previous"`, …) and the `[workspaces]` keys.

## Key bindings

Skarn's default set is small on purpose: leaving, closing and fullscreening a window, the workspaces,
the screenshot, moving and resizing with `Super`, and a way back from an application that holds the
keyboard. Everything else (a terminal, maximizing by key, moving windows between outputs...) is yours
to add;
`config.example.toml` lists the common ones commented out under its `[binds]`. With the native panel
on (the default), a second set adds the launcher, the clipboard manager, the wallpaper picker, the
media keys and the brightness keys: see below.

| Chord | Action |
|-------|--------|
| `Super+Shift+E` | exit |
| `Alt+F4` | close the focused window |
| `Super+F11` | toggle fullscreen |
| `Super+Left` / `Super+Right` | snap the focused window to the left / right half (again: on to the next output, or back) |
| `Super+Up` / `Super+Down` | maximize (a half: its top quarter) / restore (a half: its bottom quarter) |
| `Super+1` … `Super+9` | show workspace 1 … 9 |
| `Super+Shift+1` … `Super+Shift+9` | move the focused window to workspace 1 … 9, and follow it |
| `Print` | the screenshot editor (frozen screen; saved to `$XDG_PICTURES_DIR/Screenshots` and copied) |
| `Super+Escape` | take the keyboard back from an application that inhibits shortcuts (a virtual machine), or give it back |
| `Super` + left / right drag | move / resize the window under the pointer |

`Ctrl+Alt+F1` … `F12` (virtual terminal switching) is built in and not a binding.

`[binds]` is **merged over** the defaults, chord by chord: an entry replaces the default of the same
chord however it is spelt, `"none"` removes one, and every other entry is added, so a config lists
only what it adds or changes. `[general] default_binds = false` starts from nothing instead. Something
must stay bound to `exit`: when nothing is, `Super+Shift+E` is put back and an error is logged.

```toml
[binds]
"Super+D" = { spawn = ["fuzzel", "--no-icons"] }     # exec directly; a string runs through sh -c
"Super+L" = { spawn = "swaylock" }
"Alt+F4" = "none"                                    # free a default
"Super+Grave" = { toggle-special-workspace = "magic" }
"Super+Shift+Grave" = { move-window-to-workspace = "special:magic" }
"Super+C" = "inhibit-idle"                           # a caffeine toggle
"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }
"Super+F2" = { vt = 2 }
```

Chords are modifiers joined with `+` and one key: modifiers `Super` (`Logo`, `Mod4`, `Win`), `Shift`,
`Ctrl` (`Control`) and `Alt` (`Mod1`, `Meta`); the key is any xkb keysym name, case-insensitive
(`Return`, `e`, `F2`, `space`, `Page_Up`, `XF86AudioMute`), or `MouseLeft`, `MouseRight`,
`MouseMiddle`, `MouseBack`, `MouseForward` for a pointer binding (which takes
`move-window-interactive` or `resize-window-interactive` only). A binding matches on the
layout-independent latin keysym as well as the (lowered) modified keysym, so `Super+Shift+E` fires
whether Shift produces `E` or the layout is Cyrillic; the modifiers must match exactly (Caps/Num Lock
are ignored). Intercepted presses swallow their release too, so clients never see half a chord. The
defaults are tried first, then the table's other chords in the sorted order of their strings (not
file order), and the first match wins. The flags `repeat`, `when-locked` and `when-inhibited` make a
binding repeat while held, fire while the session is locked, or fire while an application inhibits
shortcuts. Unknown keys inside an action table (`{ spawn = "kitty", bogus = 1 }`) are parse errors,
as are the IPC's input actions (`key`, `type`, …).

A modifier key on its own (`Super_L`, `Super_R`, `Control_R`, …) is a **tap**: `"Super_L" = {
panel-toggle = "launcher" }` runs when Super comes up with no other key or button pressed while it
was held, so `Super+1` and `Super`+drag keep working. The modifier itself is not swallowed. In
Skarn Settings, tap the key on its own while a hotkey is being recorded.

**With `[general] panel = true`** these are added after the set above and before `[binds]`
(`--check-config` notes a `[binds]` entry over one): a tap of `Super` (`Super_L`) the launcher, `Super+C` the
clipboard manager, `Super+L` lock, `Super+W` the wallpaper picker, and `XF86AudioRaiseVolume`,
`XF86AudioLowerVolume`, `XF86MonBrightnessUp`, `XF86MonBrightnessDown` (repeating), `XF86AudioMute`,
`XF86AudioMicMute`, `XF86AudioPlay`, `XF86AudioPause`, `XF86AudioStop`, `XF86AudioNext` and
`XF86AudioPrev`, which work while locked. The brightness keys change a laptop screen's backlight
through logind (nothing on a machine without one). There is no default for the control centre or
the power grid: `"Super+A" = { panel-toggle = "control-centre" }` is yours to add. `docs/PANEL.md` has the table.

The actions are the IPC's: `config.example.toml` lists the common ones, `docs/IPC.md` every one with
its arguments, and `docs/WORKSPACES.md` the order a key goes through (VT switch, the lock, Skarn's
dialogs, shortcuts inhibit, the bindings, applications' global shortcuts, the focused client). Global
shortcuts that applications request through the portal come after the bindings, so a chord a
default uses (`Super+1`, `Print`, `Alt+F4`) is not available to them until `"none"` frees it.

Spawned processes are detached (own process group, stdio to `/dev/null`) and reaped by the
compositor once they exit, so they never become zombies; a program that cannot be started (a typo
in a bind) is logged and nothing else happens. They end with Skarn: when it is told to
exit, each program it started that still runs is sent `SIGTERM`, its whole process group, and Skarn
goes on for as long as they take to end, three seconds at most; what is left then is killed.
Nothing of a session stays behind after a logout without a window (and with the sound card, as a
music player did). A program that is to outlive the session is started out of that group, with
`setsid` or `systemd-run --user`. They inherit `WAYLAND_DISPLAY` and get
`XDG_SESSION_TYPE=wayland`, `XDG_SESSION_DESKTOP=skarn` and `XDG_CURRENT_DESKTOP=skarn` (an inherited
value that lists `skarn`, like `skarn:wlroots`, is kept), `XCURSOR_THEME`/`XCURSOR_SIZE` when the
config sets a cursor theme or size, `CHROME_EXTRA_FLAGS` with `--qt-version=6` (see
[Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)), `SKARN_SOCKET` (the IPC socket)
and `SKARN_EXE` (Skarn's own executable, for `"$SKARN_EXE" msg …`), the variables of
`[general] env`, a fresh activation token (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`) so their
first window comes forward, and XWayland's `DISPLAY` once it is up; an inherited `DISPLAY` or
activation token is removed.

## Panels, launchers and wallpapers (layer shell)

`zwlr_layer_shell_v1` surfaces are drawn around the windows: `overlay` (notifications, on-screen
displays) above everything, `top` (panels, launchers) above the windows, `bottom` and
`background` (docks, wallpapers) below them. What a panel reserves for itself with an exclusive
zone is taken out of the *work area*: maximized windows fill what is left and grow back when a
panel shrinks or goes, new windows are centred in it, and window menus are kept inside it, so a
bar is never covered. A fullscreen window covers every layer except the overlay, and while nothing
is on that layer it still goes straight to the display's plane.

Keyboard focus follows `keyboard_interactivity`: a surface asking for `exclusive` (a launcher)
is given the keyboard while it is mapped and cannot lose it to a click elsewhere; `on_demand` takes
it when clicked and keeps it until a click elsewhere; `none` never receives keys, except through a
popup that grabs them (a bar's menu, closed by Esc). When the surface goes away the focus returns
to the window that had it.

## Window and layer effects

Rules in `config.toml` give a window, a layer-shell surface or Skarn's own panel an opacity and a
blurred background; applications can ask for blur themselves and the rules decide whether they get it.

```toml
[[window_rule]]                       # kitty draws a translucent background; Skarn blurs behind it
app_id = "kitty"
blur = true
blur_size = 8.0

[[window_rule]]                       # slightly transparent while it has no focus
opacity_inactive = 0.92

[[layer_rule]]                        # rofi, matched by its layer-shell namespace
namespace = "rofi"
blur = true

[panel.effects.bar]                   # Skarn's own bar (make panel_background translucent in [decorations])
blur = true
```

**Shadows** are `[shadows]`. The panel's floating bar, popups, menus and toasts cast one by default
(`panel = "drop"`); windows cast none unless asked to:

```toml
[shadows]
windows = "drop"                      # "even": the same on every side; "off" (the default): none
windows_size = 20                     # the blur in logical pixels, 2 to 64
windows_opacity = 0.4                 # how dark, 0 to 1
panel = "drop"                        # the panel's own: "drop", "even" or "off"
```

A drop shadow is cast downwards by a third of its size, an even one has no offset. Only windows
Skarn draws a title bar for cast one: a window that draws its own title bar draws its own shadow
too, and a maximized or fullscreen window has nothing around it to cast one on. A window's shadow
fades with its opacity (rules, animations), and no shadow is drawn under what casts it, so a
translucent window or bar does not show its own shadow through itself. Screenshots and screencasts
of an output show the shadows; a capture of one window is of the window alone. The renderer draws
them analytically (no texture, whatever the size), and `panel_size` (12) and `panel_opacity` (0.4)
are the panel's two other keys: the size is a popup's, the bar's and the toasts' are two thirds of it.

`app_id` and the other match fields are regular expressions over the whole value; `skarn msg windows`
shows a window's app id and which rules matched it, `skarn msg layers` a layer surface's namespace,
and `skarn msg set-window-opacity 0.8` / `set-window-blur toggle` override a window at runtime. The
blur is computed in linear light on a private copy of what is behind the surface, so it is correct on
HDR (PQ) outputs and costs nothing while nothing behind it changes. `docs/EFFECTS.md` is the guide
(every key, matching, recipes, troubleshooting); the TTY checklist is `docs/EFX-TTY-CHECKLIST.md`.

## The session: lock, idle and the screens

With the native panel on, Skarn has a lock screen and idle timers of its own (`Super+L`, `[idle]
lock_after` and `screen_off_after`, `[lock] pam_service`); see [The native panel](#the-native-panel).
What follows is how Skarn treats a lock screen or idle daemon of your own.

* **Locking**: a lock screen (Quickshell's `WlSessionLock`, swaylock) takes the session through
  ext-session-lock. Every output then shows only its lock surface, on `[lock] color` until it has
  drawn; keys go to it, apart from VT switching and bindings marked `when-locked = true`. If the
  lock screen dies the session **stays locked**, `[lock] recovery` is run once, and a new lock
  screen (`WAYLAND_DISPLAY=wayland-1 swaylock` from another VT) can take over and unlock it.
* **Idle**: idle daemons (swayidle, Quickshell's `IdleMonitor`) learn through ext-idle-notify when
  nobody has used the machine; a visible video player's idle inhibitor, or the `inhibit-idle` action,
  holds that back. Input from scripts (`skarn msg key`, `type`) is not activity. Skarn has no idle
  timeout of its own: the daemon decides.
* **Screens off (DPMS)**: `{ set-output-power = "off" }`, `skarn msg set-output-power off` or
  wlr-output-power-management (`wlopm`) switch outputs off; a key press or the pointer turns them
  back on (`[idle] wake_on_key`, `wake_on_pointer`).
* **Selections**: the clipboard and the primary selection (middle-click paste) are bridged to X11
  both ways; clipboard managers (`wl-paste --watch cliphist store`, `wl-clip-persist`) use
  ext/wlr-data-control, which only unsandboxed clients see.

`docs/WORKSPACES.md` describes each in full, with the list of every protocol Skarn serves and who
may bind it.

## X11 applications (XWayland)

`[general] xwayland` (on by default) starts XWayland, and X11 windows then behave exactly like
Wayland ones: the same titlebar and border, the same buttons, the same key bindings, the same
move, resize, maximize, fullscreen and minimize paths. Menus and tooltips (override-redirect
windows) are left to place themselves and are never decorated or focused. The clipboard and the
primary selection are bridged both ways, so copy and paste works between X11 and Wayland clients.
`DISPLAY` is exported to everything Skarn spawns once the server is up.

X11 has one DPI for the whole screen, so Skarn runs XWayland at the scale of the first output and
tells X clients about it as a DPI: a scale of 1.5 becomes 144 dpi (96 × 1.5), published through
XSETTINGS, which GTK, Qt and Chromium read. The client draws 1.5× larger in pixels and the
compositor maps those pixels straight onto output pixels, so X11 windows are as sharp as native
ones and the same size as a Wayland window asking for the same logical size. Change `scale` and
save: the DPI follows and the X windows are reconfigured. With several outputs at different
scales, X clients still see the first one's DPI.

## The IPC and `skarn msg`

Programs of your session query and drive Skarn over a Unix socket, `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`
(in `SKARN_SOCKET` for everything Skarn starts): JSON Lines, one request answered by one reply, and
after `subscribe` a stream of events, a snapshot first and then whole-object changes, so a bar never
polls. The actions are exactly those of `[binds]`, with the same names and arguments. `skarn msg` is
the command-line client:

```sh
skarn msg windows                                    # every window, with its id
skarn msg -j focused-window | jq -r .window.title
skarn msg focus-workspace 3
skarn msg move-window-to-workspace special:magic follow=false
skarn msg focus-window app_id=firefox || firefox &   # run or raise
skarn msg set-output-power off
skarn msg screenshot region "$(slurp)" -o ~/shot.png
skarn msg --json event-stream windows workspaces focus
skarn msg watch workspaces                           # the answer again after every change
```

Only programs of your own user outside a sandbox may connect; Flatpak and Snap applications are
refused unless `[ipc] sandboxed_read` lets them read. What a program may do is split into classes
(`read`, `cursor`, `window`, `output`, `input`, `capture`, `binds`, `exec`, `session`), all allowed
by default; `[ipc] allow` narrows them, and `[ipc] enable = false` closes the socket. The IPC can also
type text and move the pointer (`skarn msg type`, `skarn msg click`), which never reaches the lock
screen or Skarn's dialogs, and programs can register key chords of their own (`skarn msg bind`)
without editing the config. Rust programs use the `skarn-ipc` crate (`ipc/`), which holds every
type of the wire. `docs/IPC.md` is the reference.

## Screenshots

`Print` freezes the screen and opens Skarn's screenshot editor: drag a region, or click a window or
an output, annotate with a pen, arrows, rectangles, ellipses and text, then Enter saves and copies
it, `Ctrl+C` copies, `Ctrl+S` saves and `Ctrl+T` reads its text (OCR, with tesseract) onto the
clipboard. `Shift+Print` and `Alt+Print` take the focused output and window at once. Skarn renders
the image itself from the scene it composites, at each output's native resolution, so it never
contains its own overlays (the editor, the sharing indicator, the portal's pickers), and SDR content
comes out bit-exact; HDR content is rolled off smoothly so highlights keep their detail and white
stays white (`[screenshot] tone_mapping`). Images are 8-bit PNGs saved to
`$XDG_PICTURES_DIR/Screenshots/` by default (`[screenshot] path`), copied as `image/png`, and
announced with a notification (through the portal) that opens the file or its folder.

Programs take screenshots the same way: `skarn msg screenshot` (every target: the editor, an
output, a window by id, a region, all outputs; to a file, stdout or the clipboard) and the IPC's
`screenshot` method. `docs/SCREENSHOT.md` has the editor's keys, every `[screenshot]` key and the
limits.

## Screen capture

Screenshot and recording tools capture through ext-image-copy-capture-v1 (with
ext-image-capture-source-v1 and ext-foreign-toplevel-list-v1): grim ≥ 1.5 (`grim`, `grim -o DP-1`,
`grim -T <window>`), wl-screenrec, OBS's wlrobs. wlr-screencopy is not implemented. An output is
captured as the screen shows it, a fullscreen window on a plane included; a window as its client
drew it, without Skarn's titlebar, border or rounded corners, also while it is minimized or on a
hidden workspace. Captures are 8-bit sRGB: HDR content is clipped at SDR reference white. Skarn's
own dialogs and indicator never appear in a capture, and an idle screen costs a capturing client
nothing: frames come when something changed. Panels get live window previews through
hyprland-toplevel-export (Quickshell's `ScreencopyView`), addressed by wlr-foreign-toplevel handles.

`[capture] clients` decides who may capture directly. `"unsandboxed"` (the default) lets every
client that did not connect through a sandbox's security context capture, as on wlroots
compositors; `"portal"` leaves capturing to the portal, so every capture asks first. Sandboxed
(Flatpak) and X11 applications never see the capture protocols and go through the portal. While
anything captures the screen for more than half a second, `[capture] indicator` (on by default)
shows a "Sharing your screen" pill in the top-right corner of every output; the `stop-sharing`
action (`Super+Shift+Escape`) ends every capture at once. Window previews do not count as sharing
unless `[capture] indicator_previews = true`.

### Keeping a window out of captures ("No screen cast")

A window can be marked so that **screen captures show opaque black in its place while your own
screen shows it as ever**: for a password manager, a chat or a mail client while you share or
record the screen.

* **From the panel**: right click an opened app and tick **No screen cast**. That is the whole
  application: every window it has, and every window it opens later, until you untick it.
* **From a titlebar**: right click it and tick **No screen cast**: that one window.
* **From the IPC or a key**: `skarn msg set-window-no-screencast` toggles the focused window
  (`on`, `off`, `toggle`, an `id`; `app = true` for its whole application). In `[binds]`:
  `"Super+Shift+N" = "set-window-no-screencast"`. `skarn msg windows` says `no_screencast`.

What is black in a capture:

* the window, all of its frame (the titlebar too: the title is its own words), with its menus,
  tooltips and other popups, and its dialogs (a file chooser, a prompt), however deep;
* a capture of the window itself, another panel's preview of it, and its picture in the share
  dialog (which shows what would be sent);
* in the panel: its block in the hover preview of its app, and the notifications of its
  application, as toasts and in the history. A notification is its application's when its
  sender is the window's process or a child of it, or when it names the window's application id
  as its desktop entry or its name.

Black, not transparent: what the window covers stays covered, so a capture never shows more than
the screen does. It applies to every capture a program can get: an output or all outputs through
ext-image-copy-capture and through the portal's screen cast (what browsers, OBS and Discord
use), and capture-protocol screenshot tools such as grim. It does **not** apply to Skarn's own
screenshot tool (`Print`, `skarn msg screenshot`): that is your own act on your own screen, and
you see the result before it goes anywhere.

The mark lasts until it is lifted or the window closes; an application marked from the panel is
remembered until it is unticked or Skarn exits. Lifting a mark from the IPC needs the `capture`
class, since it uncovers the window's pixels. The window switcher and Skarn's own dialogs are in
no capture in the first place. Not covered: the menus of an X11 application that draws them from
another process than its window's (X11 gives nothing but the process to tell whose a menu is).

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
  portal exports `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP=skarn`, `SKARN_SOCKET`,
  `SKARN_EXE` and the rest of the session environment to D-Bus-activated services and the systemd
  user manager, and has systemd restart an xdg-desktop-portal that was started for another desktop,
  before the portal was there, or before its routing files were installed
  (`SKARN_PORTAL_NO_XDP_RESTART=1` turns the restart off). `DISPLAY` is exported empty, which unsets
  it, until XWayland is up, then as XWayland's; it stays empty while `[general] xwayland` is off or
  once XWayland is gone for good. Skarn puts back what it found there when it exits. Switched off
  while Skarn runs, the export only stops: what went out stays until the exit, so set it to `false`
  before starting Skarn next to another desktop of yours.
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
  Pause, Scroll Lock); Skarn's own bindings (its defaults included), the IPC's runtime binds and
  the VT switches always win.
* **File dialogs** are `skarn-file-chooser`, an iced dialog that Skarn places over the
  application's window. Its sidebar shows the user directories, the bookmarks of both GTK
  (`~/.config/gtk-3.0/bookmarks`) and KDE (Dolphin's places, `~/.local/share/user-places.xbel`)
  and the mounted volumes; it follows changes to the folder on show, takes its colours and font
  from `[decorations]`, and remembers each application's last folder. It is English only and has
  no screen reader support: to use GTK's dialog instead, route FileChooser to `gtk` in a
  `~/.config/xdg-desktop-portal/skarn-portals.conf` (see `docs/PORTAL.md`).
* **Notifications.** Skarn has no D-Bus connection of its own; its screenshot notifications go
  through the portal to the notification server.
* **Consent.** Skarn's dialogs are system-modal and drawn over everything, so no application can
  cover or answer them; Esc cancels, and an application whose dialog the user just dismissed is
  not asked again for a few seconds. `xdg-desktop-portal-skarn permissions list` shows the
  remembered screencasts and shortcuts, and `permissions revoke APP_ID` takes them back (the
  portal is not in `PATH`: run `/usr/lib/skarn/xdg-desktop-portal-skarn`, or wherever
  `$(LIBEXECDIR)/skarn` is, or `target/release/xdg-desktop-portal-skarn` in a source tree).

## The native panel

```toml
[general]
panel = true
```

Skarn draws a desktop panel itself: one bar along the bottom of each output (46 px; `[panel] position`
puts it along the top, the left or the right instead) with the launcher,
workspace pills, the open applications (live previews on hover, per-application volume and media
controls), the system tray, the notification bell, the volume button, the control centre and the clock;
above it the popups, and around it the toasts, the lock screen, the polkit password dialog, the
clipboard manager and the wallpaper and its picker. It is on by default; with `panel = false`
nothing of it exists, no helper runs and no D-Bus name is claimed.

Skarn holds all of its state and draws every pixel; two unprivileged programs it starts next to itself
do the rest. `skarn-panel-helper` talks to D-Bus, PipeWire and the network and decodes every image
other programs send, under Landlock; `skarn-auth` does PAM and the polkit agent. They speak to Skarn
over a socket pair, and nothing in the compositor blocks on them. The colours are `[decorations]`
keys (`accent` and the `panel_*` keys, Breeze Dark by default); every other setting is a `[panel]`
table.

`docs/PANEL.md` is the guide: the parts, the keys, every `[panel]` key, the helpers' sandbox and files,
what it contacts on the network (Open-Meteo and ipinfo.io for the weather, the ECB's rates), moving
from the Quickshell port, and troubleshooting; `docs/UI-KIT.md` describes the kit it is drawn with, and
`docs/S2-TTY-CHECKLIST.md` what to check on a real session.

## A desktop shell: the Quickshell port

Without the native panel Skarn draws no bar, launcher or lock screen itself. The shell it was built for
is a port of a Quickshell configuration, run with `qs -c skarn` and started by Skarn through
`[general] startup = ["qs -c skarn"]`. It lives in a git repository of its own under
`~/.config/quickshell/skarn`, which belongs to its user and is not part of this repository. It
uses only what Skarn offers any client, and shows what a shell can build on it:

* a bar along the bottom with workspace pills (ext-workspace), a taskbar whose buttons show live
  window previews on hover (wlr-foreign-toplevel-management and hyprland-toplevel-export), and the
  windows, focus and icons from the IPC's event stream (`skarn msg --json event-stream`, through
  `SKARN_EXE`);
* notifications and toasts, a clipboard history on data-control, a polkit agent, media and volume
  keys, a control centre (clock, weather, media player, system monitor, a power menu whose "log
  out" is the IPC's `exit`) and an application launcher with search, arithmetic and conversions;
* a lock screen on ext-session-lock and idle handling on ext-idle-notify, switching the screens
  off with `skarn msg set-output-power off`;
* screenshots through Skarn's own tool (`Print`, or `skarn msg screenshot`).

Its README holds its user's `~/.config/skarn/config.toml` snippet: their own bindings (the
launcher, the clipboard picker, the lock, …) merged over Skarn's defaults, which never depend on
Quickshell. `docs/IPC.md` ("Using it from Quickshell") shows how such a shell talks to Skarn. Any
other shell that speaks these protocols works the same way (Waybar, swaylock, swayidle, fuzzel).

## GTK applications and their title-bar buttons

A GTK application that draws its own title bar (GNOME's applications, Firefox with its own title
bar, anything on libadwaita) takes the buttons from one GNOME setting,
`org.gnome.desktop.wm.preferences button-layout`. Its default is GNOME's, a close button alone, and
outside GNOME and KDE nothing changes it, so such a window can be closed and nothing else. Skarn
tells every client that it can minimize and maximize; GTK shows the buttons the setting names all the
same.

KDE writes its own layout into that setting, and so does Skarn: when it starts, and when the key
changes, it sets it to `[general] gtk_button_layout`, by default `"icon:minimize,maximize,close"`,
what Skarn's own title bars have. Running applications follow at once (GTK 3 reads the setting, GTK 4
asks the settings portal). The syntax is GTK's: the names before the `:` are at the start of the title
bar, those after it at the end, comma separated: `icon`, `menu`, `appmenu`, `minimize`, `maximize`,
`close`. `"close,minimize,maximize:"` puts the buttons on the left.

* The setting is yours, in dconf, and stays when Skarn exits; a desktop that manages it (KDE) writes
  its own the next time it runs. `gtk_button_layout = ""` makes Skarn leave it alone, and
  `gsettings reset org.gnome.desktop.wm.preferences button-layout` restores GNOME's default.
* It is written only when it differs, with `gsettings` (glib2); without it, or without
  gsettings-desktop-schemas, nothing happens and GTK shows its built-in layout, which has every
  button.
* X11 applications take the layout from XSETTINGS, which Skarn does not serve, and show every button
  already. Windows Skarn decorates itself are not concerned.
* Headless Skarn never touches the setting.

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

## Electron applications and the keyring

An Electron application chooses where its secrets go the way Chromium used to: by the desktop it
finds itself on, read from `XDG_CURRENT_DESKTOP` first, then `DESKTOP_SESSION`, then
`GNOME_DESKTOP_SESSION_ID`. On the desktops it knows by name it uses their keyring (the Secret
Service on GNOME and its relatives, KWallet on Plasma). On any other, Skarn included, it uses none
("basic text"): an application that asks for real encryption is told there is none, and one that
takes that seriously keeps no login and has you sign in again at every start. The usual remedy is
`--password-store=gnome-libsecret` on each such program's command line, and Electron applications
read no variable for extra switches, so there is no telling them all at once that way.

`[general] chromium_keyring` (on by default) therefore sets `GNOME_DESKTOP_SESSION_ID`, the mark
GNOME's sessions used to carry, for every program Skarn starts and, with `export_environment`, for
the programs D-Bus and systemd start while Skarn runs. `XDG_CURRENT_DESKTOP` stays `skarn`, so
Chromium's code falls through to the mark and uses the Secret Service (`org.freedesktop.secrets`),
whoever provides it: GNOME Keyring, KWallet 6, KeePassXC. Read off Electron 45 (Chromium 156)
started by a headless Skarn: `Selected backend for OSCrypt: BASIC_TEXT` without the variable,
`GNOME_LIBSECRET` with it, the same as with the switch.

* It needs a Secret Service, running or startable over D-Bus. With none nothing is gained and
  nothing lost. A keyring that is locked asks for its password when the first program wants it; one
  unlocked at login (PAM) does not.
* An application that kept nothing before has you sign in once more, and then remembers.
* Chromium-based browsers of late (156 at least) need none of this: they use the Secret Service
  wherever there is one. Older ones choose as Electron does, and gain the same.
* A `--password-store` on a program's own command line still decides for that program.
* The mark is a fallback for programs that cannot place a desktop by its name, and the password
  store is not all that goes by it. Chromium's code, in browsers and Electron applications alike,
  then takes its proxy settings from GNOME's (`gsettings get org.gnome.system.proxy mode`, `'none'`
  unless you set one) instead of the `http_proxy` variables, and a Chromium-based browser whose
  theme you never chose takes GTK's (its appearance settings choose another). `xdg-open` and the
  rest of xdg-utils open through `gio` instead of looking the handler up themselves; both go by the
  same `mimeapps.list`. Qt and GTK go by `XDG_CURRENT_DESKTOP` alone and are not affected.
* `chromium_keyring = false` takes the variable back (also on reload): programs Skarn starts
  inherit what Skarn inherited, and the exported environment gets that value back, or loses the
  variable. Give the applications you need it for their switch then, in the flags file their
  launcher reads, if it has one.
* A reload only reaches what starts afterwards, and after a crash Skarn's value stays in the
  systemd user environment until `systemctl --user unset-environment GNOME_DESKTOP_SESSION_ID` or
  the end of your last session.
* One of your own in `[general] env` wins over Skarn's.

## The compositor's priority

Skarn's main thread handles input and draws every frame. When it has to wait for a CPU, every window
on the screen is a frame late, however idle the GPU is. Two things made that likely: Skarn ran at
whatever priority the program that started it had, and a display manager is often pushed down
(CachyOS's ananicy rules start greetd, and the session with it, at niceness 16: below every ordinary
program, so a compiler on all cores was enough to drop frames); and everything Skarn started
inherited the same.

`[general] priority` is what that thread takes when the session starts:

| value | the main thread |
|---|---|
| `"realtime"` (default) | `SCHED_RR` at the lowest real-time priority, as KWin, sway and Hyprland take: it runs before every ordinary program, at any load. Niceness -10 beneath it, for when real time is refused |
| `"high"` | niceness -10, ordinary scheduling |
| `"inherit"` | what Skarn was started with |

* **Only that one thread is raised** (`SCHED_RESET_ON_FORK`). Skarn's other threads and every program
  Skarn starts begin with the default (ordinary scheduling, niceness 0): neither raised with Skarn nor
  held back by what Skarn was started with. A daemon that sets priorities by rule (ananicy-cpp) still
  gives each program its own.
* **Sound ranks above it.** PipeWire's real-time threads and the kernel's are above the lowest
  real-time priority. A main thread that hangs keeps one CPU busy and no more.
* **Skarn takes what the system grants** and never fails over it. Real time needs `RLIMIT_RTPRIO` of
  1 or more, niceness -10 needs `RLIMIT_NICE` of 30 or more. On Arch and CachyOS the package
  `realtime-privileges` grants both to the group `realtime`:

  ```sh
  sudo pacman -S realtime-privileges
  sudo gpasswd -a "$USER" realtime    # then log out and in: PAM sets the limits at login
  ulimit -r                           # 98 once it is in place
  ```

  Elsewhere, two lines in a file under `/etc/security/limits.d/` do the same (`@yourgroup - rtprio 98`
  and `@yourgroup - nice -11`). `CAP_SYS_NICE` on the binary (`sudo setcap cap_sys_nice+ep
  /usr/bin/skarn`) also grants both, and lets NVIDIA's driver give the renderer its high queue
  priority (`docs/PERFORMANCE.md`), but the package does not set it: it must be set again after every
  update, and a program with a file capability runs in the loader's secure mode, where
  `LD_LIBRARY_PATH`, `LD_PRELOAD` and the Vulkan loader's and xkbcommon's path variables are ignored.
* **The log says what happened**: `journalctl --user -t skarn | grep -i scheduling` has one line with
  what the main thread got and, when something was refused, one with what and which limit. Live:
  `ps -Lo tid,cls,rtprio,ni,comm -p "$(pidof skarn)"` shows the first thread as `RR 1` and the others
  as `TS` at niceness 0 or above.
* A reload moves the main thread at once. Threads and programs that exist keep what they started
  with, so a change from or to `"inherit"` is whole at the next start.
* Headless Skarn and the command-line modes (`--check-config`, `--ui-preview`, `skarn msg`, …) never
  change their priority.

## Configuration

Open **Skarn Settings** from the application launcher or run `skarn-settings` for the graphical
editor: monitor arrangement and safe display previews, unified hotkeys, appearance, effects rules,
and every configuration field. Apply validates edits and preserves handwritten comments; offline
file editing is available. See the [Settings guide](SETTINGS.md) for screenshots and usage.


Skarn reads `$XDG_CONFIG_HOME/skarn/config.toml` (usually `~/.config/skarn/config.toml`). The file is
optional: without it every output runs at its preferred mode in SDR and the
[default bindings](#key-bindings) apply. `config.example.toml` in this repository documents every key
with its default; copy it into place and edit it (its `[binds]` table repeats the defaults, and can be
deleted without changing anything).

The config directory is watched with inotify, so every successful save is applied at once (outputs,
HDR mode and metadata, key bindings, cursor theme/size, keyboard repeat, the capture policy, the
portal, workspace rules, the IPC's classes, the screenshot settings, all without restarting). A
file that does not parse is logged with its line and column and the previous configuration stays in
effect. `reload-config` (`Super+Shift+R`) reloads at once. Unknown keys are errors, so typos are
caught at load time.

The tables, briefly (see the example file for details):

| Table | Keys |
|-------|------|
| `[general]` | `panel` (false: draw the native panel, see [The native panel](#the-native-panel)), `cursor_theme`, `cursor_size`, `repeat_delay` (600 ms), `repeat_rate` (25 Hz), `keyboard_layout`/`keyboard_variant`/`keyboard_model`/`keyboard_options`/`keyboard_rules` (the system's layout when unset), `xwayland` (true), `portal` (true: start xdg-desktop-portal-skarn, see [The portal](#the-portal)), `export_environment` (true: export the session environment to D-Bus and systemd), `chromium_prefer_qt6` (true, see [Chromium-based browsers and Qt](#chromium-based-browsers-and-qt)), `chromium_keyring` (true, see [Electron applications and the keyring](#electron-applications-and-the-keyring)), `gtk_button_layout` (`"icon:minimize,maximize,close"`, see [GTK applications and their title-bar buttons](#gtk-applications-and-their-title-bar-buttons)), `priority` (`"realtime"`, see [The compositor's priority](#the-compositors-priority)), `startup` (commands run once through `sh -c`, once the portal is ready or after 2 s), `env` (variables for every program Skarn starts), `default_binds` (true: start from the [default bindings](#key-bindings)) |
| `[outputs."DP-1"]` (or `"*"` for defaults) | `brightness` (0.05–1.0), `enabled`, `mode` (`"3840x2160@144"`, `"max"`), `position`, `scale` (`1.5`), `transform`, `hdr` (`"off"`/`"on"`/`"auto"`), `sdr_white` (203 cd/m²), `sdr_transfer`, `sdr_saturation` (1.0: how vivid SDR content is in HDR mode, 0 to 2; HDR content is never touched, see `docs/HDR.md`), `max_luminance`, `min_luminance`, `max_fall`, `auto_hdr_timeout`, `vrr` (`"off"`/`"on"`/`"auto"`) |
| `[input]` | `accel_profile` (`"flat"`/`"adaptive"`), `accel_speed` (-1 to 1, 0), `virtual_devices` (true: unsandboxed programs may add virtual keyboards and pointers), `shortcuts_inhibit` (true: honour an application's keyboard-shortcuts-inhibit), `focus_follows_mouse` (false) |
| `[binds]` | `"Chord" = action` entries merged over the defaults, see [Key bindings](#key-bindings) |
| `[decorations]` | `titlebar_height` (30), `border_width` (0), `resize_handle_width` (8), `corner_radius` (6), `font`, `font_size` (13), `bold`, `icon_theme`, `active_background`, `active_text`, `inactive_background`, `inactive_text`, `active_border`, `inactive_border`, `button_hover`, `close_hover` (`"#rrggbb[aa]"`), `accent` and fourteen `panel_*` colours (the panel's; Breeze Dark defaults); Skarn's dialogs, the screenshot editor, the file chooser and the panel use them too |
| `[capture]` | `clients` (`"unsandboxed"`/`"portal"`: who may capture without the portal, see [Screen capture](#screen-capture)), `indicator` (true: show the sharing indicator), `indicator_previews` (false: live window previews do not count as sharing) |
| `[workspaces]` | `on_other_output` (`"swap"`/`"pull"`/`"jump"`), `back_and_forth` (false), `wrap` (true), `hide_special_on_switch` (true), `suspend_hidden` (true), `focus_follows_pointer` (true), `rules` (per workspace: `name`, `output`, `persistent`); see `docs/WORKSPACES.md` |
| `[ipc]` | `enable` (true), `allow` (every class), `sandboxed_read` (none), `audit` (true); see `docs/IPC.md` |
| `[switcher]` | `enabled` (true), `forward` (`"Alt+Tab"`), `backward` (`"Alt+Shift+Tab"`), `delay_ms` (150), `scope` (`"workspace"`/`"output"`/`"all"`), `include_minimized` (true), `columns_max` (unset), `show_titles` (true); see `docs/SWITCHER.md` |
| `[screenshot]` | `path`, `save`, `clipboard`, `notify`, `copy_saves`, `freeze`, `cursor`, `tone_mapping`, `tone_mapping_knee`, `tone_mapping_peak`, `png_compression`, `ocr_command`, `ocr_language`, `ocr_save`, `colors`, `widths`, `text_sizes`, `text_font`, `text_bold`, `dim`, `window_snap`; see `docs/SCREENSHOT.md` |
| `[idle]` | `wake_on_key`, `wake_on_pointer` (true: input turns outputs that are off back on), and with the panel `lock_after` (300 s) and `screen_off_after` (600 s), 0 = never |
| `[lock]` | `color` (`"#000000"`: what a locked output shows before the lock screen has drawn), `recovery` (a command run when the lock screen dies), and for the panel's lock screen `pam_service` (`"skarn-lock"`), `pam_config_dir`, `lock_on_sleep` (true), `lock_on_logind_request` (true) |
| `[panel]` | with `[general] panel = true`: `position` (`"bottom"`, `"top"`, `"left"` or `"right"`), `height` (46), `font`, `font_size` (13), `outputs`, `workspace_pills`, `clock_format`, `clock_tooltip_format`, `date_format`, `first_weekday`, `polkit_agent`, `sandbox`; the sub-tables `[panel.launcher]`, `[panel.weather]`, `[panel.notifications]`, `[panel.clipboard]`, `[panel.wallpaper]`, `[panel.mixer]`, `[panel.tray]` and `[panel.system_monitor]`; every key is in `docs/PANEL.md` |
| `[blur]` | the global blur look: `enabled` (true), `size` (12 logical px), `passes` (3), `noise` (0.0117), `brightness` (0.8172), `contrast` (0.8916), `vibrancy` (0.1696), `vibrancy_darkness` (0), `xray` (false), `client_requests` (true: honour `ext-background-effect-v1` and KDE's blur); see `docs/EFFECTS.md` |
| `[shadows]` | `panel` (`"drop"`; `"even"`, `"off"`), `panel_size` (12), `panel_opacity` (0.4): the shadows of the panel's floating bar, popups, menus and toasts; `windows` (`"off"`; `"drop"`, `"even"`), `windows_size` (20), `windows_opacity` (0.4): the shadows of the windows Skarn decorates; see [Window and layer effects](#window-and-layer-effects) |
| `[[window_rule]]`, `[[layer_rule]]`, `[[panel_rule]]` | rules (at most 256): match fields (`app_id`, `title`, `namespace`, `kind`, ... as whole-value regular expressions, `exclude`) and effect fields (`opacity`, `opacity_inactive`, `opacity_fullscreen`, `blur`, `blur_size`, `blur_passes`, `blur_noise`, `blur_brightness`, `blur_contrast`, `blur_vibrancy`, `blur_xray`, `blur_radius`, `unset`); see `docs/EFFECTS.md` |
| `[panel.effects.<kind>]` | opacity and blur per panel surface kind (`bar`, `launcher`, ..., `toast`, `lock`) or group (`popups`, `menus`, `covers`, `all`); see `docs/EFFECTS.md` |

## Logging

`tracing` output goes to three places, all filtered by `RUST_LOG` (default `info,skarn=debug`):

* stderr (the TTY Skarn was started from), compact format;
* journald with the syslog identifier `skarn`: `journalctl --user -t skarn` (or `journalctl -t skarn`
  when Skarn is not running under a user manager), skipped with a warning when the journal socket is
  unavailable;
* a daily-rotated file `$XDG_STATE_HOME/skarn/skarn.<date>.log` (`~/.local/state/skarn/`), with
  `skarn.log` linking to the current one; skipped with a warning when the directory cannot be created.

The config and log paths are logged at startup. `--test-renderer` logs to stderr only. The IPC's
connections and privileged requests are logged under the target `skarn::ipc::audit` (`[ipc] audit`).
The portal logs to journald as `xdg-desktop-portal-skarn` and to `portal.<date>.log` in the same
directory, filtered by `SKARN_PORTAL_LOG`; what it and the file chooser write to stderr ends up in
Skarn's log. See `docs/PORTAL.md`.

### Checking a config file

```sh
skarn --check-config                      # ~/.config/skarn/config.toml
skarn --check-config path/to/config.toml
```

Parses the file exactly as the compositor does and prints what it understood (the general,
keyboard, input, capture, workspace, IPC, screenshot, panel, idle, lock and decoration settings, the
outputs and every binding, key and pointer, with `(default)` or `(config)` after it), or the error
with its line and column. The `panel` lines check the panel's font, wallpaper folder and calculator,
say where the helpers and the lock's PAM file are, and add notes for what `[general] startup` runs
beside the panel and for `[binds]` entries over its default keys. The `screenshot:` line shows the path the next screenshot would get and
whether the OCR program is found. The `blur`, `window_rules`, `layer_rules`, `panel_rules` and
`panel effects` lines show the effects: each rule with its line, the anchored patterns it matches
(`app_id=^(?:kitty)$`) and what it sets, followed by notes for rules that do nothing, blur sizes the
passes cannot reach and panel colours that hide a blur. Exit status 1 on failure.

### Renderer self test and UI preview (no TTY needed)

```sh
cargo run -- --test-renderer            # uses /dev/dri/renderD128
cargo run -- --test-renderer /dev/dri/renderD129
cargo run -- --ui-preview out/          # Skarn's dialogs, rendered and checked, as PNGs
```

These can run inside any existing session. `--test-renderer` allocates GBM buffers on the render
node, imports them into Vulkan, renders clears, solid rectangles, textured quads with blending,
every output transform and the screenshot's HDR roll-off, waits on the exported `sync_file`, reads
the pixels back and checks them. It also CPU-maps a linear buffer to prove the GPU wrote straight
into the dma-buf. `--ui-preview` renders Skarn's dialogs, the screenshot editor and the sharing
indicator offscreen at scales 1, 1.5 and 2 into SDR and PQ targets, checks their pixels and their
damage, and writes PNGs into the directory.

## Headless mode and the end-to-end tests

```sh
skarn --headless [--output NAME=WxH[@HZ][,hdr][,gpu2|gpu2-copy]]... [--render-node PATH] [--socket NAME] \
                 [--test-socket PATH] [--ready-fd FD]
```

`--headless` runs the same binary without a seat, KMS or libinput: its outputs are offscreen
targets on a DRM render node (`HEADLESS-1=1920x1080@60` when no `--output` is given, `,hdr` for one
that can switch to HDR), and clients, the IPC, the portal and XWayland work as on a real session. It
never exports the session environment and treats a config that does not parse as fatal (exit 3).
`--test-socket` opens a control socket through which a test reads the screens back, waits for them
to go quiet, plugs and unplugs outputs, and is the keyboard and the mouse; it exists only headless.
Headless Skarn is for tests, not for use: it has no input devices of its own.

The end-to-end suite (`e2e/`, the crate `skarn-e2e`) starts such a Skarn per test, in private
directories with a private D-Bus, and drives it the way a user would: real clients (its own test
clients, `wayland-info`, `wl-copy`, Xwayland, the Quickshell port) on it, keys and the pointer
through the test socket, requests and events through the IPC, and checks of what the screen shows.

```sh
make e2e                                  # build, export the Quickshell port's main branch, run everything
SKARN_E2E_VALIDATION=1 make e2e           # the same under the Vulkan validation layer
make e2e E2E_ARGS=hl5                     # only the scenarios whose names contain "hl5"
```

The suite is gated: `cargo test --workspace` compiles it and runs its unit tests but starts no
session unless `SKARN_E2E=1`, which `make e2e` sets. It tests the port as committed (a `git archive`
of `~/.config/quickshell/skarn`'s `main`, `QS_PORT` and `QS_BRANCH` to change it), never the live
directory a session runs. Scenarios that need a tool the machine lacks are skipped.
`e2e/README.md` describes the harness and how to write a test; `docs/S1-TTY-CHECKLIST.md` lists
what only a real session on the real machine can check.

### Environment variables

| Variable | Effect |
|----------|--------|
| `RUST_LOG` | Log filter for stderr, journald and the log file (default `info,skarn=debug`); plane assignment results are logged at debug level when they change |
| `XDG_CONFIG_HOME` | Config file location (`$XDG_CONFIG_HOME/skarn/config.toml`, default `~/.config/skarn/config.toml`) |
| `XDG_STATE_HOME` | Log file location (`$XDG_STATE_HOME/skarn/`, default `~/.local/state/skarn/`) |
| `XDG_RUNTIME_DIR` | Where the Wayland and IPC sockets go; it must be the user's own and mode 0700, or the IPC stays off |
| `SKARN_DRM_DEVICE` | Path of the DRM device to compose on instead of udev's primary GPU. The outputs of the other GPUs show what it composed |
| `SKARN_GPU_COPY=1` | Bring the frames of an output of another GPU over through memory, never in a dma-buf the two GPUs share: for a pair of drivers that take each other's buffers and show them wrong |
| `SKARN_DISABLE_DIRECT_SCANOUT=1` | Always composite; never put client buffers on planes |
| `SKARN_NO_OVERLAY_PLANES=1` | Ignore overlay planes on every GPU (on NVIDIA they are ignored by default) |
| `SKARN_NVIDIA_OVERLAY_PLANES=1` | Use overlay planes on NVIDIA too (off by default there, as in KWin, anvil and cosmic-comp: a flip with an overlay plane can time out) |
| `SKARN_PRIMARY_SCANOUT_ANY=1` | Allow primary-plane scanout of client buffers whose format differs from the swapchain format |
| `SKARN_DISABLE_10BIT=1` | Do not try 10-bit swapchain formats |
| `SKARN_HDR_10BIT=1` / `0` | Prefer 10-bit PQ (`AB30`) / FP16 for the HDR swapchain. Unset prefers 10-bit on NVIDIA outputs with VRR support to work around device loss when VRR turns off; FP16 elsewhere. HDR stays enabled with either format. See docs/HDR.md. |
| `SKARN_GPU_PRIORITY=high` | The renderer's global Vulkan queue priority: `default`, `low`, `medium`, `high` (the default; the driver may need `CAP_SYS_NICE` and is asked for the default when it refuses) or `realtime` |
| `SKARN_DISABLE_HDR=1` | Report every output as HDR-incapable and stay in SDR regardless of the config |
| `SKARN_VK_VALIDATION=1` | Enable the Khronos validation layer (if installed) and log its messages |
| `SKARN_XWAYLAND_DPI=N` | Tell X clients this DPI (24–768) instead of 96 × the first output's scale, for an application that places its click targets as if at 96 dpi |
| `SKARN_EXPORT_NO_DMABUF=1` | Offer live window previews (hyprland-toplevel-export) shm buffers only |
| `XKB_DEFAULT_LAYOUT` etc. | Keyboard layout (standard xkbcommon variables) |
| `CHROME_EXTRA_FLAGS` | Handed on to children; `[general] chromium_prefer_qt6` adds `--qt-version=6` unless it already holds a `--qt-version` of 5 or 6 |
| `GNOME_DESKTOP_SESSION_ID` | Set for children and the exported environment by `[general] chromium_keyring`, so that Electron applications use the keyring; never read by Skarn |
| `XDG_CURRENT_DESKTOP` | Kept for children and the exported environment when one of its entries is `skarn`, else replaced by `skarn` |
| `SKARN_PORTAL=/path` | The portal binary to start instead of `xdg-desktop-portal-skarn` next to `skarn` or in the helper directory (development) |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` | Development: regular clients may bind the portal protocol too (`xdg-desktop-portal-skarn --dev`); every such bind is logged as an error |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | Do not restart an xdg-desktop-portal still running with Skarn's environment when Skarn exits (the portal reads it too, see below) |
| `SKARN_DEBUG_THUMBNAILS=1` | Give every output, window and the all-outputs source a live thumbnail and show them in a strip at the top-left of every output |
| `SKARN_PANEL_HELPER`, `SKARN_AUTH_HELPER` | The panel helper and skarn-auth binaries to start instead of the ones beside `skarn` or in the helper directory (development) |
| `SKARN_PANEL_HELPER_LOG`, `SKARN_AUTH_LOG` | The helpers' log filters in `RUST_LOG` syntax (they do not read `RUST_LOG`) |
| `SKARN_PANEL_OFFLINE=1` | The panel helper makes no network request at all |
| `SKARN_LIBEXECDIR` (build time) | The directory of the portal and the file chooser baked into Skarn and the portal (default `/usr/lib/skarn`; the Makefile sets `$(LIBEXECDIR)/skarn`) |

Skarn sets `SKARN_SOCKET` and `SKARN_EXE` for the programs it starts; `skarn msg` reads
`SKARN_SOCKET`, else finds the socket from `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` (see
`docs/IPC.md`). The end-to-end
suite's own variables are in `e2e/README.md`.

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
src/main.rs          CLI entry: the compositor, --headless, --check-config, --test-renderer,
                     --ui-preview, `skarn msg`
src/state.rs         Skarn state and the Wayland protocol handlers no subsystem owns
src/shell.rs         xdg-shell, decorations, grabs, window placement, focus
src/workspace/       workspaces: the pure model, references, [workspaces], ext-workspace
src/input.rs         the seat pipeline: libinput and synthetic input, the key filter, bindings
src/pointer_binds.rs Super+drag bindings, focus follows mouse
src/config/          config file, key binding parsing and the default set, process spawning,
                     inotify live reload
src/ipc/             the IPC server: socket, admission, actions, queries, events, icons, runtime binds
src/synthetic/       synthetic input: the IPC's pointer and keys, virtual keyboards and pointers,
                     the typist
src/screenshot/      the screenshot tool: stills, composition, annotations, PNG, saving, OCR
src/layer.rs         layer shell
src/lock.rs          ext-session-lock, and the panel's own lock
src/idle.rs          ext-idle-notify, idle inhibitors
src/power.rs         wlr-output-power-management, DPMS, [idle]
src/activation.rs    xdg-activation and urgency
src/selection.rs     primary selection, data-control, Skarn's own clipboard
src/toplevel_management.rs  wlr-foreign-toplevel-management
src/shortcuts_inhibit.rs    keyboard-shortcuts-inhibit
src/cursor.rs        Xcursor loading (arrow and resize shapes), fallback arrow
src/decor/           titlebars and borders: layout, hit testing, text (cosmic-text), icons
                     (xdg-toplevel-icon, .desktop files, icon themes, PNG/SVG), button glyphs
src/window.rs        the one place that knows whether a window is xdg-shell or X11
src/xwayland.rs      XWayland: the X11 window manager, DPI/scale, selection bridging
src/x11_helper.rs    a second X connection: _NET_WM_ICON, X client pids, XKillClient
src/backend/         libseat session, udev, DRM devices, outputs, frame scheduling, dma-buf feedback,
                     overlays, HDR modes; the headless backend and its test socket
src/render/          Vulkan renderer (Smithay renderer traits), shaders live in shaders/
src/color/           colour management: wp_color_management_v1, conversions, tone mapping
src/client.rs        client roles (regular, portal, dialog, sandboxed, typist), wp_security_context_v1
src/capture/         screen capture protocols, hyprland-toplevel-export, capture rendering,
                     mirrors, thumbnails, the policy of who sees which global
src/portal/          the portal's supervisor, session environment, skarn_portal_v1, shortcut grabs,
                     dialog clients, notifications
src/ui/              Skarn's own dialogs (picker, shortcuts dialog, colour and window pickers, the
                     screenshot editor), the sharing indicator, the widget kit
src/panel/           the native panel: config, the link to the helpers, the shell host, the bar and
                     its components, the lock screen; src/helpers/ supervises the helpers
src/foreign.rs       xdg-foreign v1 and v2 (parent windows for portal dialogs)
src/effects/         opacity and blur by rule: config types, the rule engine, the client blur
                     protocols, the backdrops and their cache (src/render/blur/ is the renderer's half)
src/hooks.rs         notifications that cross subsystems
protocols/           skarn-protocols: skarn_portal_v1, the vendored hyprland-toplevel-export, portal-probe
ipc/                 skarn-ipc: every type of the IPC's wire, the client and `skarn msg`
portal/              xdg-desktop-portal-skarn, the portal backend
file-chooser/        skarn-file-chooser, the portal's file dialog (iced)
e2e/                 skarn-e2e: the headless end-to-end suite and its test clients
panel-proto/         skarn-panel-proto: the wire between Skarn and the panel's helpers
panel-helper/        skarn-panel-helper: D-Bus, PipeWire, the network, image decoding
auth/                skarn-auth: PAM for the lock screen, the polkit agent
testkit/             skarn-testkit: private buses, PipeWire and fakes for the helpers' tests
data/                routing files, session entry, the chooser's desktop file, the lock's PAM service,
                     the control centre's weather drawings
tools/cargo-runner.sh builds the portal and the chooser before `cargo run` starts Skarn
docs/                ARCHITECTURE, WORKSPACES, IPC, SCREENSHOT, PORTAL, PANEL, UI-KIT, HDR, EFFECTS, the TTY checklists
docs/design/         the designs and contracts (portal/, shell/, panel/, effects/)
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
Milestone S1, the shell: workspaces, the default bindings, pointer bindings and focus follows
mouse; ext-workspace, wlr-foreign-toplevel-management, hyprland-toplevel-export, ext-session-lock,
ext-idle-notify and idle-inhibit, wlr-output-power-management, xdg-activation, the primary selection
and data-control, keyboard-shortcuts-inhibit, single-pixel-buffer, virtual keyboards and pointers;
the IPC and `skarn msg`; the screenshot tool; the headless backend and the end-to-end suite; and the
Quickshell port.
Milestone S2, the native panel: a bar, launcher, tray, notifications, mixer, control centre,
clipboard manager, wallpaper, lock screen and polkit dialog drawn by Skarn, with two sandboxed
helpers (`docs/PANEL.md`).

Milestone EFX, effects: opacity and blur rules for windows, layer-shell surfaces and the panel, and
client-requested blur (`docs/EFFECTS.md`).

Remaining: the panel at other edges, a layer-shell arrange that lets a client bar stack above it;
window rules for more than opacity and blur (`app_id` → workspace, size, position), blur of the popups
of windows and layer surfaces, pinned or sticky and always-on-top windows; wheel bindings (`Super` +
wheel through workspaces) and touchpad workspace swipes; EIS/libei and a RemoteDesktop portal; an HDR
file next to the SDR screenshot; animations; a window switcher; linear-light compositing (blending
currently happens in the encoded space; only the blur is computed in linear light); multi-GPU.

## License

Skarn is free software: you can redistribute it and/or modify it under the terms of the GNU General
Public License as published by the Free Software Foundation, either version 3 of the License, or (at
your option) any later version. See [LICENSE](../LICENSE).
