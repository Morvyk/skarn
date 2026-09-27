# Port inventory: `~/.config/quickshell/hyprland` → `qs -c skarn` (S1)

This is research only. I changed nothing in the repository, `~/.config` or the session, never connected to a display or bus, and ran nothing Wayland-facing. The only files I wrote are Quickshell source clones used as evidence, under `/tmp/claude-1000/-mnt-HDD-Projects-Skarn/1f23c9f6-25da-4f63-bf23-439b8841f9c6/scratchpad/shell/inventory/`:
- `qs-src` is tag v0.3.1, commit `1a4716cd…`, dated 2026-08-20. It matches the installed package: `pacman -Qi quickshell` → `0.3.1-1.1`.
- `qs-master` is commit `41651d7d…`, dated 2026-09-25.

In the paths below, `qs:` means `…/qs-src/src/`, `cfg:` means `~/.config/quickshell/hyprland/`, `hypr:` means `~/.config/hypr/hyprland.lua`, and `smithay:` means `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`. Paths without a prefix are relative to the Skarn repo.

## 0. Key findings

1. **The Hyprland surface is small.** `import Quickshell.Hyprland` appears in 9 files: `common/{BarPopup,Overlay}.qml`, `bar/{TaskButton,Workspaces}.qml`, `modules/{Clipboard,Polkit,Toasts,Screenshot}.qml` and `services/Windows.qml`.
   - `hyprctl` is called at 5 sites in 3 files.
   - There is **no** `GlobalShortcut`, **no** `Hyprland.dispatch` and **no** `HyprlandWindow`. `grep -rn "GlobalShortcut\|dispatch("` only matches the `hyprctl dispatch` strings.
2. **There are no floating islands in the current config.** `bar/Bar.qml` is already one `PanelWindow` with three groups (left row, centred clock, right row) inside one rounded `Rectangle`. It is inset by `Theme.gap` on top, left and right (`cfg:bar/Bar.qml:7,15-20,24-28`). The port changes it from a single floating, rounded, top bar to an edge-to-edge bottom bar. Nothing needs de-islanding.
3. **Media controls only exist inside the task-hover preview.** `MediaControls` is only instantiated at `cfg:bar/TaskButton.qml:239-248`. There is no standalone media widget in the bar. The media keys call `playerctl` (`hypr:309-312`), which is **not installed** (`which playerctl` → `playerctl not found`). "Keep media controls in the bar" is therefore either "keep the preview" or "add a widget"; this needs a decision.
4. **Window previews need Hyprland protocols, even in Quickshell master.** `ScreencopyView` with a `Toplevel` source only works through `hyprland_toplevel_export_manager_v1.capture_toplevel_with_wlr_toplevel_handle`, which takes a `zwlr_foreign_toplevel_handle_v1` (`qs:wayland/screencopy/manager.cpp:44-50`; `…/hyprland_screencopy.cpp:22,69-71`). Output capture uses ext-image-copy-capture, which Skarn has (`manager.cpp:28-34`). Quickshell master still has the same toplevel path (`qs-master …/manager.cpp:45-48`).
5. **Workspaces can be ported without any IPC.** Quickshell 0.3.1 ships `Quickshell.WindowManager` (Windowset / WindowsetProjection) on **ext-workspace-v1** (`qs:windowmanager/module.md`: "Currently only supports the ext-workspace-v1 wayland protocol"; `qs:wayland/windowmanager/CMakeLists.txt:10`).
6. **Skarn ignores popup grabs whose root is a layer surface.**
   - Skarn's `xdg_popup.grab` returns early when the popup's root is not a window (`src/shell.rs:1283-1289`, via `window_for_surface`, `src/state.rs:558-564`).
   - Quickshell's standard replacement for the focus grab, `PopupWindow.grabFocus` (which sets `Qt::Popup`, `qs:window/popupwindow.cpp:63`), therefore gets no grab on a bar popup.
   - Layer popups are otherwise placed and constrained correctly (`src/layer.rs:229-234`, `src/shell.rs:1139-1143,1170ff`).
7. **The lock screen will not lock on today's Skarn.** Without `ext_session_lock_v1`, Quickshell logs `qCritical "Cannot start session lock: The current compositor does not support …"` (`qs:wayland/session_lock.cpp:118`). There is also no `ext_idle_notifier_v1`, so the idle lock never fires. Neither protocol is in Skarn's globals (`src/state.rs:435-494`); Smithay 0.7 has both (`smithay:wayland/{session_lock,idle_notify,idle_inhibit}`).
8. **Quickshell state is keyed per config path.** The shell id is the MD5 of the config path (`qs:launch/launch.cpp:61-62`).
   - `md5("/home/morvyk/.config/quickshell/hyprland/shell.qml")` = `f2c45aedd10fe4be03723644fa0a8c58`, which is the existing `~/.local/state/quickshell/by-shell/f2c45…/{dnd,wallpaper}`.
   - `…/skarn/shell.qml` hashes to `89495ef2ee7e1d510cbb2f5daef3f399`.
   - The DND flag and the wallpaper are therefore lost unless the port copies them or adds `//@ pragma ShellId <id>` (`launch.cpp:118-119`).
9. **Name collision in Skarn.** Skarn already uses the word "workspace" for "all outputs composed": `CaptureSource::Workspace` (`src/capture/source.rs:78-80`), `skarn_portal_manager_v1.create_workspace_source`. The new virtual-workspace feature needs a naming decision in the contract.
10. **Skarn captures are SDR today.** Captures render offscreen in sRGB SDR, 8-bit only (`src/capture/render.rs:64,384-387`; `src/capture/session.rs:64-69`). This matters for the native screenshot's "HDR right out of the box" requirement and for any `ScreencopyView` the port keeps.

---

## 1. File-by-file map

The config has 48 files and 4 621 lines (`wc -l`). Of those, 42 QML files hold 4 209 QML lines, plus 4 scripts (411 lines) and 1 PAM file.

| File | Lines | What it does | Compositor-specific? |
|---|---:|---|---|
| `shell.qml` | 72 | `ShellRoot`: per-screen `Background` and `Bar` (Variants over `Quickshell.screens`), plus Toasts, Launcher, Clipboard, WallpaperPicker, Lock, Polkit, Screenshot. `IpcHandler` targets: `popup`(toggle,close), `notifications`(clear,dnd), `launcher`, `clipboard`, `wallpaper`(toggle,set), `lock`, `screenshot`(region) (:35-71). Pragmas: `UseQApplication`, `IconTheme breeze-dark` (:1-2). | Comment only (:4) |
| **common/** | | | |
| `BarPopup.qml` | 69 | Popup under a bar item (`PopupWindow`). Shown when `Popups.active === name`. Anchored below the bar (:35-41). `HyprlandFocusGrab` closes it on outside click, with the bar whitelisted (:48-52). Esc closes (:66). | **Yes**: focus grab; relies on Hyprland `fadePopups` (:24) |
| `Button.qml` | 58 | Rounded hover button (text/glyph/content, left/right/middle click). | No |
| `Divider.qml` | 7 | 1 px line. | No |
| `Dropdown.qml` | 64 | Inline expanding option list. | No |
| `Icon.qml` | 14 | `IconImage` from a name, path or URL through `Utils.iconFor`. | No |
| `Label.qml` | 9 | Themed `Text`. | No |
| `MenuItem.qml` | 73 | Menu row (icon/glyph, checkable, submenu arrow, danger). | No |
| `Overlay.qml` | 61 | Full-screen `PanelWindow`: Overlay layer, exclusive keyboard, click-outside/Esc closes. Used by the launcher, clipboard and wallpaper picker. Placed on the **focused monitor** (:25). Namespace `quickshell-<name>` (:29). | **Yes**: `Hyprland.focusedMonitor` |
| `Popups.qml` | 17 | Singleton that tracks the single open popup (`active`). | No |
| `SearchField.qml` | 53 | Text input with glyph/placeholder/password. | No |
| `Slider.qml` | 60 | 0..1 slider with wheel support. | No |
| `Tabs.qml` | 46 | Segmented tabs. | No |
| `Theme.qml` | 34 | Breeze Dark colours and sizes. Translucent surfaces rely on Hyprland blur (:13-15). | Relies on Hyprland layer-rule blur |
| `Utils.qml` | 53 | Icon lookup (`DesktopEntries.heuristicLookup`), `age()`, `until()` (Agents only, :41-50), `shellQuote`. | No |
| **bar/** | | | |
| `Bar.qml` | 68 | Floating **top** bar: launcher button, `Workspaces`, divider, `Tasks` on the left; `Clock` centred; `Tray`, `NotifButton`, `MixerButton`, `AgentsButton` on the right (:36-66). | No direct dependency (layout only) |
| `AgentsButton.qml` | 147 | Claude/Codex usage popup (Tabs "Claude"/"ChatGPT", usage bars, reset countdown). | No. **Removed.** |
| `Clock.qml` | 191 | HH:mm button; calendar popup (seconds clock, year progress, ISO-week month grid). | No |
| `MediaControls.qml` | 98 | MPRIS card (art, title/artist, progress, prev/play/next). | No (D-Bus) |
| `MixerButton.qml` | 256 | Volume glyph/percent; wheel changes volume, middle-click mutes. Popup: Mixer tab (output/input master and device picker, per-app streams) and Devices tab (card profiles through `Cards`). | No (PipeWire/pactl) |
| `NotifButton.qml` | 99 | Bell with count; right-click toggles DND; history popup. | No |
| `TaskButton.qml` | 299 | One app (windows grouped). Left click focuses, or cycles if already focused; middle click closes; right click opens a menu (desktop actions, close all, `kill -9`). Hover preview popup: live window previews (`ScreencopyView`), per-app stream volumes, MPRIS controls. Urgent/focused indicator. | **Yes**: `Hyprland.toplevels`, Hyprland addresses, toplevel `ScreencopyView` |
| `Tasks.qml` | 20 | Repeater over `Windows.apps`. | Indirect |
| `Tray.qml` | 65 | SNI tray; activate / secondary / menu. | No (D-Bus) |
| `TrayMenu.qml` | 70 | DBusMenu renderer with a submenu stack. | No |
| `Workspaces.qml` | 61 | Existing workspaces on this monitor (id>0), sorted by id; current, urgent and hover states; click activates; wheel cycles. | **Yes**: `Hyprland.monitorFor/workspaces`, `HyprlandWorkspace` |
| **modules/** | | | |
| `Background.qml` | 52 | Wallpaper on the Background layer, one per screen, with a 400 ms cross-fade. | No (layer rule animation only) |
| `Clipboard.qml` | 292 | cliphist picker opened **at the cursor**: search, text/image/files/colour/link rows, Enter copies, Delete removes, wipe. | **Yes**: `hyprctl cursorpos -j`, `Hyprland.focusedMonitor` |
| `Launcher.qml` | 122 | App launcher over `DesktopEntries` with scored search. | Indirect (Overlay) |
| `Lock.qml` | 79 | PAM lock (`WlSessionLock`). `IdleMonitor` locks after 300 s and blanks the screens after 600 s. | **Yes**: `hyprctl dispatch hl.dsp.dpms` |
| `LockContent.qml` | 97 | Lock UI (blurred wallpaper through `MultiEffect`, clock, password field). | No |
| `NotifCard.qml` | 161 | Notification card for toasts and history. | No |
| `Polkit.qml` | 131 | Polkit agent dialog on the Overlay layer (exclusive keyboard), on the focused monitor. | **Yes**: `Hyprland.focusedMonitor` |
| `Screenshot.qml` | 481 | Region screenshot: freeze, select/move/resize, annotations, OCR/copy. | **Yes**: `Hyprland.monitorFor().scale`, `focusedMonitor`. **Removed.** |
| `Toasts.qml` | 58 | Notification toasts top-right of the focused monitor; hidden while the focused workspace has a fullscreen window. | **Yes**: `focusedMonitor`, `activeWorkspace.hasFullscreen` |
| `WallpaperPicker.qml` | 130 | Grid picker for `/mnt/HDD/Pictures/Wallpapers`. | Indirect (Overlay) |
| **services/** | | | |
| `Agents.qml` | 43 | Singleton; runs `agent-usage.py` every 5 min. | No. **Removed.** |
| `Audio.qml` | 90 | PipeWire helpers; matches app streams to windows by pid, then class, then title (:58-74). | Needs window pid/class/title |
| `Cards.qml` | 51 | `pactl -f json list cards` and `set-card-profile`. | No |
| `NotifEntry.qml` | 77 | Notification history entry. | No |
| `Notifs.qml` | 100 | `NotificationServer`, history, toasts, DND persisted in `statePath("dnd")`. | No (state path, see §0.8) |
| `Wallpaper.qml` | 42 | Current wallpaper (`statePath("wallpaper")`) and a `find` scan. | No |
| `Windows.qml` | 139 | Window model: `hyprctl clients -j`, grouped per app, refreshed on Hyprland socket2 events; focus/close; icon queue through `window-icon.py`. | **Yes**: the central Hyprland dependency |
| **scripts/** | | | |
| `window-icon.py` | 200 | Self-provided icons for apps without a desktop icon: Wine `.exe` icon (from `/proc/<pid>/cmdline` and `cwd`, PE resource parse) or X11 `_NET_WM_ICON` (python-xlib); cached in `~/.cache/quickshell/window-icons`. | Needs pid and xwayland flag from the compositor |
| `clipboard.py` | 98 | `cliphist list`/`decode` to JSON; image cache; files/colour/link classification through `gio info`. | No (cliphist needs data-control) |
| `screenshot-finish.sh` | 33 | Crop (magick), save PNG, OCR (tesseract), `wl-copy`, `notify-send`. | **Removed** (behaviour spec, §6) |
| `agent-usage.py` | 80 | Reads Claude/Codex OAuth tokens and calls the usage APIs. | **Removed** |
| `pam/password.conf` | 1 | `auth required pam_unix.so` | No |

---

## 2. Every Hyprland or compositor-specific dependency

### 2a. `Quickshell.Hyprland` types and properties

| # | File:line | API | Used for |
|---|---|---|---|
| H1 | `common/Overlay.qml:25` | `Hyprland.focusedMonitor?.name` | Which screen the launcher, clipboard and wallpaper overlays open on |
| H2 | `modules/Polkit.qml:23` | same | Screen for the polkit dialog |
| H3 | `modules/Toasts.qml:16` | same | Screen for toasts |
| H4 | `modules/Screenshot.qml:50` | same | Screen to freeze (removed) |
| H5 | `modules/Toasts.qml:14` | `Hyprland.focusedMonitor?.activeWorkspace?.hasFullscreen` | Hide toasts while a fullscreen window is on the focused monitor's workspace |
| H6 | `modules/Clipboard.qml:58-59` | `Hyprland.focusedMonitor.x/.y` | Turn the global cursor position into monitor-local coordinates to place the panel |
| H7 | `bar/Workspaces.qml:11` | `Hyprland.monitorFor(screen)` | This bar's monitor |
| H8 | `bar/Workspaces.qml:12-14` | `Hyprland.workspaces.values`, `.id`, `.monitor` | Existing, non-special (`id > 0`) workspaces on this monitor (or unassigned), sorted by id |
| H9 | `bar/Workspaces.qml:22-23,29,36,47` | `HyprlandWorkspace`, `monitor.activeWorkspace`, `.urgent`, `.name`, `.activate()` | Highlight, urgent colour, label, click to switch |
| H10 | `bar/Workspaces.qml:52-59` | `monitor.activeWorkspace`, `.activate()` | Wheel: previous/next existing workspace on this monitor |
| H11 | `modules/Screenshot.qml:28` | `Hyprland.monitorFor(screen)?.scale` | True fractional scale (1.5) for the size readout (removed) |
| H12 | `services/Windows.qml:17` | `Hyprland.activeToplevel.address` | `activeAddress` (focused window) → TaskButton `focused`/`activeIndex` (`TaskButton.qml:22-23,137`) |
| H13 | `bar/TaskButton.qml:24` | `Hyprland.toplevels.values[].urgent/.address` | App urgent indicator (red bar, :67) |
| H14 | `services/Windows.qml:71-74` | `Hyprland.toplevels.values.find(address).wayland` | Wayland `Toplevel` handle (wlr-foreign-toplevel, resolved by Quickshell through `hyprland_toplevel_mapping_manager_v1.get_window_for_toplevel_wlr`, `qs:wayland/hyprland/ipc/toplevel_mapping.cpp:62`). Used for `t.activate()` (:78), `t.close()` (:84), and as the `ScreencopyView.captureSource` for live previews (`TaskButton.qml:177`) |
| H15 | `services/Windows.qml:131-136` | `Connections { target: Hyprland; onRawEvent }` | Refresh the window list on socket2 events (§2c) |
| H16 | `common/BarPopup.qml:48-52` | `HyprlandFocusGrab { windows: [popup, bar]; onCleared }` | Close the popup on a click outside it or the bar; gives the popup keyboard focus (Esc, :66). The task preview sets `grabFocus: false` (`TaskButton.qml:118`) |

Not used: `GlobalShortcut`, `Hyprland.dispatch`, `HyprlandWindow`, `Hyprland.refresh*`, `HyprlandToplevel.lastIpcObject`. On a non-Hyprland session, `Quickshell.Hyprland` IPC stays inert: it reads `$HYPRLAND_INSTANCE_SIGNATURE` and warns when it is unset (`qs:wayland/hyprland/ipc/connection.cpp:41-43`).

### 2b. `hyprctl` calls

| # | File:line | Command | Used for | Output fields consumed |
|---|---|---|---|---|
| C1 | `services/Windows.qml:114-120` | `hyprctl clients -j` (50 ms debounce, :122-129) | The whole window model | `mapped`, `hidden`, `workspace.id` (must be > 0), `workspace.name` (`TaskButton.qml:166`), `size[0..1]` (> 1), `class`, `initialClass`, `pid`, `address`, `at[0..1]` (sort, :109), `title`, `focusHistoryID` (`TaskButton.qml:26`), `xwayland` (:41) |
| C2 | `services/Windows.qml:79` | `hyprctl dispatch 'hl.dsp.focus({ window = "address:0x…" })'` | Focus fallback when no Wayland handle was mapped | none |
| C3 | `services/Windows.qml:85` | `hyprctl dispatch 'hl.dsp.window.close({ window = "address:0x…" })'` | Close fallback | none |
| C4 | `modules/Clipboard.qml:51-66` | `hyprctl cursorpos -j` | Open the clipboard panel at the cursor | `x`, `y` (global logical) |
| C5 | `modules/Lock.qml:32-34,62-65` | `hyprctl dispatch 'hl.dsp.dpms({ action = "enable"/"disable" })'` | Screens off after 600 s idle, back on when active | none |

The dispatch arguments use Hyprland's Lua syntax. Quickshell has a matching `bindableUsingLua` path (`qs:wayland/hyprland/ipc/workspace.cpp:153-159`).

### 2c. Hyprland socket2 events watched by `Windows.qml` (:19-20)

Any of these only triggers `refresh()`, which re-runs C1. The event payload is ignored. Descriptions are quoted from the upstream wiki source (`hyprland-wiki content/ipc/_index.md`, downloaded to the scratch directory as `ipc.md`).

| Event | Wiki description (quoted) | Why the shell needs it |
|---|---|---|
| `openwindow` | "emitted when a window is opened" `WINDOWADDRESS,WORKSPACENAME,WINDOWCLASS,WINDOWTITLE` (l.59) | New task |
| `closewindow` | "emitted when a window is closed" (l.60) | Remove task |
| `movewindow` / `movewindowv2` | "emitted when a window is moved to a workspace" (l.62-63) | Workspace label and sort order |
| `windowtitle` / `windowtitlev2` | "emitted when a window title changes." (l.71-72) | Preview titles; title-based stream matching (`Audio.qml:65-72`) |
| `changefloatingmode` | "emitted when a window changes its floating mode" (l.67) | Only a refresh trigger; floating is never read. Not applicable to Skarn (stacking WM). |
| `fullscreen` | "emitted when a fullscreen status of a window changes." (l.44) | Refresh only (Toasts reads fullscreen through H5) |
| `urgent` | "emitted when a window requests an `urgent` state" (l.68) | Refresh; the urgent flag itself comes from H13 |
| `activewindowv2` | "emitted on the active window being changed." `WINDOWADDRESS` (l.43) | `focusHistoryID` ordering (the active flag comes from H12) |
| `workspace` | "emitted on workspace change…" (l.38) | Refresh |
| `focusedmon` | "emitted on the active monitor being changed." (l.40) | Refresh |

Quickshell's own Hyprland module additionally consumes `monitoraddedv2`, `createworkspacev2`, `destroyworkspacev2`, `workspacev2`, `moveworkspacev2`, `renameworkspace` and others (`qs:…/ipc/connection.cpp:274-568`) to feed H1-H13.

### 2d. Wayland protocols the config reaches through Quickshell

The protocol names below are compiled into `/usr/bin/quickshell` (confirmed with `strings`).

| QML type (file:line) | Protocol | Skarn today |
|---|---|---|
| `PanelWindow` + `WlrLayershell` (Bar, Background, Overlay, Toasts, Polkit, Screenshot) | `zwlr_layer_shell_v1` (Background/Top/Overlay layers, exclusive keyboard, exclusion zones) | Implemented (`src/state.rs:436`, `src/layer.rs`) |
| `PopupWindow` (`BarPopup.qml:7`) | `xdg_popup` through `zwlr_layer_surface_v1.get_popup` | Placement implemented (`src/layer.rs:229`); grab missing for layer roots (`src/shell.rs:1283-1289`) |
| `HyprlandFocusGrab` (`BarPopup.qml:48`) | `hyprland_focus_grab_manager_v1` | Missing |
| `WlSessionLock` (`Lock.qml:67-78`) | `ext_session_lock_manager_v1` v1 (`qs:wayland/session_lock/manager.cpp:8`) | Missing (Smithay has `wayland/session_lock`) |
| `IdleMonitor` (`Lock.qml:57-65`) | `ext_idle_notifier_v1`. `respectInhibitors` defaults to true (`qs:wayland/idle_notify/monitor.hpp:71`) and uses `get_idle_notification` (v1, `proto.cpp:51`); inhibitors come from `zwp_idle_inhibit_manager_v1` clients | Both missing (Smithay has `idle_notify` and `idle_inhibit`) |
| `ScreencopyView` of a screen (`Screenshot.qml:122-128`) | `ext_image_copy_capture_manager_v1` + `ext_output_image_capture_source_manager_v1` (preferred, `manager.cpp:28-34`), else `zwlr_screencopy` | Implemented (`src/capture/`). Module removed anyway |
| `ScreencopyView` of a `Toplevel` (`TaskButton.qml:172-187`) | `hyprland_toplevel_export_manager_v1` v2 + `zwlr_foreign_toplevel_handle_v1` (`hyprland_screencopy.cpp:22,69`) | Missing. Skarn has the *ext* toplevel source (`src/capture/source.rs:177`), which Quickshell does not use |
| `Toplevel.activate()/close()` via H14 | `zwlr_foreign_toplevel_manager_v1` v3 (`qs:wayland/toplevel/wlr_toplevel.cpp:27`) | Missing (Skarn has only `ext_foreign_toplevel_list_v1`, `src/capture/toplevels.rs:220-231`) |

---

## 3. What Skarn must provide, per dependency

### 3a. Replacement table

| Dependency | Replacement | Detail |
|---|---|---|
| H1-H4 focused monitor | **IPC** request `focused-output` and event `output-focused {name}` | Name must equal `wl_output.name`, which is what `QScreen.name` / `Quickshell.screens[].name` is. Define "focused": the output of the keyboard-focused window, or the output under the pointer (Hyprland's `follow_mouse = 1` means it follows the mouse across monitors, `hypr:104`). Skarn's own layer fallback is the output under the pointer (`src/layer.rs:55-60`). |
| H5 fullscreen on focused workspace | **IPC** `workspace.has_fullscreen` (or derive from `windows[].fullscreen` + `workspace` + `output`) | In Skarn a fullscreen window covers the Top layer anyway (`src/layer.rs:26-29`), so toasts would be invisible regardless. Keep the check so toasts do not time out unseen. |
| H6 + C4 cursor position | **IPC** `cursor` → `{x, y, output, output_x, output_y}` (global and output-local logical) | Place the clipboard overlay on the **cursor's** output, not the focused one. |
| H7-H10 workspaces | **Protocol** `ext-workspace-v1` (preferred) or IPC | `Quickshell.WindowManager`: `WindowManager.screenProjection(screen).windowsets`; `Windowset.{id,name,coordinates,active,urgent,shouldDisplay}` and `activate()` (`qs:windowmanager/windowset.hpp:31-66`). Mapping: Hyprland `id` → `coordinates[0]` / numeric `id`; `monitor` → workspace group with that output; `activeWorkspace` → `active`; `urgent` → urgent state. XML is available in `wayland-protocols 0.32.13` `staging/ext-workspace`; there is no Smithay helper, so it is in-tree. The IPC also needs workspaces for keybinds and for `window.workspace`. |
| H11 monitor scale | Nothing (the module is removed) | If needed later: IPC `outputs[].scale`. |
| H12 active window | **IPC** `window-focused {id\|null}` event and `windows[].focused` | Also available as `Toplevel.activated` if wlr-foreign-toplevel is implemented. |
| H13 urgent | **IPC** `windows[].urgent`, `workspaces[].urgent`, event on change | Skarn needs a source of urgency: **`xdg_activation_v1`** (activation without a focus grant sets urgent; Skarn has none, `src/portal/shortcuts.rs:97`) and X11 `WM_HINTS` urgency (`smithay:xwayland/xwm/surface.rs:392` `hints()`). |
| H14 activate/close | **IPC** `focus-window {id}`, `close-window {id}` | Focus must switch to the window's workspace and output and restore it if minimized (Skarn has minimize; Hyprland does not). |
| H14 live previews | Decision needed (options below) | |
| H15 + C1 window list | **IPC** `windows` request + subscription event stream | QML can read the socket directly with `Quickshell.Io.Socket { path; parser: SplitParser }` (`qs:io/socket.hpp:27-43`). Events should carry the full window object so there is no re-query. |
| H16 focus grab | Fix Skarn's layer-rooted `xdg_popup.grab` (then `PopupWindow.grabFocus: true`), **or** implement `hyprland_focus_grab_v1` | See §8. |
| C2/C3 | **IPC** `focus-window` / `close-window` | |
| C5 DPMS | **IPC** `output-power {output\|"*", on}` (optionally also `wlr-output-power-management-unstable-v1` for `wlopm`, XML in `wayland-protocols-wlr 0.3.12`) plus **wake on key/mouse** (Hyprland `key_press_enables_dpms`/`mouse_move_enables_dpms`, `hypr:240-241`) | Skarn has no output power control: `grep -rn -i "dpms\|power_off" src` finds nothing. |
| `WlSessionLock` | **Protocol** `ext-session-lock-v1` | While locked only lock surfaces get input; binds need a per-bind "allowed while locked" flag (§7). |
| `IdleMonitor` | **Protocols** `ext-idle-notify-v1` + `zwp-idle-inhibit-v1` | Smithay `IdleNotifierState::set_is_inhibited` (`smithay:wayland/idle_notify/mod.rs:129`) links the two. |

**Live-preview options (H14 → `ScreencopyView`):**
- **P1.** Implement `zwlr_foreign_toplevel_management_v1` v3 and `hyprland_toplevel_export_v1` v2 in Skarn, reusing the capture pipeline. QML then has to map an IPC window to a `ToplevelManager` toplevel by `appId`/`title`, which is ambiguous for duplicate titles. `hyprland_toplevel_mapping_v1` would not help: only Quickshell's Hyprland module uses it.
- **P2.** Contribute ext-foreign-toplevel capture-source support to Quickshell. Skarn already implements `ext_foreign_toplevel_list_v1` and the toplevel capture source. Upstream has not done it as of 2026-09-25.
- **P3.** A Skarn IPC or protocol thumbnail: Skarn already renders offscreen thumbnails for its dialogs (`src/capture/mod.rs:46-52`, `views.rs`).
- **P4.** Drop live previews in S1 and let the S2 native panel draw them.

Every ext-image-copy-capture session counts toward the "Sharing your screen" pill after 0.5 s (`config.example.toml:328-333`; thumbnails do not count, `src/capture/mod.rs:49-52`). A decision is needed on whether shell previews should trigger it.

### 3b. IPC surface derived from the port

Only fields the port actually consumes are listed, with the consuming line.

**Window object**

| Field | Consumed at | Notes |
|---|---|---|
| `id` (string, lifetime-stable) | `Windows.qml:17,73,79,85`; `TaskButton.qml:22,24,137` | Suggest equal to the `ext_foreign_toplevel_handle_v1` identifier (`ToplevelId`, `src/capture/toplevels.rs:38-43`) so the IPC and capture sources agree |
| `pid` (u32 or null) | `Windows.qml:41,96,100`; `TaskButton.qml:32,291-293` (`kill -9`); `Audio.qml:63`; `window-icon.py` argv[1] | Wayland: client credentials. X11: `_NET_WM_PID` (`smithay:xwayland/xwm/surface.rs:372`) |
| `app_id` (string) | `Windows.qml:95` (`class`), grouping key; `TaskButton.qml:20-21,37-43`; `Audio.qml:62-70` | X11: `WM_CLASS` class (`surface.rs:357`) |
| `initial_app_id` (optional) | `Windows.qml:95` (`initialClass` fallback) | |
| `title` | `TaskButton.qml:33,162`; `Audio.qml:65-72` | |
| `xwayland` (bool) | `Windows.qml:41` → `window-icon.py` argv[2] | |
| `workspace` `{id, name}` | `Windows.qml:94` (filter > 0), `:109` (sort); `TaskButton.qml:166` ("WS name") | |
| `output` (name) | Not used today (the taskbar shows all monitors); add for a per-output taskbar | |
| `geometry` `{x, y, width, height}` (logical) | `Windows.qml:94` (size > 1), `:109` (sort by `at`) | |
| `mapped` / listed | `Windows.qml:94` (`mapped`, `!hidden`) | Minimized windows should stay **listed** (the taskbar is how you restore them) |
| `focused` | `Windows.qml:17` | |
| `focus_serial` (monotonic, larger = more recent) | `TaskButton.qml:26` (`focusHistoryID`, lowest = most recent) | Skarn has no focus history; `cycle-window` uses stacking order (`src/shell.rs:1001-1016`) |
| `urgent` | `TaskButton.qml:24` | |
| `fullscreen` | `Toasts.qml:14` (via workspace) | |
| `minimized`, `maximized` | Skarn-specific (restore on focus; styling) | |
| `icon` (optional `{name}` or `{path}`) | `Windows.qml:27-33` fallback chain | Skarn already holds `xdg_toplevel_icon` pixels (`src/decor/toplevel_icon.rs`); exporting them lets the port drop part of `window-icon.py` |

**Workspace object:** `{id, name, output, active, focused, urgent, has_fullscreen, windows}`. Consumed at `Workspaces.qml:12-13,23,29,36`; `Toasts.qml:14`.

**Output object:** `{name, x, y, width, height, scale, focused, active_workspace, power}`. Consumed at `Overlay.qml:25`, `Polkit.qml:23`, `Toasts.qml:16`, `Clipboard.qml:58-59`.

**Requests:**
- queries: `windows`, `workspaces`, `outputs`, `focused-window`, `focused-output`, `cursor`
- window actions: `focus-window {id}`, `close-window {id}`
- workspaces: `activate-workspace {id|name|"next"|"prev", output?}` (for the bar wheel and keybinds), `move-window-to-workspace {id?, workspace}`
- `output-power {output|"*", on}`
- `screenshot {…}`, for programs; owned by the screenshot contract
- `subscribe {events:[…]}`

**Events and Hyprland equivalents:**

| Skarn event | Replaces Hyprland |
|---|---|
| `window-opened {window}` | `openwindow` |
| `window-closed {id}` | `closewindow` |
| `window-changed {window}` (title, app_id, workspace, output, fullscreen, minimized, maximized, urgent; geometry throttled) | `movewindow`/`movewindowv2`, `windowtitle`/`windowtitlev2`, `fullscreen`, `urgent` |
| `window-focused {id\|null}` | `activewindowv2` |
| `workspace-activated / created / destroyed / changed` | `workspace` (+ Quickshell's `createworkspacev2`/`destroyworkspacev2`/`workspacev2`/`renameworkspace`) |
| `output-focused {name}` | `focusedmon` |
| `output-added / removed` | `monitoraddedv2`/`monitorremoved` |
| n/a | `changefloatingmode` (drop) |

Alternatives considered:
- **Emulating Hyprland's sockets** (`$HYPRLAND_INSTANCE_SIGNATURE`, `.socket.sock`/`.socket2.sock`, `qs:…/ipc/connection.cpp:41-65`) would keep `Quickshell.Hyprland` working. The catches: it must answer `j/status`, `j/clients`, `j/workspaces` and `j/monitors`, and the env var makes other programs believe they run on Hyprland. Not recommended.
- **Quickshell.I3** reads `$I3SOCK`/`$SWAYSOCK` (`qs:x11/i3/ipc/connection.cpp:68-73`). A sway-IPC subset is possible, but it has no window list.

---

## 4. External programs and scripts

| Program (installed version) | Used at | Compositor support needed |
|---|---|---|
| `cliphist` 0.7.0 | `Clipboard.qml:34,39,108`; `clipboard.py:26,52`; autostart `wl-paste --watch cliphist store` (`hypr:47`) | Indirect: the history exists only if `wl-paste --watch` runs |
| `wl-paste` / `wl-copy` (wl-clipboard 2.3.0) | autostart (`hypr:47`); `Clipboard.qml:34` (`… \| wl-copy [--type text/uri-list]`); `screenshot-finish.sh:25,31` | **`ext-data-control-v1` or `wlr-data-control-unstable-v1`.** `wl-paste` contains "Watch mode requires a compositor that supports the data-control protocol". Both binaries reference `ext_data_control_*`, `zwlr_data_control_*` and `zwp_primary_selection_*` (strings). `wl-copy` also links `xdg_toplevel`/`xdg_popup`/`xdg_activation_v1`; that it falls back to a focus surface without data-control is inferred from those strings, not tested. |
| `wl-clip-persist` 0.5.0 `-c both` | `hypr:46` | **data-control** (strings: "Either your compositor does neither support the ext-data-control-v1 nor wlr-data-control-unstable-v1…"). `-c both` also needs a **primary selection**. Skarn has neither: no `delegate_primary_selection` or data-control in `src/state.rs:36-38`. Smithay has `selection/{ext_data_control,wlr_data_control,primary_selection}`, and `ExtDataControlState::new(dh, Option<&PrimarySelectionState>, filter)` (`smithay:wayland/selection/ext_data_control/mod.rs:79-91`) |
| `tesseract` 5.5.3 (langs `eng`, `osd`) | `screenshot-finish.sh:23` | None (the native screenshot keeps it) |
| `magick` 7.1.2 | `screenshot-finish.sh:14,18,23` | None (removed with the module) |
| `notify-send` (libnotify 0.8.8) | `screenshot-finish.sh:26,28,32` | None: D-Bus → Quickshell's `NotificationServer` |
| `pactl` (libpulse 17) | `Cards.qml:18,24` | None |
| `gio` (glib2 2.88) | `clipboard.py:34` | None |
| `find` | `Wallpaper.qml:33-35` | None |
| `kill -9` | `TaskButton.qml:293` | Needs `pid` from the IPC |
| `wpctl` | media keys `hypr:305-308` | None |
| `playerctl` | media keys `hypr:309-312` | **Not installed**, so these binds do nothing today. Suggest a new `IpcHandler { target: "media" }` on `Mpris`, or install playerctl |
| `hyprctl` | §2b | Replaced by the Skarn IPC |
| `python3` 3.14.7 + `python-xlib` 0.33 | scripts | See below |

**`window-icon.py`** (`<pid> <xwayland 0|1>`):
- It reads `/proc/<pid>/cmdline` and `/proc/<pid>/cwd` (:34-35). This works for same-user processes; a pid from another pid namespace would fail.
- It parses the PE resources itself (:51-132).
- For X11 it opens `Xlib.display.Display()` using `$DISPLAY` and walks `_NET_CLIENT_LIST` → `_NET_WM_PID` → `_NET_WM_ICON` (:137-165).
- What it needs from Skarn:
  - IPC `pid` and `xwayland`.
  - `$DISPLAY` in `qs`'s environment. `config.example.toml:101` says startup commands get `DISPLAY (once XWayland is up)`. Whether `qs` could start before XWayland and miss it is unverified.
  - A root `_NET_CLIENT_LIST`, which Smithay's X11Wm maintains (`smithay:xwayland/xwm/mod.rs:818-832,1557,1690`).
- It needs nothing from hyprctl directly.

**`clipboard.py`**: needs `cliphist list`/`decode` and `gio`, caches to `~/.cache/quickshell/clipboard` (:17), and has no compositor dependency beyond cliphist being fed.

**`screenshot-finish.sh`**: removed; its behaviour is recorded in §6.

**`agent-usage.py`**: removed.

**D-Bus and system services with no compositor dependency:** SystemTray (SNI watcher; `arch-update --tray` waits for `org.kde.StatusNotifierWatcher`, `hypr:54`), Mpris, Notifications (`limine-snapper-*` waits for `org.freedesktop.Notifications`, `hypr:58-59`), `PolkitAgent` (needs the process in a logind session; unverified under Skarn), PAM, PipeWire, `DesktopEntries`.

---

## 5. Layout changes for the Skarn version

**`bar/Bar.qml`**
- `anchors.top: true` → `anchors.bottom: true` (:15); keep left and right (:16-17).
- Delete `margins.top/left/right: Theme.gap` (:18-20).
- `Rectangle` (:24-28): `radius: Theme.radius` → `0`. Replace the full `border.color` with a 1 px top line, using `Theme.border` or `Theme.divider`.
- Update the comment at :7.
- Remove `AgentsButton {}` (:65).
- Exclusion zone stays automatic. Skarn subtracts exclusive zones from the work area (`src/layer.rs:16-19`), so maximized windows sit above the bar.

**`common/BarPopup.qml`**: one file flips every popup.
- Today (:35-41): the anchor rect is the owner's x/width, `y: 0`, `height: barHeight + gap/2`, with `edges: Edges.Bottom`, `gravity: Edges.Bottom`.
- Skarn version: `anchor.rect.y: 0`, `anchor.rect.height: 1`, `anchor.edges: Edges.Top`, `anchor.gravity: Edges.Top`.
- The current rect *extends outside the parent*, which xdg-shell forbids: "the anchor rectangle may not extend outside the window geometry of the positioned child's parent surface" (`wayland-protocols-0.32.13/protocols/stable/xdg-shell/xdg-shell.xml:176-178`). Hyprland tolerates it.
- `PopupAnchor` exposes no `set_offset` (properties: `window`, `item`, `rect`, `margins`, `edges`, `gravity`, `adjustment`; `qs:core/popupanchor.hpp:79-123`). Make the `gap/2` spacing a transparent strip at the bottom of the popup instead: `implicitHeight += Theme.gap/2`, `bg` anchored with `bottomMargin: Theme.gap/2`.
- The default adjustment is `Slide` (`popupanchor.hpp:70`), so edge popups slide horizontally. Skarn constrains layer popups to the output (`src/shell.rs:1170ff`).
- Replace `HyprlandFocusGrab` (:48-52) per §8, and drop `import Quickshell.Hyprland` (:3).
- Affected popups, all through BarPopup:

  | Popup | Defined at | Width |
  |---|---|---|
  | `calendar` | `Clock.qml:29-33` | 320 |
  | `notifications` | `NotifButton.qml:38-41` | 400; list up to 640 high (:82) |
  | `mixer` | `MixerButton.qml:43-47` | 420 |
  | `task:<app>` | `TaskButton.qml:115-119` | 360, no grab |
  | `taskmenu:<app>` | `TaskButton.qml:253-256` | 240 |
  | `tray:<id>` | `Tray.qml:52-55` | 260 |
  | `agents` | `AgentsButton.qml` | removed |

**`modules/Toasts.qml`**
- `anchors.top` → `anchors.bottom` (:22), `margins.top` → `margins.bottom: Theme.gap/2` (:24).
- `exclusionMode: ExclusionMode.Normal` (:21) keeps them above the bar.
- Decide the stacking direction: the newest toast is currently first/top (:30-36).
- Moving to bottom-right also avoids Skarn's "Sharing your screen" pill, which is top-right (`config.example.toml:328`).

**`common/Theme.qml`**: `barHeight` 34, `gap` 10 (now only popup and toast spacing), `radius` 6 (no longer used by the bar), `bar` α 0.50, `panel` α 0.65, `border`, `popupWidth` 380.
- Without compositor blur, `bar`/`panel` at 50–65 % alpha lose legibility. Raise alpha until Skarn blur exists.
- Optionally add a `barEdge` property so Bar, BarPopup and Toasts read one value.

**Unchanged:** `Overlay`, `Launcher`, `WallpaperPicker`, `Polkit` (all centred), `Clipboard` (at cursor, clamped by `Theme.gap`).

**`TaskButton.qml`**: the focus indicator sits at the button's bottom (:58-60), so it lands on the screen edge. Consider moving it to the top; this is cosmetic.

---

## 6. What goes away and what stays

**Screenshot (removed):**
- Files: `modules/Screenshot.qml` (481 lines), `scripts/screenshot-finish.sh` (33 lines), `shell.qml:32` (`Screenshot { id: screenshot }`), `shell.qml:68-71` (`IpcHandler "screenshot"`).
- `Print` binds to a Skarn action (§7).
- Optionally keep `IpcHandler { target: "screenshot" }` as a thin forwarder to the Skarn IPC for muscle memory.
- Skarn already has a portal screenshot picker and colour picker (`protocols/protocols/skarn-portal-v1.xml:670-760`, `skarn_screenshot_manager_v1`) that the native tool could share UI with.

Behaviour the native tool should match or deliberately change:
- **Selection**
  - Freeze via a non-live `ScreencopyView` of **only the focused screen** (:122-128); the region cannot span monitors.
  - Dim outside the selection at `rgba(0,0,0,0.45)` (:190); 1 px accent border (:197-206).
  - Size readout in physical pixels (`sel × dpr`, :221).
  - A click without dragging selects the full screen (:283-285).
  - Drag inside to move (:269-272), 8 resize handles (:295-339).
- **Annotation**
  - Tools select/pen/arrow/rect/text, on keys 1-5 (:376-382,475).
  - 8 colours `#da4453 #f67400 #fdbc4b #27ae60 #3daee9 #9b59b6 #fcfcfc #232629` (:29), stored per shape (:88,258).
  - Widths 2/4/8 (:30). Text size `12 + width*3`, bold, JetBrainsMono (:88,168,350).
  - Undo with Ctrl+Z (:94-96,473).
  - Toolbar goes below the selection, else above, else inside (:357-368).
- **Finish and cancel**
  - Enter or Ctrl+C = copy + save (:472,474); OCR button (:446-450).
  - Esc cancels, and pressing Print again cancels (:18-19,471).
- **Output** (`screenshot-finish.sh`)
  - Path `/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png` (:11-12), PNG `compression-level=6` (:18).
  - OCR mode **also saves** the PNG (:18 runs before the mode check). It uses `-colorspace gray -resize 200%` then `tesseract -l eng`, and trims trailing whitespace and blank lines (:23).
  - Copy uses `wl-copy --type image/png` (:31).
  - Notifications: app "Screenshot", icon `applets-screenshooter`, hint `image-path`; texts "Text copied" plus the first 200 characters, "No text found", and "Screenshot copied / Saved as <file>" (:26-32).
- **Hyprland coupling that disappears:** the `no_anim` layer rule so the frozen frame lines up (`hypr:337-341`), and the `dpr` from `Hyprland.monitorFor().scale` (:27-28).

**Agents (removed):** `bar/AgentsButton.qml` (147), `services/Agents.qml` (43; a 5-minute timer with `triggeredOnStart`, :36-42), `scripts/agent-usage.py` (80; reads `~/.claude/.credentials.json` and `~/.codex/auth.json` and calls `api.anthropic.com` / `chatgpt.com`), `Bar.qml:65`, and "agents" in the `shell.qml:34` comment. `Utils.until()` (`Utils.qml:40-50`) is only used by AgentsButton (`:140`), so it can go. `Tabs` stays (MixerButton uses it).

**Kept:** Workspaces (ported per §3a) and MediaControls (`TaskButton.qml:239-248`; see §0.3).

---

## 7. Keybinds: Hyprland → Skarn `config.toml`

Skarn bind facts:
- Chord syntax is `Mods+Key` with a case-insensitive keysym. A bare key such as `"Print"` parses (`src/config/mod.rs:549-558`; test `spelled("print")` at :1673).
- Action kinds are `Named` / `spawn` / `vt` / `toggle-hdr` (`src/config/mod.rs:284-293`). Named actions: exit, close-window, reload-config, toggle-maximize, toggle-fullscreen, minimize-window, cycle-window, restore-window, stop-sharing (:342-359).
- There are no mouse binds, no repeat flag and no "allowed while locked" flag.
- The user's current Skarn binds are at `~/.config/skarn/config.toml:32-40`.

| Hyprland (`hypr:`line) | Does | Skarn equivalent | Status |
|---|---|---|---|
| `SUPER+Return` :259 | kitty | `"Super+Return" = { spawn = "kitty" }` | Exists |
| `SUPER+E` :260 | dolphin | `"Super+E" = { spawn = "dolphin" }` | Works today |
| `SUPER+B` :261 | helium-browser | `"Super+B" = { spawn = "helium-browser" }` | Works today |
| `SUPER+Space` :262 | `qs … ipc call launcher toggle` | `"Super+Space" = { spawn = "qs -c skarn ipc call launcher toggle" }` (currently `rofi -show drun`) | Works today |
| `SUPER+C` :265 | clipboard toggle | `"Super+C" = { spawn = "qs -c skarn ipc call clipboard toggle" }` | Needs data-control and IPC `cursor` |
| `SUPER+W` :266 | wallpaper toggle | `"Super+W" = { spawn = "qs -c skarn ipc call wallpaper toggle" }` | Works today |
| `SUPER+L` :267 | lock | `"Super+L" = { spawn = "qs -c skarn ipc call lock lock" }` | Needs ext-session-lock |
| `Print` :268 | QML screenshot | New Skarn action, e.g. `"Print" = "screenshot"` or `{ screenshot = "region" }` | New |
| `SUPER+Q` :271 | close window | `"Super+Q" = "close-window"` | Exists |
| `SUPER+V` :272 / `SUPER+P` :273 / `SUPER+J` :274 | float / pseudo / togglesplit | None: Skarn is a stacking WM with SSD (`src/window.rs:1-7`) | Drop, or map V → toggle-maximize |
| `SUPER+M` :277 | exit (hyprshutdown, not installed, else `hl.dsp.exit`) | `"exit"`; Skarn uses `Super+Shift+E`, and `Super+M` is `toggle-maximize` in the user's Skarn config | Conflict: decide |
| `SUPER+←→↑↓` :280-283 | directional focus | Missing, e.g. `{ focus = "left" }` | New |
| `SUPER+1..0` :286-290 | workspace 1..10 | Missing, e.g. `{ workspace = 1 }` | New (workspaces) |
| `SUPER+SHIFT+1..0` :289 | move window to workspace | Missing, e.g. `{ move-to-workspace = 1 }` | New |
| `SUPER+S` / `SUPER+SHIFT+S` :293-294 | special workspace "magic" (scratchpad) | Missing | Optional (scratchpad). The bar hides ids ≤ 0 (`Workspaces.qml:13`, `Windows.qml:94`) |
| `SUPER+wheel` :297-298 | workspace e±1 | Missing (no pointer binds) | Optional; the bar wheel covers it via ext-workspace or IPC |
| `SUPER+LMB/RMB drag` :301-302 | move/resize | Skarn has titlebar drag and edge resize only | Optional mod-drag |
| `XF86AudioRaiseVolume/LowerVolume/Mute/MicMute` :305-308 (`locked`, `repeating`) | wpctl | `{ spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+" }` etc. | Works, but no repeat and not usable while locked. Needs `repeat`/`locked` flags |
| `XF86AudioNext/Pause/Play/Prev` :309-312 | playerctl | `{ spawn = "qs -c skarn ipc call media …" }` (new handler) or install playerctl | New |
| gesture: 3-finger horizontal → workspace :114-118 | | Missing | Optional |

**Autostart** (`hypr:41-60`) → Skarn `[general] startup` (runs through `sh -c`, after the portal is ready, `config.example.toml:98-106`):
- `xrdb -merge ~/.Xresources` is probably redundant: Skarn already tells X clients the DPI (`config.example.toml:40-42`) and has no `force_zero_scaling` concept. Verify before dropping.
- `wl-clip-persist -c both` and `wl-paste --watch cliphist store` need data-control and primary selection.
- `qs -c skarn`.
- The three `gdbus wait … && …` lines stay unchanged.

**Env** (`hypr:68-77`): `XCURSOR_*` maps to Skarn `cursor_theme`/`cursor_size`. `QT_QPA_PLATFORMTHEME=qt6ct` and `XDG_MENU_PREFIX=arch-` have no Skarn home: `GeneralConfig` has no env table (`src/config/mod.rs:167-201`). Add `[env]` or set them in the session launcher.

**Input** (`hypr:97-112`): `kb_layout "se"` (Skarn detects it from the system or `keyboard_layout`); repeat 250/60 and flat accel already match the Skarn config. `follow_mouse = 1` (focus follows mouse) has no Skarn setting; this is not shell-related but affects "focused output".

---

## 8. Hyprland-only behaviour the config relies on

| Behaviour | Where | Replacement idea |
|---|---|---|
| Focus grab: outside click closes, bar whitelisted, popup gets the keyboard | `BarPopup.qml:48-52` | **(a)** Extend Skarn's `grab()` to popups whose root is a layer surface (`src/shell.rs:1274-1289`), then use `grabFocus: true` and `onVisibleChanged: if (!visible) Popups.close(name)`. Smithay's popup pointer grab keeps delivering to surfaces of the **same client** and ungrabs on other clients (`smithay:desktop/wayland/popup/grab.rs:552-604`), so bar clicks still work. `grabFocus` changes only apply on re-show (`qs:window/popupwindow.hpp:79-87`). Fixing this also helps every other layer-shell menu. **(b)** Implement `hyprland_focus_grab_v1` (small; Quickshell unchanged). **(c)** A transparent full-screen click-catcher layer, like `Overlay.qml`. |
| Blur behind translucent surfaces: layer rule for `^quickshell-(bar\|toast\|launcher\|clipboard\|wallpicker\|polkit)$`, `blur_popups`, `ignore_alpha 0.01` | `hypr:321-327`; `Theme.qml:13-15` | **ext-background-effect-v1** (staging XML in `wayland-protocols 0.32.13`). Quickshell 0.3.1 has `BackgroundEffect.blurRegion: Region { item: … }` (`qs:wayland/background_effect/qml.hpp:18-40`). The region is explicit, so `ignore_alpha` is unnecessary. Needs a blur pass in Skarn's Vulkan renderer. Whether it attaches to `PopupWindow` is unverified (the docs say "QsWindow or subclass"). Alternative: Skarn `[layer_rules]` keyed by namespace. Namespaces are listed in §2d. |
| Popup and layer animations (`fadePopups`; `layersIn popin 90%`, `layersOut fade`) | `BarPopup.qml:24`; `hypr:199-200` | QML-side opacity/scale `Behavior`s, delaying `visible=false` until the fade-out ends; or future Skarn layer animations |
| Wallpaper fade-in on first map | `hypr:330-334` | The QML already cross-fades between images (`Background.qml:37-48`); only the first appearance loses the fade |
| Screenshot `no_anim` | `hypr:337-341` | Moot (native tool) |
| Workspace slide and special-workspace animations | `hypr:204-207` | Skarn workspace feature (design) |
| Special workspaces have ids ≤ 0 and are hidden from the bar and taskbar | `Workspaces.qml:13`; `Windows.qml:94` | Scratchpad flagged in ext-workspace (`hidden` state, `shouldDisplay`) and in the IPC |
| `hidden` windows excluded | `Windows.qml:94` | In Skarn, **include** minimized windows, flagged |
| `focusHistoryID` recency | `TaskButton.qml:26` | IPC `focus_serial` |
| `0x`-prefixed address vs bare address juggling | `Windows.qml:17,72-73`; `TaskButton.qml:24` | A single IPC `id` |
| DPMS dispatcher and wake on input | `Lock.qml:32-34`; `hypr:240-241` | IPC `output-power` + compositor wake |
| Toasts hidden on fullscreen | `Toasts.qml:14` | IPC; Skarn hides the Top layer under fullscreen anyway (`src/layer.rs:26-29`) |
| Out-of-geometry anchor rect tolerated | `BarPopup.qml:39` | Keep the rect inside the bar (§5) |
| Unset `HYPRLAND_INSTANCE_SIGNATURE` on Skarn | all H* | Remove every `import Quickshell.Hyprland` (9 files, §0.1) to avoid inert objects and warnings |

---

## 9. Skarn protocol checklist for this port

| Need | Protocol / feature | Smithay 0.7 support | Skarn today |
|---|---|---|---|
| Lock | ext-session-lock-v1 | Has helper (`wayland/session_lock`) | Missing |
| Idle lock and blank | ext-idle-notify-v1, zwp-idle-inhibit-v1 | Has helpers (`idle_notify`, `idle_inhibit`) | Missing |
| Clipboard history and persistence | ext-data-control-v1 (+ wlr-data-control), primary selection | Has helpers (`selection/*`) | Missing |
| Urgency | xdg-activation-v1 (+ X11 `WM_HINTS`) | Has helper (`xdg_activation`) | Missing (`src/portal/shortcuts.rs:97`) |
| Workspaces in the bar | ext-workspace-v1 | XML only (`wayland-protocols 0.32.13` staging) | Missing, and the feature itself is new |
| Window actions via Quickshell `Toplevel` | zwlr-foreign-toplevel-management v3 | XML only (`wayland-protocols-wlr 0.3.12`) | Missing (IPC can replace) |
| Live previews | hyprland-toplevel-export v2 (Quickshell's only path) | None | Missing (see P1-P4) |
| Popup outside-click | `xdg_popup.grab` on layer roots, or hyprland-focus-grab-v1 | Popup grab helper exists | Grab ignored for layer roots |
| Blur | ext-background-effect-v1 | XML only | Missing |
| DPMS | IPC and/or wlr-output-power-management-v1 | XML only | Missing |
| Everything else in §3b | Skarn IPC socket (JSON lines; export e.g. `SKARN_SOCKET` to children) | n/a | Missing |
| Layer shell, xdg popups placement, ext-image-copy-capture, ext-foreign-toplevel-list, fractional scale, SNI and other D-Bus services | | | Present |

---

## 10. Not verified

Nothing was run under Skarn or Hyprland, so everything below comes from reading source.
- Wayland protocol interfaces were confirmed from `strings` on the installed binaries.
- Hyprland JSON field names come from how the QML consumes them, not from Hyprland's source.
- Whether Hyprland currently accepts the out-of-geometry anchor rect, and how Skarn/Smithay treat it.
- `wl-copy`'s behaviour without data-control.
- Whether `PolkitAgent` registers under Skarn's logind session.
- `BackgroundEffect` on `PopupWindow`.
- Whether Skarn starts `qs` before `$DISPLAY` exists.
- Whether Qt's `xdg_popup.grab` serial is accepted when the popup is opened from an IPC keybind.
- The runtime effect of Quickshell `Socket` fixes that landed after 0.3.1 (qs-master HEAD: "io/socket: discard sockets which have failed to connect").