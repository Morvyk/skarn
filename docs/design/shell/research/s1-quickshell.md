# Quickshell 0.3.1: what it needs from the compositor, for the `qs -c skarn` port (S1)

## 0. Sources and scope

Nothing was run: I did not start Quickshell or Skarn and did not connect to any display or bus. Every claim comes from reading source code, reading docs, or running static commands.

| Short name | What it is |
|---|---|
| `qs:` | Quickshell source at tag **v0.3.1** (commit `1a4716cd`, tagged 2026-08-20). Clone: `/tmp/claude-1000/-mnt-HDD-Projects-Skarn/1f23c9f6-25da-4f63-bf23-439b8841f9c6/scratchpad/shell/quickshell/src` |
| `qt:` | qtbase **v6.11.2**, Wayland client plugin only (`…/scratchpad/shell/quickshell/qtbase/src/plugins/platforms/wayland`). Installed Qt is 6.11.2 (`qmake6 --version`). |
| `dms:` | DankMaterialShell (`…/scratchpad/shell/quickshell/dms`, commit `10e80868`). A public Quickshell config with niri and sway backends. |
| `cfg:` | The user's config, `~/.config/quickshell/hyprland` (read only). |
| `skarn:` | The repository, branch `portal`. |
| `smithay:` | `~/.cargo/registry/src/*/smithay-0.7.0` |

**Installed binary.** `pacman -Qi quickshell` shows 0.3.1-1.1. `strings /usr/bin/qs` contains these interface names: zwlr_layer_shell_v1, zwlr_foreign_toplevel_manager_v1, zwlr_screencopy_manager_v1, hyprland_toplevel_export_manager_v1, ext_image_copy_capture_manager_v1, ext_output_image_capture_source_manager_v1, ext_session_lock_manager_v1, ext_idle_notifier_v1, zwp_idle_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibit_manager_v1, ext_workspace_manager_v1, ext_background_effect_manager_v1, zwp_linux_dmabuf_v1, and the hyprland_* protocols. It does **not** contain ext_foreign_toplevel_image_capture_source_manager_v1 or ext_foreign_toplevel_list_v1, which means neither is linked in.

**Version rule.** Quickshell asks for version N of each global. Qt then binds `min(requested, compiled XML version, server version)` (`/usr/include/qt6/QtWaylandClient/qwaylandclientextension.h:80-93`). The versions below are Quickshell's request.

---

## 1. Key findings

1. **Window previews in Quickshell 0.3.1 only work through `hyprland-toplevel-export-v1` v2, fed a `zwlr_foreign_toplevel_handle_v1`.** Skarn's existing ext-image-copy-capture toplevel sources and ext-foreign-toplevel-list are never used by Quickshell (`qs:src/wayland/screencopy/manager.cpp:44-50`; `view.hpp:26-27`). The master branch after 0.3.1 has not changed this (`git log v0.3.1..origin/master -- src/wayland/screencopy src/wayland/toplevel` shows nothing relevant).
2. **Quickshell's `Toplevel` has no ID field.** It exposes appId, title, parent, activated, screens, and the maximized/minimized/fullscreen states (`qs:src/wayland/toplevel/qml.hpp:26-77`). To join Skarn IPC windows to Quickshell `Toplevel` objects (which the preview needs), the config has to match on app_id and title. That is exactly what DMS does on niri (`dms:quickshell/Services/NiriService.qml:982-1049`). This is an open design point (§4).
3. **Workspaces:** Quickshell 0.3.1 ships `Quickshell.WindowManager`, backed only by **ext-workspace-v1 v1** (`qs:src/windowmanager/module.md`; docs: "Currently only supports the ext-workspace-v1 wayland protocol"). It shows no window-to-workspace membership and no focused output.
4. **HyprlandFocusGrab replacement:** use `PopupWindow { grabFocus: true }`. Qt turns that into an `xdg_popup.grab` on a popup parented to the bar's layer surface. **Skarn currently ignores such grabs.** `skarn:src/shell.rs:1284-1289` returns early when the popup root is not a Window, and a layer surface is not a Window (`state.rs:558-564`).
5. **Crash hazard:** Quickshell calls **`qFatal`** (which aborts the process) when an ext-image-copy-capture frame fails with `buffer_constraints` (`qs:…/image_copy_capture.cpp:182-186`). Skarn sends that failure when constraints change while a frame is pending (`skarn:src/capture/session.rs:763-790`). A *live* output `ScreencopyView` always has a frame pending. Inferred from source; not run.
6. **HDR:** Quickshell has no colour management at all (`grep -rni 'color_manage|colorspace|image_description|hdr' qs:src` finds nothing). Skarn's captures are already sRGB SDR in 8-bit formats (`skarn:src/capture/render.rs:384`; `session.rs:64-73`), so captured images come out right on HDR outputs with no extra work. The capture renders offscreen, so it never disturbs what is on screen, as the user asked. Quickshell's own surfaces carry no colour tag (below), so Skarn treats them as sRGB SDR.
7. **Protocols Skarn lacks that the port uses** (confirmed by grep in `skarn:src`): ext-session-lock, ext-idle-notify, idle-inhibit, wlr/ext data-control, wlr-foreign-toplevel-management, hyprland-toplevel-export, ext-workspace, xdg-activation, ext-background-effect. smithay 0.7 has helpers for session-lock, idle-notify v2, idle-inhibit, wlr-data-control v2, ext-data-control v1 and xdg-activation. It has none for foreign-toplevel-management, toplevel-export or ext-workspace; their bindings exist in wayland-protocols-wlr 0.3.12 and wayland-protocols 0.32.13 (staging/ext-workspace), or can be generated in `skarn:protocols`.

---

## 2. Per type: protocols, versions, required or optional, what degrades

### 2.1 PanelWindow / WlrLayershell
**Protocol:** `zwlr_layer_shell_v1`, requested at **v4** (`qs:src/wayland/wlr_layershell/shell_integration.cpp:12`). smithay advertises v4 (`smithay:src/wayland/shell/wlr_layer/mod.rs:242-243`). **Required.**

**Requests used:**
- `get_layer_surface(surface, output|null, layer, namespace)` (`surface.cpp:155-160`)
- `set_size` (0 along an axis anchored on both sides), `set_anchor`, `set_margin`, `set_exclusive_zone`, `set_keyboard_interactivity` (`surface.cpp:162-172`)
- `set_layer` (v2) and `get_popup` (`surface.cpp:235-236`, `250-269`)
- Not used: `set_exclusive_edge` (v5).

**Exclusive zone.** The default is `ExclusionMode.Auto`, which is used when exactly one edge is anchored:
- The zone is the implicit size plus the *opposite* margin (`wlr_layershell.cpp:18-35`; `panelinterface.hpp:25-38`).
- `Ignore` sends -1; `Normal` sends the configured value.
- A bottom bar anchored `{left, right, bottom}` therefore reserves `implicitHeight + margins.top`.

**Keyboard focus** (`WlrKeyboardFocus`, `surface.cpp:56-67`):
- `None`
- `Exclusive`
- `OnDemand`, which needs v4. The docs warn: "On some systems, `OnDemand` may cause the shell window to retain focus over another window unexpectedly" (`wlr_layershell.hpp:60-64`).
- `focusable: true` maps to OnDemand (`wlr_layershell.cpp:144-146`).
- Skarn already implements exclusive and on_demand (`skarn:src/layer.rs:21-24`, `139-181`).

**Per screen.** When `screen` is set, the wl_output of that QScreen is passed. When it is unset, `compositorPicksScreen` defaults to true and a null output is sent (`wlr_layershell.hpp:188`; `surface.cpp:142-153`). Skarn then uses the output under the pointer (`skarn:src/layer.rs:57-62`). Two consequences:
- This is a free replacement for `Hyprland.focusedMonitor` wherever an overlay just has to appear on the output under the pointer.
- Layer windows are rebuilt on every show (`deleteOnInvisible() == true`, `wlr_layershell.cpp:108-115`), so the output is picked again each time.

**Popups on layer surfaces.** Qt creates `xdg_surface.get_popup(parent = NULL)` (`qt:plugins/shellintegration/xdg-shell/qwaylandxdgshell.cpp:262-266`). It then calls `attachPopup` (`qt:qwaylandwindow.cpp:1898-1902`), which becomes `zwlr_layer_surface_v1.get_popup` (`qs:…/surface.cpp:262-264`). Skarn already tracks and unconstrains these (`skarn:src/layer.rs:229-234`).

**Namespace** is set once and used by compositor rules. The user's Hyprland blur and animation rules are keyed on it (`~/.config/hypr/hyprland.lua:321-342`).

### 2.2 PopupWindow
**Protocol:** `xdg_wm_base` / `xdg_popup` / `xdg_positioner`, requested at **v6** (`qs:src/wayland/xdgshell.cpp:7`). Skarn/smithay advertise v6 (`smithay:…/shell/xdg/mod.rs:1252`). **Required.**

**Grab or no grab:**
- `grabFocus: true` sets `Qt::Popup`; otherwise `Qt::ToolTip` (`qs:src/window/popupwindow.cpp:62-63`).
- Qt makes a ToolTip a plain xdg_popup, and a Popup an xdg_popup plus **`xdg_popup.grab(seat, lastInputSerial)`** (`qt:…/qwaylandxdgshell.cpp:343-356`, `306-311`).
- `popup_done` becomes a Qt close event (`qwaylandxdgshell.cpp:331-334`), which sets `visible = false` (`popupwindow.cpp:73`).

**Repositioning:**
- Quickshell calls `xdg_popup.reposition` with a fresh positioner (anchor rect, anchor, gravity, constraint_adjustment, `set_reactive`).
- With xdg_wm_base below v3 it hides and re-shows the popup instead (`qs:src/wayland/popupanchor.cpp:31-39`, `41-92`).
- The default `PopupAnchor.adjustment` is **Slide** (no flip) (`qs:src/core/popupanchor.hpp:70`). A bottom bar must therefore anchor its popups with `Edges.Top` and gravity `Top`. The current `cfg:common/BarPopup.qml:40-41` uses Bottom/Bottom, which is a config change for the port.

**Grab semantics** (xdg-shell.xml:1325-1328): "the client owning the grab will receive pointer and touch events for all their surfaces as normal … while the top most grabbing popup will always have keyboard focus." Clicks on the bar therefore keep the popup open, and clicks on anything else dismiss it. That matches the `HyprlandFocusGrab { windows: [popup, bar] }` pattern (`cfg:common/BarPopup.qml:48-52`).

**Skarn gaps:**
- Implement `grab` when the popup root is a layer surface. smithay's `PopupManager::grab_popup` accepts any root keyboard-focus target (`smithay:src/desktop/wayland/popup/manager.rs:58-74`); Skarn already has `KeyboardFocusTarget::Layer`.
- Decide keyboard policy for grabbing popups of a `keyboard_interactivity = none` bar. The layer-shell spec says the setting "is inherited by child surfaces set by the get_popup request."
- Decide serial policy. Popups opened through `qs ipc call` carry a stale `lastInputSerial` (inferred).

### 2.3 ToplevelManager / Toplevel (Quickshell.Wayland)
**Protocol:** `zwlr_foreign_toplevel_manager_v1`, requested at **v3** (`qs:src/wayland/toplevel/wlr_toplevel.cpp:27`). Docs: "via the zwlr-foreign-toplevel-management-v1 wayland protocol." **Optional**: without it `toplevels` is empty and `activeToplevel` is null. But it is **required for window previews**, and it replaces `Hyprland.activeToplevel` and the handle behind `HyprlandToplevel.wayland`.

**Events consumed:**
- title, app_id, state (activated, maximized, minimized, fullscreen; fullscreen needs v2), output_enter/leave (which gives `screens`), parent (v3), done (the toplevel becomes "ready"), closed (`wlr_toplevel.cpp:165-272`).
- `activeToplevel` is the most recently activated handle (`qml.cpp:142-167`).

**Requests:**
- `activate(lastInputDevice seat)`; a no-op when there is no seat (`wlr_toplevel.cpp:85-90`)
- `close`
- `set_maximized` / `unset_maximized`, `set_minimized` / `unset_minimized`, `set_fullscreen(output|null)` / `unset_fullscreen`
- `set_rectangle` (`wlr_toplevel.cpp:92-161`)

**Not exposed:** pid, workspace, urgency, geometry, stacking or focus history, XWayland flag. These have to come from the Skarn IPC (`cfg:services/Windows.qml:94-95`, `bar/TaskButton.qml:24-26`).

**Skarn policy notes:**
- `activate` of a window on another workspace, or a minimized one, should switch to it or restore it.
- XWayland windows must be listed too (the user's list includes Wine/Proton, `cfg:services/Windows.qml:113-121`).

### 2.4 ScreencopyView

**Screens.** Quickshell tries ext-image-copy-capture (ICC) first, then wlr-screencopy (`qs:…/screencopy/manager.cpp:26-43`).
- ICC path: `ext_output_image_capture_source_manager_v1` v1 feeds `ext_image_copy_capture_manager_v1` v1, with `options_paint_cursors` taken from `paintCursor` (`image_copy_capture.cpp:197-230`).
- Fallback: `zwlr_screencopy_manager_v1` v3 (`wlr_screencopy.cpp:26`). It depends on `buffer_done`, which is v3.
- Docs: "Requires … `wlr-screencopy-unstable` or both `ext-image-copy-capture-v1` and `ext-capture-source-v1`."
- Skarn already has ICC. wlr-screencopy is **not needed**.

**Toplevels.** Only `hyprland_toplevel_export_manager_v1` **v2**, through `capture_toplevel_with_wlr_toplevel_handle(overlay_cursor, zwlr_foreign_toplevel_handle_v1)` (`hyprland_screencopy.cpp:22`, `69-72`). The `Toplevel` becomes a capture source via `qobject_cast<Toplevel*>` followed by `implHandle()` (`manager.cpp:45-49`).
- Frame flow: `buffer`/`linux_dmabuf` events, then `buffer_done`, then `copy(buffer, ignore_damage)`. The first frame uses `ignore_damage=1`; later frames use 0, meaning the compositor waits for damage (`hyprland_screencopy.cpp:75-131`).
- Without this protocol a warning is logged ("Capture source set to non captureable object") and the view shows no content, so the "No preview" label appears (`cfg:bar/TaskButton.qml:181-186`).

**Live versus one-shot:**
- On creation of a capture context, one frame is captured.
- `live: true` requests the next frame after every paint (`view.cpp:174`).
- `live: false` keeps the ICC session open with no pending frame. `captureFrame()` grabs another.
- The ICC `damage_buffer` hints cover a full buffer after reallocation, and otherwise the previous damage, because of double buffering (`image_copy_capture.cpp:114-156`).

**dmabuf versus shm:**
- dmabuf is used when the compositor's formats intersect the Qt renderer's importable formats and GBM can allocate on the tranche device; otherwise it falls back to SHM (`buffer/manager.cpp:95-134`). `QS_DISABLE_DMABUF` forces SHM.
- Among dmabuf formats, ARGB8888 then XRGB8888 are preferred (`dmabuf.cpp:145-168`). SHM uses the first format offered (`shm.cpp:80`).
- **`zwp_linux_dmabuf_v1` ≥ v4 with default feedback is effectively required even for SHM.** The view only starts capturing once the buffer manager is ready (`view.cpp:133-154`), and readiness needs the feedback `done` event (`manager.cpp:91-93`, `140-143`; `dmabuf.cpp:307-316`, requesting v5 with no version guard). Skarn provides this (`skarn:src/backend/mod.rs:455`).

**Quirks Skarn must respect:**
- `qFatal` on `failed(buffer_constraints)` (`image_copy_capture.cpp:182-186`). The spec says the client "should re-allocate its buffers and retry." Skarn's `update_constraints` fails a pending frame whose buffer no longer fits (`session.rs:763-790`).
  - Result: a live output view plus a mode, scale or transform change would abort `qs`.
  - Mitigation for the contract: finish a pending frame at the old size before sending new constraints, or accept the risk, since the port will not use live output views once screenshots are native.
- `qCFatal` if the `dmabuf_device` array size differs from `sizeof(dev_t)` (`image_copy_capture.cpp:65-74`). Skarn sends `u64::to_ne_bytes`, which is 8 bytes (`session.rs:142`), so this is fine.

**HDR:**
- Quickshell displays whatever bytes it receives, as sRGB.
- Skarn's captures are "sRGB SDR whatever the output shows" (`skarn:src/capture/render.rs:384`; `capture/mod.rs:65`) in XRGB/ARGB/XBGR/ABGR 8888 (`session.rs:64-73`), so previews are correct on HDR outputs as they are.
- Qt only attaches a wp_color_management image description when a colour space is requested (`qt:qwaylandwindow.cpp:255-269`). Quickshell never requests one, so its surfaces are untagged sRGB.
- **Capture access:** Skarn's default capture policy `"unsandboxed"` already lets `qs` use ICC (`skarn:src/capture/policy.rs:1-27`).

### 2.5 WlSessionLock / WlSessionLockSurface
**Protocol:** `ext_session_lock_manager_v1` **v1** (`qs:src/wayland/session_lock/manager.cpp:8`). **Required for the lock screen** (`cfg:modules/Lock.qml:67-78`).
- Without it: `qCritical "Cannot start session lock: The current compositor does not support the ext-session-lock-v1 protocol."` and no lock happens (`session_lock.cpp:115-122`).
- One `get_lock_surface(surface, wl_output)` per real QScreen, re-run on screenAdded and screenRemoved (`session_lock/surface.cpp:28-37`; `session_lock.cpp:46-100`).
- The `locked` event sets `secure`. `finished` causes a local unlock. Quickshell calls `unlock_and_destroy` (`lock.cpp:23-48`).
- The docs rely on the compositor keeping outputs blank if the client dies (`session_lock.hpp:48-53`).
- smithay 0.7 has `session_lock`.

### 2.6 IdleMonitor
**Protocol:** `ext_idle_notifier_v1`, requested at **v2** (`qs:src/wayland/idle_notify/proto.cpp:21`).
- `respectInhibitors: true` is the default and uses `get_idle_notification`, which honours inhibitors.
- `false` uses `get_input_idle_notification`, which is v2. On v1 it warns and falls back (`proto.cpp:31-52`).
- The timeout is given in seconds and multiplied by 1000 (`monitor.cpp:47`).
- Without the protocol: a warning, and `isIdle` stays false (`monitor.cpp:41-45`). **The user's auto-lock (300 s) and DPMS (600 s) would silently stop working** (`cfg:modules/Lock.qml:57-65`).
- smithay has v2 with `set_is_inhibited` and `notify_activity` (`smithay:src/wayland/idle_notify/mod.rs:119`, `129`, `229`). Skarn must connect idle-inhibit state to `set_is_inhibited`.
- DPMS itself has no Quickshell type. It is `hyprctl dispatch dpms` today (`cfg:modules/Lock.qml:33`) and will need a Skarn IPC command, or wlr-output-power-management plus `wlopm`.

### 2.7 IdleInhibitor
**Protocol:** `zwp_idle_inhibit_manager_v1` **v1**, via `create_inhibitor(surface of the given window)` (`qs:src/wayland/idle_inhibit/proto.cpp:16-27`). Optional; the current config does not use it.
- The more important case is other applications: video players use this protocol, and the default `respectInhibitors` expects the compositor to honour them.

### 2.8 Workspaces: `Quickshell.WindowManager` (new in the 0.3 line)
**Protocol:** `ext_workspace_manager_v1` **v1** (`qs:src/wayland/windowmanager/ext_workspace.cpp:19`).

**QML API:**
- `WindowManager.windowsets` and `windowsetProjections`, plus `WindowManager.screenProjection(screen)` (`qs:src/windowmanager/windowmanager.hpp:60-80`).
- `Windowset`: `id`, `name`, `coordinates`, `active`, `urgent`, `shouldDisplay` (= !hidden), `projection`, `canActivate`, `canDeactivate`, `canRemove`, `canSetProjection`, plus `activate()`, `deactivate()`, `remove()`, `setProjection()` (`windowset.hpp:24-73`).
- `WindowsetProjection`: `screens`, `windowsets`.

**Protocol mapping:**
- Group maps to projection; the group's `output_enter` becomes its screens.
- `ScreenProjection` collects windowsets whose projection includes the screen (`screenprojection.cpp:12-26`).
- Changes are applied as a batch on `done` (`windowset.cpp:74-123`).
- `activate()` sends `activate` then a queued `commit` (`windowset.cpp:171-180`). `setProjection` sends `assign` (`204-240`).

**Limits in 0.3.1:**
- `canRemove` is never set from the protocol, because `commitImpl` omits `bCanRemove` (`windowset.cpp:156-169` versus `ext_workspace.cpp:108`). `remove()` therefore always fails.
- No `create_workspace`.
- No window membership.
- No "focused" workspace or output: the states are only active, urgent and hidden.

**What Skarn should emit so `screenProjection(screen)` works:**
- One group per output, with `output_enter`.
- Workspaces entered into their group, with a stable `id`, `name`, and `coordinates` for sorting (the order in the list is creation order).
- State `active`/`urgent`/`hidden`, and capabilities `activate` (plus `assign` if cross-output moves are supported).
- `done` after each batch.

This is what DMS uses on compositors without their own IPC (`dms:…/Modules/DankBar/Widgets/WorkspaceSwitcher.qml:61-70`).

**Other workspace sources:** Quickshell 0.3.1 also has `Quickshell.I3` (sway/i3 IPC, found via `I3SOCK`/`SWAYSOCK`, `qs:src/x11/i3/ipc/connection.cpp:68-76`) and `Quickshell.Hyprland`. Neither is suitable for Skarn unless Skarn imitates those sockets.

### 2.9 Clipboard in QML
- `Quickshell.clipboardText` is QClipboard, read and write. Docs: "Under wayland the clipboard will be empty unless a quickshell window is focused" (`qs:src/core/qmlglobal.hpp:137-140`).
- Qt 6.11 uses **`zwlr_data_control_manager_v1`** for QClipboard only when `QT_WAYLAND_USE_DATA_CONTROL=1` (`qt:qwaylanddisplay.cpp:335`, `811-814`). It always binds **v2** (`qt:qwaylanddatacontrolv1.cpp:21-22`), so the compositor must advertise v2. smithay advertises 2 (`wlr_data_control/mod.rs:96`).
- The user's clipboard picker does not use `clipboardText`. It runs `cliphist` and `wl-copy` (`cfg:modules/Clipboard.qml:34-39`). Hyprland starts `wl-paste --watch cliphist store` and `wl-clip-persist -c both` (`~/.config/hypr/hyprland.lua:46-47`).
- The screenshot script calls `wl-copy`, but that script goes away.
- The installed wl-clipboard 2.3.0 speaks both ext_data_control and zwlr_data_control (`strings /usr/bin/wl-copy`).
- **Data-control is required for clipboard history.** Offer wlr v2 and ext v1; smithay has both.

### 2.10 xdg-activation
Not used by Quickshell 0.3.1. `grep -rn activation qs:src` shows only doc text. The `ActivationToken` D-Bus signal is declared in the notifications XML but never emitted. Apps launched from the shell carry no token. What it does matter for is urgency: `Hyprland.toplevels[].urgent` (`cfg:bar/TaskButton.qml:24`) must come from Skarn, either the IPC or ext-workspace `urgent`. The source can be xdg-activation requests without a valid token, or the X11 urgency hint. Skarn has none yet (`skarn:src/portal/shortcuts.rs:97`).

### 2.11 Keyboard focus without HyprlandFocusGrab
HyprlandFocusGrab uses the hyprland_focus_grab_v1 protocol ("windows listed … retain keyboard focus … clicks outside … emit cleared", `qs:src/wayland/hyprland/focus_grab/qml.hpp:20-29`). Replacements, ordered by fit for this config:

1. **Bar popups:** `PopupWindow.grabFocus: true` (§2.2). The docs say it is dismissed "if the user clicks outside of the popup," and point to HyprlandFocusGrab for the Hyprland-only variant.
   - Needs Skarn's layer-root grab fix.
   - QML must mirror `visible` back into `Popups` when `popup_done` closes the popup.
   - Hover previews keep `grabFocus: false`, which is a ToolTip with no grab.
2. **Full-screen overlays** (launcher, clipboard, wallpaper picker, polkit): the existing `cfg:common/Overlay.qml` pattern works on any layer-shell v4 compositor. It is a full-screen transparent Overlay-layer PanelWindow with `WlrKeyboardFocus.Exclusive` and a click-catching MouseArea.
3. **The pattern DMS uses on niri and sway:**
   - Content in its own layer window, with `WlrKeyboardFocus.Exclusive` on non-Hyprland compositors versus `OnDemand` plus HyprlandFocusGrab on Hyprland (`dms:quickshell/Common/KeyboardFocus.qml:12-22`).
   - A full-screen transparent "background" layer with `keyboardFocus: None` and an input `mask: Region` that subtracts the content area, catching outside clicks (`dms:quickshell/Widgets/DankPopoutHost.qml:1370-1422`).

### 2.12 Consuming a JSON-lines event socket
- **`Socket`** (Quickshell.Io) is a QLocalSocket and a DataStream (`qs:src/io/socket.hpp:19-43`).
  - Properties: `path`, `connected` (writable target state), `parser`. Methods: `write(string)`, `flush()`. Signal: `error`.
  - Use `parser: SplitParser { splitMarker: "\n"; onRead: line => JSON.parse(line) }` (`datastream.hpp:65-73`).
  - **It does not reconnect after an established connection drops**: `targetConnected` is cleared when it connects (`socket.cpp:47-65`). A failed first connect appears to leave a stale socket, so toggling `connected` may not retry (inferred, not tested). QML needs a Timer or Loader to recreate it.
- **`Process`** offers `command`, `running`, `stdout`/`stderr` parsers, `exited(code, status)`, `write` (stdin) and `startDetached` (`process.hpp:56-221`).
  - A `skarnctl events` CLI read through SplitParser and restarted on `exited` is the most robust pattern.
  - niri users do the same with `niri msg --json event-stream` or a direct socket.
- **Recommendation:** make the Skarn event stream send the full state first, then deltas. niri documents its stream the same way: "give you the complete current state up-front, then follow up with updates to that state. This way, your state can never 'desync'" (https://github.com/niri-wm/niri/wiki/IPC). Reconnecting then resyncs for free.

### 2.13 Identifying screens
- `ShellScreen.name` (constant) is `QScreen::name()`. That comes from `wl_output.name` (v4), with `zxdg_output_v1.name` as fallback (`qt:qwaylandscreen.cpp:327-341`, `387-402`). Docs: "Usually something like `DP-1`."
- Skarn names outputs `<interface>-<id>` (`skarn:src/backend/apply.rs:221`), which gives values like "DP-1". The IPC must use the same strings.
- `Toplevel.screens` and `WindowsetProjection.screens` return ShellScreen objects; compare them by `.name`.
- Geometry (`x/y/width/height`) is logical and comes from xdg-output, which Skarn has (`state.rs:449`).

### 2.14 Fractional scale
- Qt 6.11 creates `wp_fractional_scale_v1` plus `wp_viewport` for **every** window, layer windows included, when both globals exist and the rounding policy is PassThrough (`qt:qwaylandwindow.cpp:239-248`). PassThrough is the Qt 6 default: "The default value is Qt::HighDpiScaleFactorRoundingPolicy::PassThrough" (doc.qt.io/qt-6/qguiapplication.html).
- The window scale then becomes `preferred_scale/120`, for example 1.5 (`qwaylandwindow.cpp:1522-1529`).
- `QsWindow`/`PanelWindow.devicePixelRatio` is **1.5**.
- `ShellScreen.devicePixelRatio` is QScreen's value, the **integer `wl_output.scale`** (`qt:qwaylandscreen.cpp:192-195`). smithay sends `ceil(1.5) = 2` for `Scale::Fractional` (`smithay:src/output.rs:194-202`), which is what Skarn uses (`skarn:src/backend/apply.rs:94-96`).
- The "rounded to 2" the user worked around is therefore the *screen* value. The per-window value is exact. In the port, use `win.devicePixelRatio` instead of `Hyprland.monitorFor(screen).scale`. `cfg:modules/Background.qml:43-44` uses `screen.devicePixelRatio`, so it decodes the wallpaper at 2×, which is harmless.
- Layer-shell sizes, margins and zones are logical; `toNativePixels` is 1:1 on Wayland (`surface.cpp:162-171`).
- Inferred from code, not measured.

### 2.15 Other types in the config
- No compositor dependency: IpcHandler (`qs ipc call`), Mpris, Pipewire, NotificationServer, PamContext, PolkitAgent, SystemTray/QsMenuOpener, DesktopEntries, Process, FileView.
- Needs `QT_QPA_PLATFORM=wayland` or `XDG_SESSION_TYPE=wayland`, which Skarn exports (`skarn:src/config/mod.rs:755`).
- Blur is a Hyprland layer rule today (`hyprland.lua:321-327`). The portable Quickshell route is **`BackgroundEffect.blurRegion`**, using **ext-background-effect-v1 v1** (`qs:src/wayland/background_effect/qml.hpp:18-40`). Skarn has no blur (ARCHITECTURE.md:462, roadmap).

---

## 3. Hyprland dependencies in the user's config and their replacements

| Where (`cfg:`) | Hyprland feature | Replacement on Skarn |
|---|---|---|
| `bar/Workspaces.qml:11-13,23,47` | `Hyprland.monitorFor`, `.workspaces`, `activeWorkspace`, `activate()` | ext-workspace plus `WindowManager.screenProjection(screen)`, or the IPC |
| `services/Windows.qml:17`, `bar/TaskButton.qml:24` | `Hyprland.activeToplevel`, `.toplevels[].urgent` | `ToplevelManager.activeToplevel` (wlr-ftm); urgency from IPC or ext-workspace |
| `services/Windows.qml:73` | `HyprlandToplevel.wayland` (Toplevel handle for preview, activate, close) | ToplevelManager plus an app_id/title join to IPC windows (§4) |
| `services/Windows.qml:116` | `hyprctl clients -j` (mapped, hidden, workspace, size, class/initialClass, pid, address, at, focusHistoryID, title, xwayland) | IPC `windows` snapshot and events |
| `services/Windows.qml:132-134` | `Hyprland.rawEvent` refresh | IPC event stream (Socket or Process with SplitParser) |
| `services/Windows.qml:79,85` | `hyprctl dispatch focus/close` | `Toplevel.activate()/close()` or IPC by window ID |
| `modules/Toasts.qml:14,16`; `Overlay.qml:25`; `Polkit.qml:23`; `Screenshot.qml:50` | `Hyprland.focusedMonitor` (name, activeWorkspace.hasFullscreen) | IPC focused output or `screen: null` (§2.1); fullscreen from IPC or `Toplevel.fullscreen && activated && screens` (DMS) |
| `modules/Clipboard.qml:53-58` | `hyprctl cursorpos -j` | IPC cursor position, or open centred |
| `modules/Lock.qml:33` | `hyprctl dispatch dpms` | IPC output power command |
| `common/BarPopup.qml:48-52` | HyprlandFocusGrab | PopupWindow.grabFocus plus the Skarn layer-root grab fix |
| `modules/Screenshot.qml` (whole file) | ScreencopyView freeze plus `Hyprland.monitorFor().scale` | Removed; Skarn's native tool bound to a Skarn key; IPC `screenshot` |
| `hyprland.lua:321-342` | Layer rules (blur, fade, no_anim) keyed on namespace | Skarn namespace rules or ext-background-effect |

---

## 4. How niri and sway Quickshell users get this state

**niri, DMS:**
- Two connections to `$NIRI_SOCKET` (`NiriService.qml:16`). One sends `"EventStream"` on connect and parses lines with `SplitParser` and `JSON.parse` (`251-273`). Handled events include WorkspacesChanged, WorkspaceActivated, WindowFocusChanged, WindowsChanged, WindowOpenedOrChanged and OutputsChanged (`382-407`). The other sends actions (`786-950`).
- Outputs come from the CLI `niri msg -j outputs` (`289-300`).
- **Window list:** Quickshell `ToplevelManager.toplevels` joined to niri windows **by appId, then title score (exact 3, substring 2, app only 1)** (`NiriService.qml:982-1049`). Activation goes through niri IPC by ID.
- **Fullscreen:** `toplevel.fullscreen && toplevel.activated && toplevel.screens includes screen` (`CompositorService.qml:793-807`, `838-849`).
- **Focused output:** from niri IPC (`CompositorService.qml:395-398`).
- Another option is the C++ plugin imiric/qml-niri, loaded through `QML_IMPORT_PATH`. It "connects via Unix socket specified by the `NIRI_SOCKET` … receiving real-time updates through an event stream" and exposes WorkspaceModel, WindowModel and focusedWindow (https://github.com/imiric/qml-niri).

**sway, DMS:**
- `Quickshell.I3` for workspaces (`I3.workspaces`, `CompositorService.qml:231`).
- Focused output from `I3.workspaces.find(ws => ws.focused).monitor.name` (`400-403`).
- DPMS through `I3.dispatch("output * dpms off")` (`1566`).
- Windows from ToplevelManager.
- The I3 module also offers `monitorFor(screen)` with `scale` (`qs:src/x11/i3/ipc/monitor.hpp:34`).

**Generic compositors:** ext-workspace through `WindowManager.screenProjection` (`WorkspaceSwitcher.qml:61-70`).

**What this means for Skarn: the join key.** Every non-Hyprland setup joins IPC windows to Quickshell Toplevels heuristically, because `Toplevel` has no ID. Options for the contract:
- (a) The same app_id/title match. It is ambiguous for identical windows.
- (b) Also have the IPC expose a creation sequence, with Skarn announcing wlr-ftm handles in that order. Quickshell appends toplevels in ready order (`qs:src/wayland/toplevel/qml.cpp:142-151`), so rank matching becomes possible, but it races.
- (c) Use the IPC for activate and close, and the Toplevel only for previews.

This needs a decision; I have not verified any of these beyond reading the code.

---

## 5. Checklist: protocol → used for in the port → priority → Skarn today

Priority key: **P0** means the port breaks or security is affected. **P1** means a requested feature degrades. **P2** means nice to have. **N/A** means not needed.

| Protocol (version Quickshell requests) | Used for in the port | Priority | Skarn today |
|---|---|---|---|
| zwlr_layer_shell_v1 **v4** (layer, anchors, margins, exclusive zone, keyboard none/exclusive/on_demand, get_popup) | Bottom bar per screen, background, toasts, overlays, polkit | P0 | ✓ (smithay v4) |
| xdg_wm_base **≥v3** (v6 requested): popups, positioner, reposition | PopupWindow bar popups, tray menus, previews | P0 | ✓ v6 |
| xdg_popup.**grab** on a **layer-surface** parent | BarPopup dismissal in place of HyprlandFocusGrab | P0 | ✗ grab ignored (`shell.rs:1284-1289`) |
| wl_output v4 name + zxdg_output | `ShellScreen.name`, joins with IPC output names | P0 | ✓ |
| wp_fractional_scale_v1 + wp_viewporter | Sharp rendering at 1.5; `QsWindow.devicePixelRatio` | P0 | ✓ |
| ext_session_lock_manager_v1 **v1** | WlSessionLock lock screen | P0 (security) | ✗ (smithay helper exists) |
| ext_idle_notifier_v1 **v2** | IdleMonitor auto-lock at 300 s and DPMS at 600 s | P0 | ✗ (smithay v2) |
| zwp_idle_inhibit_manager_v1 **v1**, wired to idle-notify inhibition | `respectInhibitors` (videos do not lock); IdleInhibitor | P1 | ✗ (smithay) |
| zwlr_data_control_manager_v1 **v2** + ext_data_control_manager_v1 v1 | cliphist history, wl-clip-persist, wl-copy; `clipboardText` with `QT_WAYLAND_USE_DATA_CONTROL=1` | P1 | ✗ (smithay has both) |
| zwlr_foreign_toplevel_manager_v1 **v3** (title, app_id, state incl. fullscreen v2, output_enter, parent v3; activate/close/min/max/fullscreen) | ToplevelManager: active window, activate, close, fullscreen-on-screen, **handles for previews** | P1 | ✗ (bindings in wayland-protocols-wlr 0.3.12) |
| hyprland_toplevel_export_manager_v1 **v2** (`capture_toplevel_with_wlr_toplevel_handle`, shm and dmabuf, damage-gated copy) | Live window previews in TaskButton | P1 (P2 if previews are deferred) | ✗ (XML in Quickshell tree; could reuse Skarn's offscreen capture renderer) |
| ext_workspace_manager_v1 **v1** (group per output, id/name/coordinates/state/capabilities, activate/assign plus commit) | Workspaces in the bar via Quickshell.WindowManager | P1 (or the IPC only) | ✗ (no workspaces yet) |
| zwp_linux_dmabuf_v1 **≥v4, default feedback** (v5 requested) | Required before any ScreencopyView starts | P0 if ScreencopyView is used | ✓ v5 |
| ext_image_copy_capture_manager_v1 v1 + ext_output_image_capture_source_manager_v1 v1 | ScreencopyView of screens (optional after native screenshots) | P2 | ✓ (check the buffer_constraints hazard, §2.4) |
| ext_background_effect_manager_v1 v1 | Blur behind bar and panels (`BackgroundEffect.blurRegion`) | P2 | ✗ (no blur yet) |
| xdg_activation_v1 | Not used by Quickshell; urgency and focus requests from apps (feeds IPC `urgent`) | P2 | ✗ |
| zwlr_output_power_management_v1 | DPMS alternative through wlopm (Quickshell has no type) | P2 (IPC preferred) | ✗ |
| zwp_keyboard_shortcuts_inhibit_manager_v1 v1 | ShortcutInhibitor, unused | N/A | ✗ (smithay) |
| zwlr_screencopy_manager_v1 v3 | Fallback only; ICC is preferred | N/A | ✗ |
| ext_foreign_toplevel_list_v1, ext_foreign_toplevel_image_capture_source_manager_v1 | Unused by Quickshell 0.3.1 | N/A for Quickshell (keep for portal and other clients) | ✓ |
| hyprland_focus_grab / global_shortcuts / surface / toplevel_mapping | Hyprland-only; remove `import Quickshell.Hyprland` | N/A | – |
| **Skarn IPC socket (JSON lines, full state first)** | Windows (id, app_id, title, pid, xwayland, workspace, output, urgent, focus order, fullscreen, geometry); workspaces with focused output; cursor position; commands (focus/close window, activate workspace, DPMS, screenshot); events | P0 | ✗ (new) |

**Cross-cutting:** gate the new privileged globals the same way capture already is, using `ClientClass` (`skarn:src/capture/policy.rs`). That covers session-lock, data-control, wlr-ftm, toplevel-export, workspace and idle-notify: unsandboxed regular clients only.

## 6. Not verified
- Nothing was run against Skarn or Hyprland.
- The screen DPR of 2 versus window DPR of 1.5 is inferred from Qt and smithay source.
- The `qFatal` crash on `buffer_constraints` is inferred from source.
- `Socket` getting stuck after a failed first connect is inferred.
- Whether Quickshell's dmabuf import works on this NVIDIA machine or falls back to SHM is unknown.
- How Skarn should validate a stale grab serial for popups opened by IPC is a design decision.
- DMS's `DankSocket` reconnect wrapper lives in an uncloned submodule and was not read.
- noctalia-shell is now a C++ project, not a Quickshell config, so I used DMS instead (`noctalia/meson.build`, `src/compositors/`).