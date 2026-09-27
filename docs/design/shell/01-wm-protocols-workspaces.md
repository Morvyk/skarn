# 01 — S1: workspaces and the window-management protocols a shell needs

**Status.** Design for milestone S1, area *window-management protocols and workspaces* (WM).
Nothing in it is implemented yet. File:line references are to `/mnt/HDD/Projects/Skarn` at
`35b43af` (branch `portal`) and were checked by reading the code; at `c3ec632`, the contract's
reference commit, only `src/config/mod.rs` past line 968 and `src/main.rs` past line 5 moved (00,
"References"). **`00-contract.md` is authoritative.** It reconciles this document with the IPC
(`02-ipc.md`), the native screenshot (`03-screenshot.md`) and the port and headless backend
(`04-quickshell-port-and-testing.md`); where they disagree the contract wins, and the sections it
changes start with a **Contract** note. The other areas' designs call this area "WS" (workspaces)
and "PROTO" (the shell protocols).

**Contract amendments that touch this document** (00 §0.2): A1 action spellings (§1.3, §4.1,
§4.6); A2 inline bind flags `repeat`, `when-locked`, `when-inhibited` (§4.4); A3 and A4 workspace
references and ids (W3, W18, §3.4); A6 activation (W13, as written); A7 DPMS through the backend's
`OutputSink`, headless included (§11); A8 activity and waking through the `on_user_activity` hook
(§10, §11); A10 no pinned windows; A11 the hooks (§16.3); A12 window facts in WM.2 (§12.4); A14
WM.3 lands the read API (§3.17); A20 the IPC's `inhibit-idle` (§10); A22 `run_action` in
`src/ipc/actions.rs` (§4.1); A23 each config table added by the package that uses it (§4.3–4.5);
A26 the portal amendment is A16 (§2.5); A28 the key filter order (§14.1). The package table is
00 §2.1; §17 below keeps the detail.

**Scope.**

* (a) the workspace model in the compositor, its key-binding actions and `[workspaces]`, and
  renaming the capture concept that is called "workspace" today;
* (b) ext-workspace-v1;
* (c) wlr-foreign-toplevel-management-unstable-v1;
* (d) hyprland-toplevel-export-v1 on Skarn's capture engine (and why hyprland-toplevel-mapping and
  hyprland-focus-grab are left out);
* (e) the layer-shell defects L1–L5, `xdg_popup` grabs on popups of layer surfaces, toasts under
  fullscreen windows;
* (f) ext-session-lock-v1, ext-idle-notify-v1 with idle-inhibit (and inhibition by IPC), DPMS in
  the KMS backend with wlr-output-power-management-v1, xdg-activation-v1 with urgency, primary
  selection, ext and wlr data-control, the compositor-owned selection the screenshot area needs,
  keyboard-shortcuts-inhibit and single-pixel-buffer.

**Out of scope:** the IPC socket, its JSON and `skarn msg` (IPC area); the native screenshot tool
(screenshot area); the QML port (port area); the headless backend (headless area).

**Conventions.**

* Paths without a prefix are relative to the repository.
* `smithay:` is `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/`,
  `wp:` the sibling `wayland-protocols-0.32.13/`, `wlr:` the sibling `wayland-protocols-wlr-0.3.12/`.
* `qs:` is a scratch clone of the Quickshell source at tag v0.3.1 (its `src/`; not kept).
* The research reports are cited by short names; all live in
  `research/` (next to this document):
  `[skarn]` = `s1-skarn.md`, `[qs]` = `s1-quickshell.md`, `[port]` = `s1-port.md`,
  `[prior]` = `s1-prior-art.md`, `[ipcc]` = `ipc-compositors.md`, `[ipcu]` = `ipc-consumers.md`.
* Decision kinds, as in `docs/design/portal/00-contract.md:266-268`: **L** = the user's decision
  (binding), **R** = reconciles the research with the code, **N** = a new rule of this design,
  **Q** = an open question kept as a parameter with the recommended default.
* "Regular", "Portal", "Dialog", "Sandboxed", "Denied" are the client classes of
  `src/capture/policy.rs:60-87`.
* Work packages are `S1.WM.<n>` (§17; the contract's table, 00 §2.1, is binding).

---

## 0. Summary

1. **Workspaces are Hyprland-shaped and global** (L): numbered regular workspaces with optional
   unique names, and named special workspaces (scratchpads). Every workspace is on exactly one
   output at a time. The `Space` keeps holding exactly what is on screen: the active regular
   workspace of every output plus at most one shown special workspace per output. Every other
   workspace's windows are unmapped and *parked* in the workspace with their position relative to
   its output, the way minimized windows are parked today (`src/shell.rs:929-966`). Hidden windows
   are never marked minimized; they are told `suspended` only while nothing captures them.
2. **Focusing a workspace shown on another output pulls it to the focused output** (L). The output it
   came from then shows the workspace the focused output had (a swap, as Hyprland's
   `focusworkspaceoncurrentmonitor` does). `[workspaces] on_other_output` can choose `"pull"` or
   Hyprland's `"jump"` instead.
3. **The capture concept "workspace" becomes "all outputs"** everywhere in code and docs. The
   private protocol's element names change, but its wire format does not: opcodes, enum values,
   interface names and version stay as they are. Persisted restore data keeps its `"workspace"`
   string.
4. **ext-workspace-v1** has one group per output, `id` "3" or "special:magic", 1-D coordinates, and
   the states active, urgent and hidden (hidden for special workspaces). Quickshell's
   `WindowManager.screenProjection(screen)` works unchanged.
5. **wlr-foreign-toplevel-management v3** lists exactly the windows of ext-foreign-toplevel-list,
   in the same order. Its requests map onto the paths the titlebar and key bindings use. Output
   enter/leave follows the window, or its workspace's output while it is hidden or minimized.
6. **hyprland-toplevel-export-v1 v2** is served by the existing capture engine as a second kind of
   capture session. Windows on hidden workspaces keep producing frames. `failed` is only sent when
   the window is gone or cannot be rendered, never for a resize, because Quickshell stops a preview
   for good on it. Toplevel-mapping and focus-grab are not implemented.
7. **Layer shell:**
   * L1: on-demand focus is kept;
   * L2: work-area changes re-fit maximized windows;
   * L3: popup grabs work with layer-surface roots;
   * L4: window popups are constrained to the work area;
   * L5: exclusive keyboard focus respects fullscreen and layer order.
8. **ext-session-lock-v1** (Smithay's) with Skarn's own state machine:
   * blank immediately, and send `locked` once every powered output has *presented* a locked frame,
     waiting up to 500 ms for the lock surfaces;
   * captures of outputs show the lock screen;
   * Skarn's dialogs are suspended while locked;
   * if the locker dies the session stays locked on a solid colour until a new locker takes over.
9. **Idle:** ext-idle-notify v2 is fed by real input. Idle inhibitors count while their surface is
   visible, and the IPC can hold its own inhibitors.
10. **DPMS:** `DrmCompositor::clear()` turns an output off, deferred until no flip is pending. While
    it is off, frame callbacks come from a 1 Hz timer. It turns back on through IPC, wlr-output-power
    v1 or input (`[idle] wake_on_*`).
11. **xdg-activation:**
    * a token the focused client created from recent input, or one Skarn made for a process it
      spawned, activates the window, switching or pulling its workspace;
    * any other token marks the window urgent, as does X11's urgency hint;
    * a workspace is urgent while one of its windows is.
12. **Selections:**
    * Skarn can own the clipboard and primary selections itself (image/png, text), written without
      blocking and bridged to X11;
    * primary selection is for everyone;
    * ext/wlr data-control is for regular clients (cliphist, wl-clipboard, wl-clip-persist).
13. **keyboard-shortcuts-inhibit** is honoured for the focused surface. VT switching,
    `toggle-shortcuts-inhibit` and binds flagged `when-inhibited = true` still work.
    **single-pixel-buffer** is a plain global.
14. Seventeen work packages in five lanes (§17). Every package has tests that run under
    `cargo test` without a session. GPU tests are `#[ignore]` as in the tree. End-to-end runs with
    Quickshell wait for the headless backend.

---

## 1. Decisions

### 1.1 Naming

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| W1 | "Workspace" means only the virtual desktops of §3 from S1 on. The capture source of every output composed (the portal's "All monitors") is renamed **all outputs** in code, tests, comments and docs (§2). The XML names of `skarn_portal_v1` change with it; the wire does not (same opcodes, enum values, interface names, version 1). The persisted restore-data kind `"workspace"`, the PipeWire `mapping_id` `"skarn-workspace"` and the portal CLI flag `--workspace` (kept as an alias of `--all-outputs`) stay. | `[skarn]` §7, `[port]` §0.9, contract D19/D21/D22 | N |

### 1.2 Workspace model

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| W2 | **Regular workspaces** are numbered 1…9999, unique, with an optional name that is unique among regular workspaces. **Special workspaces** are identified by a unique name. The set is global, and every workspace is on exactly one output (none only while no output is connected). | `[prior]` §3.5 | L |
| W3 | **Internal ids** are `WorkspaceId(u64)` from 1, never reused while Skarn runs. The ext-workspace `id` is `"N"` or `"special:NAME"`. The IPC gets the internal id, the number, the name and the reference string (§3.2). **Contract A4:** the IPC's workspace id is the reference string; the internal id is never sent. | `[prior]` §3.5, `[ipcc]` §8.4 | N |
| W4 | **What is on screen.** The `Space` holds the active regular workspace of every output, at most one shown special workspace per output, and X11 override-redirect windows. Windows of every other workspace are unmapped and parked in their workspace with an offset relative to its output's origin. They are not minimized (neither for Skarn, nor in wlr-ftm or the IPC), not iconified for X11, and told `suspended` only when `[workspaces] suspend_hidden` (default true) and nothing captures them (§3.14). | `[skarn]` §7 ("mirroring `minimized`"), user decision on hiding | L + N |
| W5 | **Focusing a workspace shown on another output pulls it** to the focused output. The default `on_other_output = "swap"` gives the other output the workspace the focused output showed before; `"pull"` gives it its own previous workspace (or a hidden one, or a new empty one); `"jump"` is Hyprland's default and moves the focus to the other output instead. | user decision; Hyprland `focusworkspaceoncurrentmonitor` (`[ipcc]` §1.4) | L + Q |
| W6 | **Lifetime.** A workspace exists while it is shown, has members (minimized ones included), or has `persistent = true` in its rule. Otherwise it is destroyed in the next `workspace_refresh` (once per main-loop turn, §16). | `[prior]` §3.5 | N |
| W7 | **A new window joins:** its transient parent's workspace (xdg `set_parent`, xdg-foreign, portal dialog, or X11 `WM_TRANSIENT_FOR` naming a managed window); otherwise the special workspace shown on the focused output; otherwise the focused output's active workspace. A window that joins a hidden workspace is parked at once and marks that workspace urgent. | — | N |
| W8 | **Transient families share one workspace.** Moving any member of a family (the root ancestor and all its descendants, `src/window.rs:477-505`) moves all of them. A window that becomes a child of a window on another workspace joins the parent's. | — | N |
| W9 | **Focus is remembered per workspace** (`last_focus`). Showing a workspace on the focused output focuses its last-focused window, else its topmost one, else nothing (an `exclusive` layer surface keeps the keyboard). | — | N |
| W10 | **The focused output** is the most recent of: the pointer crossed onto it (with `[workspaces] focus_follows_pointer`, default true); the keyboard focus moved to a window or layer surface on it; an action showed a workspace on it; `focus-output`. | `[port]` §3a H1 (Hyprland `follow_mouse = 1`) | N |
| W11 | **Fullscreen is per workspace** (`Workspace::fullscreen`). The `FullscreenSurface` output user data (`src/shell.rs:72-97`) becomes a cache of the fullscreen window of what the output shows: the regular workspace's, or the shown special workspace's; `None` while a special workspace without a fullscreen window is shown. | `[skarn]` §7 "Fullscreen" | N |
| W12 | **Minimized windows stay members** of their workspace. Their position is kept in the model as an offset, and `MinimizedWindow.location` goes away. | — | N |
| W13 | **Activating a window** (xdg-activation, wlr-ftm `activate`, IPC focus, `cycle-window`, `restore-window`, the picker): a minimized window is restored. If its workspace is shown on some output, the focus goes there and nothing is pulled. If it is hidden, it is shown on the focused output (pulled). Then the window is focused and raised with its family. | — | N |
| W14 | **Output hotplug.** A removed output's workspaces move, hidden, to the focused output (the first remaining output if the focused one is the one going away) and remember it as `home`. When an output appears, every workspace whose `home` is it, and every workspace without an output, moves back, and the workspace it showed last is shown again. | niri behaviour (`[prior]` §3.2) | N |
| W15 | **Positions follow the output.** Parked offsets are relative to the workspace's output origin. Shown on another output they are re-based, and clamped so that the frame's top-left corner is inside the work area. Maximized and fullscreen windows are re-fitted. When an output moves in the layout, the windows it shows move with it. | — | N |
| W16 | **Special workspaces** are shown over an output's active workspace, and their windows stay above that output's regular windows. Switching the regular workspace hides the special one (`hide_special_on_switch`, default true). Toggling a special workspace shown elsewhere pulls it. | Hyprland (`[prior]` §3.1) | N |
| W17 | **X11 override-redirect windows** (menus, tooltips) never belong to a workspace and stay in the `Space`. | — | N |
| W18 | **References.** `N`, `"name:X"`, `"special:X"`, `"+N"`/`"-N"` (relative among the *existing* regular workspaces of the focused output, wrapping with `wrap`: Hyprland's `m±N`), `"previous"` (per output), `"empty"`. (**Contract A3:** no `"id:K"`; the grammar lives in `skarn-ipc`.) | `[prior]` §3.5 (`e+1`), user's wheel bind | N |
| W19 | `cycle-window` and `restore-window` work on the workspaces the focused output shows. | — | N |

### 1.3 Actions and configuration

| # | Decision | Kind |
|---|----------|------|
| W20 | New actions (spellings of **Contract A1**) `focus-workspace`, `move-window-to-workspace` (with `follow`, default true), `move-window-to-output`, `toggle-special-workspace`, `rename-workspace`, `move-workspace-to-output`, `focus-output`, `set-output-power`, and the named `toggle-shortcuts-inhibit`. The TOML spelling is the IPC spelling (§4.1). Failures have kebab-case error codes (§4.2). | N |
| W21 | `[workspaces]` (behaviour plus `rules` keyed by `"N"` or `"special:NAME"`), `[lock]`, `[idle]`, `[input] shortcuts_inhibit`, `[capture] indicator_previews`. A value that fails validation is a config error, like `deny_unknown_fields` (§4.3–§4.5). **Contract A23:** each table is added by the package that uses it. | N |
| W22 | **Contract A2:** a bind value is an action with optional inline flags `when-locked`, `when-inhibited` and `repeat` (`{ spawn = "…", when-locked = true }`). `when-locked` lets the bind fire while the session is locked, `when-inhibited` while shortcuts are inhibited, `repeat` repeats it while held. All default to false. | N |

### 1.4 Protocols a shell uses

| # | Decision | Kind |
|---|----------|------|
| W23 | **ext-workspace-v1 v1** in tree (Smithay has none, `[skarn]` §0.2):<br>• one group per output;<br>• `activate` shows a workspace on its group's output;<br>• `deactivate` hides a special workspace;<br>• `assign` = `move-workspace-to-output`;<br>• no `create_workspace` and no `remove`. | N |
| W24 | **zwlr-foreign-toplevel-management v3** in tree:<br>• it lists the windows of ext-foreign-toplevel-list, in listing order;<br>• states maximized, minimized, activated and fullscreen, plus parent;<br>• `set_fullscreen`'s output is only a hint and never moves a window between workspaces;<br>• `set_rectangle` is validated and stored, and otherwise unused. | N |
| W25 | **hyprland-toplevel-export-v1 v2**, vendored under `protocols/`:<br>• frames come from capture sessions of kind *export*, which share the renderer path with ext-image-copy-capture;<br>• v1 `capture_toplevel` (a Hyprland address) is answered `failed`;<br>• resize races are letterboxed, not failed;<br>• export sessions do not count for the sharing indicator unless `[capture] indicator_previews = true`;<br>• visible to `may_capture` clients. | N + Q |
| W26 | hyprland-toplevel-mapping-v1 and hyprland-focus-grab-v1 are **not** implemented. Mapping only feeds Quickshell's Hyprland IPC module, which Skarn does not serve. Focus-grab is replaced by L3 plus `PopupWindow { grabFocus: true }` (`[qs]` §2.11). | R |
| W27 | **Joining IPC windows to Quickshell `Toplevel`s.** Every listed window gets a `listing_serial` (monotonic). wlr-ftm announces handles in that order, so windows with the same app id and title can be paired by rank (`[qs]` §4 option (b)). | N |

### 1.5 Layer shell

| # | Decision | Kind |
|---|----------|------|
| W28 | **L1.** Layer commits re-run the keyboard-focus logic only when the surface's interactivity, layer or mapped state changed. A focused `on_demand` surface keeps the keyboard until the user clicks elsewhere or it stops being focusable. | R |
| W29 | **L2.** `arrange_layers` re-fits maximized windows whenever `non_exclusive_zone()` changed, not only when layer geometry changed. The re-fit is limited to windows on that output. | R |
| W30 | **L3.** `xdg_popup.grab` on a popup whose root is a layer surface takes that layer surface as the grab root, whatever its `keyboard_interactivity`. When the grab ends, a layer surface that cannot take the keyboard gives it back to what had it before. | R |
| W31 | **L4.** A window's popups are constrained to the union of the *work areas* of the outputs the window is on (the whole output for a fullscreen window). | R |
| W32 | **L5.** An `exclusive` surface on the top layer of an output with a fullscreen window does not take the keyboard. Overlay surfaces win over top surfaces on every output, and the focused output wins ties. | R |
| W33 | **Toasts.** Top-layer surfaces stay hidden under a fullscreen window and overlay surfaces stay above it (unchanged, `src/backend/render_elements.rs:510-553`). The port puts toasts on Top. | R |

### 1.6 Lock, idle, power, activation, selections, inhibition

| # | Decision | Kind |
|---|----------|------|
| W34 | **ext-session-lock-v1** uses Smithay's `session_lock` for regular clients, with Skarn's state machine:<br>• one locker at a time;<br>• the screen is blanked at once;<br>• `locked` is sent once every powered-on output of an active session has presented a locked frame, and each has a lock surface or 500 ms have passed. | R |
| W35 | **While locked, an output shows only its lock surface, or `[lock] color`, plus the pointer and the sharing indicator.** Output captures, all-outputs captures and output thumbnails show the same. Window captures and export previews keep capturing their window. | N |
| W36 | **Input while locked** goes to lock surfaces only. Only VT switching and binds with `when-locked = true` pass the key filter. Skarn's dialogs are suspended (grabs released, overlays hidden, queue kept). Menus, move/resize grabs and drags end. The keyboard focus of before the lock comes back after unlock. | N |
| W37 | **Locker death.** The session stays locked (`Abandoned`) on `[lock] color`, and `[lock] recovery` (a command, default none) is started once. A new locker can take over, and only its `unlock_and_destroy` unlocks. (Refines: spec allows (`wp:…/ext-session-lock-v1.xml:111-120`).) | N |
| W38 | **ext-idle-notify v2** is available to all clients (Smithay has no filter). It is fed by real input events, at most every 16 ms. The IPC may call `Skarn::notify_activity()`. | R |
| W39 | **Idle inhibition.** Inhibition holds while a `zwp_idle_inhibitor_v1` surface is visible (mapped in the space on a powered output, or a mapped layer surface), or the IPC holds an inhibitor. It is ignored while the session is locked. | N |
| W40 | **DPMS.**<br>• Off is `DrmCompositor::clear()`, deferred to `frame_finish` if a flip is pending.<br>• While off: no rendering, frame callbacks from a 1 Hz timer, and colour-state changes held back.<br>• On is `reset_buffers` plus a render (a modeset), with the colour properties re-applied.<br>• Wake on input comes from `[idle] wake_on_key` and `wake_on_pointer` (both default true: the user's Hyprland config).<br>• wlr-output-power-management v1 is offered to regular clients, and the action `set-output-power` exists (Contract A1, A7). | N |
| W41 | **xdg-activation.**<br>• A token is *granted* if Skarn made it for a process it spawned, or the requesting client had the keyboard focus and its serial is not older than the keyboard's last `enter`.<br>• A granted token no older than 10 s activates the window (W13); anything else marks it urgent.<br>• A token is used once.<br>• Children get `XDG_ACTIVATION_TOKEN` and `DESKTOP_STARTUP_ID`. (Refines: niri policy (`[skarn]` §2 table).) | N |
| W42 | **Urgency.**<br>• Sources: xdg-activation requests without a granted token, and the X11 `WM_HINTS` urgency flag.<br>• It is cleared when the window gets the keyboard focus.<br>• A workspace is urgent while one of its members is. (Refines: `[port]` §3a H13.) | N |
| W43 | **Selections Skarn owns.**<br>• `SelectionUserData` becomes `SkarnSelection { X11, Owned(..) }`;<br>• owned data (image/png, text) is written through non-blocking pipes on calloop;<br>• it is offered to X clients as well;<br>• X11 primary selections are bridged too. (Refines: `[skarn]` §6.) | N |
| W44 | **Primary selection** is for every client. **ext-data-control v1** and **wlr-data-control v2** are for regular clients only, with primary support. (Refines: `[skarn]` §2.) | R |
| W45 | **keyboard-shortcuts-inhibit.**<br>• An inhibitor is activated while its surface has the keyboard focus (`[input] shortcuts_inhibit = true`, the default).<br>• VT switch keysyms, `toggle-shortcuts-inhibit` and binds with `when-inhibited = true` still work.<br>• Portal global shortcuts are suppressed while it is active. | N |
| W46 | **wp-single-pixel-buffer v1** is a plain global for every client (`smithay:src/wayland/single_pixel_buffer/mod.rs:68`). | R |
| W47 | **Visibility filters** for every new global are listed in §15. Nothing new is shown to sandboxed or XWayland clients that grants control over other clients, the lock or the clipboard. | N |
| W48 | **Nothing blocks the main loop** beyond the atomic commits Skarn already makes for HDR switches: the DPMS off/on commits are of that class. Selection writes, pipes and capture fences are all event sources. | N |

---

## 2. Renaming the capture "workspace" to "all outputs" (W1)

**Why.** Today "workspace" names the composite of every output in the capture subsystem
(`src/capture/mod.rs:37-44`), in the picker (`src/ui/mod.rs:188-195`) and in `skarn_portal_v1`
(`protocols/protocols/skarn-portal-v1.xml:40,103,208-218,326,422,455-459`). S1 needs the word for
virtual desktops. Doing the rename first (S1.WM.1, before any workspace code lands) keeps every
later diff unambiguous.

### 2.1 Compositor identifiers

| Now | Where | After |
|-----|-------|-------|
| `CaptureSource::Workspace`, `Display` "workspace" | `src/capture/source.rs:80`, `:119` | `CaptureSource::AllOutputs`, "all-outputs" |
| `SourceGeometry::workspace` | `src/capture/geometry.rs:120` | `SourceGeometry::all_outputs` |
| `WORKSPACE_MAX_SIDE` | `src/capture/geometry.rs:44` | `ALL_OUTPUTS_MAX_SIDE` |
| `workspace_scene` | `src/capture/scene.rs:222` | `all_outputs_scene` |
| `WorkspaceSchedule`, field `CaptureState::workspace` | `src/capture/render.rs:294`, `src/capture/mod.rs:156` | `AllOutputsSchedule`, `CaptureState::all_outputs` |
| `capture_workspace`, `draw_workspace_frames` | `src/capture/render.rs:728`, `:838` | `capture_all_outputs`, `draw_all_outputs_frames` |
| `MIN_WORKSPACE_FRAME_INTERVAL` | `src/capture/render.rs:157` | `MIN_ALL_OUTPUTS_FRAME_INTERVAL` |
| `ThumbnailPlace::Workspace` | `src/capture/views.rs:987` | `ThumbnailPlace::AllOutputs` |
| `SourceKey::Workspace` | `src/ui/mod.rs:194` | `SourceKey::AllOutputs` |
| `offers_workspace`, widget id `"tile/workspace"` | `src/ui/picker.rs:370`, `:249` | `offers_all_outputs`, `"tile/all-outputs"` |
| Tests with `workspace` in their names | `geometry.rs:512-548`, `source.rs:820`, `views.rs:1388`, `picker.rs:1415`, `capture/tests.rs`, `portal/tests.rs` | same names with `all_outputs` |
| `Target::Workspace`, `--workspace` | `examples/capture-probe.rs:231,316,1894` | `Target::AllOutputs`, `--all-outputs` (`--workspace` kept as an alias) |
| Comments and docs that say "the workspace" for the composite | `src/capture/*`, `src/ui/picker.rs:12`, `src/ui/strings.rs:31`, `src/portal/protocol.rs:29,84,1169`, `src/portal/mod.rs:100-105` | "all outputs" |

### 2.2 Portal crate identifiers

| Now | Where | After |
|-----|-------|-------|
| `SourceRef::Workspace`, `PersistedSource::Workspace`, `PickerTypes::WORKSPACE`, `capabilities().workspace_source` | `portal/src/media/{api,restore_match,skarn_portal}.rs`, `portal/src/screencast/{restore,start}.rs` | `AllOutputs`, `ALL_OUTPUTS`, `all_outputs_source` |
| `WORKSPACE_DESCRIPTION` (value "All monitors"), `WORKSPACE_MAPPING_ID`, `workspace_bounds` | `portal/src/capture/cast.rs:106-110,169` | `ALL_OUTPUTS_DESCRIPTION`, `ALL_OUTPUTS_MAPPING_ID`, `all_outputs_bounds`; **values unchanged** |
| CLI `Source::Workspace`, `--workspace` | `portal/src/cli.rs:38,158-159,332` | `Source::AllOutputs`, `--all-outputs`, with `--workspace` accepted as an alias |

### 2.3 `skarn_portal_v1` (`protocols/protocols/skarn-portal-v1.xml`)

| Line | Element | New name |
|------|---------|----------|
| 103 | `capability` entry `workspace_source` (value 2) | `all_outputs_source` |
| 208 | request `create_workspace_source` | `create_all_outputs_source` |
| 326 | `source_type` entry `workspace` (value 4) | `all_outputs` |
| 422 | request `preselect_workspace` | `preselect_all_outputs` |
| 455 | event `selected_workspace` | `selected_all_outputs` |
| 40, 126, 216, 369-370, 458, 677 | descriptions | reworded |

**Wire compatibility.** A Wayland message is identified by its opcode, which is the order of
declaration, and an enum entry by its value. Neither changes: every element keeps its place, its
arguments and its value, and the interface names and `version="1"` stay. An installed portal built
before the rename therefore still works with a new Skarn, and the other way round. The rename
changes the Rust names generated for both sides, which are built from the same XML
(`protocols/src/lib.rs:79-86`). The rule "every interface stays version 1"
(`protocols/src/lib.rs:15-23`) is untouched.

`protocols/tests/roundtrip.rs` and `protocols/examples/portal-probe.rs` follow the new names.

### 2.4 What stays

* The restore-token field `"kind": "workspace"` (`portal/src/screencast/restore.rs:16,142,234`). It
  sits in xdg-desktop-portal's permission store and must keep matching old tokens. The reader
  accepts `"all-outputs"` as well, and the writer keeps writing `"workspace"` so that an older
  portal still understands a new token.
* The PipeWire `mapping_id` `"skarn-workspace"` (`portal/src/capture/cast.rs:110`). Applications may
  have stored it.
* The picker label "All monitors" (contract D22).

### 2.5 Documents

* `docs/design/portal/*.md` are historical records and stay as they are. `00-contract.md` §0 gains
  amendment **A16** (Contract A26; A7–A15 exist already): "S1: the workspace source is called the all-outputs source; wire unchanged."
* `docs/ARCHITECTURE.md` gains a glossary line for both words.
* `docs/PORTAL.md` exists on `pkg/M6.7` only (`:140-142`, `--workspace`). When that branch is
  merged, its text follows the new flag name and mentions the alias.

---

## 3. The workspace model

### 3.1 Vocabulary

| Term | Meaning |
|------|---------|
| **regular workspace** | numbered 1…`MAX_NUMBER` (9999), optional name |
| **special workspace** | a scratchpad named by a string (`special:magic`) |
| **active** (on output O) | the one regular workspace O shows |
| **shown special** (on O) | the special workspace shown over O's active workspace, if any |
| **visible** | active or shown special: its windows are in the `Space` |
| **hidden** | not visible: its windows are unmapped and *parked* |
| **member** | a managed window (not override-redirect) of the workspace, minimized ones included |
| **focused output** | W10 |
| **family** | a transient root and all its descendants (`src/window.rs:477-551`) |

### 3.2 Types (`src/workspace/model.rs`, pure, generic over the window type)

The model is written without Smithay objects (only the value types `Point` and `Rectangle`), like
the ordering functions in `src/window.rs` and `ToplevelTracker<W>`
(`src/capture/toplevels.rs:115-123,201`). Its tests therefore use a model window.

```rust
use std::collections::HashMap;
use smithay::utils::{Logical, Point, Rectangle};

pub const MAX_NUMBER: u32 = 9999;

/// Never reused while Skarn runs; the IPC's workspace id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspaceId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceKind {
    Regular { number: u32 },   // 1..=MAX_NUMBER, unique among regular workspaces
    Special { name: String },  // unique among special workspaces
}

#[derive(Clone, Debug)]
pub struct Member<W> {
    pub window: W,
    /// The window geometry's top-left corner relative to the origin of the workspace's output.
    /// `Some` while the window is not in the space (workspace hidden, or window minimized);
    /// `None` while the space holds its position.
    pub parked: Option<Point<i32, Logical>>,
}

#[derive(Clone, Debug)]
pub struct Workspace<W> {
    pub id: WorkspaceId,
    pub kind: WorkspaceKind,
    /// Regular workspaces only; unique; validated (§4.3).
    pub name: Option<String>,
    /// The output it is on (connector name). `None` only while no output is connected.
    pub output: Option<String>,
    /// Where it goes back to when that output returns: the rule's `output`, else the output it was
    /// created on; `move-workspace-to-output` sets it.
    pub home: Option<String>,
    pub persistent: bool,
    /// Bottom → top: the stacking order when it was last hidden; new members go on top.
    pub members: Vec<Member<W>>,
    pub last_focus: Option<W>,
    pub fullscreen: Option<W>,
}

#[derive(Clone, Debug)]
pub struct OutputSlot {
    pub name: String,
    /// The output's rectangle in the global layout, as last reported to the model.
    pub area: Rectangle<i32, Logical>,
    pub active: WorkspaceId,
    pub special: Option<WorkspaceId>,
    /// The regular workspace that was active before `active` (for "previous" and back-and-forth).
    pub previous: Option<WorkspaceId>,
}

/// `[workspaces]` without `rules` (§4.3).
#[derive(Clone, Debug, PartialEq)]
pub struct Behaviour {
    pub on_other_output: OtherOutput,   // Swap | Pull | Jump
    pub back_and_forth: bool,
    pub wrap: bool,
    pub hide_special_on_switch: bool,
    pub suspend_hidden: bool,
    pub focus_follows_pointer: bool,
}

pub struct WorkspaceSet<W> {
    workspaces: Vec<Workspace<W>>,           // creation order
    outputs: Vec<OutputSlot>,                // layout order: by area.loc.x, then .y
    departed: HashMap<String, WorkspaceId>,  // output name → the workspace it showed when it went away
    focused_output: Option<String>,
    next_id: u64,
    behaviour: Behaviour,
    rules: Vec<(WorkspaceKey, WorkspaceRule)>, // §4.3; WorkspaceKey = Regular(u32) | Special(String)
}
```

**Changes.** Operations mutate the model and return, in the order the compositor must apply them:

```rust
#[derive(Clone, Debug, PartialEq)]
pub enum Change<W> {
    /// Record each visible member's offset with `park` (bottom → top, the space's order), then
    /// unmap them. `output` is where the workspace was shown.
    Hide { workspace: WorkspaceId, output: String },
    /// Map the members that are not minimized on `output`, bottom → top, from `unpark`.
    Show { workspace: WorkspaceId, output: String },
    /// A visible workspace's output moved in the layout: translate its visible members by
    /// `delta`.
    Translate { workspace: WorkspaceId, delta: Point<i32, Logical> },
    /// `window` changed workspace. If `to` is visible the shell maps it there from its parked
    /// offset; if not, it has been parked already.
    Moved { window: W, from: WorkspaceId, to: WorkspaceId },
    /// Give the keyboard to this workspace (W9) when its output is the focused output.
    Focus { workspace: WorkspaceId },
    /// The focused output changed.
    FocusOutput { output: String },
    Created(WorkspaceId),
    Destroyed(WorkspaceId),
    /// Name, output, home, persistence or fullscreen changed.
    Updated(WorkspaceId),
}
```

**API** (`impl<W: Clone + PartialEq> WorkspaceSet<W>`):

```rust
pub fn new(behaviour: Behaviour, rules: Vec<(WorkspaceKey, WorkspaceRule)>) -> Self;
pub fn apply_config(&mut self, behaviour: Behaviour, rules: Vec<(WorkspaceKey, WorkspaceRule)>) -> Vec<Change<W>>;
pub fn output_added(&mut self, name: &str, area: Rectangle<i32, Logical>) -> Vec<Change<W>>;
pub fn output_removed(&mut self, name: &str) -> Vec<Change<W>>;     // the slot stays until forget_output
pub fn forget_output(&mut self, name: &str);                          // after its Hides were applied
pub fn output_moved(&mut self, name: &str, area: Rectangle<i32, Logical>) -> Vec<Change<W>>;
pub fn resolve(&self, reference: &WorkspaceRef) -> Result<Resolved, WorkspaceError>; // Existing(id) | New(WorkspaceKey, Option<String>)
pub fn focus(&mut self, reference: &WorkspaceRef) -> Result<Vec<Change<W>>, WorkspaceError>;
pub fn show(&mut self, id: WorkspaceId) -> Vec<Change<W>>;           // on its own output (ext-workspace activate); a special one as that output's shown special
pub fn hide_special(&mut self, id: WorkspaceId) -> Vec<Change<W>>;   // ext-workspace deactivate
pub fn toggle_special(&mut self, name: &str) -> Result<Vec<Change<W>>, WorkspaceError>;
pub fn move_family(&mut self, family: &[(W, Point<i32, Logical>)], target: &WorkspaceRef, follow: bool)
    -> Result<Vec<Change<W>>, WorkspaceError>;   // offsets relative to the source output
pub fn rename(&mut self, id: WorkspaceId, name: Option<String>) -> Result<Vec<Change<W>>, WorkspaceError>;
pub fn move_to_output(&mut self, id: WorkspaceId, output: &str) -> Result<Vec<Change<W>>, WorkspaceError>;
pub fn focus_output(&mut self, output: &str) -> Result<Vec<Change<W>>, WorkspaceError>; // the shell warps (§3.8)
pub fn pointer_on(&mut self, output: &str) -> Vec<Change<W>>;         // W10 crossing
pub fn keyboard_on(&mut self, output: &str) -> Vec<Change<W>>;        // W10 focus
pub fn add_window(&mut self, window: W, to: WorkspaceId, parked: Option<Point<i32, Logical>>);
pub fn remove_window(&mut self, window: &W) -> Option<WorkspaceId>;
pub fn set_last_focus(&mut self, window: &W);
pub fn set_fullscreen(&mut self, window: &W, on: bool) -> Option<W>;  // returns a window that lost fullscreen
pub fn park(&mut self, id: WorkspaceId, window: &W, offset: Point<i32, Logical>);
pub fn unpark(&mut self, id: WorkspaceId) -> Vec<(W, Point<i32, Logical>)>; // bottom → top, minimized excluded
pub fn gc(&mut self) -> Vec<Change<W>>;                                // Destroyed for W6
pub fn workspace_of(&self, window: &W) -> Option<WorkspaceId>;
pub fn get(&self, id: WorkspaceId) -> Option<&Workspace<W>>;
pub fn iter(&self) -> impl Iterator<Item = &Workspace<W>>;
pub fn outputs(&self) -> &[OutputSlot];
pub fn focused_output(&self) -> Option<&str>;
pub fn is_visible(&self, id: WorkspaceId) -> bool;
pub fn target_for_new_window(&self) -> Option<WorkspaceId>;           // W7 last two cases
```

`WorkspaceError` (the IPC maps each variant to its code, §4.2):
`NoSuchWorkspace`, `NoSuchOutput`, `NoOutputs`, `InvalidName(&'static str)`, `NameTaken`,
`NotSpecial`, `NotRegular`, `NumberOutOfRange`, `NoFocusedWindow`, `NoSuchWindow`. The last two are
raised by `Skarn::move_window_to_workspace`, not by the model.

### 3.3 Invariants (checked by `WorkspaceSet::check()` in debug builds and every model test)

1. Every connected output has exactly one active regular workspace, and at most one shown special
   workspace, whose `output` is that output.
2. A workspace is active on at most one output. A special workspace is shown on at most one.
3. `workspace.output` names a connected output, or is `None` only while none is connected.
4. Every managed window is a member of exactly one workspace. Override-redirect windows are members
   of none.
5. `parked` is `None` exactly for members that are in the space, that is members of visible
   workspaces that are not minimized.
6. Transient families share one workspace (W8). The model gets families from the shell, so the
   shell keeps this.
7. Regular numbers, regular names and special names are unique.
8. `last_focus` and `fullscreen` are members or `None`.

### 3.4 References (`src/workspace/reference.rs`)

> **Contract (A3).** `WorkspaceRef`, its string grammar, `Display` and serde forms live in
> `skarn-ipc` (`ipc/src/action.rs`, IPC.1), without the `Id` variant and without `"id:K"`; this
> module resolves them. Internal callers (`activate_window`, ext-workspace requests) pass
> `WorkspaceTarget = Ref(WorkspaceRef) | Id(WorkspaceId)`. The enum below is kept for the grammar;
> read its `Id` row as `WorkspaceTarget::Id`.

```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceRef {
    Number(u32),        // 3 or "3"
    Name(String),       // "name:web"
    Special(String),    // "special:magic"; the bare "special" means "special:special" (Hyprland)
    Id(WorkspaceId),    // "id:12" (IPC; ids from the IPC or ext-workspace are never numbers)
    /// "+1"/"-2": existing regular workspaces of the focused output (scope Output);
    /// "e+1"/"e-1": existing regular workspaces of every output (scope Any);
    /// "r+1"/"r-1": the focused output's active number ± N, existing or not (scope Numbers).
    /// All ordered by number; Output and Any wrap when `wrap`, Numbers clamps to 1…MAX_NUMBER.
    Relative { delta: i32, scope: RelScope },
    Previous,           // "previous": the focused output's `previous`
    Empty,              // "empty": the lowest-numbered existing regular workspace without members that is
                        // not visible elsewhere, else the lowest free number
}
```

* **Deserialisation** is from a TOML/JSON integer or string. `Display` gives the canonical string
  (`"3"`, `"name:web"`, `"special:magic"`, `"+1"`, `"e-1"`, `"r+2"`, `"previous"`,
  `"empty"`).
* **`RelScope`** is `Output | Any | Numbers`. The grammar is that of the IPC draft (`02-ipc.md`
  §9).
* **Parse errors:** an integer outside 1…9999, an empty name, or an unknown prefix.
* **Resolving** an absolute reference that does not exist yields `Resolved::New`. It is created only
  by `focus`, `move_family`, `toggle-special-workspace` and `focus-workspace = "special:…"`. For every other
  action it is `NoSuchWorkspace`.
* A `Name` that does not exist gets the lowest free number and that name.

### 3.5 Lifetime, creation and configuration

* **Creation.**
  * At startup and on every `apply_config`, every rule with `persistent = true` that has no
    workspace yet gets one: hidden, on its rule's `output` if connected, else on the focused output
    (or the first output).
  * On demand as in §3.4.
  * `output_added` creates the lowest free number when an output has nothing to show (§3.9).
* **Startup order.** `Skarn::new` builds the model from `Config::default()` (`src/state.rs:465`).
  `backend::run` sets the loaded config before the outputs exist (`src/backend/mod.rs:241-244`), and
  must then also call `workspaces.set.apply_config(..)`, so that the first `output_added` already
  knows the rules.
* **Destruction** happens in `gc()` (W6), run by `workspace_refresh` (§16) after the space dropped
  dead windows.
* **Names** from rules are applied at creation and again by `apply_config`. A rule's name wins over
  a runtime rename on reload. A name that collides with another workspace's is refused, the rule is
  logged and ignored.
* **`home`** is the rule's `output` if set, else the output the workspace was created on.
  `move-workspace-to-output` overwrites it. A reload updates `home` but moves no workspace; moves
  happen at hotplug (§3.9).

### 3.6 Which workspace a window joins (W7, W8)

`Skarn::assign_workspace(window) -> WorkspaceId` runs once per managed window, at the first of:

* `new_toplevel` (`src/shell.rs:1218-1256`) for xdg toplevels;
* `map_window_request` (`src/xwayland.rs:410-443`) for managed X11 windows.

In order:

1. A `Transient` parent (`src/window.rs:458-464`: xdg `set_parent`, xdg-foreign, portal dialog):
   the parent's workspace.
2. An X11 window whose `WM_TRANSIENT_FOR` (`src/window.rs:198-203`) names a managed X11 window's id
   (`x11_window_id`, `:189-194`): that window's workspace.
3. The focused output's shown special workspace.
4. The focused output's active workspace.
5. No output: the workspace every window is parked in until one appears, which is the lowest
   regular workspace, created if needed and dangling (`output = None`).

A later `parent_changed` (`src/shell.rs:1428-1458`) that makes the window a child of a window on
another workspace moves the child's family there (`move_family`, follow = false).

If the chosen workspace is hidden:

* the window is parked, with its placement computed relative to the workspace's output (see below);
* its workspace is marked urgent through the window (`window::set_urgent(window, true)`, §12);
* it gets no keyboard focus (`awaiting_focus` stays until it is first shown);
* xdg toplevels get `bounds` from the workspace's output (`src/shell.rs:1243-1248`).

**Placement on a hidden workspace:**

* `place_new_window` (`src/shell.rs:687-694`) and `centre_window` (`:626-637`) take the target
  output from the window's workspace, not `placement_output` (`:616-622`).
* `map_window` (`:700-707`) recognises parked windows (§3.7) and turns the location into an offset.

### 3.7 Showing and hiding (compositor side, `src/workspace/mod.rs`)

`Skarn::apply_workspace_changes(changes: Vec<Change<Window>>)` is the only place that maps or unmaps
workspace windows.

**`Hide { workspace, output }`:**

1. `members` = the workspace's members in the space, in `space.elements()` order (bottom → top).
2. For each member:
   * `offset = space.element_location(w) - slot.area.loc`, using the model's area for `output`,
     which stays valid while the output is being removed (`on_output_removed` runs before
     `unmap_output`, `src/backend/device.rs:573-616`);
   * `park(workspace, w, offset)`;
   * `w.set_activated(false)`;
   * `window::send_configure(w, false)`;
   * `space.unmap_elem(w)`;
   * clear the decoration's hover/pressed state (as `src/shell.rs:953-956`).
3. End pointer grabs that involve a hidden window with `end_grab_for_hidden_window`
   (`src/shell.rs:202-212`). Dismiss popup grabs whose root is a hidden window (the pattern of
   `ui_focus_before`, `src/ui/mod.rs:1691-1708`).
4. Cancel `self.interactive` if its window was hidden.
5. If the keyboard focus was on a hidden window, or a popup of one, it is re-evaluated after all
   changes have been applied.
6. Clear `FullscreenSurface` on `output`, and reset its buffers (`backend.reset_buffers`, as
   `src/shell.rs:920-922`).

**`Show { workspace, output }`:**

1. `for (w, offset) in unpark(workspace)`, bottom → top:
   * `location = clamp_to_work_area(slot.area.loc + offset, frame size, work_area(output))`: the
     frame's top-left corner is kept inside the work area. A frame larger than the work area is
     pinned to its top-left corner (the rule of `centre_over`, `src/shell.rs:585-611`);
   * `space.map_element(w, location, false)`. This raises each in turn and so restores the order.
2. For each shown member:
   * maximized → `remaximize(w)` (`src/shell.rs:824-830`);
   * fullscreen → `fullscreen_window_request(w, None)` re-fit on its output;
   * X11 → `configure_x11_from_space(w)` and `raise_x11_window(w)` (`src/xwayland.rs:327-346`).
3. Set `FullscreenSurface` on `output` from the model (W11), and reset the output's buffers.
4. If the output shows a special workspace, re-raise that workspace's members (W16).
5. For windows with `awaiting_focus`, where the output is focused: focus as in `handle_commit`
   (`src/shell.rs:1586-1601`).

**`Translate { workspace, delta }`:** for every member in the space,
`map_element(w, location + delta, false)` in stacking order.

**`Moved { window, to }`:** if `to` is visible, map the window from its parked offset exactly as in
`Show`. It goes on top of `to`'s windows (special workspaces stay above, W16).

**After a batch:**

* **Focus:** if the keyboard focus is on a window no longer in the space, or a `Focus` change came
  for the focused output, run `focus_workspace(id)` (§3.10).
* `refresh_pointer_focus()`: a synthetic `pointer.motion` at the current location, as
  `ui_end_session` does (`src/ui/mod.rs:1750-1760`), so pointer focus and the hovered decoration
  follow.
* Schedule a repaint of every output named in the changes.
* Fire `on_workspaces_changed()` (§16).

**`map_window` guard.** `Skarn::map_window` (`src/shell.rs:700-707`) is called from many places (X11
`configure_request`/`configure_notify` at `src/xwayland.rs:515-517,537-542`, move and resize grabs,
buffer offsets at `src/state.rs:1072-1078`, …). It gains a first check: if the window is a parked
member, store `location - workspace_output_origin` as its offset with `workspaces.park(...)` and
return without touching the space. A client that moves itself while hidden therefore moves its
parked position instead of reappearing.

### 3.8 Operations

Let **O** be the focused output. Every operation fails with `NoOutputs` when there is none, except
the ones that only record (`rename`).

#### `focus(reference)` — the `focus-workspace` action

1. **Special reference.** Behaves as `toggle_special`, except that it never hides: a special
   workspace already shown on O is only focused.
2. Resolve the reference to a regular workspace **W**. If it does not exist, create it on O
   (`Created`) and continue at step 5.
3. **W is O's active workspace.** If `back_and_forth` and the reference was absolute (number, name,
   id) and O has a `previous`, continue with W := previous. Otherwise emit only `Focus(W)`.
4. **W is active on another output P.** Let X = O.active.
   * **swap** (the default):
     `Hide{X,O}`, `Hide{W,P}`; W.output=O, X.output=P; O.active=W, P.active=X; O.previous=X,
     P.previous=W; `Show{W,O}`, `Show{X,P}`, `Focus(W)`.
   * **pull**: `Hide{X,O}`, `Hide{W,P}`; W.output=O; O.active=W; O.previous=X;
     P.active=`fallback(P)`; `Show{fallback,P}`, `Show{W,O}`, `Focus(W)`.
     `fallback(P)` is, in order: P.previous if it is hidden and on P; else the lowest-numbered
     hidden regular workspace on P; else a new workspace with the lowest free number, on P.
   * **jump**: `FocusOutput(P)` and `Focus(W)`. Nothing moves.
5. **W is hidden** (on O or any other output): `Hide{O.active,O}`; W.output=O; O.previous=O.active;
   O.active=W; `Show{W,O}`, `Focus(W)`.
6. If O shows a special workspace S, `hide_special_on_switch` holds, and O.active changed:
   `Hide{S,O}`, O.special=None. This is emitted before the `Show` of step 4 or 5. With swap and
   pull, the same applies to P when P.active changed.
7. Emit `Updated` for every workspace whose output changed.

#### `toggle_special(name)` — `toggle-special-workspace`, and ext-workspace `activate`/`deactivate` on a special workspace

Let **S** be the special workspace called `name`. If it does not exist, create it on O, hidden.

* **S shown on O:** `Hide{S,O}`, O.special=None, `Focus(O.active)`.
* **S shown on another output P:** `Hide{S,P}`, P.special=None. If O shows another special T:
  `Hide{T,O}`. S.output=O, O.special=S, `Show{S,O}`, `Focus(S)`.
* **S hidden:** hide O's other special if any, S.output=O, O.special=S, `Show{S,O}`, `Focus(S)`.

#### `move_family(family, reference, follow)` — `move-window-to-workspace`, and IPC moves

The compositor collects the family of the target window (§3.2 invariant 6) with each member's offset
relative to its source output: from the space if the member is visible, else its `parked` offset.
Then:

1. Resolve T; create it if it is `New`: a regular workspace on O, hidden; a special one on O,
   hidden. T equal to the source workspace is a no-op.
2. Every member leaves the source and joins T on top of its members, with its offset kept.
   * If T is hidden, the shell unmaps the members that were visible (`Moved` with T hidden).
   * If T is visible on output U, the shell maps them there (`Moved`), re-based on U (W15).
3. **Fullscreen.** If a moved member was the source's `fullscreen`, the source's fullscreen becomes
   `None`. It becomes T's fullscreen if T has none (re-fitted to T's output on show). Otherwise the
   moved member is unfullscreened (`unfullscreen_window`).
4. `last_focus` of the source is cleared if it was a moved member.
5. **follow = true:** continue as `focus(Id(T))`, which pulls or swaps as W5 says, then focus the
   target window.
   **follow = false:** if the keyboard focus was in the family, emit `Focus(source)`.

#### `rename(id, name)` — `rename-workspace`

Regular workspaces only (`NotRegular` otherwise). Validation:

* the name must be 1–64 bytes of UTF-8;
* no control characters, no `:`;
* not only ASCII digits;
* it must not start with `+` or `-`;
* it must not be `previous`, `empty` or `special`.

`None` or `""` removes the name. A name another regular workspace has is `NameTaken`. Emits
`Updated`.

#### `move_to_output(id, output U)` — `move-workspace-to-output`, and ext-workspace `assign`

* **W visible on P ≠ U, regular:** P.active=`fallback(P)`, `Hide{W,P}`, `Show{fallback,P}`.
  W.output=U, W.home=U. Then W becomes U's active, as `focus` step 5 does from U's side:
  `Hide{U.active,U}`, U.previous=U.active, U.active=W, `Show{W,U}`. The focused output becomes U
  (`FocusOutput(U)`, `Focus(W)`).
* **W hidden:** W.output=U and W.home=U; nothing is shown.
* **Special W shown on P:** `Hide{W,P}`, P.special=None, W.output=U, hide U's special if any,
  U.special=W, `Show{W,U}`.
* **U equal to W.output:** no-op. An unknown U is `NoSuchOutput`. `"next"` and `"prev"` resolve in
  layout order, wrapping.

#### `focus_output(U)` — `focus-output`

1. `focused_output = U`.
2. `Focus(U.special or U.active)`.
3. The compositor warps the pointer to the centre of U's work area (`Skarn::warp_pointer`, §3.17),
   unless the pointer is already on U or the caller asked not to (the IPC's `warp_pointer = false`;
   `Skarn::focus_output(output, warp: bool)`). Without the warp, the next motion would take the
   focused output back when `focus_follows_pointer` holds.

### 3.9 Output hotplug and layout

`on_output_added` (`src/hooks.rs:31-33`, called at the end of `connector_connected`,
`src/backend/device.rs:537`) calls `workspaces.output_added(name, area)`. `on_output_removed`
(`src/hooks.rs:36-38`, called at the start of `remove_output`, `src/backend/device.rs:566-575`)
calls `output_removed`.

**`output_added(N, area)`:**

1. Insert the slot in layout order.
2. **Workspaces coming back:** every workspace whose `home` is N, and every workspace with
   `output = None`.
   * If one is active on another output P, P gets `fallback(P)` (Hide/Show).
   * A shown special workspace is hidden where it is.
   * All of them get output = N.
3. **N shows:** `departed[N]` if it is now on N; else the lowest-numbered persistent workspace on N;
   else the lowest-numbered regular workspace on N; else a new workspace with the lowest free number.
   `Show` it. Dangling windows parked while there was no output are mapped here.
4. If no output was focused, N becomes the focused output.

**`output_removed(N)`:**

1. F = the focused output if it is not N; else the first remaining output in layout order.
2. If there is no F:
   * `Hide` everything N showed;
   * every workspace on N gets `output = None`;
   * the slot is removed (`forget_output`, after the `Hide`s were applied);
   * `focused_output = None`.
3. Otherwise:
   * `departed[N] = slot.active`;
   * `Hide{active, N}`, and `Hide{special, N}` if one is shown;
   * every workspace on N gets `output = F`, keeping `home = N`;
   * if N was focused: `focused_output = F`, `Focus(F.special or F.active)`;
   * the slot is removed once the shell has applied the `Hide`s, which read its `area`
     (`WorkspaceSet::forget_output(N)`, called by `apply_workspace_changes` at the end of the
     batch).

`output_moved(N, area)` is called for every connected output at the end of `apply_config`
(`src/backend/apply.rs:244-259`), before `fixup_window_positions`. If the origin changed it emits
`Translate` for what N shows: windows move with their output (W15). `fixup_window_positions`
(`src/shell.rs:1112-1133`) then only has windows that really have no output to re-centre, and
parked windows are not in the space, so they never are.

### 3.10 Focus, the focused output, stacking

**`Skarn::focus_workspace(id)`**, run for `Change::Focus`:

1. Locked (§9) → record the target as the focus to restore at unlock, and stop.
2. An exclusive layer surface keeps the keyboard (`exclusive_layer`, fixed by W32).
3. Candidates:
   1. `last_focus` if it is in the space and not override-redirect;
   2. else the topmost member in the space;
   3. else keyboard focus `None`, with every window of the output deactivated (as
      `src/input.rs:686-693`).
4. `focus_window(candidate)` (`src/state.rs:661-692`), which also applies modal redirection.

**`last_focus`** is updated by the `on_focus_changed` hook (§16) whenever a window gets the keyboard
focus (for a popup, its window).

**`refocus_topmost`** (`src/state.rs:718-741`) becomes:

1. exclusive layer surface;
2. the topmost non-override-redirect member of O's shown special workspace;
3. the topmost of O's active workspace;
4. the topmost window of the whole space;
5. `None`.

**The focused output is updated:**

* in `on_pointer_motion` and `on_pointer_motion_absolute` (`src/input.rs:367-478`), after the new
  location is known: if the output under it differs from the last and `focus_follows_pointer` holds,
  `workspaces.pointer_on(name)`. This is cheap, one comparison per event;
* in `SeatHandler::focus_changed` (`src/state.rs:1200-1206`): the output of the focused window's
  workspace, or the layer surface's output, through `keyboard_on`;
* by `Show` from an action, and by `focus-output`;
* a click on the empty background of an output (`src/input.rs:683-694`) sets it too.

**Stacking.** The space's order is the stacking order. Hidden workspaces keep theirs in `members`.
Special workspaces stay on top of their output: after `focus_window` or `map_window(..,
activate=true)` of a regular window on an output that shows a special workspace, the special
workspace's members are raised again in their order (`raise_special(output)`). Windows of different
outputs can overlap (floating windows may straddle outputs); their relative order is whatever
focusing last made it, as today.

### 3.11 Fullscreen (W11)

* **`fullscreen_window_request`** (`src/shell.rs:881-904`) records the window as the fullscreen
  window of *its workspace* (`workspaces.set_fullscreen`). A previous fullscreen window of that
  workspace is unfullscreened. The output cache (`FullscreenSurface::set`) is written only when the
  workspace is what the output shows (§1.2 W11).
* **`unfullscreen_window`** (`:907-927`), **`clear_window_state`** (`:765-785`) and
  **`toplevel_destroyed`** (`:1489-1495`) clear the model entry and the cache.
* **`Show` and `Hide`** rewrite the cache of their output. When a special workspace is shown over a
  workspace with a fullscreen window and has none itself, the cache is `None`: the output composites
  normally. The regular fullscreen window is then drawn as an ordinary window at output size, the
  top layer above it, and the special workspace above everything.
* **Readers keep working unchanged:** `fullscreen_window(output)` is read by `render_elements`
  (`:510`), VRR (`src/backend/surface.rs:586-587`), `pointer_target` (`src/decor/mod.rs:1037-1054`)
  and `update_keyboard_focus` (`src/input.rs:671-681`).

### 3.12 Minimize, restore, cycle, activation (W12, W13, W19)

* `MinimizedWindow` (`src/state.rs:390-396`) loses `location`. The position lives in the model
  (`Member::parked`), in the same output-relative form.
* `minimize_window` (`src/shell.rs:931-966`) calls `workspaces.park(ws, w, offset)` before
  unmapping. `Skarn::minimized` keeps only the minimize order (the first entry is the least recently
  minimized).
* **`restore_window(w)`** (`:969-987`):
  * if w's workspace is hidden, `activate_window(w)` first, which shows the workspace (W13) and maps
    the non-minimized members;
  * then map w from its offset, re-based on its workspace's output and clamped (§3.7), and focus it.
* **`cycle_window`** (`:1003-1017`): candidates are the members of the workspaces the focused output
  shows. The least recently minimized of them is restored; else the bottom-most visible one is
  focused.
* **`restore_last_minimized`** (`:995-999`): the most recently minimized member of the focused
  output's shown workspaces; else the most recently minimized window anywhere, through
  `activate_window`.

**`Skarn::activate_window(window, source: ActivationSource)`**, shared by xdg-activation,
wlr-ftm `activate`, the IPC's focus and restore, `cycle-window` and the picker:

1. Locked → set it as the focus to restore at unlock, clear its urgency, and stop.
2. Minimized → `restore_window` (which calls back here for step 3).
3. Its workspace is visible on output P → `focused_output = P`.
   Hidden, regular → `focus(Id(ws))` on the focused output. That is a *show*, since a hidden
   workspace is never "shown on another output", so W5 does not apply.
   Hidden, special → `toggle_special` on the focused output.
4. `focus_window(window)` raises the family and applies modal redirection.
5. `window::set_urgent(window, false)`.

`ActivationSource` = `Protocol | Ftm | Ipc | Bind | Picker`. It is only logged.

### 3.13 Transients, portal dialogs, XWayland

* **Families** are moved as one (W8). Rendering a fullscreen window's dialogs
  (`src/backend/render_elements.rs:523-539`) and hit-testing them (`src/decor/mod.rs:1041-1050`)
  stay correct because dialogs share the parent's workspace.
* **Portal dialog clients** (`src/shell.rs:1225-1242`) take the parent's workspace. If it is hidden,
  the dialog is parked and the workspace is marked urgent. The file chooser a background window
  asked for does not pop up over another workspace.
* **XWayland:**
  * managed X11 windows are members like xdg toplevels;
  * hidden X11 windows stay mapped on the X side (like minimized ones today, `src/xwayland.rs:531-536`)
    and get no `_NET_WM_STATE_HIDDEN`, which pagers read as minimized (`smithay:src/xwayland/xwm/surface.rs:533-540`);
  * `configure_request` and `configure_notify` of a parked window update its parked offset through
    the `map_window` guard (§3.7);
  * `window_for_x11` (`src/xwayland.rs:317-323`) and the exit loop (`:674-708`) enumerate
    `managed_windows()`;
  * `remove_x11_window` (`:359-380`) also removes the window from the model (`remove_window`);
  * override-redirect windows are never members (W17). When their owner's workspace is hidden they
    stay where they are. Menus close on the pointer-grab end of step 3 of `Hide` in practice; an
    application that leaves one open shows it until it goes (§19 R9).

### 3.14 Capture of hidden windows and `suspended`

Window capture already works for windows on no output (`[prior]` §2.7; `src/capture/scene.rs:171-216`
takes the window's own geometry). Four changes:

1. **`WindowPlace`** (`src/capture/mod.rs:174-181`) gets `hidden: bool` next to `minimized`.
   * `window_place` (`:421-436`) finds a parked window through the model. Its `area` is
     `output_origin + offset` with its current size, and `hidden = true`.
   * `WindowPlace::on_screen()` = `!minimized && !hidden`. It replaces `!place.minimized` where the
     question is "can the pointer be over it, can override-redirect companions overlap it":
     `src/capture/render.rs:580-588,616-620,681`, `src/capture/views.rs:1138-1143` and
     `src/capture/cursor.rs:448-453`.
   * Frame callbacks keep testing `minimized` only (`src/capture/render.rs:693-694`,
     `views.rs:1195`). A hidden window that is being captured is not suspended (item 3), so the
     capture paces its drawing.
2. **`hidden_window_output`** (`src/capture/render.rs:1078-1087`) returns, for a parked window, its
   workspace's output (if connected). It no longer requires `space.element_location`. It still
   returns `None` for minimized and closed windows.
3. **Suspension (W4).** `workspace_refresh` (§16) computes for every parked member of a hidden
   workspace: `want = behaviour.suspend_hidden && !self.window_is_captured(w)`.
   * `window_is_captured(w)` is true when any of these exists for its identifier:
     * a live image or export session (`CaptureState::is_capturing(&CaptureSource::Toplevel(id))`,
       `src/capture/session.rs:833-837`; export sessions join it, §7);
     * an export frame in the last 5 s;
     * a thumbnail of it (`Thumbnails::sources()`, `src/capture/views.rs:871`), for the picker.
   * If `want` differs from the window's current `suspended` state, `win::set_suspended` and
     `win::send_configure` are called for Wayland windows. X11 windows are never suspended for being
     hidden, because `set_suspended` sets `_NET_WM_STATE_HIDDEN`.
   * `Show` unsuspends every member that is not minimized.
   * The effect: a hidden window stops drawing until something captures it, a preview or screencast
     of it becomes live within one configure round trip, and its first frame is the last buffer it
     committed.
4. **The picker** (`picker_windows`, `src/ui/picker.rs:1110-1150`) ranks by `managed_windows()`
   order: visible top → bottom, then hidden, then minimized. Thumbnails of hidden windows work like
   those of minimized ones, but are live.

### 3.15 Layer shell and work areas

Layer surfaces belong to outputs, not workspaces. They do not change on a switch.

* `work_area(output)` (`src/layer.rs:68-71`) is unchanged.
* `arrange_layers` (W29, §8) re-fits the maximized members of the workspaces the output shows.
* The maximized members of hidden workspaces are re-fitted by `Show` (§3.7 step 2).

### 3.16 Where Skarn enumerates windows

`Skarn::managed_windows(&self) -> impl Iterator<Item = &Window>` yields, without duplicates:

1. `space.elements()` (bottom → top, override-redirect included);
2. the parked members of hidden workspaces (workspace creation order, member order);
3. the windows in `Skarn::minimized`.

It replaces the `space.elements().chain(minimized)` chains at:

| Site | Use |
|------|-----|
| `src/state.rs:557-564` | `window_for_surface` |
| `src/xwayland.rs:317-323` | `window_for_x11` |
| `src/xwayland.rs:676-687` | XWayland exit |
| `src/capture/mod.rs:365-369` | toplevel list sync |
| `src/portal/parent.rs:153-161` | `x11_parent` |
| `src/portal/dialog.rs:212-217` | `clear_transients` |
| `src/ui/picker.rs:1110-1116` | `picker_windows` |
| `src/shell.rs:1584-1585` | the "mapped" test of `handle_commit`: a window is mapped when it has a buffer and is in the space; a parked one waits |

It also replaces the `minimized.retain` calls at `src/shell.rs:1472-1473` and `src/xwayland.rs:372,687`,
which additionally call `workspaces.remove_window`.

### 3.17 The compositor API (`src/workspace/mod.rs`)

> **Contract (A14).** WM.3 lands `WorkspaceState` as a `Skarn` field with the read accessors below
> (`managed_windows`, `window_workspace`, `workspace_output`, `focused_output`, `shown_workspaces`,
> `window_placement`, `workspace_infos`) answering from the model, which stays empty until WM.4
> wires outputs and windows into it: until then `focused_output()` is the output under the pointer
> and `managed_windows()` is the space plus the minimized windows. WM.4 adds the rest. The IPC's
> `focus_window_anywhere` (02 §25.1) is `activate_window`/`activate_window_no_raise`.

```rust
pub struct WorkspaceState {
    pub(crate) set: model::WorkspaceSet<Window>,
    pub(crate) protocol: protocol::ExtWorkspaceState,    // §5
    config: crate::config::WorkspacesConfig,
}

impl WorkspaceState {
    /// Creates the ext-workspace global (D7 of the portal contract: subsystems create their own globals).
    pub fn new(dh: &DisplayHandle, config: &WorkspacesConfig) -> Self;
}

impl Skarn {
    pub fn managed_windows(&self) -> impl Iterator<Item = &Window> + '_;
    pub fn window_workspace(&self, window: &Window) -> Option<WorkspaceId>;
    pub fn workspace_output(&self, id: WorkspaceId) -> Option<Output>;        // None while dangling
    pub fn focused_output(&self) -> Option<Output>;
    pub fn shown_workspaces(&self, output: &Output) -> (Option<WorkspaceId>, Option<WorkspaceId>); // (active, special)
    pub fn window_placement(&self, window: &Window) -> WindowPlacement;
    pub fn workspace_infos(&self) -> Vec<WorkspaceInfo>;                       // for the IPC, §21
    pub fn run_workspace_action(&mut self, action: &WorkspaceAction) -> Result<(), WorkspaceError>;
    pub fn activate_window(&mut self, window: &Window, source: ActivationSource);
    /// As `activate_window`, but only keyboard focus and activation: the family is not raised
    /// (the IPC's `raise = false`).
    pub fn activate_window_no_raise(&mut self, window: &Window, source: ActivationSource);
    pub fn move_window_to_workspace(&mut self, window: &Window, target: &WorkspaceRef, follow: bool)
        -> Result<(), WorkspaceError>;
    pub fn warp_pointer(&mut self, location: Point<f64, Logical>);           // clamped; synthetic motion
    pub fn refresh_pointer_focus(&mut self);                                  // warp_pointer(current)
    pub(crate) fn assign_workspace(&mut self, window: &Window) -> WorkspaceId;
    pub(crate) fn apply_workspace_changes(&mut self, changes: Vec<Change<Window>>);
    pub(crate) fn workspace_refresh(&mut self);                               // §16
}

pub struct WindowPlacement {
    pub workspace: Option<WorkspaceId>,
    pub output: Option<Output>,   // visible: the output its centre is on; else its workspace's output
    pub visible: bool,            // in the space
    pub minimized: bool,
    pub hidden: bool,             // member of a hidden workspace (not minimized)
}

pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub number: Option<u32>,
    pub name: Option<String>,
    pub special: bool,
    pub reference: String,        // "3", "special:magic": what ext-workspace sends as id
    pub output: Option<String>,
    pub active: bool,             // regular: active on its output; special: shown
    pub focused: bool,            // active and on the focused output (a shown special is focused, its regular is not)
    pub urgent: bool,
    pub persistent: bool,
    pub windows: usize,           // members, minimized included
    pub fullscreen: bool,
    pub last_focus: Option<Window>,
}
```

---

## 4. Actions and configuration

### 4.1 Actions (`skarn-ipc`'s `Action`)

> **Contract (A1, A22).** The action type is `skarn_ipc::Action` (`ipc/src/action.rs`, IPC.1): the
> spellings, fields and primary fields below are the contract's (00 §1.4), written in the three
> forms of 02 §9.1, and the variants are struct variants of that enum rather than newtypes in
> `src/config/mod.rs`. `Skarn::run_action` lives in `src/ipc/actions.rs` (IPC.2); WM.4 replaces the
> `unsupported` arms of these actions. The window is named by `id` (an ext-foreign-toplevel
> identifier), never by `window`.

The TOML spellings below are also the IPC's JSON spellings (`[prior]` §2.7: "actions are exactly the
TOML action values"). **Bold** is the primary field.

| TOML | Meaning | Rust |
|------|---------|------|
| `{ focus-workspace = 3 }`, `= "name:web"`, `= "+1"`, `= "-1"`, `= "previous"`, `= "empty"`, `= "special:magic"`; fields **`workspace`**, `output` | §3.8 `focus` (on `output` when given) | `FocusWorkspace { workspace: WorkspaceRef, output: Option<OutputRef> }` |
| `{ move-window-to-workspace = 3 }` or `{ move-window-to-workspace = { workspace = 3, follow = false, id = "<identifier>" } }`; fields **`workspace`**, `id`, `follow` (default true) | move the focused window's family, or the named window's, then follow | `MoveWindowToWorkspace { workspace: WorkspaceRef, id: Option<WindowId>, follow: bool }` |
| `{ move-window-to-output = "DP-2" }`; fields **`output`**, `id`, `follow` (default true) | move the family to that output's active workspace | `MoveWindowToOutput { output: OutputRef, id: Option<WindowId>, follow: bool }` |
| `{ toggle-special-workspace = "magic" }`; fields **`name`** (default `"special"`), `output` | §3.8 `toggle_special` | `ToggleSpecialWorkspace { name: String, output: Option<OutputRef> }` |
| `{ rename-workspace = "web" }` (the focused output's active workspace) or `{ rename-workspace = { workspace = 3, name = "" } }`; fields **`name`** (string or null), `workspace` | §3.8 `rename`; `""` or null unsets | `RenameWorkspace { name: Option<String>, workspace: Option<WorkspaceRef> }` |
| `{ move-workspace-to-output = "DP-2" }` (`"next"`, `"previous"`) or `{ move-workspace-to-output = { workspace = 3, output = "DP-2" } }` | §3.8 `move_to_output` | `MoveWorkspaceToOutput { output: OutputRef, workspace: Option<WorkspaceRef> }` |
| `{ focus-output = "DP-2" }` (`"next"`, `"previous"`); fields **`output`**, `warp_pointer` (default true) | §3.8 `focus_output` | `FocusOutput { output: OutputRef, warp_pointer: bool }` |
| `{ set-output-power = "off" }` (`"on"`, `"toggle"`; every output) or `{ set-output-power = { state = "off", output = "DP-1" } }` (`output` default `"*"` = all) | §11 | `SetOutputPower { state: Toggle, output: OutputRef }` |
| `"toggle-shortcuts-inhibit"` | §14 | `ToggleShortcutsInhibit {}` |

* **`id`** in `move-window-to-workspace` is an ext-foreign-toplevel identifier. A bind has no use
  for it, but it parses there too, so the IPC and binds share one type. An unknown identifier is
  `no-such-window`.
* **Dispatch.** `Skarn::run_action` (`src/ipc/actions.rs` after IPC.2, moved from
  `src/input.rs:289`) has one arm per variant. Workspace arms go through `run_workspace_action`,
  and errors are logged at `debug!` for binds (02 §9.5). The IPC gets them as error replies (§4.2).
* **While a Skarn dialog is up**, `passes_modal` (`src/input.rs:143-151`) is unchanged: workspace
  binds go to the dialog like every other key.
* **`WorkspaceAction`** (the argument of `run_workspace_action`, §3.17) is
  `enum WorkspaceAction { Focus(WorkspaceRef), MoveTo(MoveTarget), ToggleSpecial(String),
  Rename(RenameTarget), MoveToOutput(MoveToOutputTarget), FocusOutput(String) }`. It holds the
  payloads of the workspace and output rows above. A function in `src/workspace/mod.rs`,
  `workspace_action(&skarn_ipc::Action) -> Option<WorkspaceAction>`, converts (`skarn-ipc` knows
  nothing of Skarn).

### 4.2 Errors

> **Contract (A21).** These codes are variants of `skarn_ipc::ErrorCode`.

| `WorkspaceError` / condition | Code (for the IPC) |
|------------------------------|--------------------|
| `NoSuchWorkspace` | `no-such-workspace` |
| `NoSuchOutput` | `no-such-output` |
| `NoOutputs` | `no-outputs` |
| `InvalidName(reason)` | `invalid-name` |
| `NameTaken` | `name-taken` |
| `NotSpecial` / `NotRegular` | `wrong-workspace-kind` |
| `NumberOutOfRange` (parse) | `invalid-reference` |
| no focused window for `move-window-to-workspace` without `id` | `no-focused-window` |
| unknown `id` | `no-such-window` |

The session being locked is **not** an error: actions apply, and the focus is deferred (§9.5).

### 4.3 `[workspaces]` (`src/workspace/config.rs`, new `Config::workspaces`)

> **Contract (A23).** The struct lives in `src/workspace/config.rs`; `Config` gains one field.

```rust
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspacesConfig {
    pub on_other_output: OtherOutput,      // "swap" | "pull" | "jump"; default "swap" (W5)
    pub back_and_forth: bool,              // default false
    pub wrap: bool,                        // default true ("+1"/"-1" wrap)
    pub hide_special_on_switch: bool,      // default true (W16)
    pub suspend_hidden: bool,              // default true (W4, §3.14)
    pub focus_follows_pointer: bool,       // default true (W10)
    /// Keyed by "N" (1..=9999) or "special:NAME".
    pub rules: BTreeMap<String, WorkspaceRule>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceRule {
    pub name: Option<String>,      // regular only; validated as in §3.8 rename
    pub output: Option<String>,    // home output (connector name)
    pub persistent: bool,          // exists even when empty and hidden
}
```

**Validation** (in `config::parse`, after deserialising, reported with the file position of the
table, `src/config/mod.rs:644-672`):

* a key that is neither a number in range nor `special:NAME`;
* `name` on a special rule;
* an invalid or duplicate name.

Any of these makes the whole file fail, as an unknown key does. `apply_config`
(`src/backend/apply.rs:236-259`) calls `workspaces.set.apply_config(..)` and applies the changes it
returns.

### 4.4 Bind flags (W22)

> **Contract (A2).** This section is replaced. A `[binds]` value is an action with optional inline
> flags: `"XF86AudioMute" = { spawn = "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle", when-locked = true }`.

```rust
// ipc/src/bind.rs (IPC.1)
/// A `[binds]` value: the action and the bind's flags.
#[derive(Clone, Debug, PartialEq)]
pub struct BindValue {
    pub action: Action,
    /// `when-locked`: fires while the session is locked (§9.5).
    pub locked: bool,
    /// `when-inhibited`: fires while shortcuts are inhibited (§14).
    pub inhibited: bool,
    /// `repeat`: repeats at the keyboard's rate while the chord is held.
    pub repeat: bool,
}
// Deserialize: a string is an action without flags; a table has the keys `repeat`,
// `when-locked` and `when-inhibited` (booleans) removed first, and the rest is parsed as an
// `Action` (02 §9.1's one-key rule). A string action takes flags through its table form:
// `{ exit = {}, when-locked = true }`.
```

* **Where it goes.** `Config::binds` becomes `BTreeMap<String, BindValue>` (IPC.2). `Keybind`
  (`src/config/mod.rs:380`) gains `locked`, `inhibited` and `repeat`, and `compile_binds`
  (`:696`) fills them.
* **The IPC never accepts the flags**: they are properties of binds, not of actions.
* **`"none"`** as a bind value is `BindValue::Unbind`: it removes Skarn's default bind of that
  chord (00 A33, §4.7).
* The default `exit` bind that `compile_binds` appends is not `when-locked`.
  `toggle-shortcuts-inhibit` always behaves as `when-inhibited = true`.
* `when-locked` is applied by WM.13 (§9.5), `when-inhibited` and `repeat` by WM.16 (§14.1).

### 4.5 Other new keys

> **Contract (A23).** Each key is added by the package that uses it: `[lock]` by WM.13 (in
> `src/lock.rs`), `[idle]` by WM.14 (in `src/power.rs`), `[input] shortcuts_inhibit` by WM.16,
> `[capture] indicator_previews` by WM.9.

| Key | Type, default | Meaning |
|-----|---------------|---------|
| `[lock] color` | colour string (`crate::decor::Rgba`, `src/decor/image.rs:89`), `"#000000"` | what an output shows while locked without a lock surface |
| `[lock] recovery` | `Command` (string or array, `src/config/mod.rs:364-367`), unset | run once when the locker dies while locked (W37) |
| `[idle] wake_on_key` | bool, `true` | a key press turns powered-off outputs on (§11) |
| `[idle] wake_on_pointer` | bool, `true` | pointer motion, buttons or scrolling do too |
| `[input] shortcuts_inhibit` | bool, `true` | honour `zwp_keyboard_shortcuts_inhibitor_v1` (§14) |
| `[capture] indicator_previews` | bool, `false` | toplevel-export sessions count for the sharing indicator (W25) |
| `[general] default_binds` | bool, `true` | start `[binds]` from Skarn's default set (§4.7; 00 A33, WM.18) |
| `[input] focus_follows_mouse` | bool, `false` | the keyboard focus follows the pointer onto windows, without raising (§4.8; 00 A34, WM.19) |

All of them go in `config.example.toml`, and `--check-config` (`src/main.rs:272-340`) prints one
line per new table:

```
  workspaces: on_other_output=swap back_and_forth=false wrap=true hide_special_on_switch=true suspend_hidden=true focus_follows_pointer=true rules=N
  lock: color=#000000 recovery=unset
  idle: wake_on_key=true wake_on_pointer=true
```

Every bind line prints its flags.

### 4.6 Example: the user's own bindings in Skarn

> **Contract (U11, A33).** This is **the user's config**, written over Skarn's defaults (§4.7),
> not a default: `[binds]` is merged over the defaults chord by chord, so the user lists only
> what they add or change. Skarn's defaults switch workspaces with `Super+1…9` too; `Super+0`,
> the special workspace and the media keys are the user's additions.

```toml
[workspaces.rules]
"1" = { persistent = true }
"2" = { persistent = true }
"3" = { persistent = true }
"4" = { persistent = true }
"5" = { persistent = true }
"special:magic" = { output = "DP-1" }

[binds]
"Super+1" = { focus-workspace = 1 }                 # … "Super+0" = { focus-workspace = 10 }
"Super+Shift+1" = { move-window-to-workspace = 1 }  # follows the window, as hl.dsp.window.move does
"Super+S" = { toggle-special-workspace = "magic" }
"Super+Shift+S" = { move-window-to-workspace = "special:magic" }
"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }
```

* `Super` + wheel binds are an agreed follow-up (00 U10); the bar's wheel (ext-workspace
  `activate`) covers workspace scrolling meanwhile. `Super` + left and right drag are Skarn's
  default pointer binds (§4.8).
* Key repeat for binds is the `repeat` flag (Contract A2), applied by WM.16.

### 4.7 Skarn's default binds (00 A33, S1.WM.18)

The built-in set is 00 A33's table: a universal set for a floating compositor that needs nothing
but Skarn and a terminal (`$TERMINAL`, else kitty). `default_binds()` (`src/config/mod.rs:681`)
returns it and `config.example.toml`'s `[binds]` lists it. `compile_binds` (`:696`) starts from it
unless `[general] default_binds = false`, then applies `[binds]` chord by chord by canonical chord
(an entry replaces, `"none"` removes), then routes pointer chords to §4.8, and finally puts
`Super+Shift+E = "exit"` back when nothing is bound to `exit` (logging an error, as today). None of
the defaults is `when-locked` or `repeat`. Tiling binds (split, pseudo-tile, float toggles) and
the user's Hyprland-specific binds (launcher, clipboard, lock, wallpaper, special workspace,
`Super+0`) are not defaults.

### 4.8 Pointer binds and focus follows mouse (00 A34, S1.WM.19)

* **Code:** `src/pointer_binds.rs` (new), with its tests; one call line each in TEST.2's
  `pointer_button` and the motion functions (`src/input.rs`), and two small wrappers beside
  `begin_move`/`begin_resize` (`src/shell.rs:1022`, `:1081`) that start the grabs for a bind:
  the press was not sent to the client, so the grab's release is not either (as for a titlebar
  drag, `end_grab(…, notify_client = false)`, `src/shell.rs:234-245`).
* **Chords:** modifiers plus `MouseLeft`, `MouseRight`, `MouseMiddle`, `MouseBack` or
  `MouseForward`; at least one modifier; the action `move-window-interactive` or
  `resize-window-interactive` only (00 A1). Defaults: `Super+MouseLeft`, `Super+MouseRight`.
* **When a pointer bind fires, and what it does:** 00 A34. The window is found as the
  focus-on-click finds it (`pointer_target`, a surface's window or a `Decoration` hit,
  `src/input.rs:643-681`); the resize edges come from the quarter of the window's frame the
  pointer is in.
* **Focus follows mouse:** 00 A34. It uses `activate_window_no_raise` (WM.4) and runs after the
  pointer focus is updated for the motion, so the client under the pointer has both. It is
  independent of `[workspaces] focus_follows_pointer` (W10), which only moves the focused
  output.

---

## 5. ext-workspace-v1 (W23; S1.WM.6)

### 5.1 Placement and bindings

* **Code:** `src/workspace/protocol.rs`, with the harness in `src/workspace/tests.rs`.
* **Bindings:** `smithay::reexports::wayland_protocols::ext::workspace::v1::server::{ext_workspace_manager_v1,
  ext_workspace_group_handle_v1, ext_workspace_handle_v1}` (`wp:src/ext.rs:141-152`). Smithay turns
  on `staging` (`smithay:Cargo.toml.orig:59`).
* **Global:** `ext_workspace_manager_v1` version 1, created in `WorkspaceState::new`. Filter:
  `may_manage_windows(client_class(c))`, true for Regular only (§15).
* **Dispatch** is generic over a handler trait, so the harness drives it with a `TestState`, as
  `ForeignHandler` does (`src/foreign.rs`):

```rust
pub trait ExtWorkspaceHandler {
    fn ext_workspace_state(&mut self) -> &mut ExtWorkspaceState;
    /// The requests one manager sent before `commit`, in order.
    fn ext_workspace_commit(&mut self, requests: Vec<WorkspaceRequest>);
    /// The `wl_output`s `client` has bound for the output called `output`.
    fn ext_workspace_outputs(&self, output: &str, client: &Client) -> Vec<WlOutput>;
}

pub enum WorkspaceRequest {
    Activate(WorkspaceId),
    Deactivate(WorkspaceId),
    Assign(WorkspaceId, String /* the group's output */),
    Remove(WorkspaceId),
}

/// What clients are told; built from the model by `Skarn::ext_workspace_snapshot()`.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub groups: Vec<String>,                 // output names, layout order
    pub workspaces: Vec<WorkspaceView>,      // creation order
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceView {
    pub id: WorkspaceId,
    pub ext_id: String,                      // "3" | "special:magic"
    pub name: String,                        // name, else the number; the special's name
    pub coordinates: Option<Vec<u32>>,       // Some([number]) regular; None special (never sent)
    pub state: u32,                          // active 1 | urgent 2 | hidden 4
    pub capabilities: u32,                   // activate 1 | deactivate 2 | assign 8
    pub group: Option<String>,               // output name; None while dangling
}

impl ExtWorkspaceState {
    pub fn new<D: ExtWorkspaceHandler + 'static>(dh: &DisplayHandle, filter: impl Fn(&Client) -> bool + Send + Sync + 'static) -> Self;
    /// Diffs `snapshot` against what each manager was told and sends the difference, then `done`
    /// to every manager that got anything.
    pub fn update<D: ExtWorkspaceHandler>(&mut self, state: &D, snapshot: &Snapshot);
    /// A client bound a new `wl_output` of `output`: `output_enter` on its group, then `done`.
    pub fn output_bound(&mut self, output: &str, wl_output: &WlOutput);
}
```

### 5.2 Mapping

| Model | ext-workspace |
|-------|---------------|
| connected output | group with capabilities `0` (no `create_workspace`); `output_enter` for each of the client's `wl_output`s of it |
| regular workspace | `id` "N", `name` (name or "N"), `coordinates` `[N]` (one `u32`, native endian), `state` = active if active on its output, + urgent; capabilities = `activate` \| `assign` |
| special workspace | `id` "special:NAME", `name` NAME, no `coordinates`, `state` = hidden (always) + active while shown + urgent; capabilities = `activate` \| `deactivate` \| `assign` |
| workspace on output O | `workspace_enter` on O's group |
| dangling workspace (no output) | in no group |

**Why these values.**

* The `id` is stable across sessions for the same number or special name, as the spec asks
  (`wp:…/ext-workspace-v1.xml:254-270`).
* Hidden is always set for special workspaces, as Hyprland does (`[prior]` §3.4), so bars that
  filter `shouldDisplay` (`qs:src/wayland/windowmanager/ext_workspace.cpp:95-99`) never show them.

### 5.3 Event order

Per manager, everything within one `update` is followed by exactly one `done`.

1. **New group:**
   * `workspace_group(new id)`;
   * `capabilities(0)`;
   * `output_enter` for each of the client's `wl_output`s of the output;
   * `workspace_enter` for workspaces already on it (only when the workspace objects exist, see 2).
2. **New workspace:**
   * `workspace(new id)`;
   * `id`, `name`, `coordinates` (regular only), `state`, `capabilities`;
   * then `workspace_enter` on its group.

   New workspaces are announced before the group events of the same update refer to them.
3. **Changed workspace:** only the changed events among `name`, `state`, `capabilities`,
   `coordinates`. `id` never changes.
4. **Workspace changes output:** `workspace_leave` on the old group, `workspace_enter` on the new
   one (spec: an output moving between groups is reported before `done`, `:90-104`).
5. **Destroyed workspace:** `workspace_leave` on its group, then `removed`. The spec requires that a
   removed workspace belongs to no group (`:362-374`).
6. **Removed output:** its workspaces have already moved to another group in the same update, by
   the model (§3.9); then `output_leave` for each of the client's `wl_output`s of it, then `removed`.
7. **Bind:** everything as in 1 and 2, then `done`.
8. **`stop`:** `finished` (a destructor event). The object is gone; a later request on it is
   `wl_display.invalid_object`, as the spec says (`:114-126`).

### 5.4 Requests

Requests are collected per manager and handed to `ext_workspace_commit` on `commit`, in order.
Requests on a workspace or group whose object is inert (`removed` sent) are dropped. The compositor
applies each request as below, then emits the changes (sent in the same loop turn, so one `done`).

| Request | Effect |
|---------|--------|
| `activate` on a regular workspace | `workspaces.show(id)`: show it on its own output (it is in that output's group, so nothing is pulled). Focus follows only if that output is the focused output. |
| `activate` on a special workspace | `workspaces.show(id)`: show it on its own output (its group's), replacing that output's shown special; no-op if shown |
| `deactivate` on a special workspace | hide it (`hide_special`) |
| `deactivate` on a regular workspace | ignored (capability not advertised) |
| `assign(group)` | `move_to_output(id, group's output)` (§3.8) |
| `remove` | ignored (capability not advertised) |
| `create_workspace(name)` | ignored (capability not advertised) |

A request that fails (e.g. the output of the group is gone) is ignored with a `debug!`. The protocol
has no error reply.

**Quickshell.** `Windowset.activate()` sends `activate` then `commit`
(`qs:src/wayland/windowmanager/windowset.cpp:171-180`), and `setProjection` sends `assign`
(`:204-240`). Both work as intended.

### 5.5 When updates are sent

`on_workspaces_changed`, `on_output_added` and `on_output_removed`, and urgency changes (§12) mark
the protocol dirty. `wm_protocols_refresh` (§16) then builds the snapshot once per loop turn and
calls `update`. `OutputHandler::output_bound` (`smithay:src/wayland/output/mod.rs:112-115`; Skarn's
empty impl is at `src/state.rs:1336`) calls `on_output_bound`, which calls
`ExtWorkspaceState::output_bound`.

---

## 6. wlr-foreign-toplevel-management-unstable-v1 (W24, W27; S1.WM.7)

### 6.1 Placement and bindings

* **Code:** `src/toplevel_management.rs`, with the harness in `src/toplevel_management/tests.rs`
  (the layout of `src/foreign.rs`).
* **Bindings:** `smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::{zwlr_foreign_toplevel_manager_v1,
  zwlr_foreign_toplevel_handle_v1}` (`wlr:src/lib.rs:47-58`; Smithay re-exports the crate,
  `smithay:src/reexports.rs:24`).
* **Global:** `zwlr_foreign_toplevel_manager_v1` version 3, created in
  `ForeignToplevelManagementState::new`. Filter: `may_manage_windows` (Regular only).

```rust
pub trait ForeignToplevelManagementHandler {
    fn ftm_state(&mut self) -> &mut ForeignToplevelManagementState;
    fn ftm_request(&mut self, identifier: &ToplevelId, request: FtmRequest);
    fn ftm_outputs(&self, output: &str, client: &Client) -> Vec<WlOutput>;
}

pub enum FtmRequest {
    Activate,
    Close,
    SetMaximized(bool),
    SetMinimized(bool),
    SetFullscreen(Option<WlOutput>),
    UnsetFullscreen,
}

/// User data of every handle: which window it is, for toplevel-export (§7).
#[derive(Debug)]
pub struct FtmHandleData {
    pub identifier: ToplevelId,
    closed: AtomicBool,
    rectangle: Mutex<Option<(WlSurface, Rectangle<i32, Logical>)>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToplevelView {
    pub identifier: ToplevelId,
    pub listing_serial: u64,
    pub title: String,               // clipped to 1024 bytes (src/capture/toplevels.rs:63-78)
    pub app_id: String,
    pub maximized: bool,
    pub minimized: bool,
    pub activated: bool,
    pub fullscreen: bool,
    pub outputs: Vec<String>,        // §6.2
    pub parent: Option<ToplevelId>,
}

impl ForeignToplevelManagementState {
    pub fn new<D: ForeignToplevelManagementHandler + 'static>(dh: &DisplayHandle, filter: impl Fn(&Client) -> bool + Send + Sync + 'static) -> Self;
    pub fn update<D: ForeignToplevelManagementHandler>(&mut self, state: &D, toplevels: &[ToplevelView]);
    pub fn output_bound(&mut self, output: &str, wl_output: &WlOutput);
}
```

### 6.2 What is listed and how

* **The windows.** Exactly the toplevels of ext-foreign-toplevel-list (`CaptureState::toplevels()`,
  `src/capture/mod.rs:313-315`), in listing order, which is creation order
  (`src/capture/toplevels.rs:307-310`). `ToplevelTracker` gets a `listing_serial: u64` per tracked
  window (a counter bumped when a handle is created, `:283-294`), exposed in `ToplevelInfo`. New wlr
  handles are announced in `listing_serial` order (W27). `update` runs after the ext list's sync in
  the same loop turn (§16), so the two lists never disagree for longer than that turn.
* **`maximized` / `fullscreen`:** `window::is_maximized` / `is_fullscreen` (`src/window.rs:205-225`).
* **`minimized`:** `Skarn::is_minimized` (`src/shell.rs:989-992`). A window on a hidden workspace is
  **not** minimized (W4).
* **`activated`:** `window::is_activated` (`src/window.rs:162-171`): what the client itself is told.
  Quickshell's `activeToplevel` is the most recently activated handle (`[qs]` §2.3).
* **`outputs`:**
  * a window in the space: `space.outputs_for_element` (every output it overlaps);
  * a hidden or minimized window: its workspace's output (the Hyprland convention, `[skarn]` §7);
  * a dangling one: none.

  Changes are sent as `output_enter` / `output_leave` with each client's `wl_output`s. A client that
  binds a `wl_output` later gets `output_enter` for the windows on it, and `done` (the
  `on_output_bound` hook).
* **`parent`** (v3): `window::transient_parent_window` (`src/window.rs:466-469`) if the parent is
  listed, else null. A handle whose parent's handle this client does not have yet gets `parent` in
  the update that creates the parent's handle. Handles of one update are created parents first, so
  that happens at once. When a parent closes, its children get `parent(null)` before the parent's
  `closed`.
* **Versions.** State `fullscreen` only goes to v2+ handles, and `parent` only to v3 handles (the
  handle has its manager's version).

### 6.3 Event order

* **New handle:** `toplevel(new id)` on the manager; `title`, `app_id`, `output_enter`…, `state`,
  `parent` (v3, if not null), `done`.
* **Change:** only what changed, then `done`.
* **Window no longer listed:** `closed`. The handle becomes inert; requests on it are ignored except
  `destroy`.
* **`stop`:** `finished` (destructor).

The state array holds `u32` values in native endianness: maximized 0, minimized 1, activated 2,
fullscreen 3 (`wlr:…/wlr-foreign-toplevel-management-unstable-v1.xml:153-166`).

### 6.4 Requests

The target window is the one whose listed identifier the handle carries; inert handles are ignored.

| Request | Skarn |
|---------|-------|
| `activate(seat)` | `activate_window(w, Ftm)` (W13) |
| `close` | `window::send_close` (`src/window.rs:228-237`) |
| `set_maximized` / `unset_maximized` | `maximize_window` / `unmaximize_window` (`src/shell.rs:852-878`) |
| `set_minimized` | `minimize_window` if the window is in the space |
| `unset_minimized` | `restore_window` (it focuses, as the titlebar path does) |
| `set_fullscreen(output)` (v2) | `fullscreen_window_request(w, output)` only if `output` is null or the window's workspace output; otherwise fullscreen on the workspace's output. A window is never moved to another workspace by this request. |
| `unset_fullscreen` (v2) | `unfullscreen_window` |
| `set_rectangle(surface, x, y, w, h)` | `w < 0 \|\| h < 0` → protocol error `invalid_rectangle`; otherwise stored in `FtmHandleData` (`0×0` clears). Nothing uses it in S1. |
| `destroy` | forget the handle |

While Skarn's dialogs are up (`ui.is_modal()`), requests that change focus or stacking wait: they
call the same functions, whose focus changes the UI session already defers (`src/ui/mod.rs:1273-1278`).

### 6.5 Hooks

The handles need to hear about changes that nothing reports today (`[skarn]` §9): state, focus,
outputs, parent, workspace. §16 adds `on_window_changed(window, WindowChange)` and
`on_focus_changed`, which mark this protocol dirty. `update` diffs a freshly built `ToplevelView`
list against what each manager was told, once per loop turn.

---

## 7. hyprland-toplevel-export-v1 (W25, W26; S1.WM.8 and S1.WM.9)

### 7.1 Protocol files

* **Vendored XML:** `qs:src/wayland/screencopy/hyprland_screencopy/hyprland-toplevel-export-v1.xml`
  (BSD-3-Clause, copyright Vaxry) goes to `protocols/protocols/hyprland-toplevel-export-v1.xml`
  unchanged: interface versions 2, requests and events as in the file. The licence header stays in
  the file, and `protocols/README` (new, a few lines) records its origin and licence.
* **`protocols/Cargo.toml`:**
  * `wayland-protocols-wlr = { version = "0.3.12" }`, the version Smithay resolves to (Cargo.lock),
    so the generated code names Smithay's `ZwlrForeignToplevelHandleV1`;
  * features `server = [..., "wayland-protocols-wlr/server"]` and
    `client = [..., "wayland-protocols-wlr/client"]`.
* **`protocols/src/lib.rs`** gets:

```rust
/// `hyprland_toplevel_export_v1` (vendored from Hyprland through Quickshell 0.3.1): toplevel
/// capture addressed by a `zwlr_foreign_toplevel_handle_v1`.
pub mod hyprland {
    pub mod toplevel_export {
        pub mod v1 {
            skarn_protocol!(
                "protocols/hyprland-toplevel-export-v1.xml",
                [wayland_protocols_wlr::foreign_toplevel::v1]
            );
        }
    }
}
```

* **Check:** `cargo tree -i wayland-protocols-wlr` shows a single 0.3.12.

### 7.2 The capture engine gets a second kind of session (S1.WM.8)

The existing machinery (`src/capture/session.rs`) is built around ext-image-copy-capture objects.
Export frames reuse it through two enums:

```rust
// src/capture/session.rs
pub enum SessionResource {
    Ext(ExtImageCopyCaptureSessionV1),
    /// A stream of hyprland export frames: `manager` is the export manager object that asks.
    Export { manager: ObjectId },
}
pub enum FrameResource {
    Ext(ExtImageCopyCaptureFrameV1),
    Export(HyprlandToplevelExportFrameV1),
}
impl FrameResource {
    fn is_alive(&self) -> bool;
    /// ext: transform, damage…, presentation_time, ready. export: flags(0), damage… (unless
    /// `ignore_damage`), ready(tv_sec_hi, tv_sec_lo, tv_nsec).
    fn ready(&self, damage: &[Rectangle<i32, Buffer>], presented: Duration, send_damage: bool);
    /// ext: failed(reason). export: failed (it carries no reason).
    fn failed(&self, reason: FailureReason);
}
```

What changes:

1. **`Session`** (`:328-351`):
   * `resource: SessionResource`;
   * new `counts_as_sharing: bool` — true for ext image sessions; for export sessions it is
     `[capture] indicator_previews`.
2. **`FrameRecord`** (`:400-431`):
   * `resource: FrameResource`;
   * new `ignore_damage: bool` (export);
   * new `constraints: Option<Constraints>`: an export frame's own constraints, sent in its `buffer`
     events.
3. **Constraints and stopping:**
   * `update_constraints` (`:767-793`) on an export session stores the constraints and sends
     nothing (constraints go per frame). It never fails a pending export frame: that frame is drawn
     letterboxed into its buffer by `window_frame_geometry`, which takes the size from the pending
     frame's record for export sessions (`src/capture/render.rs:637-641`).
   * `stop_session` (`:795-816`) sends no `stopped` for export sessions (the protocol has none) and
     fails their pending frames.
4. **Counting:** `active_sessions()` (`:828-831`) counts `is_live() && counts_as_sharing`, so the
   indicator ignores previews by default. `sessions_changed` is only raised for sessions that count.
5. **Delivery:** `frame_ready` and `frame_failed` (`:691-755`) go through `FrameResource`. For export
   frames, `ready` sends damage only when `!ignore_damage` (spec: "sent right before the ready event
   when ignore_damage was not set").

The existing capture harness (`src/capture/tests.rs`) must pass unchanged. That is the acceptance test
of S1.WM.8.

### 7.3 The protocol (S1.WM.9, `src/capture/export.rs`)

* **Global:** `hyprland_toplevel_export_manager_v1` version 2, created in `CaptureState::new` with
  `CaptureGlobalData` (`src/capture/policy.rs`), so it follows `[capture] clients` like the other
  capture globals. `delegate_hyprland_export!` lives in `export.rs` (D7).
* **Streams:**

```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StreamKey {
    manager: ObjectId,
    toplevel: ToplevelId,
    paint_cursors: bool,
}

pub(crate) struct ExportState {
    streams: HashMap<StreamKey, SessionId>,
    /// When each export session last had a frame, for `window_is_captured` (§3.14) and idle
    /// stream pruning.
    last_frame: HashMap<SessionId, Instant>,
}
```

**`capture_toplevel_with_wlr_toplevel_handle(frame, overlay_cursor, handle)`:**

1. The handle's `FtmHandleData` (§6.1) gives the identifier. If there is none, the handle is closed,
   or the window is no longer listed → init the frame and send `failed`.
2. The session for `StreamKey { manager, identifier, overlay_cursor != 0 }`:
   * **none yet:** create one (`SessionResource::Export`, `SessionKind::Image { paint_cursors }`,
     source `CaptureSource::Toplevel(identifier)`) with `add_session`;
   * **it has a frame that is not finished:** this frame gets a throw-away session of its own, which
     is removed when the frame ends. Two concurrent frames of one stream would otherwise break its
     damage tracking. Quickshell never does this (`qs:…/hyprland_screencopy.cpp:63-72`).
3. Constraints come from `CaptureHandler::capture_constraints` (`src/capture/mod.rs:492-506`): the
   window's buffer size, held while it resizes, and the renderer's dma-buf formats. Send:
   * `buffer(format, w, h, stride = 4·w)` for each of `IMAGE_SHM_FORMATS`
     (`src/capture/session.rs:64-69`);
   * `linux_dmabuf(fourcc, w, h)` for each of `IMAGE_FOURCCS` (`:73`) the render device offers
     (none with `SKARN_EXPORT_NO_DMABUF=1`, a kill switch read once);
   * `buffer_done`.
4. The frame record is `Building` with those constraints.

**`capture_toplevel(frame, overlay_cursor, handle: u32)`** (v1, a Hyprland window address): init
the frame, send `failed`.

**`copy(buffer, ignore_damage)`:**

1. A second `copy` → protocol error `already_used`.
2. `check_buffer(buffer, frame constraints)` (`src/capture/session.rs:271-322`) → on any mismatch
   (not shm/dma-buf, size, format, stride) protocol error `invalid_buffer`: the client received the
   size in this very frame.
3. `capture_frame`. It is urgent if `ignore_damage != 0` or the session is `stale` (§ "Captured",
   `src/capture/session.rs:456-470`).
4. From here the capture pass draws it exactly like an ext window frame (`capture_windows`,
   `src/capture/render.rs:539-627`): the probe decides, the dma-buf or shm path draws, and the fence
   finishes it with `ready` or `failed`.

**`destroy` (frame):** as for ext frames (`remove_frame`): a frame being drawn is thrown away and
its damage carried over.

**`destroy` (manager):** every stream of the manager is removed (`remove_session`); frames outlive
their sessions, as ext frames do.

**Pruning:** in the capture pass, an export session with no frame for 5 s is removed, which frees
its staging texture (`renders`, `src/capture/mod.rs:145`).

### 7.4 Behaviour details

* **Hidden and occluded windows** are drawn by the capture pass, not by an output repaint, so a
  window on a hidden workspace produces frames (§3.14). The capture paces its frame callbacks
  (`capture_frame_callbacks`, `src/capture/render.rs:1042-1050`). While frames come, the window is
  not suspended.
* **Minimized windows** freeze on their last frame, as for ext capture (contract D25). A frame with
  `ignore_damage=1` completes with the last buffer. A frame without it waits, pending and never
  `failed`, until the window draws again after it is restored.
* **`failed` is sent only when:**
  * the window is gone;
  * the buffer cannot be rendered into (`Failure::Bind`: a dma-buf with a modifier the renderer
    refuses);
  * a render fails.

  Quickshell ends the preview on `failed` and never retries
  (`qs:…/hyprland_screencopy.cpp:130-133`). A resize therefore never fails a frame: a pending frame
  is letterboxed into its buffer, and the next frame gets the new size.
* **Pointer:** drawn when `overlay_cursor` is set and the pointer is over the window, never over a
  hidden or minimized one (§3.14).
* **Timestamps:** `CLOCK_MONOTONIC` of when the window was drawn, as for ext window captures.
* **Colour:** 8-bit sRGB like every capture (`src/capture/scene.rs:1-9`). Quickshell has no colour
  management (`[qs]` §1.6), so previews on the HDR output are right.

### 7.5 Not implemented (W26)

* **hyprland-toplevel-mapping-v1** maps a wlr handle to a Hyprland window address. Only Quickshell's
  `Quickshell.Hyprland` module uses it (`[port]` §2a H14, `[ipcc]` §1.6), and that module needs the
  Hyprland IPC sockets, which Skarn does not provide (`[port]` §3b "Alternatives"). IPC windows are
  joined to `Toplevel` objects by app id, title and rank instead (W27, §21).
* **hyprland-focus-grab-v1.** The bar popups use `PopupWindow { grabFocus: true }`, which is an
  `xdg_popup.grab` on a layer-rooted popup (`qs:src/window/popupwindow.cpp:63`). L3 (§8.3) makes
  that work, and it is the portable route (`[qs]` §2.11).

---

## 8. Layer shell: L1–L5, popups of layer surfaces, toasts (W28–W33; S1.WM.10)

### 8.1 L1: on-demand focus lost on the next layer commit (W28)

**Defect.** `handle_commit` (`src/layer.rs:250-271`) calls `refocus_layers` on every layer commit
(`:269`). With no exclusive surface and the focus on any layer surface, `refocus_layers` calls
`refocus_topmost` (`:171-181`). A clicked `on_demand` panel therefore loses the keyboard at the next
commit of any layer surface, such as a clock tick or the caret (`[skarn]` §1.4).

**Fix.**

```rust
/// What the last commit of a layer surface said about focus, in the `LayerSurface`'s user data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FocusMemo {
    interactivity: KeyboardInteractivity,
    layer: Layer,
    mapped: bool, // has a buffer
}
```

* `handle_commit` computes the memo, compares it with the stored one (none on the first commit),
  stores it, and calls `refocus_layers` only if it changed.
* `layer_destroyed` (`:236-244`) always calls `refocus_layers`.
* `refocus_layers` becomes:
  1. an exclusive surface (as fixed by W32) takes the keyboard;
  2. otherwise, if the focus is `Layer(l)` and `l` is dead, unmapped or
     `!l.can_receive_keyboard_focus()` (`smithay:src/desktop/wayland/layer.rs:543`), the focus goes
     back (step 4);
  3. otherwise the focus stays: an `on_demand` surface keeps it until a click elsewhere, which
     `update_keyboard_focus` handles (`src/input.rs:656-694`);
  4. **going back:** to `focus_before_layer` if it is alive and shown, else `refocus_topmost`.

  `focus_before_layer: Option<KeyboardFocusTarget>` is a new `Skarn` field. It records the focus
  that a layer surface took the keyboard from in `focus_layer` (`src/layer.rs:153-163`), unless
  that focus was a layer surface itself. The effect: closing a launcher gives the keyboard back to
  the window that had it, not the topmost one.

### 8.2 L2: maximized windows do not grow back (W29)

**Defect.**

* `arrange_layers` (`src/layer.rs:96-110`) re-fits maximized windows only when `LayerMap::arrange()`
  returns true. That happens only when a layer's size or position changed
  (`smithay:src/desktop/wayland/layer.rs:248-433`).
* `unmap_layer` already arranges inside (`:98-109`), so the second `arrange` in `layer_destroyed`
  (`src/layer.rs:241-242`) returns false.
* A commit that changes only `exclusive_zone` never re-fits.
* `docs/ARCHITECTURE.md:415-416` claims re-fit "on map, unmap, commit".

**Fix.**

* A per-output `LastZone(Cell<Option<Rectangle<i32, Logical>>>)` in the `Output`'s user data.
* `arrange_layers` compares `layer_map_for_output(output).non_exclusive_zone()`
  (`smithay:…/layer.rs:136`) with it after arranging, and re-fits when either `changed` or the zone
  differs.
* The re-fit is `remaximize` of the maximized members of the workspaces the output shows (§3.15).
  Today it re-fits every maximized window of every output (`src/layer.rs:99-107`).
* The ARCHITECTURE text is corrected in S1.WM.17.

### 8.3 L3: popup grabs whose root is a layer surface (W30)

**Defect.** `XdgShellHandler::grab` (`src/shell.rs:1274-1325`) returns early when the popup's root
is not a window (`:1283-1289`). Quickshell's `PopupWindow { grabFocus: true }` sends exactly that
grab (`[qs]` §2.2).

**Fix** (in `grab`):

1. Find the root surface (`find_popup_root_surface`).
   * If it belongs to a window, keep today's path.
   * Else if `layer_for_surface(&root)` (`src/layer.rs:75-77`) finds a layer surface, use
     `root = KeyboardFocusTarget::Layer(layer)`.
   * Otherwise return.
2. The modal-dialog check (`:1293-1300`) applies only to windows. The `ui.is_modal()` check
   (`:1276-1279`) and the new session-lock check (refuse and send `popup_done` while locked, §9)
   apply to both.
3. The grab root must satisfy `PopupManager::grab_popup`, which only asserts that the root's
   surface is the popup's root (`smithay:src/desktop/wayland/popup/manager.rs:58-74`).
   `From<KeyboardFocusTarget> for WlSurface` (`src/state.rs:190-196`) already covers `Layer`.
   Update its comment: the root may be a layer surface.
4. The keyboard is grabbed whatever the layer's `keyboard_interactivity`. xdg-shell says the
   topmost grabbing popup has the keyboard, and a bar with `none` still needs Esc in its popup
   (`[port]` §1 `BarPopup.qml:66`). The layer-shell text says interactivity "is inherited by child
   surfaces set by the get_popup request" (`[qs]` §2.2). Skarn reads that as the popup's *passive*
   focus policy, not a veto on an explicit grab. §20 lists this deviation.
5. **When the grab ends,** Smithay puts the keyboard back on the grab root
   (`smithay:src/desktop/wayland/popup/grab.rs:371-378`), which may be a bar that must not have it.
   Before the grab, record `focus_before_layer` (§8.1) if the root is a layer surface. At the end,
   `refresh_focus` (`src/state.rs:702-716`) gets a case: the focus is `Layer(l)`, `l` cannot take
   the keyboard, and the keyboard is not grabbed → go back as in §8.1 step 4.

**Pointer behaviour** needs no change. Smithay's `PopupPointerGrab` keeps delivering to surfaces of
the same client and dismisses on others (`[port]` §8), so a click on the bar keeps the popup, and
Quickshell toggles it.

**Serials.** `grab` validates serials only against an existing grab (`src/shell.rs:1305-1324`), so a
popup opened from `qs ipc call` (stale serial) is accepted, which is what the port wants.

### 8.4 L4: window menus under the bar (W31)

**Defect.**

* Windows and their popups are drawn and hit-tested below the top layer
  (`src/backend/render_elements.rs:559-579`, `src/decor/mod.rs:1056-1072`).
* `unconstrain_popup` keeps a window's popup inside the union of its outputs
  (`src/shell.rs:1145-1168`).

A context menu near the bottom bar therefore opens under the bar.

**Fix.** The constraint rectangle becomes the union of `work_area(output)` over the window's outputs,
and the output geometry for a fullscreen window, whose output shows no top layer. The positioner
flips or slides the menu above the bar (default constraint adjustments). A client that forbids
adjustment can still overlap. Drawing window popups above the top layer was considered and rejected:
it would split `AsRenderElements for Window` and the hit-test order for little gain.

Layer popups keep the output constraint (`src/shell.rs:1171-1189`): they sit above windows anyway.

### 8.5 L5: exclusive focus through a fullscreen window, and layer order across outputs (W32)

**Defect.**

* `exclusive_layer` (`src/layer.rs:138-150`) loops outputs first, so a Top surface on output 1 beats
  an Overlay surface on output 2.
* It ignores fullscreen: a Top surface hidden under a fullscreen window keeps the keyboard.
* The spec limits exclusive focus to surfaces "above the shell surface layer" and gives it to the
  top-most (`[skarn]` §1.4).

**Fix.**

```rust
pub fn exclusive_layer(&self) -> Option<LayerSurface> {
    if self.lock.is_locked() { return None; }                         // §9
    let outputs = /* the focused output first, then the others in layout order */;
    for layer in [Layer::Overlay, Layer::Top] {
        for output in &outputs {
            if layer == Layer::Top && crate::shell::fullscreen_window(output).is_some() { continue; }
            let map = layer_map_for_output(output);
            if let Some(s) = map.layers_on(layer).rev().find(|s|
                s.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
                && has_buffer(s.wl_surface())) { return Some(s.clone()); }
        }
    }
    None
}
```

The `has_buffer` check (the one `src/capture/toplevels.rs:149-152` uses) keeps a surface that has
not mapped from taking the keyboard.

### 8.6 Toasts under fullscreen (W33)

No code change is needed:

* **What is drawn.** With a fullscreen window, an output draws only the overlay layer and the
  window's dialogs above it (`src/backend/render_elements.rs:510-553`). Top, bottom and background
  are hidden.
* **Hit-testing** mirrors this (`src/decor/mod.rs:1030-1054`).
* **The port** puts toasts on `WlrLayer.Top` (`[skarn]` §1.3), so they never cover a fullscreen
  game or video. Lock screens, OSDs and the polkit dialog stay on Overlay.
* **What changes with S1:** fullscreen is per workspace (§3.11). A fullscreen window on a hidden
  workspace no longer hides the bar. A shown special workspace makes the output composite normally.

---

## 9. ext-session-lock-v1 (W34–W37; S1.WM.13)

### 9.1 Pieces

**Smithay's protocol side** (`smithay:src/wayland/session_lock/`):

* global creation with a filter (`mod.rs:79`);
* the handler with `lock`, `unlock`, `new_surface` and `ack_configure` (`:161-183`);
* `SessionLocker::lock()` sends `locked`, and dropping it sends `finished` (`:185-225`);
* role, duplicate-output, buffer and size checks (`lock.rs:53-179`);
* `unlock_and_destroy` (`lock.rs:181-189`).

**Skarn:**

> **Contract (A31).** `src/lock.rs` exists from WM.2 with `LockView`, `lock_view` (answering
> `None`) and `Skarn::is_locked` (answering `false`); WM.13 replaces the bodies and adds
> everything else below. The same holds for `src/power.rs` (`OutputPower`, `PowerCause`,
> `output_power` answering `On`), which WM.14 fills (§11).

* `src/lock.rs`: `LockState`, the state machine, `LockView`, and the `SessionLockHandler` impl;
* `delegate_session_lock!(Skarn)`;
* `src/lock/tests.rs`: the harness.

```rust
pub struct LockState {
    manager: SessionLockManagerState,
    phase: LockPhase,
    /// Lock surfaces by output name.
    surfaces: HashMap<String, LockSurface>,
    /// The keyboard focus to give back at unlock (updated by focus requests while locked).
    restore_focus: Option<KeyboardFocusTarget>,
    generation: u64,
    wait_timer: Option<RegistrationToken>,
    color: Color32F,                     // [lock] color
    recovery: Option<Command>,           // [lock] recovery
    /// `SessionLockHandler::unlock` was called; resolved by `lock_refresh` (§9.2).
    unlock_pending: bool,
    /// The focus went to a non-lock surface while locked; `lock_refresh` corrects it (§9.5).
    refocus: bool,
}

pub enum LockPhase {
    Unlocked,
    /// Blanked; `locked` not sent yet.
    Locking { locker: SessionLocker, client: ClientId, since: Instant, generation: u64 },
    /// `locked` sent; `lock` is the client's object.
    Locked { lock: ExtSessionLockV1, client: ClientId, generation: u64 },
    /// The locker died while locked (or while locking): stays locked until a new locker unlocks.
    Abandoned { generation: u64 },
}

/// In every `Output`'s user data while locked; read by `output_elements_at`.
#[derive(Debug, Default)]
pub struct LockedOutput(RefCell<Option<LockView>>);

#[derive(Clone, Debug)]
pub struct LockView {
    pub surface: Option<WlSurface>,      // the output's lock surface once it has a buffer
    pub color: Color32F,
    pub generation: u64,
}

pub fn lock_view(output: &Output) -> Option<LockView>;

impl Skarn {
    pub fn is_locked(&self) -> bool;    // any phase but Unlocked
}
```

**Global.** `ext_session_lock_manager_v1` v1 (Smithay's version, `mod.rs:69`). Filter:
`matches!(client_class(c), ClientClass::Regular)`, so the portal, its dialogs, sandboxed clients and
XWayland never see it.

### 9.2 State machine

| Event | From | To and actions |
|-------|------|----------------|
| `lock(locker)` | `Unlocked` | `Locking`, `generation += 1`, `start_lock()` (§9.3) |
| `lock(locker)` | `Abandoned` | `Locking` with the same generation (already blanked). A new locker takes over (spec `:118-120`). |
| `lock(locker)` | `Locking` or `Locked` with a live locker | drop `locker` → `finished` (the spec's "decides that the locked event will not be sent") |
| every output qualifies (§9.4) | `Locking` | `locker.lock()` → `Locked` |
| `unlock()` | `Locked` | only sets `unlock_pending`; `lock_refresh` in the same loop turn decides (below) |
| the locker's `ExtSessionLockV1` is no longer alive (polled in `lock_refresh`, §16) | `Locking` or `Locked` | `Abandoned`: every output shows `color`, `recovery` is started once through `Skarn::spawn` (`src/config/mod.rs:1020-1031`), `error!` logged |
| a new output while locked | any locked phase | gets a `LockView` with no surface; the locker is expected to add a surface (Quickshell does, `[qs]` §2.5) |
| an output removed | any | its surface forgotten (Smithay's duplicate-output bookkeeping is per `wl_output` resource) |

**Why `unlock()` is not trusted directly.** Smithay's `unlock_and_destroy` handler posts
`invalid_unlock` to a client whose lock was never `locked`, but then clears its bookkeeping and calls
`SessionLockHandler::unlock()` all the same (`smithay:…/session_lock/lock.rs:181-189`). The handler
gets no argument saying which lock asked. A denied second locker could therefore unlock the session.
`lock_refresh` resolves `unlock_pending` against the phase `Locked { lock, client }`:

* `lock` is no longer alive (destroyed by `unlock_and_destroy`) and `client` is still connected
  (`display_handle.backend_handle().get_client_data(client).is_ok()`) → `Unlocked`,
  `finish_unlock()` (§9.7);
* `client` is gone (it was killed by a protocol error) → `Abandoned`;
* `lock` is still alive → the request came from another client: `warn!`, stay locked.

In every case `unlock_pending` is cleared. In `Locking` or `Abandoned` it is ignored.

**`new_surface(surface, wl_output)`:**

* Find the `Output` (`Output::from_resource`). If it is unknown, or the phase is not `Locking` or
  `Locked` of this surface's client, ignore it: it is never shown.
* Otherwise set the pending size to the output's logical size (`space.output_geometry(output).size`)
  with `surface.with_pending_state(|s| s.size = Some(..))`. Smithay sends the initial configure
  right after the handler returns (`lock.rs:176-179`).
* When the output's mode, scale or transform changes while locked, send the new size (the output
  change path in `src/backend/apply.rs` calls `lock_output_changed(output)`).

**Commit.** `shell::handle_commit` (`src/shell.rs:1562-1615`) first asks `lock::handle_commit(state,
surface)`. For a lock surface it:

* records the surface in its output's `LockView` once it has a buffer (`None` for a null buffer);
* schedules a repaint of that output;
* returns true.

### 9.3 Blanking at once (`start_lock`)

1. Store a `LockView { surface: None, color, generation }` in every output's `LockedOutput`, and
   reset their buffers (`backend.reset_buffers`) so that the next frame is complete. Schedule a
   repaint of every output.
2. End everything the user was doing:
   * `self.ui_suspend()` (§9.6);
   * popup grabs are dismissed (the loop of `ui_focus_before`, `src/ui/mod.rs:1691-1708`, for the
     focused popup's root);
   * `pointer.unset_grab` ends move and resize grabs and drags (`ClientDndGrabHandler::dropped`
     clears the icon, `src/state.rs:1269-1272`);
   * `portal.grabs.release_all(now)` releases global shortcuts (as `src/ui/mod.rs:1724`);
   * pointer constraints are deactivated (focus leaves the constrained surface).
3. Keyboard: remember the current focus in `restore_focus`, and set the focus to `None` until a
   lock surface maps. Every client gets `leave`.
4. Pointer: `refresh_pointer_focus()`. `surface_under` now only finds lock surfaces (§9.5).
5. Arm a 500 ms timer (`LOCK_SURFACE_WAIT`) that re-checks §9.4.
6. `on_lock_changed(true)` (§16).

### 9.4 When `locked` is sent

`locked` is sent at the first check where **every** output passes one of:

* **powered off** (§11): it shows nothing;
* **session inactive** (`backend.session.is_active()` false: another VT has the display);
* **presented a locked frame:** its `SurfaceData.lock_presented >= generation` (§9.5), **and**
  either its `LockView.surface` was in that presented frame, or 500 ms have passed since `since`.

**Checks run** at every `frame_finish` of an output with `lock_queued` set, when the timer fires,
when an output is removed or powered off, and on session activation. The rule matches the spec: a
locked frame, from a lock surface or the compositor's blanking, has been presented on every output,
and waiting for the client's surfaces has a limit (`wp:…/ext-session-lock-v1.xml:84-103`).

**Bookkeeping in the backend** (`src/backend/surface.rs`):

* `SurfaceData` gets `lock_queued: Option<(u64, bool)>` (generation, had a surface) and
  `lock_presented: (u64, bool)`.
* `render_frame` (`:576-707`) reports through `RenderOutcome` (`:518-527`, new field
  `locked: Option<(u64, bool)>`) whether it drew a `LockView`, and `render_surface` stores it in
  `lock_queued` when the frame was queued.
* `frame_finish` (`:1041-1170`) moves `lock_queued` into `lock_presented` after a successful
  `frame_submitted`, then calls `self.lock_check()`.

### 9.5 Rendering and input while locked

**Rendering** (`src/backend/render_elements.rs`). `output_elements_at` (`:498-581`) starts with:

```rust
if let Some(view) = crate::lock::lock_view(output) {
    let mut content = OutputContent::default();
    let mut elements = custom;                            // pointer (+ drag icon: none while locked) + overlays
    if let Some(surface) = view.surface.as_ref().filter(|s| s.alive()) {
        // the surface tree at the output's origin, tagged with its descriptions, like layer surfaces
        elements.extend(lock_surface_elements(surface, renderer, scale, output_color, &mut content));
    }
    return (elements, view.color, content);
}
```

* Because this is `output_elements_at`, every output capture (`src/capture/scene.rs:129-169`), the
  all-outputs mirrors and output thumbnails show the lock scene. A screencast of a monitor shows the
  lock screen, not the desktop (W35).
* Window captures and export frames are drawn from `window_scene`, which is not affected. A capture
  of one window goes on while locked. §20 lists this decision.
* **Overlays** (`src/backend/overlay.rs:69-96`): while `ui.suspended`, only the sharing indicator.
  The debug strip and the dialogs are left out.
* **Per-surface bookkeeping:**
  * `pre_repaint` (`src/state.rs:746-791`) visits the output's lock surface tree (commit timing);
  * `post_repaint` (`:795-880`) sends it frame callbacks, dma-buf feedback and fractional scale
    (`with_fractional_scale`, as for layers);
  * `update_primary_scanout_output` (`:886-914`) and `take_presentation_feedback` (`:917-945`) visit
    it too.

  Each gets an extra `lock_surface: Option<&WlSurface>` argument or reads `lock_view(output)`.

**Pointer.**

* `pointer_target` (`src/decor/mod.rs:1030-1075`) starts with: if locked, the lock surface of the
  output under `pos` (`surface_under` over its tree at the output's origin) or `None`.
* No decoration, layer or window is reachable. `update_keyboard_focus` (`src/input.rs:643-696`)
  gets a first branch while locked:
  * a click on a lock surface focuses it (`KeyboardFocusTarget::Lock`), so a click on another
    output's lock surface moves the keyboard there;
  * any other click leaves the focus alone. Without this branch, the "nothing under the pointer"
    case at `:683-694` would clear the focus.

**Keyboard.**

* **Focus.** `KeyboardFocusTarget` gets a variant `Lock(WlSurface)`. `surface()`, `IsAlive`,
  `WaylandFocus`, `KeyboardTarget` and `From<KeyboardFocusTarget> for WlSurface`
  (`src/state.rs:117-240`) are extended.
* The first lock surface to map on the focused output (else any) gets the focus.
* **Key filter.** `KeyFilter` (`src/input.rs:165-214`) gets `locked: bool`. While locked:
  * VT keysyms switch;
  * binds with `when-locked = true` fire;
  * everything else goes to the focused lock surface.

  Skarn's dialogs and global shortcuts are skipped.
* **Focus paths.** Every path that sets the keyboard focus returns early while locked, storing its
  wish in `restore_focus`: `focus_window` (`src/state.rs:661-692`), `refocus_topmost` (`:718-741`),
  `refresh_focus` (`:702-716`), `focus_layer` / `refocus_layers` (`src/layer.rs:153-183`),
  `ui_end_session` (`src/ui/mod.rs:1731-1768`) and `activate_window` (§3.12).
* **Safety net.** In `SeatHandler::focus_changed` (`src/state.rs:1200-1206`): if locked and the new
  focus is neither `Lock` nor `None`, log `error!` and set `lock.refocus = true`. Setting the focus
  again from inside the callback that reports it is avoided: Smithay calls it from `set_focus`.
  `lock_refresh` (§16), in the same loop turn, gives the keyboard back to the lock surface. The key
  filter never delivers keys to a non-lock surface in between, because while locked it only
  forwards to the focus when that is `Lock`.

**Other requests while locked:**

* `xdg_popup.grab` is refused with `popup_done` (§8.3);
* `begin_move` and `begin_resize` return early, as for modal dialogs (`src/shell.rs:1046-1049,1093-1096`);
* the drag icon is not drawn, and `ClientDndGrabHandler::started` returns early as it does for
  dialogs (`src/state.rs:1247-1252`);
* xdg-activation only records `restore_focus` (§12);
* workspace actions apply to the model and the space, and their focus goes to `restore_focus`.

### 9.6 Skarn's dialogs while locked

`Ui` (`src/ui/mod.rs`) gets `suspended: bool`:

* **`ui_suspend()`**, if a dialog is up:
  * `keyboard.unset_grab`, `pointer.unset_grab`;
  * `suspended = true`;
  * `is_modal()` returns false while suspended, so the shell and the key filter behave as without
    dialogs;
  * `output_elements` draws nothing;
  * `ui_apply` shows no next dialog;
  * new dialogs are queued as usual (`MAX_MODALS`).
* **`ui_resume()`** at unlock:
  * `suspended = false`;
  * `ui_take_seat(true, true)` (`src/ui/mod.rs:1794-…`);
  * `ui.reshown(now)` (`:947-957`), which re-arms the 500 ms activation guard so that keys typed
    into the lock screen cannot land on Allow;
  * the dialog is repainted.

A dialog whose owner went away while locked is dropped as today (`remove_owner`, `:802-810`).

### 9.7 Unlock (`finish_unlock`)

1. Clear every `LockedOutput`, reset buffers, repaint every output. Forget the surfaces.
2. `ui_resume()`, if suspended.
3. Keyboard: `restore_focus` if alive and shown (the test `ui_focus_shown` uses,
   `src/ui/mod.rs:1662-1685`), else `refocus_topmost`. Then `refresh_pointer_focus()`.
4. `on_lock_changed(false)`.

### 9.8 Other interactions

* **Idle** (§10): inhibitors are ignored while locked; notifications keep running, so the port's
  600 s DPMS works on the lock screen.
* **DPMS** (§11): an output powered off while locking counts as blanked.
* **Captures:** new sessions may start while locked, since only clients can ask. Output sessions
  show the lock scene (W35).
* **Recovery.** VT switching always works. From a TTY the user can start a new locker against the
  session (`WAYLAND_DISPLAY=wayland-1 <locker>`), which takes over (W37), and unlock with it.
  `[lock] recovery` automates that.

---

## 10. Idle: ext-idle-notify-v1, idle-inhibit, inhibition by IPC (W38, W39; S1.WM.15)

> **Contract (A8, A20).** Activity reaches `notify_activity` through the hook
> `on_user_activity(kind)` (created by TEST.2, called by the seat pipeline for physical input and by
> the virtual keyboard and pointer, never for IPC input or the typist), not by a call in
> `process_input_event`. IPC inhibitors are held with the IPC action `inhibit-idle` (one per
> connection, `IdleInhibitOwner(conn)`, released by the `on_ipc_connection_closed` hook; binds
> share `IdleInhibitOwner(0)`); WM.15 adds its arm. WM.15 also keeps `window::set_inhibits_idle`
> current for the IPC's `Window.idle_inhibiting`, and its body of `on_user_activity` records the
> clock time of the activity for `Skarn::last_activity_ms()` (the IPC's
> `SessionState.last_activity_ms`, 00 A36). `src/idle.rs` with `IdleInhibitOwner`,
> `IdleInhibitorInfo`, `idle_inhibited`, `idle_inhibitors` and `last_activity_ms` exists from WM.2
> as placeholders (00 A31); WM.15 replaces their bodies and adds the rest.

* **Code:** `src/idle.rs`, with `IdleState` in a Skarn field `idle`.

```rust
pub struct IdleState {
    notifier: IdleNotifierState<Skarn>,          // smithay:src/wayland/idle_notify/mod.rs:111
    _inhibit: IdleInhibitManagerState,           // smithay:src/wayland/idle_inhibit/mod.rs:56
    inhibitors: HashSet<WlSurface>,              // from IdleInhibitHandler::inhibit / uninhibit
    ipc: HashMap<IdleInhibitOwner, String>,      // owner → reason, for the IPC
    last_activity: Option<Instant>,              // throttle
    inhibited: bool,                             // last value handed to the notifier
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdleInhibitOwner(pub u64);            // allocated by the IPC area per connection or request

impl Skarn {
    /// Real input or IPC synthetic input: resets the idle timers (at most every 16 ms).
    pub fn notify_activity(&mut self);
    pub fn set_ipc_idle_inhibit(&mut self, owner: IdleInhibitOwner, reason: Option<String>); // None releases
    pub fn idle_inhibited(&self) -> bool;
    pub fn idle_inhibitors(&self) -> Vec<IdleInhibitorInfo>; // surface windows' identifiers + IPC reasons, for the IPC
    pub(crate) fn idle_refresh(&mut self);                     // §16
}
```

* **Activity.** `process_input_event` (`src/input.rs:218-232`) calls `notify_activity()` first, for
  every event type it handles. The call reaches
  `IdleNotifierState::notify_activity(&self.seat)` (`smithay:…/idle_notify/mod.rs:229`) at most once
  per 16 ms, because every call re-arms every notification's timer. `resumed` is late by at most
  16 ms.
* **Inhibitors.** `IdleInhibitHandler::inhibit(surface)` and `uninhibit(surface)`
  (`smithay:…/idle_inhibit/mod.rs:124-134`) only maintain the set. Dead surfaces are pruned by
  `idle_refresh`.
* **`idle_refresh`**, once per loop turn (§16):

  ```
  inhibited = !locked && (!ipc.is_empty() || inhibitors.iter().any(visible))
  ```

  **visible** means one of:
  * the surface's root is a window in the space that overlaps a powered-on output;
  * it is a layer surface mapped on a powered-on output;
  * it is a popup of one of those.

  A change calls `set_is_inhibited(inhibited)` (`:129`) and `on_idle_inhibit_changed`. Quickshell's
  `respectInhibitors: true` default uses `get_idle_notification`, which honours this (`[qs]` §2.6).
* **Globals.** `ext_idle_notifier_v1` v2 and `zwp_idle_inhibit_manager_v1` v1 for every client.
  Smithay's constructors have no filter; §15 explains why that is acceptable.
* **IPC inhibitors** are released by the IPC area when their connection closes
  (`set_ipc_idle_inhibit(owner, None)`), so a crashed script cannot keep the screen on for ever.

---

## 11. Output power: DPMS and wlr-output-power-management-v1 (W40; S1.WM.14)

> **Contract (A7, A8).** This area owns DPMS; 02 §19.6 is not built. The backend calls go through
> TEST.1's `OutputSink`: `OutputSink::set_power(on)`, whose `Drm` arm is `clear()` /
> `reset_buffers` as below and whose `Headless` arm (also WM.14, TEST.3 having landed) sets
> `HeadlessSink::powered` so that nothing is rendered and a readback is black. The wake rule runs in
> the body of the `on_user_activity` hook (§10 note), not in `process_input_event`. WM.14 adds the
> `set-output-power` arm to `run_action` and the `[idle]` table to `src/power.rs`.

### 11.1 Backend

* **Code:** `src/power.rs` (state machine, protocol and API), plus `src/backend/surface.rs`.

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputPower { On, Off }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerCause { Ipc, Protocol, Bind, Wake }

/// In SurfaceData (src/backend/surface.rs:249-282).
#[derive(Debug, Default)]
pub struct PowerState {
    pub mode: OutputPower,                 // On by default
    pub pending: Option<OutputPower>,      // waiting for the flip in flight
    pacer: Option<RegistrationToken>,      // 1 Hz frame-callback timer while off
    pub held_color: bool,                  // a colour change arrived while off
}

impl Skarn {
    pub fn set_output_power(&mut self, output: &Output, mode: OutputPower, cause: PowerCause);
    pub fn set_all_outputs_power(&mut self, mode: OutputPower, cause: PowerCause);
    pub fn output_power(&self, output: &Output) -> OutputPower;
}
```

**Off** (`set_output_power(o, Off)`):

1. If already `Off`, or `pending == Some(Off)`, do nothing.
2. If a flip is pending (`SurfaceData::frame_pending`, `src/backend/surface.rs:328-330`), set
   `pending = Some(Off)`. `frame_finish` applies it right after `frame_submitted` (next to the colour
   change at `:1132-1160`). An atomic modeset while a flip is outstanding would fail.
3. Otherwise `drm_output.with_compositor(|c| c.clear())`
   (`smithay:src/backend/drm/output.rs:702-710`, `…/drm/compositor/mod.rs:4062-4077`). This disables
   the CRTC and connector with an `ALLOW_MODESET` commit (`…/drm/surface/atomic.rs:948-987`). An
   error other than `DeviceInactive` is logged, and the output stays `On`.
4. `mode = Off`. Remove the repaint and vblank-throttle timers (`take_timers`, `:445-455`). Insert
   the pacer.
5. `on_output_power_changed(o)`.

**While off:**

* `render_surface` (`:858-1023`) returns at once. `schedule_repaint_*` (`:710-814`) skips the output.
* The capture output hook never runs for it: output captures of it stall, as the screen does.
* The **pacer** (1 Hz) calls `pre_repaint` and `post_repaint` for the output with empty
  `RenderElementStates`. Clients waiting for frame callbacks, fifo barriers or commit-timing
  deadlines on that output make progress at 1 Hz instead of hanging, as covered windows already do
  (`throttle = 1 s`, `src/state.rs:803`).
* `request_color_state` for it records the target and sets `held_color`: a connector-property commit
  on a disabled CRTC is not attempted (`src/backend/hdr.rs`).
* Session activation after a VT switch (`reset_scheduling`, `:435-441`) leaves it off. That takes
  work: on `ActivateSession` Skarn calls `drm_output_manager.activate(false)`
  (`src/backend/mod.rs:383-406`), which re-reads each CRTC's state from the kernel
  (`smithay:src/backend/drm/output.rs:509-520`), i.e. the state the other VT left, normally lit;
  and the output manager's bandwidth fallbacks in `initialize_output`, `use_mode` and
  `try_to_restore_modifiers` (`smithay:…/drm/output.rs:725-800, 917-938`, reached on hotplug, a
  mode change or `configure-output`) submit and commit a frame on **every** compositor of the
  device, a cleared one included, which re-enables its CRTC. So right after `activate()` in
  `ActivateSession` (one call line in `src/backend/mod.rs`) and after every call into the output
  manager that can fall back (in `src/backend/device.rs`), `reclear_powered_off(node)` runs
  `with_compositor(|c| c.clear())` again for every surface whose `PowerState.mode` is `Off`, and
  `reapply_output_color` skips them (their `held_color` stays set for the way back on). TTY T25b
  (00 §3.2) checks the VT case.

**On:**

1. `mode = On`, remove the pacer.
2. `drm_output.reset_buffers()`, `mark_color_reapply(node)` (`src/backend/hdr.rs:1115`), apply a
   held colour target.
3. `schedule_render_now`. The next `queue_frame` re-enables the CRTC; that is the documented way
   back (`smithay:…/compositor/mod.rs:4062-4065`).
4. `on_output_power_changed(o)`.

**Wake** (in `process_input_event`, before dispatch): if any output is `Off`, and the event is a key
press with `[idle] wake_on_key`, or a pointer motion, button or axis event with `wake_on_pointer`,
then `set_all_outputs_power(On, Wake)`. The event is still delivered.

**Output removed while off:** the timers go with the surface (`remove_output`,
`src/backend/device.rs:566-620`).

**Lock** (§9.4): off outputs count as blanked.

### 11.2 wlr-output-power-management-v1

* **Bindings:** `smithay::reexports::wayland_protocols_wlr::output_power_management::v1::server::{zwlr_output_power_manager_v1,
  zwlr_output_power_v1}` (`wlr:src/lib.rs:113-128`).
* **Global:** `zwlr_output_power_manager_v1` v1, filter Regular (§15). It is created in
  `OutputPowerState::new` (`src/power.rs`).

| Request | Effect |
|---------|--------|
| `get_output_power(id, wl_output)` | init with the output's name; send `mode` at once (on 1 / off 0). An inert or unknown `wl_output` → `failed`. |
| `set_mode(mode)` | an unknown value → protocol error `invalid_mode` (1); else `set_output_power(output, mode, Protocol)` |
| `destroy` | forget it |

* **Events:** every live object for an output gets `mode(new)` from `on_output_power_changed`, after
  the change took effect (deferred ones when `frame_finish` applies them). An output that is removed
  sends `failed` to its objects.
* **Exclusivity:** several clients may hold objects for one output. The spec's "another client
  already has exclusive control" is not used.
* **Why implement it:** it is small, and `wlopm` and other tools use it. The user's lock module will
  use the IPC action (`[port]` §2b C5).

### 11.3 Action

`{ set-output-power = … }` (§4.1) calls `set_output_power` or `set_all_outputs_power` with `Bind` or
`Ipc`. `"toggle"` means: all outputs `On` if any is `Off`, else `Off`.

---

## 12. xdg-activation-v1 and urgency (W41, W42; S1.WM.12)

### 12.1 Code

* `src/activation.rs`, with `ActivationState` in a Skarn field `activation`.
* Smithay's `XdgActivationState::new` (`smithay:src/wayland/xdg_activation/mod.rs:180`) creates the
  global, v1, for every client (§15), and `delegate_xdg_activation!` (`:286`).
* `docs/ARCHITECTURE.md:283-284` ("XdgActivation is omitted for now") is updated.

### 12.2 Tokens

```rust
/// Stored in `XdgActivationTokenData::user_data` when the token is created.
#[derive(Debug)]
pub struct TokenGrant(pub bool);

pub const ACTIVATION_TOKEN_TTL: Duration = Duration::from_secs(10);
pub const TOKEN_MAX_AGE: Duration = Duration::from_secs(60);   // tokens older than this are pruned
```

**`token_created(token, data)`** (`:244-273`) always returns true, so that an ungranted token still
leads to urgency. It stores `TokenGrant(g)`, where `g` is true iff all of these hold:

1. `data.client_id` is the client of the current keyboard focus. For a popup or layer surface, its
   client.
2. `data.serial` is `Some((serial, seat))` for Skarn's seat, and `serial` is no older than the
   keyboard's last `enter` (`KeyboardHandle::last_enter`, `smithay:src/input/keyboard/mod.rs:1163`),
   compared with `Serial::is_no_older_than`.
3. Skarn's dialogs are not up and the session is not locked.

**Tokens for children.** `Skarn::spawn` (`src/config/mod.rs:1020-1031`) creates one with
`create_external_token(XdgActivationTokenData::default())` (`:199-208`), sets `TokenGrant(true)`,
and adds `XDG_ACTIVATION_TOKEN=<token>` and `DESKTOP_STARTUP_ID=<token>` to that child's
environment. This covers `[general] startup` and `spawn` binds. The portal child gets none.

**Pruning.** `retain_tokens` (`:223-229`) drops tokens older than `TOKEN_MAX_AGE`. It runs once per
`token_created` and once per `request_activation`.

### 12.3 `request_activation(token, data, surface)`

1. Remove the token (single use).
2. Find the window: `window_for_surface(&root_surface(surface))`. Layer surfaces and unknown surfaces
   are ignored.
3. If the grant is true and `data.timestamp.elapsed() <= ACTIVATION_TOKEN_TTL`:
   `activate_window(window, Protocol)` (§3.12), which switches or pulls its workspace, restores it,
   raises it and focuses it.
4. Otherwise, if the window does not have the keyboard focus: `window::set_urgent(window, true)`.

### 12.4 Urgency (`src/window.rs`)

```rust
/// In the window's user data.
pub fn set_urgent(window: &Window, urgent: bool) -> bool;   // true if it changed
pub fn is_urgent(window: &Window) -> bool;
```

**Sources:**

* §12.3 step 4;
* a window that joins a hidden workspace (§3.6);
* **X11:** `property_notify(WmWindowProperty::Hints)` (`src/xwayland.rs:546-560`, which today returns
  on everything but title and class) reads `surface.hints().map(|h| h.urgent)`
  (`smithay:src/xwayland/xwm/surface.rs:392-394`; `x11rb::properties::WmHints::urgent`).

**Clearing:** `focus_window` of the window, or any keyboard focus on it (`on_focus_changed`, §16),
clears it.

**Effects:**

* every change calls `on_window_changed(window, URGENT)`;
* the workspace's `urgent` (§3.17 `WorkspaceInfo`, ext-workspace `state` bit 2) is derived: any
  member urgent;
* the IPC exposes both, and the port's bar reads them (`[port]` §3a H13).

---

## 13. Selections: compositor-owned selection, primary selection, data-control (W43, W44; S1.WM.11)

### 13.1 Where it lives

`src/selection.rs`, with tests in `src/selection/tests.rs`. It moves the `SelectionHandler` impl out
of `src/state.rs:1219-1238` (subsystem rule D7). State in a Skarn field `selection`:

```rust
pub struct SelectionState {
    primary: PrimarySelectionState,                                   // primary_selection/mod.rs:113
    _ext_control: ext_data_control::DataControlState,                 // ext_data_control/mod.rs:79
    _wlr_control: wlr_data_control::DataControlState,                 // wlr_data_control/mod.rs:81
    writers: usize,                                                   // live SelectionWriters
    next_owned: u64,
}
```

**Constructors:**

* `PrimarySelectionState::new::<Skarn>(dh)`, for every client;
* `ext_data_control::DataControlState::new::<Skarn, _>(dh, Some(&primary), may_control_selection)`;
* `wlr_data_control::DataControlState::new::<Skarn, _>(dh, Some(&primary), may_control_selection)`
  (v2, as Qt requires, `[qs]` §2.9).

`may_control_selection(client) = client_class(client) == ClientClass::Regular` (§15).

Both data-control modules name their trait `DataControlHandler` and their state `DataControlState`.
Import them as `ext_data_control::{DataControlHandler as ExtDataControlHandler, DataControlState as
ExtDataControlState}` and the same for wlr. Delegates: `delegate_primary_selection!`,
`delegate_ext_data_control!` (`:240`), `delegate_data_control!` (`:245`).

### 13.2 User data and the owned selection

```rust
#[derive(Clone, Debug)]
pub enum SkarnSelection {
    /// An X client owns it; Skarn relays reads to the XWM.
    X11,
    /// Skarn owns it (a screenshot, OCR text).
    Owned(Arc<OwnedSelection>),
}

#[derive(Debug)]
pub struct OwnedSelection {
    pub id: u64,
    /// (mime types, bytes): every mime type of an entry reads the same bytes.
    pub entries: Vec<(Vec<String>, Arc<[u8]>)>,
}

pub const TEXT_MIME_TYPES: [&str; 5] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"];
pub const MAX_OWNED_BYTES: usize = 256 << 20;   // larger offers are refused (logged)

impl OwnedSelection {
    pub fn text(text: &str) -> Self;                      // TEXT_MIME_TYPES → UTF-8 bytes
    pub fn png(bytes: Arc<[u8]>) -> Self;                 // ["image/png"]
}

/// The screenshot area's shape (`03-screenshot.md` §11), a thin wrapper over the above.
pub enum CompositorSelection { Png(Arc<[u8]>), Text(Arc<str>) }

impl Skarn {
    /// `set_owned_selection(Clipboard, OwnedSelection::png | text)`; returns the selection's id.
    pub fn set_compositor_clipboard(&mut self, data: CompositorSelection) -> u64;
    /// Makes Skarn the owner of `target` (clipboard or primary) with `selection`; returns its id.
    pub fn set_owned_selection(&mut self, target: SelectionTarget, selection: OwnedSelection) -> u64;
    /// Clears `target` if Skarn still owns it with `id` (a newer client selection is left alone).
    pub fn clear_owned_selection(&mut self, target: SelectionTarget, id: u64);
}
```

`type SelectionUserData = SkarnSelection;`

**`set_owned_selection`:**

1. `set_data_device_selection(dh, seat, mimes, SkarnSelection::Owned(..))`
   (`smithay:src/wayland/selection/data_device/mod.rs:264-290`), or `set_primary_selection`
   (`primary_selection/mod.rs:178`).
2. Offer it to X clients: Smithay only tells the handler about *client* selections
   (`data_device/device.rs:134`), so call `xwayland::wayland_selection_changed(self, target,
   Some(mimes))` (`src/xwayland.rs:742-750`, which takes the mime list instead of a
   `SelectionSource`).

Data-control clients see the compositor selection like any other, so cliphist records screenshots.

### 13.3 Serving reads without blocking

**`SelectionHandler::send_selection(ty, mime, fd, seat, user_data)`:**

* `SkarnSelection::X11` → `xwayland::wayland_selection_requested` (today's path,
  `src/xwayland.rs:753-767`).
* `SkarnSelection::Owned(sel)` → find the entry for `mime` (none: drop `fd`) →
  `self.write_selection(fd, bytes)`.

**`XwmHandler::send_selection`** (`src/xwayland.rs:651-656`) — an X client reads a Wayland-side
selection. For the clipboard, `request_data_device_client_selection`
(`data_device/mod.rs:307-341`); for the primary selection, `request_primary_client_selection`
(`primary_selection/mod.rs:220`). If that returns `ServerSideSelection`:

* `current_data_device_selection_userdata(seat)` (`:343`) or its primary sibling (`:256`);
* `Owned` → `write_selection(fd, bytes)`;
* `X11` does not happen (X serves X).

**`write_selection(fd, bytes)`:**

1. If `writers >= 32`, drop `fd` (the reader sees EOF) and log.
2. Set `O_NONBLOCK` on the fd (`rustix::fs::fcntl_setfl`).
3. Insert `Generic::new(fd, Interest::WRITE, Mode::Level)` into the event loop:
   * each wake-up writes up to 64 KiB;
   * `EAGAIN` → `Continue`;
   * all written, `EPIPE`, or any other error → `Remove`.
4. A 30 s `Timer` removes a writer that has not finished.

Rust ignores `SIGPIPE`, so a vanished reader is `EPIPE`. Nothing waits on a client.

### 13.4 X11 bridging of both selections

* **`XwmHandler::new_selection`** (`src/xwayland.rs:658-664`) handles `SelectionTarget::Primary` as
  well: `set_primary_selection(dh, seat, offerable_mime_types(mimes), SkarnSelection::X11)`.
* **`cleared_selection`** (`:666-670`): `clear_primary_selection` (`primary_selection/mod.rs:277`)
  for primary.
* **`wayland_selection_requested`** already takes the target type.

The effect: `wl-clip-persist -c both` (`[port]` §4) works across X and Wayland.

### 13.5 Focus

`SeatHandler::focus_changed` (`src/state.rs:1200-1206`) calls `set_primary_focus(dh, seat, client)`
(`primary_selection/mod.rs:158`) next to `set_data_device_focus`.

---

## 14. keyboard-shortcuts-inhibit and single-pixel-buffer (W45, W46; S1.WM.16)

### 14.1 Shortcuts inhibit

**Code:** `src/shortcuts_inhibit.rs`.

* `KeyboardShortcutsInhibitState::new::<Skarn>(dh)` (`smithay:src/wayland/keyboard_shortcuts_inhibit/mod.rs:69`,
  no filter) and `delegate_keyboard_shortcuts_inhibit!` (`:244`).
* A Skarn field `shortcuts_inhibit: ShortcutsInhibit { state, suspended: HashSet<WlSurface> }`.

**Handler:**

* `new_inhibitor(inhibitor)` (`:226-235`): if `[input] shortcuts_inhibit`, the inhibitor's surface
  has the keyboard focus, and it is not in `suspended` → `inhibitor.activate()` (`:131`).
* `inhibitor_destroyed`: drop it from `suspended`.

**On every focus change** (`on_focus_changed`, §16):

* inactivate the active inhibitor of the surface that lost the focus;
* activate the new focus's inhibitor, if any and not suspended.

**`toggle-shortcuts-inhibit`:** if the focused surface has an inhibitor, toggle its surface in
`suspended` and (in)activate it.

**Key filter** (`src/input.rs:186-213`): `KeyFilter` gets `inhibited: bool`, which is true when
`seat.keyboard_shortcuts_inhibited()` (`KeyboardShortcutsInhibitorSeat`, `:171-222`). While it is
true:

* VT switch keysyms still switch;
* binds with `when-inhibited = true`, and binds whose action is `toggle-shortcuts-inhibit`, fire;
* everything else, portal global shortcuts included, goes to the client.

**Filter order** (updating the module docs at `src/input.rs:1-16`):

> **Contract (A28).** The order is: VT (physical keys only); lock (`when-locked` binds); Skarn's
> dialogs (`passes_modal`: `exit`, `vt`, `stop-sharing`, `screenshot`); shortcuts inhibit
> (`when-inhibited` binds and `toggle-shortcuts-inhibit`); `[binds]` (with `repeat`); the IPC's
> runtime binds (02 §16); portal global shortcuts; the client. IPC key presses skip VT, and skip
> the three bind steps unless `binds: true`.

1. VT;
2. lock;
3. Skarn's dialogs;
4. shortcuts inhibit;
5. binds;
6. global shortcuts;
7. the client.

While locked, inhibition is irrelevant: the lock surface has the focus.

### 14.2 single-pixel-buffer

* In `src/state.rs`: `SinglePixelBufferState::new::<Self>(&dh)`
  (`smithay:src/wayland/single_pixel_buffer/mod.rs:68`) and `delegate_single_pixel_buffer!(Skarn)`
  (`:148`).
* Import is skipped by Smithay (`smithay:src/backend/renderer/utils/wayland.rs:505-513`), and the
  element draws a solid colour (`…/element/surface.rs:237-238,401`), which Skarn's `draw_solid`
  converts like any colour (`src/render/frame.rs:687-697`).
* Such a buffer reports no underlying storage, so it is composited, never scanned out.
* `has_buffer` in the toplevel list (`src/capture/toplevels.rs:149-152`) counts it as a buffer, which
  is right.

---

## 15. Who sees which global (W47)

Classes as in `src/capture/policy.rs:5-18`. New predicates are added in `src/capture/policy.rs`
(which becomes the one place for client-visibility rules):

```rust
/// wlr-ftm, ext-workspace, wlr-output-power: control over other clients' windows and the outputs.
pub fn may_manage_windows(class: ClientClass) -> bool { class == ClientClass::Regular }
/// ext/wlr data-control: read every selection in the background.
pub fn may_control_selection(class: ClientClass) -> bool { class == ClientClass::Regular }
/// ext-session-lock.
pub fn may_lock(class: ClientClass) -> bool { class == ClientClass::Regular }
```

| Global | Portal | Regular | Dialog | Sandboxed | XWayland | Why |
|--------|:------:|:-------:|:------:|:---------:|:--------:|-----|
| `ext_workspace_manager_v1` | – | ✓ | – | – | – | activates and moves workspaces; the bar is an unsandboxed shell |
| `zwlr_foreign_toplevel_manager_v1` | – | ✓ | – | – | – | closes and activates any window; titles are private (`[ipcu]` §3.3 item 6) |
| `hyprland_toplevel_export_manager_v1` | ✓ | per `[capture] clients` | – | – | – | a capture global (`may_capture`, `src/capture/policy.rs:96-102`) |
| `ext_session_lock_manager_v1` | – | ✓ | – | – | – | only a locker needs it |
| `zwlr_output_power_manager_v1` | – | ✓ | – | – | – | turns screens off |
| `ext_data_control_manager_v1`, `zwlr_data_control_manager_v1` | – | ✓ | – | – | – | clipboard managers read everything |
| `zwp_primary_selection_device_manager_v1` | ✓ | ✓ | ✓ | ✓ | (bridged) | ordinary middle-click paste, focus-bound like `wl_data_device` |
| `ext_idle_notifier_v1` | ✓ | ✓ | ✓ | ✓ | – | Smithay has no filter; reveals only idleness |
| `zwp_idle_inhibit_manager_v1` | ✓ | ✓ | ✓ | ✓ | – | video players, Flatpak ones included |
| `xdg_activation_v1` | ✓ | ✓ | ✓ | ✓ | – | the policy is in the grant (§12) |
| `zwp_keyboard_shortcuts_inhibit_manager_v1` | ✓ | ✓ | ✓ | ✓ | – | only works while focused, and the user can always toggle it (§14) |
| `wp_single_pixel_buffer_manager_v1` | ✓ | ✓ | ✓ | ✓ | – | harmless |

XWayland binds none of these itself. Selections reach X clients through the XWM (§13.4).

---

## 16. Main loop, threading, hooks

### 16.1 Order of a main-loop turn

This extends `src/backend/mod.rs:269-293`:

```
event_loop.dispatch
space.refresh(); layer_map cleanup; popups.cleanup()          (as today)
workspace_refresh()      NEW: prune dead members, gc (W6), fullscreen cache, urgency, suspended (§3.14),
                              apply pending Changes
lock_refresh()           NEW: resolve `unlock_pending`; locker alive? → Abandoned (§9.2); `refocus` → keyboard to the lock surface (§9.5)
refresh_focus()          (as today, plus §8.3 layer fallback)
capture_refresh()        (as today; the toplevel list syncs over managed_windows())
wm_protocols_refresh()   NEW: ext-workspace and wlr-ftm snapshots → diff → send (needs the synced list)
idle_refresh()           NEW: inhibition (§10)
color_management.flush_information(); reap_children(); flush_clients()   (as today)
```

Each new step returns at once when nothing is dirty.

### 16.2 Threading

Everything in this design runs on the main thread, in the event loop, and none of it waits:

* selection writes are `Generic` sources (§13.3);
* capture frames finish on fence readiness (unchanged);
* the lock waits with a timer;
* DPMS waits for `frame_finish`.

The DPMS off and on commits are synchronous `ALLOW_MODESET` atomic commits: the same kind of call
Skarn already makes when it switches an output to HDR (`src/backend/hdr.rs`). They are rare and
user-triggered. `[lock] recovery` goes through `spawn`, which never waits (`src/config/mod.rs:1020-1031`).

### 16.3 Hooks (`src/hooks.rs`, append-only as the portal contract's D8 prescribes)

> **Contract (A11, A12).** WM.2 creates every hook below with an empty body and a doc comment
> naming its callers, and adds the call sites of `on_window_opened`, `on_window_changed`,
> `on_focus_changed` and `on_output_bound`; WM.4, WM.13, WM.14 and WM.15 add the call sites of the
> others. The contract adds `on_user_activity(kind)` (TEST.2), `on_ipc_connection_closed(conn)`
> (IPC.3), `on_config_reloaded` (IPC.5), `on_modal_changed` (IPC.9) and `on_screenshot_taken`
> (SHOT.4); 00 §1.6 lists every hook with its callers and bodies. The IPC marks its windows through
> these hooks. WM.2 also adds `window::{last_focused, set_inhibits_idle, inhibits_idle}` and the
> toplevel tracker's `listing_serial` (not WM.7).

```rust
bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct WindowChange: u32 {
        const TITLE      = 1 << 0;
        const APP_ID     = 1 << 1;
        const STATE      = 1 << 2;   // maximized, fullscreen, minimized, activated
        const GEOMETRY   = 1 << 3;   // moved or resized
        const WORKSPACE  = 1 << 4;   // joined another workspace, or shown/hidden with its workspace
        const OUTPUTS    = 1 << 5;
        const URGENT     = 1 << 6;
        const PARENT     = 1 << 7;
        const ICON       = 1 << 8;   // reserved for the IPC area's icon work
    }
}

impl Skarn {
    /// A managed window got its first buffer, or an X11 window was mapped (it is listed now).
    pub fn on_window_opened(&mut self, window: &Window);
    pub fn on_window_changed(&mut self, window: &Window, change: WindowChange);
    /// Keyboard focus moved (SeatHandler::focus_changed); `None` = nothing focused.
    pub fn on_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>);
    /// The workspace model changed (created, destroyed, renamed, shown, hidden, moved, urgency).
    pub fn on_workspaces_changed(&mut self);
    pub fn on_focused_output_changed(&mut self, output: Option<&Output>);
    pub fn on_output_power_changed(&mut self, output: &Output, on: bool);
    pub fn on_lock_changed(&mut self, locked: bool);
    pub fn on_idle_inhibit_changed(&mut self, inhibited: bool);
    /// A client bound a wl_output of `output`.
    pub fn on_output_bound(&mut self, output: &Output, wl_output: &WlOutput);
}
```

**Bodies from this area:**

* `on_window_changed` marks wlr-ftm dirty, and for `TITLE | APP_ID` also calls
  `capture.toplevels_changed()` (today called directly at `src/shell.rs:1104-1109,1460-1467` and
  `src/xwayland.rs:551-556`). For `URGENT` it marks ext-workspace dirty.
* `on_focus_changed` updates `last_focus`, clears urgency, handles the focused output (W10) and
  shortcuts inhibitors, and marks wlr-ftm dirty.
* `on_workspaces_changed`, `on_output_bound` and `on_output_added` / `on_output_removed` mark
  ext-workspace (and wlr-ftm outputs) dirty.
* `on_output_power_changed` sends wlr-output-power `mode` and runs `lock_check()`.

**Call sites:**

| Hook | Called from |
|------|-------------|
| `STATE` | `maximize_window`, `unmaximize_window`, `fullscreen_window_request`, `unfullscreen_window`, `minimize_window`, `restore_window`, `activate_only` (`src/shell.rs:732-736,852-987`); X11 requests arrive through the same functions |
| `GEOMETRY` | `map_window` (`:700-707`) and resize commits (`finish_resize`, `:1618-1648`; `ResizeSurfaceGrab`); consumers throttle |
| `WORKSPACE` | `apply_workspace_changes` |
| `PARENT` | `parent_changed` (`:1428-1458`) and portal dialog links (`src/portal/dialog.rs`) |
| `on_window_opened` | `handle_commit` placement (`src/shell.rs:1595-1598`) and `map_window_request` (`src/xwayland.rs:410-443`) |
| `on_window_closed` | unchanged (`src/hooks.rs:22-26`) |

The IPC area adds its own line to each hook body (§21).

---

## 17. Work packages

> **Contract (00 §2).** The contract's package table (00 §2.1), lanes, hot files and waves are
> binding; this section keeps the detail. Its changes: WM.2 gains `listing_serial`,
> `last_focused`, `inhibits_idle`, all the hooks (A11, A12) and the lock, power and idle
> placeholders (A31); WM.3 keeps only the model, the
> references' resolution, `[workspaces]` and the read accessors (A3, A14, A23), the `Action`
> variants and `BindValue` being IPC.1's and IPC.2's; WM.4 adds the `run_action` arms (A22);
> WM.9 adds `[capture] indicator_previews`; WM.10 leaves `docs/ARCHITECTURE.md` to DOC.1; WM.13
> adds `[lock]` and `when-locked` and owns PR-4; WM.14 adds `[idle]`, both sinks' power with
> `HeadlessSink::powered`, the VT-return and fallback re-clear (§11.1) and the `set-output-power`
> arm, and depends on WM.2 and TEST.1–TEST.4; WM.15 adds `inhibit-idle` and `last_activity_ms`;
> WM.16 adds `[input] shortcuts_inhibit`, `when-inhibited` and `repeat`; WM.17 writes
> `docs/WORKSPACES.md`; new WM.18 (Skarn's default binds, 00 A33) and WM.19 (pointer binds and
> focus follows mouse, 00 A34). A package owns an end-to-end scenario only if it depends on the
> harness (TEST.6) and on everything the scenario needs; the others are TEST.8's or a later
> package's (00 A32).

### 17.1 Rules

As the portal contract (`docs/design/portal/00-contract.md:2220-2234`) and 00 §1.8:

* A package is done when its acceptance tests pass, `cargo test` and `cargo clippy` of the touched
  crates pass, and `skarn --test-renderer` stays green for render changes.
* Every config key it adds is in `config.example.toml`, and `skarn --check-config
  config.example.toml` passes.
* Commits go to the package's branch `pkg/S1.WM.<n>`, one or more per package (00 §1.8).

**Hot files** (serialise edits unless marked A = append-only):

| File | Packages |
|------|----------|
| `src/state.rs` | WM.2, WM.4, WM.10, WM.11, WM.12, WM.13, WM.15, WM.16 |
| `src/shell.rs` | WM.2, WM.4, WM.10, WM.13 |
| `src/input.rs` | WM.4, WM.13, WM.14, WM.15, WM.16 |
| `src/layer.rs` | WM.10, WM.13 |
| `src/xwayland.rs` | WM.2, WM.4, WM.11, WM.12 |
| `src/config/mod.rs`, `config.example.toml` | WM.3, WM.4, WM.9, WM.13, WM.14, WM.16 |
| `src/hooks.rs` | WM.2 creates the new hooks; every other package (A) |
| `src/main.rs` | `mod` lines (A); `--check-config` lines: WM.3, WM.13, WM.14 |
| `src/capture/{mod,session,render,views,cursor}.rs` | WM.1, WM.5, WM.8, WM.9 (one lane) |
| `src/backend/render_elements.rs` | WM.1, WM.13 |
| `src/backend/surface.rs` | WM.13, WM.14 |
| `src/backend/apply.rs`, `src/backend/device.rs` | WM.4, WM.13 (lock output change) |
| `src/ui/mod.rs` | WM.1, WM.13 |
| `protocols/*` | WM.1, WM.9 |

**Lanes** (packages within a lane are sequential):

* **Shell:** WM.1 → WM.10 → WM.2 → WM.4 → WM.5 → WM.12 → WM.13
* **Protocols:** WM.3 (at any time) → WM.6 (after WM.4) ∥ WM.7 (after WM.4) → WM.8 (after WM.1) →
  WM.9 (after WM.7, WM.8)
* **Clipboard:** WM.11 (at any time; it shares `state.rs` and `xwayland.rs` with the shell lane, so
  rebase)
* **Power / idle:** WM.14 (at any time) → WM.15 (after WM.13 for the lock check; before it, a stub
  `is_locked() = false`) → WM.16 (after WM.3)
* **Docs:** WM.17 last.

**The port area can start early with:** WM.10 (L3 for bar popups), WM.11 (cliphist), WM.14/15 (idle
and DPMS), WM.13 (lock), WM.6 (bar workspaces), WM.7 + WM.9 (previews).

### 17.2 Packages

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| S1.WM.1 | Rename "workspace" (capture) → "all outputs" (§2) | `src/capture/{source,geometry,scene,render,views,mod,tests}.rs`, `src/ui/{mod,picker,strings}.rs`, `src/portal/{protocol,mod,tests}.rs`, `examples/capture-probe.rs`, `protocols/protocols/skarn-portal-v1.xml`, `protocols/{tests/roundtrip.rs,examples/portal-probe.rs}`, `portal/src/**` (§2.2), `docs/design/portal/00-contract.md` (A7) | — | `cargo test --workspace --all-features` green; `grep -rniw 'workspace' src/capture src/ui portal/src protocols/protocols` finds only `restore.rs` persisted kind, `WORKSPACE_MAPPING_ID` value, CLI alias; a **wire test** added to `protocols/tests/roundtrip.rs`: opcodes of every `skarn_portal_manager_v1`/`skarn_screencast_picker_v1` message equal the pre-rename XML's (the old XML kept as `protocols/tests/fixtures/skarn-portal-v1-pre-s1.xml`, compared by parsing both with `roxmltree` (new dev-dependency of `skarn-protocols`, `version = "0.21"` as the file chooser uses) into (interface, request/event, index, argument types, enum values) lists); restore tokens with `"kind": "workspace"` and `"all-outputs"` both decode (`restore.rs` tests) |
| S1.WM.2 | Hooks and window facts: `WindowChange`, `on_window_opened/changed`, `on_focus_changed`, `on_output_bound` (with `OutputHandler::output_bound`), urgency and focus-stamp user data in `window.rs`, `Skarn::warp_pointer`/`refresh_pointer_focus` | `src/hooks.rs` (A), `src/window.rs`, `src/shell.rs`, `src/state.rs`, `src/xwayland.rs` | WM.1 (shell lane order only) | unit tests: `set_urgent` reports a change only when the value changes; focus stamps increase strictly; `WindowChange` bits unique; review that every call site of §16.3 calls its hook exactly once (the hooks are exercised end to end by the WM.6/WM.7 harnesses); existing `cargo test` green |
| S1.WM.3 | Workspace model, references, config: `src/workspace/{model,reference}.rs`, `WorkspacesConfig`, `WorkspaceRule`, `BindValue`/`BindSpec`, new `Action` variants and `NamedAction::ToggleShortcutsInhibit` (parsed, dispatch stubbed `warn!("not yet")`), `[lock]`/`[idle]`/`[input] shortcuts_inhibit`/`[capture] indicator_previews` keys (parsed only), `--check-config` lines | `src/workspace/{mod,model,reference}.rs` (new; `mod.rs` only declares), `src/config/mod.rs`, `config.example.toml`, `src/main.rs` | — | model unit tests over a model window type, one per row of §3.8 and §3.9 (swap/pull/jump; back-and-forth; relative wrap; previous; empty; special toggle local/remote/hidden; move with/without follow incl. fullscreen hand-over; rename validation and uniqueness; move-to-output of active/hidden/special; hotplug remove with/without focused, remove last output, re-add restores `departed`, dangling windows; gc rules; `check()` invariants after every step, plus a seeded random sequence of 10 000 operations over 3 outputs checking invariants); reference parse/Display round trip; config tests: example parses, bad rule keys/names are errors with positions, `BindValue` both forms, flags compile into `Keybind` |
| S1.WM.4 | Workspaces in the compositor (§3.5–§3.17): `WorkspaceState` field, `assign_workspace`, `apply_workspace_changes`, `map_window` guard, `managed_windows()` at every §3.16 site, fullscreen cache, focus rules, focused output, minimize/restore/cycle, `activate_window`, families, X11 guards, hotplug and layout, action dispatch in `run_action`, `workspace_refresh` | `src/workspace/mod.rs`, `src/state.rs`, `src/shell.rs`, `src/input.rs`, `src/xwayland.rs`, `src/layer.rs` (remaximize scope), `src/backend/{mod,apply,device}.rs`, `src/portal/{parent,dialog}.rs`, `src/ui/picker.rs`, `src/hooks.rs` (A) | WM.2, WM.3 | pure tests of the shell-side helpers (`clamp_to_work_area`, offset re-basing, family collection over `window.rs` generic functions); in-process test with Smithay `Space<Window>`-free model is covered by WM.3; **headless e2e** (needs the headless area): two virtual outputs, `foot`-like test client (the harness's minimal xdg client) windows on 1 and 2, `focus-workspace 2` on output A pulls (swap) — the space's windows and their outputs checked through the IPC, positions preserved relative to the output; unplug B → B's workspaces on A hidden, replug → back; **manual**: user's binds of §4.6 on DP-1, a maximized window on ws 2 keeps its size after switching, a fullscreen mpv on ws 3 does not hide the bar on ws 1, `Super+Shift+S` puts a window into the scratchpad and `Super+S` toggles it over a fullscreen window |
| S1.WM.5 | Capture of hidden windows (§3.14): `WindowPlace::hidden`, `on_screen`, `hidden_window_output`, suspended policy, picker ranking | `src/capture/{mod,render,views,cursor}.rs`, `src/workspace/mod.rs`, `src/ui/picker.rs` | WM.4, WM.1 | unit test of the suspended decision table (`suspend_hidden` × captured × minimized × X11); `capture/tests.rs` fake handler case: a hidden window's pending frame is drawn by the capture pass and gets callbacks; **GPU test** (`#[ignore = "needs a Vulkan device: cargo test -- --ignored"]`): window scene of a parked window renders its buffer; **manual**: `capture-probe --toplevel <id>` of a window on a hidden workspace streams, the window is unsuspended while streaming and suspended 5 s after |
| S1.WM.6 | ext-workspace-v1 (§5) | `src/workspace/{protocol,tests}.rs` (new), `src/workspace/mod.rs`, `src/capture/policy.rs`, `src/hooks.rs` (A) | WM.4 | harness (`src/workspace/tests.rs`, wayland-client over socket pairs as `src/foreign/tests.rs`): visibility per class; bind dump order (groups, workspaces, enter, `done`); id/name/coordinates/state/capabilities values incl. special; rename → `name` + `done` only; pull → leave/enter in one `done`; destroy → leave, removed; output removal → moves, output_leave, removed; late `wl_output` bind → `output_enter`; requests batched until `commit`; activate/deactivate/assign reach the handler in order; requests on removed objects dropped; `stop` → `finished`; **headless e2e**: `qs -c skarn` with `WindowManager.screenProjection(screen).windowsets` lists 1–5, clicking activates |
| S1.WM.7 | wlr-foreign-toplevel-management v3 (§6), `listing_serial` in the toplevel tracker | `src/toplevel_management.rs` + `tests.rs` (new), `src/capture/toplevels.rs`, `src/state.rs`, `src/capture/policy.rs`, `src/hooks.rs` (A) | WM.4 | harness: visibility; new handle event order; v1/v2/v3 clients get only their states/events; title clip; state changes → one `done`; output enter/leave for visible, hidden (workspace output) and minimized windows, late `wl_output` bind; parent set, cleared before the parent's `closed`; `closed` for unlisted windows; every request reaches `ftm_request` with the right identifier; `set_rectangle` negative → `invalid_rectangle`; handles announced in `listing_serial` order, identical to the ext list order |
| S1.WM.8 | Capture engine: export session kind (§7.2) | `src/capture/{session,protocol,render,mod,tests}.rs` | WM.1 | the whole existing capture harness unchanged and green; new unit tests: `counts_as_sharing = false` sessions do not change `active_sessions` or raise `sessions_changed`; `update_constraints` on an export session sends nothing and fails nothing; `stop_session` on export fails pending frames without `stopped` |
| S1.WM.9 | hyprland-toplevel-export-v1 v2 (§7.1, §7.3, §7.4); `[capture] indicator_previews` applied | `protocols/protocols/hyprland-toplevel-export-v1.xml` (new), `protocols/{Cargo.toml,src/lib.rs,README}`, `src/capture/{export (new),mod,tests}.rs`, `src/config/mod.rs`, `config.example.toml`, `Cargo.lock` | WM.7, WM.8 | `cargo tree -i wayland-protocols-wlr` shows one version; roundtrip test in `protocols/tests/` for the new module (server+client); capture harness cases: frame on a live handle gets `buffer`×4, `linux_dmabuf`×n, `buffer_done`; closed handle → `failed`; v1 `capture_toplevel` → `failed`; wrong-size buffer → `invalid_buffer`; second `copy` → `already_used`; first copy with `ignore_damage=1` pending urgently; `ready` carries `flags(0)` and damage only without `ignore_damage`; two concurrent frames of one stream both complete; manager destroy removes streams; idle stream pruned after 5 s (fake clock); resize between `buffer_done` and draw letterboxes (no `failed`); **GPU test**: shm and dma-buf export frames of a scripted window match a reference render; **manual / headless**: Quickshell `ScreencopyView { captureSource: toplevel; live: true }` shows a window on a hidden workspace, updates live, sharing pill absent |
| S1.WM.10 | Layer fixes L1–L5, layer popup grabs, work-area popup constraint (§8) | `src/layer.rs`, `src/shell.rs`, `src/state.rs`, `docs/ARCHITECTURE.md` (layer paragraph) | — | unit tests: `FocusMemo` change detection; `exclusive_layer` ordering with a pure helper over (output, layer, fullscreen, exclusive) tuples; popup constraint rectangle helper (work areas union, fullscreen = output); harness-free review of `grab`; **headless e2e**: Quickshell bar at the bottom with a `grabFocus: true` popup: Esc closes it, a click on the bar keeps it, a click on a window closes it, focus returns to the window; an on-demand text field keeps typing through clock ticks; a maximized window re-grows when the bar's exclusive zone shrinks and when `qs` quits; **manual**: a window's context menu near the bottom bar opens above it |
| S1.WM.11 | Selections (§13): `SkarnSelection`, writer, owned selection API, primary selection, ext + wlr data-control, X11 bridging of both targets | `src/selection.rs` + `tests.rs` (new), `src/state.rs`, `src/xwayland.rs`, `src/capture/policy.rs` | — | unit tests: writer over a pipe (partial writes, `EAGAIN`, reader closes early → removed, 30 s timeout with a fake timer, >32 writers dropped); `OwnedSelection::text/png` mime sets; harness: a wayland-client data device reads an owned text and PNG selection; a data-control (ext and wlr) client sees owned and client selections and can set one (Regular), is refused as Sandboxed; primary focus follows keyboard focus; **manual**: `wl-paste --watch cliphist store` records, `wl-copy`/`wl-paste` work, `wl-clip-persist -c both` keeps selections, xclip reads an owned selection |
| S1.WM.12 | xdg-activation + urgency (§12), spawn tokens, X11 urgency hint | `src/activation.rs` (new), `src/window.rs`, `src/state.rs`, `src/config/mod.rs` (spawn env), `src/xwayland.rs` | WM.2, WM.4 | unit tests: grant rule table (focused client × serial age × dialog × lock), TTL, single use, pruning; `child_env` contains the token only for spawned children; **headless e2e**: a test client requesting activation with a token from a focused client's click activates a window on a hidden workspace (workspace pulled); without a grant the window becomes urgent, ext-workspace sets urgent on its workspace, focusing clears both |
| S1.WM.13 | ext-session-lock (§9) incl. `LockView` rendering, backend lock bookkeeping, input/focus guards, UI suspension, `[lock]` applied, recovery | `src/lock.rs` + `tests.rs` (new), `src/state.rs`, `src/input.rs`, `src/decor/mod.rs`, `src/layer.rs`, `src/shell.rs`, `src/backend/{render_elements,surface,overlay,apply}.rs`, `src/ui/mod.rs`, `src/config/mod.rs`, `src/main.rs` | WM.10, WM.4 (focus paths), WM.14 (power query; before it, all outputs count as on) | pure state-machine tests (all rows of §9.2 and §9.4 with fake outputs: presented / off / inactive / timer); harness with Smithay's `SessionLockManagerState` in a `TestState`: Regular sees the global, Sandboxed and Portal do not; lock → configure size = output size; second locker gets `finished`; a denied locker's `unlock_and_destroy` does not unlock (§9.2); locker dies → `Abandoned`, new locker takes over and unlocks; **GPU test**: `output_elements_at` with a `LockView` contains only pointer + lock surface elements and the clear colour (no windows, no layers) and an output capture scene equals it; key filter tests: while locked only VT and `when-locked = true` binds are intercepted; **headless e2e**: `WlSessionLock` of the port locks, `locked` arrives after one presented frame, captures show the lock screen, PAM unlock restores focus; **manual**: `kill -9` of qs while locked leaves the screen locked (colour), VT switch works, `[lock] recovery` runs |
| S1.WM.14 | DPMS + wlr-output-power + `output-power` action + wake (§11) | `src/power.rs` + `tests.rs` (new), `src/backend/{surface,hdr,device}.rs`, `src/input.rs`, `src/config/mod.rs`, `config.example.toml` | — | pure state-machine tests (off with/without pending flip, on, held colour, wake rules, toggle); harness: `get_output_power` sends `mode`, `set_mode(7)` → `invalid_mode`, mode change reaches every object, output removal → `failed`, Sandboxed cannot see the global; **manual on the NVIDIA machine** (headless cannot test KMS): `skarn msg set-output-power off` (IPC area) or a bind turns DP-1 off, a key press turns it on, HDR state is restored, a frame-callback client keeps ticking at ~1 Hz while off |
| S1.WM.15 | Idle notify + inhibit + IPC inhibition (§10) | `src/idle.rs` (new), `src/input.rs`, `src/state.rs` | WM.13 (lock check), WM.14 (powered outputs) | unit tests: throttle (16 ms), inhibition rule table (visible/hidden/powered/locked/IPC owners); harness: `ext_idle_notification_v1` goes `idled` after its timeout with no input and `resumed` on `notify_activity`; an inhibitor on a mapped surface keeps `respectInhibitors` notifications from idling, and not after its window's workspace is hidden; **headless e2e**: the port's `IdleMonitor` 300 s lock fires with a shortened timeout |
| S1.WM.16 | keyboard-shortcuts-inhibit, bind flags in the key filter, `toggle-shortcuts-inhibit`, single-pixel-buffer (§14) | `src/shortcuts_inhibit.rs` (new), `src/input.rs`, `src/state.rs`, `src/config/mod.rs` | WM.3 | key-filter unit tests extending `src/input.rs:847-1075` (inhibited: VT passes, `when-inhibited = true` bind fires, others forwarded, global shortcuts suppressed; `toggle-shortcuts-inhibit` always fires); harness: inhibitor activates only while its surface is focused and deactivates on focus change; single-pixel-buffer global advertised and a 1×1 buffer attaches without error |
| S1.WM.17 | Documentation | `docs/ARCHITECTURE.md` (workspaces, lock, idle/DPMS, selections, protocols list; corrected layer paragraph; glossary workspace vs all outputs), `config.example.toml` completeness, `README.md` (new keys and binds) | all | review; `skarn --check-config config.example.toml` |

---

## 18. Testing without a live session

1. **Pure unit tests** (`cargo test`). The model (§3.2) is generic over its window type, as
   `ToplevelTracker<W>` and the `window.rs` ordering functions are. So are the lock, DPMS and idle
   state machines, the activation grant rule, the key filter (whose tests exist,
   `src/input.rs:774-1076`) and the selection writer (over `rustix::pipe::pipe()`).
2. **In-process protocol harnesses** (`cargo test`). A small `TestState` compositor and
   wayland-client connections over socket pairs, inserted with the `ClientState` (and so the role) a
   real client would have, as in `src/foreign/tests.rs:1-14` and `src/capture/tests.rs:1-20`. Every
   new protocol's dispatch is generic over a handler trait (§5.1, §6.1, `CaptureHandler` for §7) so
   that the harness can drive it without `Skarn`. The dev-dependencies needed are already there
   (`Cargo.toml` `[dev-dependencies]`: wayland-client, wayland-protocols with client/staging/unstable).
   WM.7 and WM.14 add `wayland-protocols-wlr = { version = "0.3.12", features = ["client"] }` to
   Skarn's dev-dependencies. WM.9 uses the `skarn-protocols` client feature (already a
   dev-dependency).
3. **GPU tests.** `#[ignore = "needs a Vulkan device: cargo test -- --ignored"]`, as in
   `src/capture/tests.rs:1590`, on `VulkanRenderer::new_for_any_device()`. `/dev/dri/renderD128` is
   mode 0666 here, so no KMS or libseat is needed (`[skarn]` §8).
4. **Headless end-to-end** (needs the headless area's backend and harness). Run `skarn` with virtual
   outputs in a private `XDG_RUNTIME_DIR` and `XDG_CONFIG_HOME`, with `export_environment = false`
   and `portal = false` (`[skarn]` §8 item 6). Drive it with the IPC (`skarn msg`) and Quickshell
   (`QT_QPA_PLATFORM=wayland qs -c skarn` under `dbus-run-session`). Scenarios are listed per package
   in §17.2. They never touch the user's session.
5. **Manual on the machine** only for what needs KMS: DPMS on NVIDIA, a real lock over HDR, the
   milestone walkthrough.

---

## 19. Risks

| # | Risk | Mitigation |
|---|------|------------|
| R1 | `map_window` has many callers (§3.7); one that bypasses the parked-window guard maps a hidden window. | The guard is inside `map_window`. `debug_assert!` in `workspace_refresh` checks invariant 5 (the space holds no parked window, and every non-minimized member of a visible workspace is in the space). |
| R2a | Smithay's `unlock_and_destroy` calls `unlock()` even after posting `invalid_unlock` (`smithay:…/session_lock/lock.rs:181-189`). | Skarn never unlocks from `unlock()` alone (§9.2 "Why `unlock()` is not trusted directly"); a harness test sends `unlock_and_destroy` from a denied second locker and checks the session stays locked. |
| R2 | Smithay's session-lock keeps a per-`wl_output` list that it clears only on `unlock_and_destroy` (`smithay:…/session_lock/lock.rs:62-66,187`). A denied lock whose client already created surfaces, followed by a second lock from the same client with the same `wl_output`, triggers `duplicate_output` and disconnects it. Different clients (a new Quickshell after a crash) are not affected: the resources differ. | Quickshell never relocks while locked. If the harness shows the problem in practice, port the 400-line module in tree as was done for xdg-foreign (`src/foreign.rs:12-19`). |
| R3 | NVIDIA may refuse the re-enable modeset after `clear()`, or take long. | The existing `TestFailed` recovery (`src/backend/surface.rs:992-1011`) resets and retries. DPMS is only tested manually on this machine. `set_output_power(On)` logs the time the first frame took. |
| R4 | Quickshell may allocate dma-bufs for export previews with a modifier Skarn cannot render into → `failed` → the preview stops for good. | Skarn advertises its render formats in the default feedback, which Quickshell allocates from. The kill switch `SKARN_EXPORT_NO_DMABUF=1` sends no `linux_dmabuf`, and Quickshell then uses shm (`[qs]` §2.4). |
| R5 | The app id + title + rank join (W27) can pair the wrong windows briefly when two identical windows open or close in the same turn. | Previews and focus for identical windows are interchangeable in practice. The IPC performs actions by id, so only the preview picture can be swapped. |
| R6 | The pull/swap semantics surprise when the other output's workspace moves (W5). | `on_other_output` offers `"pull"` and `"jump"`; §20. |
| R7 | `suspended` for hidden windows (W4): a toolkit that stops drawing entirely may show a stale first frame in a preview for one round trip; some old toolkits mishandle `suspended`. | `suspend_hidden = false` turns it off; minimized windows already use the state today. |
| R8 | Hide/Show of many windows at once costs one configure each (activated off) plus maps. | Tens of windows are cheap; the change batches into one repaint per output. |
| R9 | An X11 override-redirect menu of a window on a workspace being hidden can stay visible (W17). | The pointer grab ends on `Hide` (step 3); most toolkits close menus then. A later refinement could hide override-redirect windows of the same pid, as capture companions do (`src/capture/scene.rs:329-364`). |
| R10 | The rename (S1.WM.1) touches many files in three crates and collides with any in-flight capture work. | It goes first and alone. It is mechanical, and the wire test proves the protocol unchanged. |
| R11 | wlr-ftm and ext-workspace diffing every turn a hook fired could cost with frequent `GEOMETRY` changes (a window being dragged). | wlr-ftm does not carry geometry: `GEOMETRY` only affects `outputs`, which is compared cheaply. The IPC area throttles geometry itself. |
| R12 | Lock surfaces of an output created before the locker gets `locked`: Skarn waits up to 500 ms. A slow Quickshell (QML load) shows black first. | The spec allows it (`wp:…/ext-session-lock-v1.xml:92-96`); 500 ms is a constant that is easy to raise. |

---

## 20. Decisions the user may want to revisit

> **Contract (U4, U6, U7; 00 §0.4).** All accepted as written; item 11's flag is `when-locked`.

1. **`on_other_output = "swap"`** (W5). The user asked for "pull". Swap is Hyprland's own "pull to
   the current monitor" and keeps both outputs populated. `"pull"` (the other output falls back to
   its previous or a new empty workspace) and `"jump"` are one config value away.
2. **Activating a window on a workspace shown on another output does not pull** (W13): focus moves
   there. Only `focus-workspace` pulls. The alternative is to pull there too.
   A window on a *hidden* workspace is shown on the **focused** output (pulled). The port draft's
   RQ-WS-2 assumes the workspace's own output instead. On the user's single monitor the two are the
   same.
3. **`"+1"`/`"-1"` mean existing workspaces on this output** (Hyprland's `m+1`), not "number + 1".
4. **`previous` is per output**, not global.
5. **`suspend_hidden = true`**: hidden windows are suspended unless captured.
6. **Window captures continue while locked** (only outputs show the lock screen). The stricter
   alternative stops or blanks window sessions while locked.
7. **The sharing indicator stays visible on the lock screen.**
8. **Export previews do not light the sharing indicator** (`indicator_previews = false`).
9. **Layer popups get the keyboard on grab even when their bar has `keyboard_interactivity =
   none`** (§8.3 step 4).
10. **Wake on input** defaults to key and pointer (the user's Hyprland setting), for outputs turned
    off by any means, `wlopm` included.
11. **`exit` does not work while locked** unless the user flags a bind `when-locked = true`.
12. **A new window on a hidden workspace** (a dialog of a background window) stays hidden and marks
    the workspace urgent, rather than pulling it.
13. **No window rules** (`app_id` → workspace), and no pinned or sticky windows, in S1.

---

## 21. Interfaces with other areas

> **Contract (00 §1.6).** 00 §1.6 is the binding list of hooks and cross-area functions; the text
> below keeps the detail, with the spellings of A1.

### 21.1 This area provides

**To the IPC area:**

* **Window facts:** `managed_windows()`, `window_placement(window)` (workspace, output, visible,
  hidden, minimized), `window::is_urgent`, `window::focus_stamp` (monotonic, for most-recently-used
  ordering), the ext identifier as the window id, and `ToplevelInfo::listing_serial` (W27: expose it,
  e.g. `list_order`, so QML can join `ToplevelManager.toplevels`).
* **Workspaces:** `workspace_infos()`, `WorkspaceRef` (parse/Display, the reference grammar for JSON)
  and `WorkspaceError` with codes (§4.2).
* **Outputs:** `focused_output()`, `shown_workspaces(output)`, `output_power(output)`.
* **Actions:** every §4.1 action through `run_action` / `run_workspace_action`, `activate_window(w,
  Ipc)`, `move_window_to_workspace`, `warp_pointer`, `set_output_power` / `set_all_outputs_power`.
* **Idle and lock:** `notify_activity()`, `set_ipc_idle_inhibit(owner, reason)`, `idle_inhibited()`,
  `idle_inhibitors()`, `is_locked()`.
* **Selections:** `set_owned_selection` (for a future "copy" action).
* **Hooks** (§16.3) to append to: `on_window_opened`, `on_window_changed` (with `WindowChange`),
  `on_window_closed`, `on_focus_changed`, `on_workspaces_changed`, `on_focused_output_changed`,
  `on_output_added` / `removed`, `on_output_power_changed`, `on_lock_changed`,
  `on_idle_inhibit_changed`.
* **Error codes** of §4.2.

**To the screenshot area:**

* `set_compositor_clipboard(CompositorSelection::Png | Text)`, the exact shape `03-screenshot.md`
  §11 asks for, over the more general `set_owned_selection` (§13.2);
* `is_locked()`: refuse interactive screenshots while locked;
* the lock scene: output scenes already show the lock screen;
* the renamed capture API: `CaptureSource::AllOutputs`, `scene::output_scene`,
  `all_outputs_scene`, `ALL_OUTPUTS_MAX_SIDE`;
* `focused_output()` for "screenshot of the focused output".

**To the port area:**

* Protocols: ext-workspace (bar), wlr-ftm + hyprland export (task buttons and previews),
  ext-session-lock (lock), ext-idle-notify + inhibit (IdleMonitor), data-control (cliphist).
* Behaviour: L3 (`PopupWindow { grabFocus: true }` replaces `HyprlandFocusGrab`; popups need
  `anchor.edges: Edges.Top`, `[qs]` §2.2), Top-layer toasts hidden under fullscreen, the
  `set-output-power` action for `Lock.qml`, and the bind examples of §4.6.
* The join rule W27.

**To the headless area:** everything here is backend-agnostic except §11.1. On a headless output,
`set_output_power` should just stop rendering and start the pacer (the headless backend provides a
no-op `clear`).

### 21.2 This area needs

**From the IPC area:**

* The IPC socket, the JSON for the objects above, and the event stream. Workspace, window and
  output objects should use `WorkspaceInfo`, `WindowPlacement` and the hook stream as their source.
* `IdleInhibitOwner` allocation, and release on disconnect.
* Refusing synthetic input while `is_locked()` (`[ipcu]` §3.5 R3).
* A decision whether IPC synthetic input calls `notify_activity()` (recommended: yes).

**From the headless area:**

* the virtual-output backend and the test harness that runs Quickshell and wayland clients for the
  e2e scenarios of §17.2;
* a `clear()` equivalent for power off.

**From the port area:**

* the QML changes: `Workspaces.qml` on `Quickshell.WindowManager`, and `Windows.qml` joining IPC
  windows to `ToplevelManager` by app id, title and `listing_serial` rank;
* `Lock.qml` calling the IPC `set-output-power`;
* `BarPopup.qml` with `grabFocus: true`;
* toasts on `WlrLayer.Top`.

**From the config owner** (whoever owns binds overall): key repeat for binds (the user's volume keys
were `repeating` in Hyprland, `[port]` §7). It is not part of this area. `BindSpec` (§4.4) is where a
`repeat` flag would go, additively.

### 21.3 Reconciliation with the sibling drafts

> **Contract.** Resolved in 00 §0: action names → A1 (no serde aliases: `move-window-to-workspace`,
> `toggle-special-workspace`, `set-output-power`; `{ focus-workspace = "previous" }` instead of
> `focus-workspace-previous`); bind flags → A2 (inline, `when-locked`, `when-inhibited`, `repeat`);
> `WorkspaceRef` → A3 (no `"id:K"`: the IPC's ids are references, A4); DPMS owner → A7 (this
> area); pinned windows → A10 (removed from the IPC); activation → `activate_window` (A14);
> hidden window on activation → U4, A6 (the focused output); compositor clipboard → as below.

`02-ipc.md`, `03-screenshot.md` and `04-quickshell-port-and-testing.md` were being written at the same
time as this document. Read on 2026-09-25, they differ from it in the points below. The semantics
agree in every case; the S1 contract picks the spellings. This document's model and compositor API
(`WorkspaceAction`, `run_workspace_action`, `set_output_power`, …) do not depend on the spelling.

| Topic | This document | Sibling draft | Recommendation |
|-------|---------------|---------------|----------------|
| Action names | `move-to-workspace`, `toggle-special`, `output-power`, `{ focus-workspace = "previous" }` (§4.1) | IPC: `move-window-to-workspace`, `toggle-special-workspace`, `set-output-power { state, output }`, `focus-workspace-previous`, with a primary-field rule (`02-ipc.md` §9). Port: `move-to-workspace`, `toggle-special`, `output-power { output, on }` (RQ-WS-6, RQ-IPC-9). | Take the IPC draft's `Action` (it owns the type and its primary-field rule), and add `move-to-workspace` and `toggle-special` as serde aliases, because the port's binds and the Hyprland-shaped vocabulary use them. |
| Bind flags | `{ action = …, locked = true, inhibited = true }` (§4.4) | Port RQ-BIND-1: inline options in every table action, `when-locked = true`, `repeat = true`, owned by the `Action` owner. | Adopt the inline form. `locked` ≡ `when-locked`; this area's `inhibited` becomes `when-inhibited`. Key repeat stays with the `Action` owner. |
| `WorkspaceRef` | now the IPC draft's grammar plus `"id:K"` (§3.4) | IPC draft without `"id:K"` | Add `"id:K"` so IPC clients can use the ids they are given. |
| DPMS owner | this area (§11, S1.WM.14: backend, wlr-output-power, wake) | IPC I30: "implemented in the backend by this area" | One owner. This document recommends S1.WM.14, with the IPC calling `set_output_power`. The wake rule agrees: the IPC wants any key, button or motion; `[idle] wake_on_*` defaults to exactly that. Port RQ-DPMS-1 adds synthetic input: the IPC area calls `set_all_outputs_power(On, Wake)` from its input core. |
| Pinned windows | none in S1 (§20 item 13) | IPC `pin-window` expects `set_window_pinned` from WS | Answer `unsupported` in S1, as the IPC draft already allows. Pinning later = a window that belongs to no workspace and stays in the space. |
| Activation | `activate_window(window, source)` (§3.12) | IPC `Skarn::focus_window_anywhere` | Same function. The IPC's `raise = false` maps to a keyboard-focus-only variant, `activate_window_no_raise`, which this area adds with S1.WM.4. |
| Hidden window on activation | shown on the focused output (W13) | Port RQ-WS-2: on its own output | §20 item 2. |
| Compositor clipboard | `set_owned_selection` plus the wrapper `set_compositor_clipboard` (§13.2) | Screenshot §11: `set_compositor_clipboard(CompositorSelection)` | Already matched by the wrapper. |

