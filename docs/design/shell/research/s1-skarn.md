# Skarn and Smithay 0.7 today, and the gaps for S1 (research report, key `skarn-gaps`)

**Conventions**
- Repo paths are relative to `/mnt/HDD/Projects/Skarn` at `35b43af` (branch `portal`).
- `smithay:` means `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/`. `Cargo.lock:3285-3288` pins 0.7.0.
- `wp:` means `…/wayland-protocols-0.32.13/` (`Cargo.lock:4202-4205`). `wlr:` means `…/wayland-protocols-wlr-0.3.12/` (`Cargo.lock:4255-4258`).
- `qs:` means the Quickshell source checkout a sibling agent left in `…/scratchpad/shell/quickshell/src`. `CMakeLists.txt:2` there reads `VERSION "0.3.1"` (commit `1a4716c`), and `/usr/bin/qs --version` prints `Quickshell 0.3.1`. I only read it.
- `~/.config/quickshell/hyprland` was read, not changed.
- I started nothing and connected to no display or bus. Every behaviour claim comes from reading code. The items marked **BUG** were found by reading and were not reproduced at runtime.

---

## 0. Summary

1. **Globals present today** (`src/state.rs:435-494`, plus the in-tree ones):
   - compositor, xdg-shell, xdg-decoration, `wlr_layer_shell` v4, shm, dmabuf, drm-syncobj, `wl_output` + xdg-output
   - seat, `wl_data_device`, presentation, fractional-scale, viewporter, fifo, commit-timing, security-context, relative-pointer, cursor-shape, pointer-constraints
   - `wp_color_management_v1`, `xwayland_shell`, `xdg_toplevel_icon_v1` (in-tree)
   - ext-image-copy-capture, the ext capture sources and ext-foreign-toplevel-list
   - xdg-foreign v1/v2, `skarn_portal_v1`

   **Absent:** primary-selection, both data-controls, ext-session-lock, ext-idle-notify, idle-inhibit, xdg-activation (`docs/ARCHITECTURE.md:283` says "XdgActivation is omitted for now"), keyboard-shortcuts-inhibit, single-pixel-buffer, wlr-foreign-toplevel-management, ext-workspace, wlr-output-power. There is no IPC socket at all: the only `UnixListener`s are in tests and the security-context listener.

2. **Smithay 0.7 ships ready-made:** session-lock, idle-notify, idle-inhibit, ext-data-control, wlr-data-control, primary-selection, xdg-activation, keyboard-shortcuts-inhibit, single-pixel-buffer and xdg-toplevel-icon.
   - It does **not** ship wlr-foreign-toplevel-management, ext-workspace-v1 or wlr-output-power-management. A grep of `smithay:src` for `zwlr_foreign_toplevel|ext_workspace|output_power` finds nothing.
   - Their server bindings are still reachable through `smithay::reexports::{wayland_protocols, wayland_protocols_wlr}`: `smithay:src/reexports.rs:20-24`, with Smithay enabling `staging` and `server` in `smithay:Cargo.toml.orig:59-60`.

3. **Layer-shell defects found by reading:**
   - **L1:** `on_demand` keyboard focus is taken away on the next commit of any layer surface.
   - **L2:** maximized windows do not grow back when a bar unmaps or only changes its exclusive zone.
   - **L3:** `xdg_popup.grab` on a popup whose parent is a layer surface is refused. This is what Quickshell `PopupWindow { grabFocus: true }` sends.
   - **L4:** window popups (menus) are drawn and hit-tested *under* top-layer bars, and are only kept inside the output, not the work area.
   - **L5:** an `exclusive` top-layer surface hidden by a fullscreen window still takes the keyboard.

4. **Screenshots are fully offscreen already.**
   - A capture never reads the swapchain. It builds its own element list, and Skarn's overlays are never in it (`src/capture/scene.rs:1-9`, `src/backend/overlay.rs:1-15`).
   - Every building block a native screenshot needs is in-process: scene building, offscreen textures, async readback with a sync_file, PNG encoding (including a 16-bit PQ `cICP` writer in `src/ui/preview.rs:1873-1901`).
   - The portal's still/PNG path is a separate Wayland-client process and cannot be reused in-process as a whole.

5. **HDR today:** captures are always rendered in `OutputColorState::SDR`.
   - SDR content comes out bit-exact.
   - HDR content is **clipped** at reference white (203 cd/m² maps to SDR white), not tone-mapped (`docs/HDR.md:37-42`).
   - There is **no freeze** anywhere. The colour picker reads the live output after the click.

6. **The UI kit** is a retained widget kit for cards: fills, one-line text, icons, fixed glyphs, live thumbnails.
   - Missing: stroke/path primitive, text entry, drag and press/release hooks off the card, right/middle button, pointer modifiers.
   - tiny-skia 0.12 is already in the tree through `resvg::tiny_skia` (`src/decor/icons.rs:27,294-296`), so annotations can be rasterised on the CPU.

7. **Clipboard:** Smithay can make Skarn own the selection (`set_data_device_selection`). But Skarn's `SelectionUserData = ()` and `send_selection` always forward to XWayland (`src/state.rs:1219-1238`), so a compositor-owned image/text selection needs a small refactor plus XWayland bridging.

8. **Workspaces:** there is one `Space<Window>` (`src/state.rs:260`), about 165 uses of `.space` outside tests across 19 files, fullscreen tracked per output in output user-data (`src/shell.rs:72-97`), and a parked `minimized` list. That list is the natural model for windows on hidden workspaces.

9. **A headless backend is feasible but touches the backend boundary.**
   - `Backend` is concrete: a `LibSeatSession` plus DRM devices (`src/backend/mod.rs:99-117`). Capture hooks and repaint scheduling are keyed by `(DrmNode, crtc)`.
   - `VulkanRenderer::new(&render_node)` works without KMS or libseat (`src/render/mod.rs:257-263`, used by `--test-renderer` and `--ui-preview`). `/dev/dri/renderD128` is mode 0666 on this machine.

10. **Quickshell 0.3.1 specifics that change S1 scope** (binary strings plus `qs:` source):
    - Toplevel screencopy (the bar's window previews) exists **only** through `hyprland_toplevel_export_manager_v1.capture_toplevel_with_wlr_toplevel_handle` (`qs:src/wayland/screencopy/manager.cpp:26-49`, `…/hyprland_screencopy.cpp:69-71`).
    - `ToplevelManager` is wlr-foreign-toplevel. `WindowManager.windowsets` is ext-workspace. `HyprlandFocusGrab` is the `hyprland_focus_grab_v1` Wayland protocol, not IPC.

---

## 1. Layer-shell completeness

### 1.1 What exists

| Aspect | Status | Evidence |
|---|---|---|
| Global | Smithay `WlrLayerShellState`, created at **v4** (no `exclusive_edge`, which is v5) | `src/state.rs:436`; `smithay:src/wayland/shell/wlr_layer/mod.rs:242-243` |
| Output choice | Named `wl_output`, else the output under the pointer, else the first. Chosen once, at creation. | `src/layer.rs:57-62, 206-227` |
| Output removed | Every layer surface on it gets `closed` | `src/backend/device.rs:610-615` |
| Layout | Smithay `LayerMap::arrange` (anchors, margins, zones, `-1` = DontCare) | `smithay:src/desktop/wayland/layer.rs:248-433` |
| Output enter/leave | Sent by `LayerMap` for surfaces and their popups | same file `:262-285, 110-128` |
| Frame callbacks, feedback, presentation | Sent for layers | `src/state.rs:844-854, 905-907, 931-935` |
| Initial configure | Sent on first commit; layout runs first | `src/layer.rs:250-271` |
| Work area | Output minus `non_exclusive_zone()`; the whole output if the zone collapsed | `src/layer.rs:68-71, 192-199` |

### 1.2 Exclusive zones vs maximize and fullscreen
- **Maximize** uses the work area: `maximized_geometry` (`src/shell.rs:806-821`, comment at 809-810). New windows are centred in the work area (`src/shell.rs:626-637`), and dialogs are clamped to it (`centre_over`, `src/shell.rs:585-611`).
- **Fullscreen** uses the whole output (`src/shell.rs:880-904` → `output_geometry_for_window`, `:1191-1198`). That is correct: the spec says "Fullscreen shell surfaces are typically rendered at the top layer" (`wlr:wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml:81`).
- Re-fitting: `arrange_layers` re-maximizes only if `LayerMap::arrange()` returned `changed` (`src/layer.rs:96-110`). Smithay's `changed` tracks only layer *sizes and locations* (`smithay:…/layer.rs:249, 397-400, 425`), not the zone.
- **BUG L2**, two failure cases:
  1. **Unmap:** `unmap_layer` already runs `arrange()` internally (`smithay:…/layer.rs:98-109`). Skarn's second `arrange()` in `layer_destroyed` (`src/layer.rs:241-242`) then returns `false`, so maximized windows keep the smaller size after the bar goes away (for example `qs` restart or reload). They shrink again when the bar comes back, because its first commit changes its size.
  2. **Zone-only change:** a commit that changes only `exclusive_zone` (auto-hide style) never re-fits.

  `docs/ARCHITECTURE.md:413-416` claims re-fit "on map, unmap, commit", which the code does not do. **Fix:** compare `non_exclusive_zone()` before and after.

### 1.3 Stacking vs fullscreen (the toast requirement)
- Render order, front to back, with a fullscreen window on the output (`src/backend/render_elements.rs:510-553`): the **overlay layer**, then the fullscreen window's transient dialogs, then the window over black. **Top, bottom and background are not drawn.**
- Without fullscreen (`:559-580`): overlay and top, then windows (each with its popups and decoration), then bottom and background.
- Hit-testing mirrors this (`src/decor/mod.rs:1030-1075`): overlay first, then the fullscreen window and its dialogs (which take everything on that output), then top, windows, bottom and background.
- So "toasts not over fullscreen apps" already holds for surfaces on **Top**. The user's `modules/Toasts.qml:20` already uses `WlrLayer.Top`, so its `hasFullscreen` check becomes redundant.
- **BUG L4:** because windows (and their popups) are drawn after both layers above them (`render_elements.rs:559-579`), a window's context menu that reaches over a bottom bar is **drawn and hit-tested under the bar**. `unconstrain_popup` keeps popups inside the *output*, not the work area (`src/shell.rs:1135-1168`). **Fix:** constrain to the work area, and/or draw window popups above the top layer.

### 1.4 Keyboard interactivity
- **`exclusive`:** `exclusive_layer()` (`src/layer.rs:138-150`) finds one on Overlay or Top. It is focused on map or commit (`refocus_layers`, `:168-183`) and again whenever the focus is recomputed (`refocus_topmost`, `src/state.rs:718-724`). Clicks elsewhere do not move the focus while one exists (`src/input.rs:651-655`).
  - Minor: the search loops outputs first, then layers, so an exclusive **Top** surface on output 1 beats an exclusive **Overlay** surface on output 2. The spec wants the top-most layer to win (`wlr-layer-shell…xml:226-236`).
  - **BUG L5:** it ignores fullscreen. A Top-layer exclusive surface hidden under a fullscreen window still grabs the keyboard. The spec limits exclusive focus to surfaces "above the shell surface layer", `:228`.
- **`on_demand`:** a click on a layer surface focuses it if `can_receive_keyboard_focus()` (`src/input.rs:659-665`). **BUG L1:** `handle_commit` calls `refocus_layers` on **every** layer commit (`src/layer.rs:269`). With no exclusive layer and the focus on *any* layer, `refocus_layers` calls `refocus_topmost` (`:172-181`). A clicked `on_demand` surface therefore loses the keyboard as soon as it or any other layer surface commits: a bar clock tick, or the caret redraw. Text fields in on-demand panels are effectively broken.
- **`none`:** a click on it neither focuses it nor passes focus to the window behind (`src/input.rs:657-665`). That is correct.

### 1.5 `xdg_popup`s parented to layer surfaces
- Created, tracked and kept inside the output relative to the layer (`src/layer.rs:229-234`, `src/shell.rs:1170-1189`).
- Get their initial configure through the xdg path (`src/layer.rs:250-255`, `src/shell.rs:1608-1614`).
- Drawn with their layer: Smithay's `AsRenderElements for LayerSurface` includes popups (`smithay:src/desktop/space/wayland/layer.rs:21-48`). So a Top-layer bar's popup is also hidden under fullscreen.
- Hit-tested through `layer_under` (bounding box with popups) and `surface_under(ALL)` (`src/layer.rs:114-134`, `smithay:…/layer.rs:155-169`).
- **BUG L3 (gap):** `XdgShellHandler::grab` returns early when the popup's root is not a window (`src/shell.rs:1284-1289`). A grabbing popup on a layer surface gets no keyboard grab and no dismiss-on-outside-click. Quickshell sends that grab for `PopupWindow { grabFocus: true }` (`qs:src/window/popupwindow.cpp:63` → `Qt::Popup`).
  - **Fix is small:** use `KeyboardFocusTarget::Layer(layer)` as the grab root. `PopupManager::grab_popup` only asserts that the root's surface is the popup's root (`smithay:src/desktop/wayland/popup/manager.rs:58-74`), and `From<KeyboardFocusTarget> for WlSurface` already covers `Layer` (`src/state.rs:190-196`).
- Without a grab, a click on a layer popup focuses the **parent layer surface**, not the popup (`src/input.rs:659-665` → `focus_layer`).

### 1.6 Session lock
None exists, so layers have no lock behaviour. The spec requires that "the compositor must stop rendering and providing input to normal clients… blank all outputs", that it send `locked` only after a locked frame is presented on all outputs, and that it not unlock if the locker dies (`wp:protocols/staging/ext-session-lock/ext-session-lock-v1.xml:77-115`). Every layer (Overlay included), every Skarn dialog, and `exclusive_layer` focus must be suppressed while locked. See §2.

### 1.7 Minor
- `new_fractional_scale` (`src/state.rs:1343-1369`) and colour-management `preferred_output` (`:1384-1389`) fall back to window or first-output lookups. A layer surface on output 2 can get output 1's scale or description until its first frame.

---

## 2. Protocols: Smithay 0.7 vs Skarn, with glue estimates

Sizes are rough estimates of new or changed lines: S ≤150, M 150–600, L 600–1500.

| Protocol | In Skarn today | Where it lives (paths:lines) | Glue needed in Skarn | Size |
|---|---|---|---|---|
| **ext-session-lock-v1** | no | `smithay:src/wayland/session_lock/mod.rs`: `SessionLockManagerState::new::<D,F>(dh, filter)` `:79`; `SessionLockHandler{lock_state, lock(SessionLocker), unlock, new_surface(LockSurface, WlOutput), ack_configure}` `:161-183`; `SessionLocker::lock()` `:217`; `delegate_session_lock!` `:227`; `LockSurface` `surface.rs:120-230` | Lock state machine (locking → locked after a presented frame on **every** output, which needs a hook in `frame_finish`, `src/backend/surface.rs:1041`). Lock surfaces per output, configured to the output size. Commit routing in `shell::handle_commit`. Render only lock surface or black, with no layers and no overlays except maybe the sharing indicator (`output_elements_at`, `render_elements.rs:498`). Pointer and keyboard only to lock surfaces (`pointer_target`, `refocus_topmost`, `update_keyboard_focus`). Suspend Skarn dialogs. Block or blank output and workspace captures and thumbnails. Stay locked with a solid colour if the client dies. Role filter: Regular only (`src/client.rs:57-70`). | L |
| **ext-idle-notify-v1** (v2 input-idle too) | no | `smithay:src/wayland/idle_notify/mod.rs`: `IdleNotifierHandler` `:65-68`; `IdleNotifierState::<D>::new(dh, loop_handle)` `:111`; `set_is_inhibited` `:129`; `notify_activity(&seat)` `:229`; `delegate_idle_notify!` `:371` | Call `notify_activity` in `process_input_event` (`src/input.rs:218-232`). Feed `set_is_inhibited` from idle-inhibit. | S |
| **idle-inhibit-unstable-v1** | no | `smithay:src/wayland/idle_inhibit/mod.rs`: `IdleInhibitManagerState::new::<D>` `:56`; `IdleInhibitHandler{inhibit, uninhibit}` `:124-134`; `delegate_idle_inhibit!` `:138` | A surface set, re-evaluated each loop turn ("visible" = mapped on an output, on the active workspace, not while locked) → `set_is_inhibited`. | S |
| **ext-data-control-v1** | no | `smithay:src/wayland/selection/ext_data_control/mod.rs`: `DataControlHandler` `:64-67`; `DataControlState::new::<D,F>(dh, Option<&PrimarySelectionState>, filter)` `:79-96`; `delegate_ext_data_control!` `:240` | State plus delegate; filter to Regular clients (a clipboard manager reads everything). Sets from data-control already call `SelectionHandler::new_selection` (`…/ext_data_control/device.rs:52,75`), so the XWayland bridge follows. Needed by wl-clipboard 2.3.0 / cliphist: `wl-copy` strings list `ext_data_control_*` and `zwlr_data_control_*`. | S |
| **wlr-data-control** | no | `smithay:…/selection/wlr_data_control/mod.rs`: `DataControlState::new` (creates **v2**) `:81-100`; `delegate_data_control!` `:245` | As above. Both types are named `DataControlState`, so alias the imports. | S |
| **primary-selection** | no | `smithay:…/selection/primary_selection/mod.rs`: handler `:92-95`; `PrimarySelectionState::new::<D>` `:113`; `set_primary_focus` `:158`; `set_primary_selection` `:178`; `delegate_primary_selection!` `:395` | Call `set_primary_focus` next to `set_data_device_focus` in `focus_changed` (`src/state.rs:1200-1206`). Extend the X11→Wayland bridge, which is clipboard-only today (`src/xwayland.rs:658-670`). Pass it to the data-control constructors for primary support. | S |
| **xdg-activation-v1** | no (`docs/ARCHITECTURE.md:283`) | `smithay:src/wayland/xdg_activation/mod.rs`: `XdgActivationState::new::<D>` `:180`; `XdgActivationHandler{activation_state, token_created, request_activation}` `:244-273`; `delegate_xdg_activation!` `:286` | Token validation policy (serial/seat, age, focused app) → `focus_window`, including restoring minimized windows and switching workspace. Otherwise mark the window **urgent**, which should feed ext-workspace `urgent`, IPC events and a future wlr state. Optionally give `XDG_ACTIVATION_TOKEN` to processes spawned from binds (`src/config/mod.rs:1020-1030`). | S–M |
| **wlr-foreign-toplevel-management** (v3) | no; only ext-foreign-toplevel-list (`src/capture/toplevels.rs:1-45, 318`) | **Not in Smithay.** Bindings: `wlr:src/lib.rs:47-58` (`foreign_toplevel::v1`), via `smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server`; XML `…/wlr-foreign-toplevel-management-unstable-v1.xml:28,71` | In-tree Global/Dispatch in the style of `src/foreign.rs` and `src/capture/protocol.rs`. Handles are driven from `ToplevelTracker::sync` (`src/capture/toplevels.rs:257`) with title, app_id, states (activated/maximized/minimized/fullscreen), `output_enter/leave` and `parent`. Requests map to existing functions: `focus_window`/`restore_window`, `send_close` (`src/window.rs:228`), maximize/minimize/fullscreen (`src/shell.rs:833-966`); ignore `set_rectangle`. Needs change hooks that do not exist yet (see §9). Required by Quickshell `ToplevelManager` and by hyprland-toplevel-export. | M–L |
| **ext-workspace-v1** (v1) | no; no workspaces at all | **Not in Smithay.** Bindings: `wp:src/ext.rs:141-152` (`ext::workspace::v1`, staging) via `smithay::reexports::wayland_protocols`; interfaces at XML `:30,128,234` | In-tree protocol (manager/group/handle, `commit`, `done`), one group per output with `output_enter`. Quickshell maps groups to screens (`qs:src/wayland/windowmanager/ext_workspace.cpp:26-170`, `windowset.cpp:160-167`). The workspace model itself is §7. | M (protocol) + L (model) |
| **wlr-output-power-management-v1** | no | **Not in Smithay.** `wlr:src/lib.rs:113-128`; XML v1 `:45,68` | Protocol (S) plus DPMS in the KMS backend: `DrmCompositor::clear()` "DPMS state to off, disabling all planes" (`smithay:src/backend/drm/compositor/mod.rs:4062-4077`), wrapped by `DrmOutput::with_compositor` (`smithay:src/backend/drm/output.rs:702`). Stop scheduling renders for the output; pace frame callbacks by timer while off; `queue_frame` re-enables; wake policy on input. The user's lock module only needs an IPC `dpms on/off` (it calls `hyprctl dispatch dpms`, `modules/Lock.qml:32-34`); the protocol is optional. | M |
| **keyboard-shortcuts-inhibit** | no | `smithay:src/wayland/keyboard_shortcuts_inhibit/mod.rs`: `KeyboardShortcutsInhibitState::new::<D>` `:69`; `KeyboardShortcutsInhibitor::activate()` `:131`; handler `:226-235`; `delegate_keyboard_shortcuts_inhibit!` `:244` | Activate the inhibitor when its surface gets focus. Bypass `[binds]` and global shortcuts in `KeyFilter::press` (`src/input.rs:186-201`) except VT, exit and the lock-safe set. | S |
| **xdg-toplevel-icon** | **already, in-tree** (`src/state.rs:488-490`, `src/decor/toplevel_icon.rs`), chosen over Smithay's so an early-freed buffer does not disconnect the client | Smithay's is at `smithay:src/wayland/xdg_toplevel_icon.rs:220,390` (unused) | — | — |
| **single-pixel-buffer** | no | `smithay:src/wayland/single_pixel_buffer/mod.rs`: `SinglePixelBufferState::new::<D>` `:68`; `delegate_single_pixel_buffer!` `:148` | State plus delegate only. Import is skipped by Smithay (`smithay:src/backend/renderer/utils/wayland.rs:505-513`); the element draws `SolidColor` (`…/element/surface.rs:237-238, 401`); Skarn's `draw_solid` applies the colour conversion (`src/render/frame.rs:687-697`). | S |
| hyprland-focus-grab-v1 (optional) | no | XML at `qs:src/wayland/hyprland/focus_grab/hyprland-focus-grab-v1.xml`; vendor into `protocols/` like `skarn-portal-v1.xml` (`protocols/src/lib.rs:27-60`) | Whitelist grab: a click outside the listed surfaces sends `cleared`; keyboard goes to a listed surface. Lets `common/BarPopup.qml:48-52` keep working unchanged. The alternative is fixing L3 and porting to `grabFocus`. | S–M |
| hyprland-toplevel-export-v1 (optional) | no | XML at `qs:…/hyprland_screencopy/hyprland-toplevel-export-v1.xml` | The **only** way Quickshell 0.3.1 captures a toplevel (`qs:…/screencopy/manager.cpp:44-49`), used by the bar's window previews (`bar/TaskButton.qml:172-179`). Reuse the window scene and pipeline (`src/capture/scene.rs:176`, `render.rs:1136-1305`); needs wlr handles. Otherwise drop the previews. | M |

Available in Smithay but not needed for S1: virtual_keyboard (useful for headless tests, `smithay:src/wayland/virtual_keyboard/mod.rs:178`), xdg_system_bell, xdg_dialog, content_type, pointer_gestures. Quickshell also binds `ext_background_effect_manager_v1` (blur); it is not in Smithay and is optional.

---

## 3. Config, key binds, startup

### 3.1 Structure
- `Config` has `general`, `outputs`, `binds`, `decorations`, `input`, `capture`, all `#[serde(default, deny_unknown_fields)]` (`src/config/mod.rs:46-60`). Unknown keys are errors.
- Parse errors keep line and column (`:644-672`). `--check-config` prints a summary (`src/main.rs:272-…`) and must be extended for new tables.

### 3.2 Actions
- `Action` is untagged: `Named(NamedAction)` | `{spawn = Command}` | `{vt = N}` | `{toggle-hdr = "DP-1"|"*"}` (`src/config/mod.rs:284-294`). The inline tables are `deny_unknown_fields` newtypes.
- `NamedAction`: `exit, close-window, reload-config, toggle-maximize, toggle-fullscreen, minimize-window, cycle-window, restore-window, stop-sharing` (`:342-362`).
- `Command` is `Shell(String)` (run through `sh -c`) or `Argv(Vec<String>)` (`:364-370`).
- Dispatch is `Skarn::run_action` (`src/input.rs:289-334`).

### 3.3 Matching
- Order of the key filter (`src/input.rs:1-16`): VT keysyms, then Skarn dialogs (modal), then `[binds]` in **BTreeMap key order** (first match wins), then portal global shortcuts, then the client.
- A chord is exactly Super/Ctrl/Alt/Shift plus the raw latin keysym or the lower-cased modified keysym; locks are ignored (`src/config/mod.rs:416-437`).
- While a dialog is up only VT, `exit`, `vt` and `stop-sharing` pass (`src/input.rs:143-151`). A screenshot toggle bind ("Print again cancels") would need adding there.
- If `[binds]` has no surviving `exit` bind, the default is appended (`src/config/mod.rs:696-716`).
- **Limits:** press-only; no release/repeat/"locked" flags; no mouse-button or Super+drag binds; no bind allowlist for a locked session.

### 3.4 Reload
- inotify watches the **directory**; `CLOSE_WRITE`/`MOVED_TO` are debounced 150 ms (`src/config/watch.rs:1-11, 25`).
- `reload_config` → `apply_config` (outputs, decorations, capture policy, env, portal; `src/backend/apply.rs:236-259`) plus `apply_input_config` (binds, repeat, xkb, cursor, pointer; `src/config/mod.rs:1055-1073`), all in `:1141-1157`.
- Also available as the `reload-config` action.

### 3.5 Startup commands
- `[general] startup: Vec<String>` (`src/config/mod.rs:188`): strings only, each run through `sh -c`.
- Held behind a gate until the portal is `ready`, 2 s at most, once per compositor lifetime (`src/portal/supervisor.rs:50-55, 991-1036`; armed at `src/backend/mod.rs:265-266`).
- Children are detached (own process group, stdio null, `DISPLAY` removed, `child_env` added) and reaped every loop turn (`src/config/mod.rs:730-759, 946-962, 1020-1030`).
- No restart-on-exit, and a reload does not run new entries. `startup = ["qs -c skarn"]` works as is. For the IPC, `child_env` should also export the IPC socket path, e.g. `SKARN_SOCKET` (and the portal-exported session env).

### 3.6 Where new sections fit
- **Add fields to `Config`**, each with its own `#[serde(default, deny_unknown_fields)]` struct, applied in `reload_config`/`apply_config`:
  - `[screenshot]`: `dir`/`path` template (strftime, e.g. `/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png`), `freeze = true`, `cursor = false`, `copy = true`, `notify = true`, `ocr_lang = "eng"`, `hdr = "sdr"|"sdr+hdr-png"`, palette, widths.
  - `[workspaces]`: count, names, per-output assignment, persistent.
  - `[idle]`: optional compositor-side DPMS fallback.
  - `[panel]`: reserved for S2.
- **Add `Action` variants:** `{ screenshot = "region"|"output"|"window"|"all" }`, `{ workspace = N }`, `{ move-to-workspace = N }`, and named `workspace-next`/`workspace-prev`.
- **Document everything in `config.example.toml`.**
- Skarn has **no chrono dependency**; strftime naming needs `chrono`, which is already in `Cargo.lock` for the portal (`portal/Cargo.toml` "chrono … clock").

---

## 4. Capture pipeline and a native screenshot

### 4.1 How an output is rendered offscreen today
- Output captures run right after the output's own frame is queued (`src/backend/surface.rs:938,978` → `Skarn::capture_after_output_render(node, crtc, …)`, `src/capture/render.rs:325-435`).
- Steps: switch the renderer to `OutputColorState::SDR` (`:386-387`, restored at `:424`); build the scene with `scene::output_scene` (`src/capture/scene.rs:129-156`), which is the display's own list via `output_elements_at` (`src/backend/render_elements.rs:498-581`) at the capture scale, without overlays.
- Then `draw_frame` (`render.rs:1136-1205`):
  - probes damage (`ScenePipeline`, `src/capture/pipeline.rs:316-370`);
  - for **dma-buf**: renders into the client buffer (`:1228-1250`);
  - for **shm**: renders into a staging offscreen texture (`Offscreen::create_buffer`, `src/render/offscreen.rs:116-150`), then `copy_texture_async` (`src/render/export.rs:409-425`) returns a mapping plus a sync_file watched in calloop (`render.rs:430-…`, `capture_watch`/`capture_keep`).
- The scene (holding client buffers, which matters for explicit-sync release) is kept until the fence is readable (`render.rs:64-72` docs).

### 4.2 Colour, format and cursor
- **Colour and size:** always 8-bit sRGB, upright, native resolution (`src/capture/scene.rs:1-9`). Offered formats are XRGB/ARGB/XBGR/ABGR8888 (`src/capture/session.rs:73`, `render.rs:1310-1318`).
- **Pointer:** placed *first* in the scene and sliced off per session by `paint_cursors` (`scene.rs:83-93, 129-156`). It is drawn from the **unconverted** sRGB cursor image (`capture_pointer_elements`, `render_elements.rs:344-367`). A drag icon is content and always drawn.
- **Sources:** a window is its client area without Skarn decorations, at its output's scale (`scene.rs:10-20, 176-…`; `src/capture/geometry.rs:8-14`). "Workspace" here means the portal's **All monitors**: a composite of per-output mirrors at the largest scale, ≤8192 px a side (`geometry.rs:44`; `src/capture/views.rs:13-38`).
- The offscreen formats include FP16 and 10-bit (`src/render/format.rs:40-49`), so HDR stills are possible.

### 4.3 How the portal's Screenshot becomes a PNG (M6.3)
1. In the portal process, the media thread takes a **still**: its own ext-image-copy-capture session into one shm buffer, first frame, then stops (`portal/src/capture/still.rs:1-16, 97-…`).
2. The image is written by `png::encode`: 8-bit RGB for monitors, straight RGBA (un-premultiplied) for windows, sRGB chunk, Fast compression (`portal/src/screenshot/png.rs:84-128`).
3. It goes to `~/Pictures/Screenshots/Screenshot from %Y-%m-%d %H-%M-%S.png` with `create_new` and numbered duplicates (`:23-82`). The directory is not configurable (`portal/src/main.rs:162`).
4. Targets are screen and window only; **area** is "not offered" (`portal/src/screenshot/mod.rs:15-17, 88-99`).

The Skarn side is the picker only: the screencast picker with `PickerPurpose::Screenshot` (`src/ui/picker.rs:102-118`; commit `e7e34d8`).

### 4.4 Reuse in-process: yes for the render side, no for the portal's transport
- **Reusable:**
  - `scene::output_scene`/`window_scene`/`workspace_scene` (`pub(crate)`);
  - an offscreen `Abgr8888` target plus `ScenePipeline::paint` or a plain frame;
  - `copy_texture_async` with the calloop fence pattern;
  - `SourceGeometry`/`PointerSpot` pixel mapping (`src/ui/mod.rs:241-275`);
  - the PNG encoders (portal `png.rs` 8-bit; `src/ui/preview.rs:1873-1901` 16-bit PQ with `cICP [9,16,0,1]`). Move them into a small shared crate or copy about 60 lines. Skarn already depends on `png 0.18`.
- **Side benefits:** no ext-image-copy-capture session, so the sharing indicator is not touched. It never delays a flip (render after queue, or in the loop).
- **New pieces:** crop and annotate on the CPU, PNG encode off the main thread (a 4K encode is about 100 ms+, **not measured**), file write, compositor-owned clipboard (§6), `tesseract` as a child process fed from stdin (`tesseract 5.5.3`, only `eng`/`osd` installed; checked with `tesseract --list-langs`), and a notification.
- **Notifications:** Skarn has **no D-Bus client** (it shells out, e.g. `dbus-update-activation-environment`, `src/portal/supervisor.rs:126`). Choices are spawning `notify-send` (installed; used by the old script), routing through the portal (zbus), or zbus on a thread. Actions such as "open" need a long-lived connection, which fits S2's helper.
- **Existing references:** the old flow is `~/.config/quickshell/hyprland/scripts/screenshot-finish.sh` (crop, save, OCR with a 200% grayscale upscale, copy, notify). The QML (`modules/Screenshot.qml:1-60`) has 8 colours, widths 2/4/8, and select/pen/arrow/shape/text tools.

### 4.5 HDR (PQ) outputs today, and what "right out of the box" needs
- **Today:** the capture is drawn in SDR state, so sRGB content is passed through bit-exact (identical to an SDR-mode screenshot). HDR/PQ content is decoded, scaled so the source reference white (203 cd/m²) hits SDR white, and **clipped**: "a plain clip, not a tone mapper" (`docs/HDR.md:37-42`; `render_elements.rs:27-31`; the portal also documents "HDR outputs clipped at reference white", `portal/src/capture/still.rs:6-8`). The FP16 PQ swapchain is never read.
- **For S1:**
  1. Save SDR 8-bit by default. It is correct for all SDR content.
  2. Add tone mapping for HDR content in SDR captures (a shader conversion mode). This is new renderer work and unverified.
  3. Optionally, when `OutputContent.hdr_content` is set (`render_elements.rs:423-433, 464`), also write a 16-bit PQ BT.2020 `cICP` PNG rendered in the output's state (FP16 offscreen target; the writer already exists).
- The clipboard copy should be SDR `image/png`.

### 4.6 Freeze
- Nothing freezes today: the colour picker reads the live output *after* the click (`portal/src/screenshot/mod.rs:23-28`).
- **Proposed pattern:** at trigger time, for each output render
  - (a) the **SDR still** (what gets saved), and
  - (b) a **display copy in the output's own colour state**: FP16 PQ on HDR outputs, tagged with the output description so it passes through unchanged.
- Show (b) as a full-output element from `Dialog::output_elements` (`src/ui/mod.rs:444-456`, drawn behind the card, in front of the scrim; `:1311-1350`). The live pointer stays above it.
- Do **not** reuse the SDR mirrors (`views.rs:13-38`) for display on HDR outputs: HDR content would visibly clip at the moment of freezing.
- Do **not** keep the `CaptureScene` alive while the user annotates. It holds client buffers and their explicit-sync release points (`render.rs:64-72`), so both renders must happen immediately.

---

## 5. UI kit (`src/ui`, `src/ui/kit`)

### 5.1 Model
- A retained display list: a dialog lays out a `Frame` of `Prim`s plus hit rectangles, focus stops and scroll areas (`src/ui/kit/mod.rs:1-30`).
- The `Painter` turns frames into render elements with stable ids; an idle dialog damages nothing (`src/ui/kit/paint.rs:1-36`).
- Everything is sRGB SDR, converted for HDR outputs by the shaders (`kit/mod.rs:26-30`).
- Primitives (`kit/mod.rs:275-321`):
  - `Fill`: rounded rect, optional clip.
  - `Text`: **one line**, ellipsized.
  - `Icon`: `IconSource` = theme name, xdg-toplevel-icon buffers, or app_id; `src/decor/mod.rs:472-481`.
  - `Glyph`: fixed line glyphs Minimize/Maximize/Restore/Close/Check/Monitor/Window/Warning; `src/decor/buttons.rs:1-9, 27-46`.
  - `Thumb`: live capture texture.
- Widgets (`src/ui/kit/widgets.rs:130-460`): card, label, section, separator, button (Primary/Secondary, enabled), switch, tile (with thumbnail), chip (Normal/Capturing/Conflict/Empty), badge, scroll_view. Rings are fills; "no stroke primitive is needed" (`widgets.rs:14-16`).

### 5.2 Text
cosmic-text/swash, single-line, premultiplied ARGB8888 image cached as a texture (`src/decor/text.rs:1-20`; `src/decor/image.rs:1-4`). No multi-line layout, no caret or selection, no editing.

### 5.3 Input
- The modal manager takes the whole seat (`src/ui/grab.rs:1-20`).
- Keys:
  - `Dialog::key` gets raw `UiKey` (keycode, modified keysym, raw latin keysym, mods; `src/ui/mod.rs:313-331`) before navigation.
  - Tab/arrows/Home/End/PgUp/PgDn navigate; Esc cancels; Enter/Space activate.
  - There is no xkb compose or dead-key handling for text.
- Pointer:
  - **left button only** (`ui/mod.rs:1195-1198`), as click = press+release on the same widget;
  - off-card press+release → `Dialog::clicked(spot)`;
  - motion → hover plus `Dialog::pointer_moved(Option<PointerSpot>)` over every output; wheel → scroll views (`grab.rs:202-240`).
- **Missing:** press/drag/release hooks off the card, right/middle button, pointer modifiers, off-card double click.
- The card lives on one host output. `card_origin` can place it (`ui/mod.rs:412-416`), but the host is chosen at open (`:17-35`).

### 5.4 The M6.3 overlays
- **Screenshot picker:** the screencast picker card on the host output, a scrim over every output, live thumbnails from `CaptureState` thumbnails and mirrors (`views.rs:40-80`); one source, a "Show cursor" switch.
- **Colour picker:** no scrim, a small card at the top, crosshair cursor, a full-output crosshair built from thin `Fill`s on the output under the pointer (`src/ui/color_picker.rs:1-22, 210-234`); click or Enter picks, after a 0.5 s `GUARD` (`:52-53`).
- Both are overlays in the display's `custom` list, front of all clients and behind the pointer (`src/backend/overlay.rs:1-15, 72-97`), never in captures. **Neither freezes.**

### 5.5 What an annotation editor needs

| Need | Status |
|---|---|
| Selection rectangle, dim outside, resize handles | Possible with `Fill` prims from `output_elements`, as the crosshair does |
| Drag hooks and modifiers on the pointer | Missing |
| Colour swatches | Easy: a fill plus the rings pattern |
| Toolbar buttons | Buttons exist. Icons come from the theme (`IconSource{name}`, e.g. `draw-freehand` — theme availability **unverified**) or from new line glyphs |
| Width selector | Chip-like, feasible |
| Text boxes | Need a multi-line cosmic-text layout plus a caret and editing (new) |
| Strokes, arrows, shapes | CPU raster (next) |
| Undo | Model-side only |

### 5.6 tiny-skia feasibility
- tiny-skia 0.12 (through `resvg 0.47`, `Cargo.lock:2884-2894`; used at `src/decor/icons.rs:27, 294-296`) has `fill_path`, `stroke_path` (anti-aliased, caps, joins) and `draw_pixmap` (`tiny-skia-0.12.0/src/painter.rs:112-160`), and `PathBuilder` (ovals, arrows).
- Its pixmap is premultiplied RGBA8. Upload it as `MemoryRenderBuffer` with `Fourcc::Abgr8888` (same byte order; Skarn's own `Image` is Argb8888, `decor/image.rs:157-159`), with damage-limited updates for live strokes.
- The final composite onto the 8-bit still is done on the CPU at physical resolution, so it is exact.
- An HDR 16-bit export would need annotation colours converted to PQ at SDR white. The CPU reference maths is in `src/color/math.rs`.

---

## 6. Clipboard: can Skarn own the selection?

- **Smithay API:**
  - `set_data_device_selection(dh, seat, mime_types, user_data)` makes a compositor-provided selection (`smithay:src/wayland/selection/data_device/mod.rs:257-290`).
  - Readers trigger `SelectionHandler::send_selection(ty, mime, fd, seat, &user_data)` (`smithay:src/wayland/selection/mod.rs:31-55`).
  - Primary: `set_primary_selection` (`primary_selection/mod.rs:178`).
  - Data-control devices also offer compositor selections, so cliphist sees them.
- **Skarn today:** `type SelectionUserData = ()` and `send_selection` always calls `xwayland::wayland_selection_requested` (`src/state.rs:1219-1238`). Skarn already *uses* compositor selections to bridge X11-owned clipboards (`src/xwayland.rs:658-670`).
- **Needed:**
  1. Change `SelectionUserData` to an enum such as `X11 | Image(Arc<[u8]>) | Text(Arc<str>)`, and pass `X11` at `xwayland.rs:662`.
  2. Serve `Image`/`Text` by writing to the fd **without blocking the loop**: non-blocking fd plus a calloop writer, or a thread. The PNG can be megabytes and the pipe fills after 64 KB.
  3. **X11 readers:** `request_data_device_client_selection` returns `ServerSideSelection` for compositor selections (`data_device/mod.rs:299, 307-341`), so `XwmHandler::send_selection` (`src/xwayland.rs:651-656`) must serve them itself.
  4. Smithay calls `new_selection` only for **client** sets (`data_device/device.rs:134`), so Skarn must call `wm.new_selection` itself to offer the screenshot to X clients.
  5. Text MIME set: `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `STRING`, `TEXT`.
  6. Without data-control, cliphist (`wl-paste --watch`) and `wl-copy` fall back to focus hacks, so ext/wlr data-control belong to S1 (§2).

---

## 7. Workspaces: the current model and what adding them touches

**Model today**
- One `Space<Window>` holds every mapped toplevel, and the outputs are mapped into it (`src/state.rs:259-260`; `src/backend/device.rs:419`).
- Minimized windows are **unmapped** and parked in `Skarn::minimized` with their location (`src/state.rs:358-359, 390-396`; `src/shell.rs:929-999`).
- Fullscreen is per output in `FullscreenSurface` output user-data (`src/shell.rs:72-97`).
- The keyboard focus picks the topmost window in the space (`src/state.rs:718-741`). Placement uses the output under the pointer (`src/shell.rs:614-622`). There is **no "focused output"** concept, which the QML needs (`Hyprland.focusedMonitor`).

**Recommended shape** (least invasive, mirroring `minimized`): workspaces belong to outputs. Only the active workspace of each output is mapped in the Space. Windows on hidden workspaces are unmapped and parked with location and stacking order, re-mapped back to front on switch (`map_element` raises, so order must be restored).

**What it touches**

| Area | Change needed |
|---|---|
| Lookups | `window_for_surface` chains `minimized` (`state.rs:557-564`); it and every `space.elements()` + `minimized` walker (`src/ui/picker.rs:1108-1116`, `src/capture/mod.rs:421-436`, `src/xwayland.rs`, `src/portal/{parent,dialog}.rs`) must include hidden-workspace windows. `toplevel_destroyed` cleanup must also clear the parked list (`shell.rs:1469-1503`). |
| Focus | Per-workspace last focus; switch → focus that. `refocus_topmost` should prefer the focused output's workspace. `modal_dialog`/transients: a child follows its parent's workspace, and portal dialogs (`shell.rs:1227-1233`) must land on the parent's workspace. |
| Stacking | Per-workspace order (see above); X11 `raise_x11_window` on switch. |
| Fullscreen | `FullscreenSurface` becomes per (output, workspace). Otherwise a fullscreen window on a hidden workspace keeps hiding the bar. |
| Capture | `WindowPlace` has only `minimized` vs on-screen (`capture/mod.rs:174-181, 421-436`). It needs a third state, "hidden workspace" (on no output), and a decision on `suspended` and frame callbacks. Minimized windows get none (`render.rs:52-60`), which would freeze previews and screencasts of windows on other workspaces. |
| Thumbnails and picker | Window thumbnails do not need an output (`window_scene`). The picker lists every listed toplevel (`picker.rs:1108-1150`); decide the ordering. |
| Foreign toplevel | ext-foreign-toplevel-list has no outputs. wlr needs `output_enter/leave` semantics for hidden windows (Hyprland convention: the workspace's monitor). |
| Naming clash | "Workspace" already means **All monitors** in capture and portal code: `CaptureSource::Workspace`, `SourceKey::Workspace`, `create_workspace_source`, `WORKSPACE_MAX_SIDE` (`src/capture/mod.rs:34-41`, `src/ui/mod.rs:215-223`, `geometry.rs:44`). The contract should pick distinct terms. |
| `fixup_window_positions` | Recentres windows not on any output (`shell.rs:1111-1133`). Parked windows must be excluded, which works because they are unmapped. |
| Protocol and IPC | ext-workspace (one group per output, `active`, `urgent`, `hidden`) plus IPC events (§9). The urgent state comes from xdg-activation denials. |

---

## 8. Headless backend

**What exists**
- `--test-renderer`: renderer-only checks on a render node, including FP16 PQ, offscreen and readback (`src/render/selftest.rs:1-17, 1850-1863`).
- `--ui-preview`: the real modal manager and Painter drawn through `OutputDamageTracker` into offscreen textures at scales 1/1.5/2, SDR and PQ, pixel-checked, written as PNG (`src/ui/preview.rs:1-50`). It uses a stand-in desktop, not clients.
- Protocol harnesses use small `TestState` compositors and wayland-client socket pairs (`src/capture/tests.rs:1-20`, `src/portal/tests.rs:1-30`, `src/ui/seat_tests.rs:1-16`, `src/foreign/tests.rs`). The portal's integration tests use a 2641-line **fake** Skarn (`portal/tests/common/skarn.rs:1-60`).
- **Nothing runs the real `Skarn` state without KMS.**

**Coupling to break**
- `Backend` is concrete: `session: LibSeatSession`, `devices: HashMap<DrmNode, Device>` (`src/backend/mod.rs:99-117`).
- `backend.devices` has 31 references in 7 files (backend, `capture/render.rs`, `capture/views.rs`). `session.is_active()` is checked in `capture/render.rs:561,750,915`, `views.rs:1004`; VT switching at `src/input.rs:362`.
- Rendering is `SurfaceData.drm_output` plus the vblank loop (`src/backend/surface.rs:249-261, 575-640, 858-1000`).
- Repaint scheduling and the capture hook are keyed by `OutputId{node, crtc}` (`surface.rs:728-743`; `render.rs:325`).
- `Skarn::new` takes the concrete `Backend` (`src/state.rs:402-411`). The dmabuf global and syncobj come from the KMS device fd (`src/backend/mod.rs:441-465`).

**What is needed**
1. A backend enum or trait (KMS | Headless) with accessors: renderer for an output, primary renderer, `is_active`, `change_vt` as a no-op. Re-key the capture and repaint hooks on `Output`.
2. Headless outputs:
   - a configurable list (size, refresh, scale, transform, optionally an "HDR" colour state);
   - `VulkanRenderer::new(&renderD128)` (`src/render/mod.rs:257-263`; the node is mode 0666 here);
   - a 2–3 texture offscreen "swapchain" plus `OutputDamageTracker` (the preview has this code path);
   - a calloop timer frame loop calling `post_repaint` and presentation with synthetic times;
   - the capture hook after each frame;
   - optional readback to PNG, which includes overlays and so shows what the user would see.
3. Globals: dmabuf default feedback from renderer formats and the render node `dev_id`; syncobj on a render-node `DrmDeviceFd` (DRM syncobj works on render nodes; **unverified here**).
4. **Never** open libseat, udev or libinput in headless mode: it would contend with the user's session.
5. Input injection for tests: IPC test verbs (motion/button/key) that drive the same code as `process_input_event` (refactor the `B::Event`-generic handlers, `src/input.rs:218-286`); optionally Smithay `virtual_keyboard` plus an in-tree `zwlr_virtual_pointer_v1` (`wlr:src/lib.rs:145-157`).
6. Isolation defaults for tests:
   - a private `XDG_RUNTIME_DIR`, since `ListeningSocketSource::new_auto` picks `wayland-N` there (`src/state.rs:413-433`);
   - a private `XDG_CONFIG_HOME`;
   - **`export_environment = false`**, because it rewrites the user's shared systemd/D-Bus env (`config.example.toml` §general);
   - `portal = false` or run under `dbus-run-session`; XWayland optional.
7. A harness to drive Quickshell (`QT_QPA_PLATFORM=wayland`, a private session bus for its services), wl-clipboard/cliphist, grim, and the portal via `ashpd`, as in the portal's examples. Only the NVIDIA ICD is installed (`/usr/share/vulkan/icd.d/nvidia_icd.json`); a GPU-less CI would need lavapipe. Whether lavapipe supports the required dma-buf, modifier and external fd extensions (`src/render/device.rs:17-24`) is **unverified**.

**Cost estimate:** L to XL (roughly 1.5–2.5k lines across the backend split, headless surface and loop, input path, CLI and harness). The recommended order is backend split → headless outputs → IPC test verbs.

---

## 9. IPC socket (needed by goal (b); nothing exists)

- **Absence:** confirmed by grep. The only listeners are the display and security-context ones (`src/client.rs:319-340`, whose `RetryingListener` wrapper is generic and reusable).
- **Hooks available today** (`src/hooks.rs:16-60`): `on_window_closed`, `on_output_added`, `on_output_removed`, thumbnails, capture sessions. **Missing:** window opened/mapped, focus changed (`SeatHandler::focus_changed`, `src/state.rs:1200-1206`), title/app_id changed (`shell.rs:1104-1109, 1460-1467`), fullscreen/maximize/minimize changed, workspace changed, urgent, config reloaded. The same hooks would feed wlr-foreign-toplevel and ext-workspace.
- **What the current shell asks Hyprland for** (`services/Windows.qml:19-20, 79, 85, 116`; `modules/Clipboard.qml:53`; `modules/Lock.qml:32-34`; `bar/Workspaces.qml:11-12`):
  - `clients -j` (address, pid, class, title, workspace, position, xwayland);
  - `cursorpos -j`; focused monitor (name, position, scale, active workspace, has-fullscreen);
  - dispatch focus/close by window id; `dpms on/off`;
  - events: `openwindow`, `closewindow`, `movewindow(v2)`, `windowtitle(v2)`, `changefloatingmode`, `fullscreen`, `urgent`, `activewindowv2`, `workspace`, `focusedmon`.
- **Consumable from QML:** Quickshell.Io has `Socket` and `SplitParser` (`/usr/lib/qt6/qml/Quickshell/Io/quickshell-io.qmltypes:200, 288`), so newline-delimited JSON request/response plus a subscribe stream fits. Skarn has no `serde_json` yet.
- **Client pids:** available through `SO_PEERCRED` (`src/client.rs:154-160`) or `Client::get_credentials`. X11 windows have `X11Surface::pid()` (used at `src/capture/scene.rs:346`).
- **Screenshot IPC** should honour `[capture] clients` (`src/capture/policy.rs:1-27`).
- **Socket placement:** `$XDG_RUNTIME_DIR` with 0700 permissions, exported to children through `child_env` (`src/config/mod.rs:946-962`).

---

## 10. Quickshell 0.3.1 facts that constrain S1

- **Interfaces the binary references** (`strings /usr/bin/qs`):
  - ext: background_effect, idle_notifier, image_copy_capture plus the **output** source manager only, session_lock, workspace, and `ext_foreign_toplevel_handle_v1` (probably only as a type name from the capture-source XML; **unverified**).
  - hyprland: focus_grab, global_shortcuts, surface, toplevel_export, toplevel_mapping.
  - zwlr: foreign_toplevel, layer_shell, screencopy.
  - zwp: idle_inhibit, keyboard_shortcuts_inhibit, linux_dmabuf.
  - **No `ext_foreign_toplevel_image_capture_source_manager_v1`**, so Skarn's ext toplevel capture is unusable by QS.
- **Screen capture** uses ext first, then wlr (`qs:src/wayland/screencopy/manager.cpp:26-43`). Skarn's ext capture already serves `ScreencopyView` of screens for Regular clients under the default policy (`src/capture/policy.rs:5-11`).
- **Toplevels** can be captured only through hyprland toplevel export with a wlr handle (`manager.cpp:44-49`; `hyprland_screencopy.cpp:69-71`).
- **`PopupWindow.grabFocus`** maps to `Qt::Popup` (xdg_popup grab) vs `Qt::ToolTip` (`qs:src/window/popupwindow.cpp:63`), which ties to L3.
- **`Quickshell.WindowManager`** (`Windowset`/`WindowsetProjection`) runs on ext-workspace (`/usr/lib/qt6/qml/Quickshell/WindowManager/quickshell-windowmanager.qmltypes:12-206`).

---

## 11. Work items for the contract (rough size)

| # | Item | Size |
|---|---|---|
| 1 | Layer fixes L1–L5, plus popup grab on layer roots and a work-area constraint for window popups | S–M |
| 2 | Primary-selection, ext and wlr data-control, single-pixel, keyboard-shortcuts-inhibit, idle-notify, idle-inhibit | S each |
| 3 | xdg-activation plus the urgent state | S–M |
| 4 | ext-session-lock (render, input, focus, capture, UI suspension) | L |
| 5 | Workspaces model | L |
| 6 | ext-workspace protocol | M |
| 7 | wlr-foreign-toplevel-management | M–L |
| 8 | Optional hyprland focus-grab / toplevel-export | S–M / M |
| 9 | DPMS (backend) plus optional wlr-output-power | M |
| 10 | Change hooks plus IPC socket (queries, commands, event stream, screenshot verb) | M–L |
| 11 | Compositor-owned selection refactor, including X11 bridging and non-blocking writes | S–M |
| 12 | Native screenshot. Capture/freeze/save/clipboard/OCR/notify: M–L. Editor UI, i.e. drag hooks, text entry, tiny-skia annotation layer, toolbar: L. HDR tone map or HDR PNG: M. | M–L, L, M |
| 13 | Config tables and actions (`[screenshot]`, `[workspaces]`, `[idle]`, `[panel]` stub), `--check-config`, example config | S–M |
| 14 | Headless backend plus test harness | L–XL |

---

## 12. Not verified / open

- **Runtime behaviour:** none was exercised. L1–L5 are from reading, and I did not check how Qt reacts (e.g. whether QtWayland re-requests focus).
- **Clients and tools:**
  - whether Quickshell's `ext_foreign_toplevel_handle_v1` string is anything more than a type reference;
  - whether wl-clipboard prefers ext or wlr data-control;
  - whether freedesktop icon names for the toolbar exist in the user's theme.
- **Rendering and backend:**
  - lavapipe support for Skarn's required Vulkan extensions;
  - DRM syncobj on a render-node fd (believed to work, not tested);
  - PNG encode timings, and the cost of FP16 freeze textures (about 66 MB per 4K output, computed, not measured);
  - that `DrmCompositor::clear()` plus `queue_frame` is a clean DPMS cycle on NVIDIA.
- **Policy decisions for the contract:**
  - `suspended` state for windows on hidden workspaces vs keeping previews and screencasts live;
  - `output_enter` semantics for hidden windows in wlr-foreign-toplevel;
  - which binds work while locked;
  - whether `exit` may end a locked session.