# 04 — S1: the Quickshell port and the verification strategy

> **Status.** Design for milestone S1, areas QS (the port) and TEST (headless backend and harness).
> **`00-contract.md` is authoritative**: where it and this document disagree the contract wins, and
> the sections it changes start with a **Contract** note. Amendments that touch this document
> (00 §0.2): A1 the action spellings (§2.20, RQ-WS-6); A2 inline bind flags (RQ-BIND-1, §2.20); A6 a
> window on a hidden workspace is shown on the **focused** output (RQ-WS-2); A7 WM owns DPMS, the
> headless arm included (§4.2, RQ-DPMS-1); A8 activity and waking through the hook
> `on_user_activity` (RQ-PROTO-5, RQ-DPMS-1, §4.4); A9 one seat pipeline (TEST.2) instead of a
> synthetic `InputBackend`, the test socket's input being physical (TD5, TD7, §4.3, §4.4); A12/A13
> `created_seq` and clipped strings (RQ-IPC-6, RQ-IPC-10); A15 icon paths (RQ-IPC-11); A16
> `SKARN_EXE` (RQ-IPC-1); A17 screenshot spellings; A19 the screenshot defaults; A24 the port speaks
> the IPC's wire (§2.7, §3.1); A25 the harness uses `skarn-ipc` (§4.5); A29 notifications through the
> portal (QD25); A30 the port directory is a git repository (§5.2). §0.3 of the contract is the
> ledger of every requirement of §3 with the package that satisfies it. The package tables are
> 00 §2.4 and §2.5; the TTY checklist is 00 §3.2. "WS" and "PROTO" below are area WM (`01`), "IPC" is
> `02`, "SHOT" is `03`.

This is the S1 area design for two things:

* **(A) the port** of the user's Quickshell shell from `~/.config/quickshell/hyprland` to
  `~/.config/quickshell/skarn`, started by Skarn through `[general] startup = ["qs -c skarn"]`;
* **(B) verification**: a headless backend for Skarn and an end-to-end harness that runs the real
  Skarn binary with real clients (Quickshell with the ported config, wl-clipboard/cliphist, the
  portal, protocol probes) without a seat, a TTY or the user's session, plus the checklist of what
  only the user can check on a TTY.

The other S1 areas are referred to by name: **IPC** (socket, `skarn msg`, shared serde types,
icons, input injection), **WS** (workspaces model, ext-workspace), **SHOT** (native screenshot),
**PROTO** (Wayland protocols and layer-shell fixes: session lock, idle, data-control,
wlr-foreign-toplevel-management, hyprland-toplevel-export, xdg-activation, DPMS). Where their
designs and this one disagree, the S1 contract reconciles them; §3 is the hard list of what this
area needs from them and §8 the summary of every interface crossing the boundary.

**Conventions.**

| Prefix | Means |
|--------|-------|
| `SK:` | the Skarn tree at `35b43af` (branch `portal`), `/mnt/HDD/Projects/Skarn` |
| `cfg:` | `~/.config/quickshell/hyprland/` (read only; every one of its 48 files was read for this design) |
| `port:` | `~/.config/quickshell/skarn/` (the port, to be created) |
| `hypr:` | `~/.config/hypr/hyprland.lua` |
| `qs:` | Quickshell source at tag v0.3.1 (a scratch clone of its `src/`, not kept), which is the installed `quickshell 0.3.1-1.1` |
| `smithay:` | `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/` |
| `R-QS`, `R-PORT`, `R-SKARN`, `R-ART`, `R-IPCC`, `R-IPCI` | the research reports `s1-quickshell.md`, `s1-port.md`, `s1-skarn.md`, `s1-prior-art.md`, `ipc-compositors.md`, `ipc-consumers.md` in `research/` (next to this document) |

Nothing was run for this design: no Skarn, no Quickshell, no connection to the user's session.
Code claims were checked by reading the files cited. British spelling throughout.

---

## 0. Summary

> **Contract (A9, A12, A24).** Item 4: the order is the IPC's `created_seq`. Item 8: headless input
> comes from the test control socket through TEST.2's seat pipeline as physical input, not from a
> synthetic `InputBackend`. Requests use `skarn msg --json request` on the IPC's wire.

1. **The port is small and mechanical except for one file.** Nine files import
   `Quickshell.Hyprland` and three call `hyprctl` (R-PORT §0.1). Of the 48 files, 9 are modified,
   5 rewritten and 6 deleted (Screenshot, Agents and three scripts); 28 are copied unchanged; 2 are
   new (§2.1). All knowledge of Skarn's IPC JSON lives in **one new file,
   `services/Skarn.qml`** (QD2), so a wire-format change is a one-file change.
2. **Skarn state comes from `skarn msg --json event-stream` run as a `Process`**, not from
   `Quickshell.Io.Socket`: `Socket` never reconnects after an established connection drops and gets
   stuck after a failed first connect (`qs:io/socket.cpp:47-51, 75-84`). The process is restarted
   with back-off and the stream's snapshot resynchronises everything (QD3).
3. **Workspaces in the bar come from ext-workspace-v1 through `Quickshell.WindowManager`** (QD6);
   windows, focus, outputs, cursor, DPMS, icons and PIDs come from the IPC; previews come from
   `hyprland-toplevel-export-v1` on wlr-foreign-toplevel handles, as the user decided.
4. **Quickshell's `Toplevel` has no id**, so previews need a join between IPC windows and
   Quickshell toplevels. The port pairs windows with equal `(app_id, title)` **in creation order**:
   Quickshell appends toplevels in the order their handles become ready
   (`qs:wayland/toplevel/qml.cpp:142-151`, `wlr_toplevel.cpp:58,67`), and PROTO must announce
   handles in the IPC's `created_seq` order with identical strings (QD8, RQ-PROTO-7, RQ-IPC-10).
5. **Bar popups use `PopupWindow.grabFocus`** (an `xdg_popup.grab`) instead of
   `HyprlandFocusGrab`, open **upward** from the bottom bar, and keep `Popups` in step when Skarn
   dismisses them. This needs PROTO's fix of layer-rooted popup grabs (`SK:src/shell.rs:1274-1289`,
   defect L3) and of window popups hidden under a bottom bar (L4) (RQ-PROTO-1, -2).
6. **Removed:** the QML screenshot module (Print is bound to Skarn's native tool), the Agents
   button, service and script, and `window-icon.py` (icons come from the IPC, which reads X11
   `_NET_WM_ICON` itself). **Kept:** workspaces, per-app volume and MPRIS controls in the hover
   preview, DND and wallpaper state (through a `StateDir` pragma that keeps the existing state
   directory, QD18).
7. **Media keys** use a new `IpcHandler { target: "media" }` over Quickshell's Mpris service,
   because `playerctl` is not installed (QD17).
8. **Headless Skarn is a runtime mode of the same binary** (`skarn --headless --output
   NAME=WxH@HZ …`): no libseat, udev or libinput; outputs render into offscreen Vulkan textures on
   the render node through `OutputDamageTracker`; a timer stands in for vblank; input comes only
   from a synthetic `InputBackend`. The refactor keeps the `(DrmNode, crtc)` keys, so repaint
   scheduling, frame callbacks, presentation feedback, captures and HDR bookkeeping are shared
   with KMS (TD2).
9. **The end-to-end harness is a workspace crate `e2e/`** (`skarn-e2e`) that starts headless Skarn
   in private XDG directories with a private D-Bus, drives it through a headless-only **test control
   socket** (input, output hotplug, readback of what the screen shows, frame counters) and the
   IPC, runs real clients, and asserts protocol behaviour, IPC state and pixels (§4).
10. **What stays manual** is listed in the TTY checklist (§4.9): real KMS, HDR on the real monitor,
    DPMS power, NVIDIA scanout, VT switching, real devices and apps, PAM with the real password.

---

## 1. Decisions

Kind: **U** = the user's decision (binding), **R** = follows from the research, **N** = new here.

### 1.1 The port

> **Contract (A24, A1, A7, A29, A35, A37, U8).** QD4 and QD16 are amended in place: requests are
> `skarn msg --json request '{"method": …, "params": …}'`, and DPMS is the action `set-output-power`.
> QD25 holds: notifications are Skarn's, through the portal. QD19's forwarder is an IPC peer: its
> editor is captioned "Screenshot for skarn" with the 500 ms guard, and `skarn msg` waits for it
> without a timeout (A35); the user's `Print` is Skarn's own default bind (A33). QD17's "no new bar
> widget" is about the bar: the control centre (QD26) has a full player. QD26 and QD27 are new (U8).

| # | Decision | Rationale / evidence | Kind |
|---|----------|----------------------|------|
| QD1 | **The port lives in `~/.config/quickshell/skarn`**, is started by Skarn with `[general] startup = ["qs -c skarn"]` and keybinds call `qs -c skarn ipc call …`. `~/.config/quickshell/hyprland` is never modified. | User decision | U |
| QD2 | **One IPC adapter.** `port:services/Skarn.qml` is the only file that parses or builds IPC JSON; every other file uses its properties and functions (§2.7). | A wire change touches one file | N |
| QD3 | **Event stream = `Process { command: [exe, "msg", "--json", "event-stream"] }` with a `SplitParser`**, restarted on exit after 1 s, doubling to 10 s, reset to 1 s when a snapshot arrives. Not `Quickshell.Io.Socket`. | `Socket` clears `targetConnected` once connected (`qs:io/socket.cpp:50`) so a dropped connection is never retried, and a failed connect leaves `socket != nullptr` so `connected = true` does nothing (`:75-84`). `Process` kills its child on destruction (`qs:io/process.cpp:31-37`). R-QS §2.12 | R |
| QD4 | **Requests = one `skarn msg --json request '<request>'` process each** (the IPC's `{"method", "params"}` wire, which prints the reply's `ok` object): fire-and-forget actions through `Quickshell.execDetached`, queries through a `Process` + `StdioCollector`. | Requests are rare (clicks, keybinds); no socket lifecycle in QML | N |
| QD5 | **Binary: `$SKARN_EXE`, else `skarn` from `PATH`.** Skarn exports `SKARN_EXE` (absolute path of its own executable) and `SKARN_SOCKET` to every child (RQ-IPC-1). | Skarn is run from the development tree today (`which skarn` finds nothing) | N |
| QD6 | **The workspace pills use `Quickshell.WindowManager` (ext-workspace-v1)**: `WindowManager.screenProjection(screen).windowsets`, filtered by `shouldDisplay`, sorted by `coordinates[0]`; click and wheel call `activate()`. The IPC's workspaces are used only for labels and filtering elsewhere. | Standard protocol, no process per click; exercises WS's ext-workspace with a real client (`qs:windowmanager/windowset.hpp:24-73`) | N |
| QD7 | **Window list from the IPC; activation and close through the IPC by id.** Quickshell's `ToplevelManager` is used only as the preview source. | IPC `focus-window` switches workspace and restores minimized windows (RQ-IPC-9); wlr `activate` is a hint | R (R-QS §4 option c) |
| QD8 | **Toplevel join by `(app_id, title)` groups paired in creation order** (IPC `created_seq` ascending vs `ToplevelManager.toplevels` order). A group whose two sides differ in size stays unpaired until they agree ("No preview" for that moment). | §0.4; the only race is transient and self-heals on the next change | N |
| QD9 | **Minimized windows are listed** (the taskbar restores them); windows on **special** workspaces are not; windows of size ≤ 1 are not. | Hyprland listed neither hidden nor special (`cfg:services/Windows.qml:94`); Skarn has minimize | R (R-PORT §8) |
| QD10 | **Icons from the IPC**, in this order: the app's own pixels (`icon.source` `toplevel-buffer` or `x11` → `icon.path`), then `icon.name` if absolute or present in the shell's theme, then `icon.path`, then `Utils.appIcon(app_id)`, then `application-x-executable`. The desktop menu uses `DesktopEntries.byId(icon.desktop_id)` before `heuristicLookup`. | User decision (no `window-icon.py`); `qs:core/desktopentry.hpp:309-313` | U + N |
| QD11 | **Bar popups: `PopupWindow.grabFocus: true`** (the base property, not a redeclared one), anchored `Edges.Top`/`Edges.Top` on a 1-pixel rect at the bar's top edge, the `Theme.gap / 2` spacing a transparent strip masked out of the input region, and `onVisibleChanged` closing the popup in `Popups` when Skarn dismissed it. Hover previews keep `grabFocus: false`. | `qs:window/popupwindow.cpp:63,73`; xdg-shell grab semantics (R-QS §2.2); the old anchor rect extended outside the parent, which xdg-shell forbids (R-PORT §5) | R |
| QD12 | **One edge-to-edge bar at the bottom**: anchored bottom/left/right, no margins, no radius, the panel colour as the window colour, a 1 px `Theme.border` line along its top edge, Top layer (so a fullscreen window covers it, `SK:src/backend/render_elements.rs:510-553`), automatic exclusive zone (= `Theme.barHeight`). | User decision | U |
| QD13 | **Translucency raised because S1 has no blur**: `Theme.bar` α 0.50 → 0.94, `Theme.panel` α 0.65 → 0.96. | Skarn has no blur (`SK:docs/ARCHITECTURE.md:462`); R-PORT §5 | N |
| QD14 | **Toasts bottom-right, above the bar, newest nearest the bar.** | Mirrors the old top-right placement for a bottom bar; stays clear of the sharing indicator (top-right) | N |
| QD15 | **Overlays (launcher, wallpaper picker), the polkit dialog and toasts open on the IPC's focused output; the clipboard picker opens on the output under the cursor, at the cursor.** | `Hyprland.focusedMonitor` today (R-PORT H1–H6) | R |
| QD16 | **DPMS through the IPC** (`set-output-power` with `state` `"on"`/`"off"` on `output = "*"`); Skarn wakes powered-off outputs on physical input by itself (RQ-DPMS-1), the QML's "on" call is kept as a second path. | `cfg:modules/Lock.qml:32-34,62-65`; `hypr:240-241` | R |
| QD17 | **Media keys through `qs -c skarn ipc call media playPause|next|previous`**, served by a new `IpcHandler` over Mpris. | `playerctl` is not installed (R-PORT §4). No new bar widget: user decision | U + N |
| QD18 | **State kept with `//@ pragma StateDir $BASE/quickshell/by-shell/f2c45aedd10fe4be03723644fa0a8c58`**, the Hyprland config's state directory, so DND and the wallpaper carry over and stay shared with the Hyprland config. | `qs:launch/launch.cpp:118-125`, `qs:core/paths.cpp:305` (`$BASE` = `GenericStateLocation` on Qt ≥ 6.7); existing `~/.local/state/quickshell/by-shell/f2c45…/{dnd,wallpaper}`; `qs ipc` finds instances by path id, which the pragma does not change (`qs:launch/command.cpp:255`) | N |
| QD19 | **The QML screenshot module and `screenshot-finish.sh` are removed**; `IpcHandler { target: "screenshot" }` stays as a one-line forwarder to Skarn's screenshot action so `qs ipc call screenshot region` keeps working. | User decision | U |
| QD20 | **The Agents button, service and script are removed**, with `Utils.until()`, used only by them. | User decision; R-PORT §6 | U |
| QD21 | **`window-icon.py` is removed**; the shell reads neither `/proc` nor X11. | User decision | U |
| QD22 | **A `debug` IpcHandler** returns the shell's view as JSON (`qs -c skarn ipc call debug state`), for the end-to-end tests (§4.7). | Makes QML state observable without pixels | N |
| QD23 | **Idle timeouts overridable by environment**: `QS_SKARN_LOCK_AFTER` (default 300 s) and `QS_SKARN_DPMS_AFTER` (default 600 s). Unset in the real session. | Lets the tests run the real idle flow in seconds | N |
| QD24 | **Each bar lists the workspaces of its own screen**, as today. | `cfg:bar/Workspaces.qml:12-14` | R |
| QD25 | **The shell sends no screenshot notifications**; SHOT owns them. If SHOT decides otherwise, §2.7 gives the ten-line handler. | Keeps notification logic in one place | N |
| QD26 | **A control centre** (§2.21): a bar popup from a button at the bar's right end and `qs -c skarn ipc call controlcentre toggle`, holding the clock, weather, player and system-monitor cards and a power menu. | User decision (U8) | U |
| QD27 | **The launcher gains favourites, categories and a search that also calculates, converts and searches the web** (§2.22). | User decision (U8) | U |
| QD28 | **Settings the user edits live in `settings.json`** at the port's root (weather place and units, web-search URL), read by `services/Settings.qml`; state the shell writes (favourites, the weather cache) lives in the state directory (QD18). | Config in the config directory, state in the state directory | N |

### 1.2 Verification

> **Contract (A9).** TD5 and TD7 are replaced: there is no synthetic `InputBackend`. TEST.2 turns the
> handlers of `src/input.rs` into source-aware functions; the test control socket calls them with
> `InputSource::Physical`, because on a headless seat it *is* the keyboard and the mouse. So test
> input reaches Skarn's dialogs and the lock screen as physical input does, and the IPC's gate stays
> closed for IPC input in every mode (and is tested headless, scenario IPC-9). **Contract (A30,
> A32):** TD8's separation is enforced by a gate: every scenario returns at once unless
> `SKARN_E2E=1`, which `make e2e` sets after building, so `cargo test --workspace` never starts a
> session, and TD15's guard only acts behind the gate. TD12's `SKARN_E2E_QS_CONFIG` is, under
> `make e2e`, a copy of the port repository's `main` (`target/e2e-qs`), never the live directory
> mid-package.

| # | Decision | Rationale / evidence | Kind |
|---|----------|----------------------|------|
| TD1 | **Headless is `skarn --headless`, a runtime mode of the one binary**, not a cargo feature. | The tested binary is the shipped binary | N |
| TD2 | **Backend refactor that keeps the `(DrmNode, crtc)` keys**: `Backend.session: Option<LibSeatSession>`, `Device.kms: Option<KmsDevice>` (the KMS-only fields), `SurfaceData.sink: OutputSink` (`Drm(SkarnDrmOutput)` or `Headless(HeadlessSink)`). Headless outputs live on a `Device` for the render node with synthetic CRTC handles `0xE000_0001 + n` (`drm::control::from_u32`, `drm-0.14.1/src/control/mod.rs:83`). | `render_surface`, `frame_finish`, capture hooks and HDR bookkeeping are keyed by `(node, crtc)` (`SK:src/backend/surface.rs:858, 1041`; `SK:src/capture/render.rs:380-969`); keeping the keys shares all of it | N |
| TD3 | **Real-time frame clock**: after a headless frame is queued, a calloop timer of one frame duration calls the unchanged `frame_finish(node, crtc, &mut None)`. Idle outputs render nothing, as on KMS. | Clients run on real clocks; `frame_finish` already handles missing hardware timestamps (`surface.rs:1056-1068`) | N |
| TD4 | **Headless never opens libseat, udev or libinput, never exports the session environment, never needs the system bus; config errors are fatal (exit 3); the portal child gets `SKARN_PORTAL_NO_XDP_RESTART=1`.** | Tests must not touch the user's session; `export_environment = false` stops every export (`SK:src/portal/supervisor.rs:620`) | N |
| TD5 | **Contract A9:** all test input goes through the seat pipeline of TEST.2 (`Skarn::keyboard_key`, `pointer_motion_to`, `pointer_button`, `pointer_axis`, … with `InputSource::Physical`); the IPC's input actions use the same functions with `InputSource::Synthetic`. (Draft: a synthetic `InputBackend` in `src/synthetic.rs`.) | `SK:src/input.rs:218-232` is generic over `B: InputBackend`; Smithay provides `UnusedEvent` for unused kinds (`smithay:src/backend/input/mod.rs:78, 627-679`) | N |
| TD6 | **Test verbs travel on a separate headless-only control socket** (`--test-socket PATH`), not on the IPC. | Test verbs can never reach a real session or the stable IPC schema, and the harness does not wait for IPC's schedule | N |
| TD7 | **Contract A9:** the test socket's input is physical input of the headless seat, so it reaches Skarn's modal UI and the lock screen like a real keyboard; the IPC's rails (R-IPCI R3: never into Skarn's dialogs or a locked session) stay in every mode. | The screenshot editor and the lock flow must be testable | N |
| TD8 | **The harness is a workspace member `e2e/` (`skarn-e2e`, `publish = false`)**; tests in `e2e/tests/<area>.rs`, one file per S1 area, append-only. `make e2e` builds, then runs `cargo test -p skarn-e2e`. | Keeps GPU- and process-heavy tests out of the root `cargo test` | N |
| TD9 | **Isolation by allowlist**: every process the harness starts gets `env_clear()` plus an allowlisted environment, private `XDG_RUNTIME_DIR` (0700), `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, a private `dbus-daemon` without service directories, and `DBUS_SYSTEM_BUS_ADDRESS` pointing at a socket that does not exist. | A test run from a terminal of the user's Hyprland session must not reach it (`HYPRLAND_INSTANCE_SIGNATURE`, `DISPLAY`, the session bus, polkit on the system bus) | N |
| TD10 | **Missing external tools skip a test** with a `SKIP:` line; `SKARN_E2E_STRICT=1` turns skips into failures (CI). `qs` is required only by the port suite. | `grim`, `wtype`, `playerctl` are not installed here | N |
| TD11 | **Pixels are checked with probes and tolerances**, never with golden images of Qt text. Two sources: *readback* (what the screen shows, overlays and cursor included, test socket) and *stills* (IPC screenshot or ext-image-copy-capture, overlays excluded). | Font rasterisation differs between machines and versions | N |
| TD12 | **The port under test is copied read-only** from `$SKARN_E2E_QS_CONFIG` (default `~/.config/quickshell/skarn`) into the test's `XDG_CONFIG_HOME`; only the copy's `pam/password.conf` is replaced (pam_exec with a test password). | The tests never write to the user's files | N |
| TD13 | **Headless HDR outputs** (`--output NAME=WxH@HZ,hdr`) switch the offscreen target to FP16 PQ/BT.2020 without connector properties, so SHOT's tone-mapping tests run headless. | `SK:src/backend/hdr.rs` applies states through `DrmCompositor::set_format` + connector commits; the headless sink replaces both | N |
| TD14 | **CI is later and needs a GPU runner.** Whether lavapipe offers Skarn's required extensions is unverified; `skarn --test-renderer` on the runner is the check. | `SK:src/render/device.rs:17-24`; R-SKARN §8 | R |
| TD15 | **The stale-binary guard**: the harness refuses to run when the `skarn` binary is older than the newest file under `src/`, `protocols/` or `portal/src/` and says to build. | An agent editing Skarn and running only `cargo test -p skarn-e2e` would otherwise test an old binary | N |
| TD16 | **Each S1 area writes its own acceptance scenarios** in its `e2e/tests/<area>.rs`, using the harness API (§4.5); §4.7 lists the scenarios this design expects, per area. | One harness, many owners | N |

---

## 2. The port, file by file

### 2.1 Target tree and file map

Every file of `cfg:` (48 files, 4 621 lines, R-PORT §1) with its fate. "Keep" = copied byte for
byte.

| File | Lines | Fate | What changes (section) |
|------|------:|------|------------------------|
| `shell.qml` | 72 | **Rewrite** | pragmas, no Screenshot, `media`/`debug` handlers, screenshot forwarder (§2.3) |
| `common/BarPopup.qml` | 69 | **Rewrite** | upward anchor, `grabFocus`, dismissal sync, mask, fade-in (§2.6) |
| `common/Button.qml` | 58 | Keep | |
| `common/Divider.qml` | 7 | Keep | |
| `common/Dropdown.qml` | 64 | Keep | |
| `common/Icon.qml` | 14 | Keep | |
| `common/Label.qml` | 9 | Keep | |
| `common/MenuItem.qml` | 73 | Keep | |
| `common/Overlay.qml` | 61 | Modify | screen from the IPC, no Hyprland import, fade-in (§2.11) |
| `common/Popups.qml` | 17 | Keep | |
| `common/SearchField.qml` | 53 | Keep | |
| `common/Slider.qml` | 60 | Keep | |
| `common/Tabs.qml` | 46 | Keep | (MixerButton uses it) |
| `common/Theme.qml` | 34 | Modify | alphas, comments (§2.4) |
| `common/Utils.qml` | 53 | Modify | `until()` removed (§2.15) |
| `bar/AgentsButton.qml` | 147 | **Delete** | QD20 |
| `bar/Bar.qml` | 68 | **Rewrite** | bottom, edge to edge, no Agents (§2.5) |
| `bar/Clock.qml` | 191 | Keep | |
| `bar/MediaControls.qml` | 98 | Keep | (still only inside the hover preview) |
| `bar/MixerButton.qml` | 256 | Keep | |
| `bar/NotifButton.qml` | 99 | Keep | |
| `bar/TaskButton.qml` | 299 | Modify | IPC windows, icons, urgency, focus order, join, indicator on top (§2.9) |
| `bar/Tasks.qml` | 20 | Keep | |
| `bar/TrayMenu.qml` | 70 | Keep | |
| `bar/Tray.qml` | 65 | Keep | |
| `bar/Workspaces.qml` | 61 | **Rewrite** | ext-workspace through `Quickshell.WindowManager` (§2.10) |
| `modules/Background.qml` | 52 | Modify | first wallpaper fades in (§2.15) |
| `modules/Clipboard.qml` | 292 | Modify | cursor from the IPC, cursor's output (§2.12) |
| `modules/Launcher.qml` | 122 | **Rewrite** | favourites, categories, grid, calculator and web search (§2.22, QS.8) |
| `modules/Lock.qml` | 79 | Modify | DPMS via the IPC, overridable timeouts (§2.13) |
| `modules/LockContent.qml` | 97 | Keep | (its blur is Qt's `MultiEffect`, not the compositor's) |
| `modules/NotifCard.qml` | 161 | Keep | |
| `modules/Polkit.qml` | 131 | Modify | screen from the IPC (§2.11) |
| `modules/Screenshot.qml` | 481 | **Delete** | QD19 |
| `modules/Toasts.qml` | 58 | Modify | bottom-right, IPC focus and fullscreen (§2.11) |
| `modules/WallpaperPicker.qml` | 130 | Keep | |
| `pam/password.conf` | 1 | Keep | |
| `scripts/agent-usage.py` | 80 | **Delete** | QD20 |
| `scripts/clipboard.py` | 98 | Keep | |
| `scripts/screenshot-finish.sh` | 33 | **Delete** | QD19 |
| `scripts/window-icon.py` | 200 | **Delete** | QD21 |
| `services/Agents.qml` | 43 | **Delete** | QD20 |
| `services/Audio.qml` | 90 | Keep | (PIDs now come from the IPC through `Windows.apps`, §2.18) |
| `services/Cards.qml` | 51 | Keep | |
| `services/NotifEntry.qml` | 77 | Keep | |
| `services/Notifs.qml` | 100 | Keep | (DND file through QD18) |
| `services/Wallpaper.qml` | 42 | Keep | (wallpaper file through QD18) |
| `services/Windows.qml` | 139 | **Rewrite** | on the IPC; grouping, join, icons (§2.8) |
| `services/Skarn.qml` | — | **New** | the IPC adapter (§2.7) |
| `services/Media.qml` | — | **New** | the player the media keys act on (§2.14) |
| `services/Settings.qml`, `settings.json` | — | **New** (QS.1) | the user's settings (QD28) |
| `bar/ControlCentreButton.qml`, `controlcentre/{ControlCentre,ClockCard,WeatherCard,MediaCard,MonitorCard,Dial,PowerMenu}.qml`, `controlcentre/weather/*.svg`, `services/{SystemStats,Weather}.qml` | — | **New** (QS.7) | the control centre (§2.21) |
| `launcher/{CategoryPane,AppGrid,ResultStrip}.qml`, `services/{Apps,Calc}.qml` | — | **New** (QS.8) | the launcher (§2.22) |

Totals of the copy: 27 kept, 9 modified, 6 rewritten (incl. `shell.qml` and, in QS.8, `Launcher.qml`), 6 deleted
(48 in all), 4 new files in QS.1–QS.4, and the files of QS.7 and QS.8. After QS.4,
`grep -rnE --exclude-dir=.git 'Quickshell\.Hyprland|hyprctl|Hyprland[A-Z.]' port:` must print nothing (acceptance
of S1.QS.4; QS.1 removes them from its own files only, 00 §2.5).

Quickshell's `qs.` import scheme registers new singletons in `services/` by their `pragma
Singleton`; no `qmldir` is needed.

### 2.2 Coverage: every Hyprland dependency and its replacement

Identifiers H1–H16 and C1–C5 are R-PORT §2a–2b.

| Id | Old | New | Where |
|----|-----|-----|-------|
| H1, H2, H3 | `Hyprland.focusedMonitor?.name` (overlays, polkit, toasts) | `Skarn.focusedOutput` | §2.11 |
| H4, H11 | Screenshot's monitor and scale | removed with the module | QD19 |
| H5 | `focusedMonitor.activeWorkspace.hasFullscreen` | `Skarn.focusedOutputHasFullscreen` | §2.7, §2.11 |
| H6, C4 | `hyprctl cursorpos -j` + monitor offset | `Skarn.query("cursor", …)` (`output`, `output_x`, `output_y`) | §2.12 |
| H7–H10 | `Hyprland.monitorFor/workspaces/activeWorkspace/activate` | `WindowManager.screenProjection(screen)` / `Windowset.activate()` | §2.10 |
| H12 | `Hyprland.activeToplevel.address` | `Skarn.focusedWindowId` | §2.8 |
| H13 | `Hyprland.toplevels[].urgent` | window `urgent` | §2.9 |
| H14 | `HyprlandToplevel.wayland` (activate, close, preview) | IPC `focus-window` / `close-window`; `Windows.toplevel(id)` from the join for previews | §2.8 |
| H15, C1 | `hyprctl clients -j` refreshed on socket2 events | the IPC event stream | §2.7 |
| H16 | `HyprlandFocusGrab` | `PopupWindow.grabFocus` | §2.6 |
| C2, C3 | `hyprctl dispatch focus/close` | IPC actions | §2.8 |
| C5 | `hyprctl dispatch dpms` | IPC `set-output-power` | §2.13 |
| socket2 events | `openwindow` … `focusedmon` (R-PORT §2c) | `window-opened`, `window-changed`, `window-closed`, `workspace-changed`, `output-changed`, `focus-changed`, the `*-snapshot` events, `done` (02 §10) | RQ-IPC-5 |
| `window-icon.py` | Wine `.exe` / `_NET_WM_ICON` via `/proc` and Xlib | IPC `icon` | QD10, RQ-IPC-11 |

### 2.3 `shell.qml` (rewrite)

> **Contract (00 §2.5, A37).** The file below is the state after QS.4. QS.1 writes it without the
> `screenshot` and `media` handlers and with a `debug` handler holding only what QS.1's files
> provide (`popup`, `dnd`, `toasts`, `wallpaper`); QS.2 adds `screenshot` and the IPC and window
> fields of `debug`, QS.3 the `workspaces` field, QS.4 `media`, `locked` and
> `fullscreenOnFocusedOutput`. QS.7 adds `PowerMenu { onLockRequested: lock.lock() }`, the
> `controlcentre` handler (`toggle()`, `close()`) and a `controlCentre` field in `debug`
> (§2.21); QS.8 adds the launcher's `favourite(id: string)` and `query(text: string)` functions
> and a `launcher` field in `debug` (§2.22).

```qml
//@ pragma UseQApplication
//@ pragma IconTheme breeze-dark
//@ pragma StateDir $BASE/quickshell/by-shell/f2c45aedd10fe4be03723644fa0a8c58

// Quickshell desktop shell for Skarn. Skarn starts it: [general] startup = ["qs -c skarn"].
// Keybinds call into it with: qs -c skarn ipc call <target> <function>
// The state directory is the Hyprland config's (DND and wallpaper carry over and stay shared).

import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.WindowManager
import qs.common
import qs.services
import qs.bar
import qs.modules

ShellRoot {
    Variants {
        model: Quickshell.screens
        Background {}
    }

    Variants {
        model: Quickshell.screens
        Bar {}
    }

    Toasts {}
    Launcher {}
    Clipboard { id: clipboard }
    WallpaperPicker {}
    Lock { id: lock }
    Polkit {}

    // Open any bar popup by name: calendar, notifications, mixer, task:<app>, taskmenu:<app>, tray:<id>
    IpcHandler {
        target: "popup"
        function toggle(name: string): void { Popups.toggle(name); }
        function close(): void { Popups.close(); }
    }

    IpcHandler {
        target: "notifications"
        function clear(): void { Notifs.clear(); }
        function dnd(): void { Notifs.setDnd(!Notifs.dnd); }
    }

    IpcHandler {
        target: "launcher"
        function toggle(): void { Popups.toggle("launcher"); }
    }

    IpcHandler {
        target: "clipboard"
        function toggle(): void { clipboard.toggle(); }
    }

    IpcHandler {
        target: "wallpaper"
        function toggle(): void { Popups.toggle("wallpicker"); }
        function set(path: string): void { Wallpaper.set(path); }
    }

    IpcHandler {
        target: "lock"
        function lock(): void { lock.lock(); }
    }

    // Media keys (playerctl is not installed): the playing player, else one that can play
    IpcHandler {
        target: "media"
        function playPause(): void { if (Media.active?.canTogglePlaying) Media.active.togglePlaying(); }
        function next(): void { if (Media.active?.canGoNext) Media.active.next(); }
        function previous(): void { if (Media.active?.canGoPrevious) Media.active.previous(); }
    }

    // Print is bound to Skarn's own screenshot tool; this keeps the old command working
    IpcHandler {
        target: "screenshot"
        function region(): void { Skarn.action({ "screenshot": "interactive" }); }  // SHOT's action (RQ-SHOT-1)
    }

    // For Skarn's end-to-end tests: what the shell believes, as JSON
    IpcHandler {
        target: "debug"
        function state(): string {
            return JSON.stringify({
                ipcReady: Skarn.ready,
                focusedOutput: Skarn.focusedOutput,
                focusedWindow: Skarn.focusedWindowId,
                fullscreenOnFocusedOutput: Skarn.focusedOutputHasFullscreen,
                popup: Popups.active,
                locked: lock.locked,
                dnd: Notifs.dnd,
                toasts: Notifs.toasts.length,
                wallpaper: Wallpaper.current,
                apps: Windows.apps.map(a => ({
                    id: a.id,
                    pids: a.pids,
                    windows: a.windows.map(w => ({
                        id: w.id, title: w.title, minimized: w.minimized,
                        workspace: Windows.workspaceLabel(w),
                        toplevel: Windows.toplevel(w.id) !== null,
                        icon: Windows.iconFor(w, a.cls)
                    }))
                })),
                workspaces: Quickshell.screens.map(s => ({
                    screen: s.name,
                    windowsets: WindowManager.screenProjection(s).windowsets
                        .filter(w => w.shouldDisplay)
                        .map(w => ({ id: w.id, name: w.name, active: w.active, urgent: w.urgent }))
                }))
            });
        }
    }
}
```

`Lock` exposes `locked` already (`cfg:modules/Lock.qml:13`). The pragma lines must stay above the
first `import` (`qs:launch/launch.cpp` stops reading pragmas at the first `import` line).

### 2.4 `common/Theme.qml` (modify)

* Line 13 comment → `// Nearly opaque surfaces: Skarn has no blur yet (see the ext-background-effect note in 04 §2.19)`.
* `bar: Qt.rgba(0.125, 0.137, 0.149, 0.94)` (was 0.50).
* `panel: Qt.rgba(0.125, 0.137, 0.149, 0.96)` (was 0.65).
* `gap` (10) is now only the popup/toast spacing; `radius` (6) is still used by popups, cards and
  overlays; `barHeight` stays 34. No other change.

### 2.5 `bar/Bar.qml` (rewrite)

The window becomes the bar; its three groups move out of the rounded `Rectangle` unchanged, except
that `AgentsButton {}` (`cfg:bar/Bar.qml:65`) is dropped. Write the file as:

```qml
import QtQuick
import QtQuick.Layouts
import Quickshell
import Quickshell.Wayland
import qs.common

// Edge-to-edge bar along the bottom of each screen
PanelWindow {
    id: root

    required property var modelData
    screen: modelData

    WlrLayershell.namespace: "quickshell-bar"
    anchors.bottom: true
    anchors.left: true
    anchors.right: true
    implicitHeight: Theme.barHeight
    color: Theme.bar

    // Where the bar meets the windows
    Rectangle {
        anchors.top: parent.top
        anchors.left: parent.left
        anchors.right: parent.right
        height: 1
        color: Theme.border
    }

    // cfg:bar/Bar.qml:30-50 unchanged (launcher Button with its original glyph, Workspaces, divider, Tasks)
    // cfg:bar/Bar.qml:52-54 unchanged (Clock centred)
    // cfg:bar/Bar.qml:56-66 unchanged except that line 65 (AgentsButton {}) is removed
}
```

The copied blocks keep their `anchors.*: parent.*`; `parent` is now the window's content item.
Copy the lines with the file's own bytes: the launcher glyph is a Nerd Font private-use character.
The exclusive zone stays automatic: `ExclusionMode.Auto` with one edge anchored reserves
`implicitHeight` plus the opposite margin (0) (R-QS §2.1), so Skarn's work area loses 34 logical
pixels at the bottom.

### 2.6 `common/BarPopup.qml` (rewrite)

```qml
import QtQuick
import Quickshell

// A popup that opens upward from a bar item (the bar is at the bottom of the screen).
// Visible while Popups.active === name. With grabFocus (the default) Skarn grabs the pointer and
// keyboard for it: a click outside the shell dismisses it, clicks on the bar still reach the bar,
// and Esc closes it.
PopupWindow {
    id: root

    required property string name
    required property Item owner
    property int contentWidth: Theme.popupWidth
    default property alias content: body.data
    readonly property bool shown: Popups.isOpen(name)

    // Where the owner sits in the bar, captured when the popup opens
    property real ownerX: 0

    // Called when the popup opens, so contents can refresh
    signal opened

    // PopupWindow's own property (an xdg_popup grab); a user such as the task preview sets it false.
    // Do not redeclare it: a `property bool grabFocus` here would shadow the real one.
    grabFocus: true

    // Position first, then show, so the popup never appears at a stale spot
    onShownChanged: {
        if (shown) {
            ownerX = owner.mapToItem(null, 0, 0).x;
            visible = true;
            opened();
        } else {
            visible = false;
        }
    }
    // Skarn dismissed it (click outside the shell, another client's grab): keep Popups in step
    onVisibleChanged: if (!visible && shown) Popups.close(name)

    // A 1 px anchor rect along the bar's top edge (xdg-shell forbids a rect outside the parent);
    // the popup is centred on the owner and grows upward. Slide (the default) keeps it on screen.
    anchor.window: owner.QsWindow.window
    anchor.rect.x: ownerX
    anchor.rect.y: 0
    anchor.rect.width: owner.width
    anchor.rect.height: 1
    anchor.edges: Edges.Top
    anchor.gravity: Edges.Top

    visible: false
    color: "transparent"
    implicitWidth: contentWidth
    implicitHeight: Math.max(40, Math.max(body.childrenRect.height, body.children[0]?.implicitHeight ?? 0) + 24) + Theme.gap / 2
    // The gap between the popup and the bar is part of the surface but takes no input
    mask: Region { item: bg }

    Rectangle {
        id: bg
        anchors.fill: parent
        anchors.bottomMargin: Theme.gap / 2
        radius: Theme.radius
        color: Theme.panel
        border.color: Theme.border
        // Stands in for Hyprland's fadePopups (fade in only; hiding is immediate)
        opacity: root.visible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 110 } }

        Item {
            id: body
            anchors.fill: parent
            anchors.margins: 12
            focus: true
            Keys.onEscapePressed: Popups.close(root.name)
        }
    }
}
```

Behaviour contract with Skarn (RQ-PROTO-1): a grabbing popup on the bar's layer surface gets the
keyboard even though the bar is `keyboard_interactivity = none`; a click on another client (or the
desktop) sends `popup_done`, which Quickshell turns into `visible = false`
(`qs:window/popupwindow.cpp:73`), which `onVisibleChanged` turns into `Popups.close(name)`; a
click on the bar (same client) reaches the bar, so the owner button's toggle still works. Popups
opened from a keybind (`qs ipc call popup toggle calendar`) carry Qt's last input serial; Skarn
only refuses a grab when another grab holds the seat under a different serial
(`SK:src/shell.rs:1305-1321`), so they get the grab.

### 2.7 `services/Skarn.qml` (new): the IPC adapter

> **Contract (A24).** Rewritten against the IPC's wire (02 §4, §7, §10): requests are
> `{"method", "params"}` through `skarn msg --json request`, which prints the reply's `ok` object;
> the stream is `*-snapshot` events, whole-object deltas and `done`; fields have no `is_` prefix
> (00 §0.3 has the mapping from the draft's names).

```qml
pragma Singleton

import QtQuick
import Quickshell
import Quickshell.Io

// Skarn's IPC. The event stream (`skarn msg --json event-stream`: a snapshot of each topic, then
// whole-object changes, each batch closed by `done`) is kept here as plain JS objects; requests go
// out through `skarn msg --json request`. This is the only file that knows the IPC's JSON
// (Skarn's docs/IPC.md; 04 §3.1 and the S1 contract §0.3 for what the shell relies on).
Singleton {
    id: root

    readonly property string exe: Quickshell.env("SKARN_EXE") || "skarn"

    // False until the current stream delivered its snapshot, and again while reconnecting
    // (the last state stays readable meanwhile).
    property bool ready: false
    property var outputs: ({})       // output name -> Output
    property var workspaces: ({})    // workspace id ("3", "special:magic") -> Workspace
    property var windows: ({})       // window id -> Window
    property string focusedWindowId: ""
    property string focusedOutput: ""
    property int retryDelay: 1000

    // A fullscreen window on the active workspace of the focused output (toasts stay away)
    readonly property bool focusedOutputHasFullscreen: {
        const out = outputs[focusedOutput];
        if (!out) return false;
        return Object.values(windows).some(w => w.fullscreen && !w.minimized
            && w.workspace === out.active_workspace);
    }

    function workspaceOf(w) {
        if (!w || w.workspace === null || w.workspace === undefined) return null;
        return workspaces[w.workspace] ?? null;
    }

    // ---- requests ----

    function request(method, params) {
        Quickshell.execDetached([exe, "msg", "--json", "request", JSON.stringify({ method: method, params: params ?? {} })]);
    }
    function action(a) { request("action", a); }
    function focusWindow(id) { action({ "focus-window": { id: id } }); }
    function closeWindow(id) { action({ "close-window": { id: id } }); }
    function setOutputPower(on) { action({ "set-output-power": { state: on ? "on" : "off", output: "*" } }); }

    // A request whose reply is needed: callback(the reply's `ok` object, or null on any failure)
    function query(method, params, callback) {
        const proc = queryComponent.createObject(root, { callback: callback });
        proc.command = [exe, "msg", "--json", "request", JSON.stringify({ method: method, params: params ?? {} })];
        proc.running = true;
    }

    Component {
        id: queryComponent
        Process {
            id: proc
            property var callback
            property bool answered: false
            function answer(payload) {
                if (answered) return;
                answered = true;
                callback(payload);
                proc.destroy();
            }
            // `request` prints the `ok` object and exits 0; on an error reply it prints nothing
            // on stdout and exits 1, so the parse fails and the answer is null.
            stdout: StdioCollector {
                onStreamFinished: {
                    let ok = null;
                    try { ok = JSON.parse(text); } catch (e) {}
                    proc.answer(ok);
                }
            }
            // After a normal exit the stream has already finished (and answered); after a failed
            // start (no `skarn` binary) only `running` changes: answer null then.
            onRunningChanged: if (!running) proc.answer(null)
        }
    }

    // ---- the event stream ----

    Process {
        id: stream
        command: [root.exe, "msg", "--json", "event-stream", "outputs", "workspaces", "windows", "focus"]
        running: true
        stdout: SplitParser {
            splitMarker: "\n"
            onRead: line => root.handle(line)
        }
        // Covers both an exit and a failed start (which emits no `exited`)
        onRunningChanged: {
            if (running) return;
            root.ready = false;
            root.staged = null;
            retry.interval = root.retryDelay;
            root.retryDelay = Math.min(root.retryDelay * 2, 10000);
            retry.restart();
        }
    }

    Timer {
        id: retry
        onTriggered: stream.running = true
    }

    // Changes are collected into copies of the maps and published at `done`, so bindings see
    // each batch once, with every reference in it resolved (02 §10.3).
    property var staged: null

    function stage(kind) {
        if (!staged) staged = {};
        if (!staged[kind]) staged[kind] = Object.assign({}, root[kind]);
        return staged[kind];
    }

    function keyed(list, keyOf) {
        const map = {};
        for (const x of list ?? []) map[keyOf(x)] = x;
        return map;
    }

    function handle(line) {
        let e;
        try { e = JSON.parse(line); } catch (err) { console.warn("skarn ipc: unreadable event:", line); return; }
        if (!staged) staged = {};
        switch (e.event) {
        case "outputs-snapshot":    staged.outputs = keyed(e.outputs, o => o.name); break;
        case "workspaces-snapshot": staged.workspaces = keyed(e.workspaces, w => w.id); break;
        case "windows-snapshot":    staged.windows = keyed(e.windows, w => w.id); break;
        case "output-added":
        case "output-changed":      stage("outputs")[e.output.name] = e.output; break;
        case "output-removed":      delete stage("outputs")[e.name]; break;
        case "workspace-created":
        case "workspace-changed":   stage("workspaces")[e.workspace.id] = e.workspace; break;
        case "workspace-removed":   delete stage("workspaces")[e.id]; break;
        case "window-opened":
        case "window-changed":      stage("windows")[e.window.id] = e.window; break;   // icons included
        case "window-closed":       delete stage("windows")[e.id]; break;
        case "focus-changed":
            staged.focusedWindowId = e.focus.window ?? "";
            staged.focusedOutput = e.focus.output ?? "";
            break;
        case "done": {
            const batch = staged;
            staged = null;
            for (const k of ["outputs", "workspaces", "windows", "focusedWindowId", "focusedOutput"])
                if (batch[k] !== undefined) root[k] = batch[k];
            if (e.snapshot) {
                ready = true;
                retryDelay = 1000;
            }
            break;
        }
        default:
            break;                   // events the shell does not use; the IPC only adds events
        }
    }
}
```

The shell sends no screenshot notifications: they are Skarn's, through the portal (QD25, S1
contract A29).

**Process events.** Quickshell ends the stdout parser (`streamFinished`) before it emits `exited`
and `runningChanged` on a normal exit, and emits only `runningChanged` when the binary cannot be
started (`qs:io/process.cpp:274-296`); both handlers above rely on that order.

**Threading and cost.** Every event replaces one JS object map (tens of windows); consumers
(`Windows.qml`) debounce their rebuild by 16 ms. The QML never blocks: requests are separate
processes, and a stream that stalls or dies only delays updates until the restart.

### 2.8 `services/Windows.qml` (rewrite)

```qml
pragma Singleton

import QtQuick
import Quickshell
import Quickshell.Wayland
import qs.common

// Open windows from Skarn's IPC (services/Skarn.qml), grouped per app. Minimized windows are
// listed (the taskbar is where they come back from); windows on special workspaces are not.
Singleton {
    id: root

    // [{ id, cls, windows: [window…], pids: [pid…] }] in a stable order
    property var apps: []
    readonly property string activeId: Skarn.focusedWindowId

    function workspaceLabel(w) {
        const ws = Skarn.workspaceOf(w);
        return ws ? ws.label : "";           // the name, else the number (02 §7.2)
    }

    // The app's own pixels first (xdg-toplevel-icon buffers, X11 _NET_WM_ICON), then the theme
    // name Skarn resolved (looked up in this shell's theme), then Skarn's own PNG, then the
    // desktop-entry heuristics, then a generic icon.
    function iconFor(w, appId) {
        const icon = w?.icon;
        if (icon) {
            const own = icon.source === "toplevel-buffer" || icon.source === "x11";
            if (own && icon.path) return "file://" + icon.path;
            if (icon.name && (icon.name.startsWith("/") || Quickshell.hasThemeIcon(icon.name))) return Utils.iconFor(icon.name);
            if (icon.path) return "file://" + icon.path;
        }
        return Utils.appIcon(appId);
    }

    // The desktop entry for the app menu: the one Skarn matched, else Quickshell's heuristics
    function desktopEntry(w, appId) {
        const id = (w?.icon?.desktop_id ?? "").replace(/\.desktop$/, "");
        return (id ? DesktopEntries.byId(id) : null) ?? (appId ? DesktopEntries.heuristicLookup(appId) : null);
    }

    function focus(w) { if (w) Skarn.focusWindow(w.id); }
    function close(w) { if (w) Skarn.closeWindow(w.id); }

    // Quickshell Toplevel (wlr-foreign-toplevel) for an IPC window: the ScreencopyView source
    function toplevel(id) { return toplevels[id] ?? null; }

    // Toplevel has no id. Windows with the same (app id, title) are paired in creation order:
    // Skarn announces wlr handles in `created_seq` order and Quickshell keeps them in the order they
    // became ready. A group whose sides differ in size (one has not caught up) stays unpaired.
    readonly property var toplevels: {
        const key = (appId, title) => (appId ?? "") + "\u0001" + (title ?? "");
        const ours = new Map();
        for (const t of ToplevelManager.toplevels.values) {
            const k = key(t.appId, t.title);
            if (!ours.has(k)) ours.set(k, []);
            ours.get(k).push(t);
        }
        const theirs = new Map();
        for (const w of Object.values(Skarn.windows).sort((a, b) => a.created_seq - b.created_seq)) {
            const k = key(w.app_id, w.title);
            if (!theirs.has(k)) theirs.set(k, []);
            theirs.get(k).push(w);
        }
        const map = {};
        for (const [k, ws] of theirs) {
            const ts = ours.get(k) ?? [];
            if (ts.length === ws.length) ws.forEach((w, i) => map[w.id] = ts[i]);
        }
        return map;
    }

    function listed(w) {
        const ws = Skarn.workspaceOf(w);
        return !(ws && ws.special) && w.geometry.width > 1 && w.geometry.height > 1;
    }

    function rebuild() {
        const groups = new Map();
        for (const w of Object.values(Skarn.windows)) {
            if (!listed(w)) continue;
            const cls = w.app_id || "";
            const key = (cls || (w.pid !== null && w.pid !== undefined ? "pid-" + w.pid : "id-" + w.id)).toLowerCase();
            if (!groups.has(key)) groups.set(key, { id: key, cls: cls, windows: [], pids: [] });
            const g = groups.get(key);
            g.windows.push(w);
            if (w.pid !== null && w.pid !== undefined && !g.pids.includes(w.pid)) g.pids.push(w.pid);
        }
        // Keep existing apps where they were; new ones go on the end
        const order = apps.map(a => a.id).filter(id => groups.has(id));
        for (const id of groups.keys()) if (!order.includes(id)) order.push(id);
        const number = w => Skarn.workspaceOf(w)?.number ?? 1e9;
        apps = order.map(id => {
            const g = groups.get(id);
            g.windows.sort((a, b) => number(a) - number(b) || a.geometry.x - b.geometry.x || a.geometry.y - b.geometry.y);
            return g;
        });
    }

    Timer {
        id: debounce
        interval: 16
        onTriggered: root.rebuild()
    }

    Connections {
        target: Skarn
        function onWindowsChanged() { debounce.restart(); }
        function onWorkspacesChanged() { debounce.restart(); }
    }

    Component.onCompleted: rebuild()
}
```

The join depends on `ToplevelManager.toplevels.values`, each `t.appId`/`t.title` (all with change
signals, `qs:wayland/toplevel/qml.hpp:26-77`) and `Skarn.windows`, so QML re-evaluates it on every
change.

### 2.9 `bar/TaskButton.qml` (modify)

Line numbers are `cfg:bar/TaskButton.qml`'s.

| Line(s) | Change |
|---------|--------|
| 4 | delete `import Quickshell.Hyprland` |
| 21 | `readonly property var entry: Windows.desktopEntry(windows[0], appId)` |
| 22 | `readonly property int activeIndex: windows.findIndex(w => w.id === Windows.activeId)` |
| 24 | `readonly property bool urgent: windows.some(w => w.urgent)` |
| 25–26 | comment "Most recently focused window"; `readonly property var latest: windows.reduce((best, w) => !best \|\| (w.focus_seq ?? 0) > (best.focus_seq ?? 0) ? w : best, null)` |
| 53 | `source: Windows.iconFor(root.windows[0], root.appId)`; add `opacity: root.windows.length && root.windows.every(w => w.minimized) ? 0.6 : 1` |
| 59 | `anchors.top: parent.top` (the indicator moves away from the screen edge) |
| 137 | `readonly property bool isActive: modelData.id === Windows.activeId` |
| 157 | `source: Windows.iconFor(win.modelData, root.appId)` |
| 166 | `text: "WS " + Windows.workspaceLabel(win.modelData) + (win.modelData.minimized ? " · minimized" : "")` |
| 177 | `captureSource: Popups.isOpen(root.previewName) ? Windows.toplevel(win.modelData.id) : null` |

Everything else stays, including `grabFocus: false` on the preview popup (line 118, now the base
property of `BarPopup`), the stream matching through `Audio.streamsFor(pid, appId, titles)` (lines
30–36), the MPRIS repeater (lines 240–248) and `kill -9` of `app.pids` (line 293).

### 2.10 `bar/Workspaces.qml` (rewrite)

```qml
import QtQuick
import Quickshell
import Quickshell.WindowManager
import qs.common

// Workspaces on this screen (ext-workspace through Quickshell.WindowManager); click to switch,
// scroll to cycle. Special workspaces are hidden by the compositor (shouldDisplay false).
Row {
    id: root

    required property var screen
    readonly property var projection: WindowManager.screenProjection(screen)
    readonly property var workspaces: (projection?.windowsets ?? [])
        .filter(w => w.shouldDisplay)
        .sort((a, b) => (a.coordinates[0] ?? 0) - (b.coordinates[0] ?? 0))
    readonly property var current: workspaces.find(w => w.active) ?? null

    spacing: 4

    Repeater {
        model: ScriptModel { values: root.workspaces }

        Rectangle {
            required property var modelData
            readonly property bool current: modelData.active

            anchors.verticalCenter: parent.verticalCenter
            width: current ? 34 : 24
            height: 22
            radius: Theme.radiusSmall
            color: current ? Theme.accent : modelData.urgent ? Theme.red : mouse.containsMouse ? Theme.cardHover : Theme.card

            Behavior on width { NumberAnimation { duration: 150; easing.type: Easing.OutCubic } }
            Behavior on color { ColorAnimation { duration: 150 } }

            Label {
                anchors.centerIn: parent
                text: modelData.name
                font.pixelSize: Theme.fontSmall
                font.bold: parent.current
                color: parent.current ? "#1b1e20" : Theme.text
            }

            MouseArea {
                id: mouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: if (modelData.canActivate) modelData.activate()
            }
        }
    }

    WheelHandler {
        acceptedDevices: PointerDevice.Mouse | PointerDevice.TouchPad
        onWheel: event => {
            const list = root.workspaces;
            const next = list[list.indexOf(root.current) + (event.angleDelta.y > 0 ? -1 : 1)];
            if (next && next.canActivate) next.activate();
        }
    }
}
```

`activate()` sends `activate` then `commit` (`qs:windowmanager/windowset.cpp:171-180`, R-QS §2.8).
The label is the ext-workspace `name`, which WS sets to the configured name or the number
(RQ-WS-1). Without an ext-workspace global the row is simply empty.

### 2.11 `common/Overlay.qml`, `modules/Polkit.qml`, `modules/Toasts.qml` (modify)

**Overlay** (`cfg:common/Overlay.qml`):
* delete line 4 (`import Quickshell.Hyprland`); add `import qs.services`;
* add `property string screenName: Skarn.focusedOutput` after line 17;
* line 25 → `screen: Quickshell.screens.find(s => s.name === root.screenName) ?? Quickshell.screens[0]`;
* lines 6–9 comment: drop "so only the panel itself gets blurred";
* in `Rectangle { id: panel }` add `opacity: root.shown ? 1 : 0` and
  `Behavior on opacity { NumberAnimation { duration: 120 } }` (stands in for `layersIn popin`).

**Polkit** (`cfg:modules/Polkit.qml`): delete line 5; add `import qs.services`; line 23 →
`screen: Quickshell.screens.find(s => s.name === Skarn.focusedOutput) ?? Quickshell.screens[0]`.

**Toasts** (`cfg:modules/Toasts.qml`), whole file:

```qml
import QtQuick
import Quickshell
import Quickshell.Wayland
import Quickshell.Services.Notifications
import qs.common
import qs.services

// Notification popups in the bottom-right corner of the focused output, above the bar, newest
// nearest the bar. Hidden while the focused output shows a fullscreen window (which covers the
// Top layer anyway; this keeps their timeouts from running unseen).
PanelWindow {
    id: root

    readonly property bool fullscreen: Skarn.focusedOutputHasFullscreen

    screen: Quickshell.screens.find(s => s.name === Skarn.focusedOutput) ?? Quickshell.screens[0]
    visible: Notifs.toasts.length > 0 && !fullscreen && !Popups.isOpen("notifications")

    WlrLayershell.namespace: "quickshell-toast"
    WlrLayershell.layer: WlrLayer.Top
    exclusionMode: ExclusionMode.Normal      // zone 0: placed inside the work area, above the bar
    anchors.bottom: true
    anchors.right: true
    margins.bottom: Theme.gap / 2
    margins.right: Theme.gap
    implicitWidth: Theme.popupWidth
    implicitHeight: Math.max(1, column.height)
    color: "transparent"

    Column {
        id: column
        width: parent.width
        spacing: 8

        Repeater {
            model: ScriptModel { values: Notifs.toasts.slice().reverse() }

            NotifCard {
                id: card
                required property NotifEntry modelData

                entry: modelData
                isToast: true
                width: column.width
                onDismissed: Notifs.hideToast(modelData)

                NumberAnimation on progress {
                    running: card.entry.urgency !== NotificationUrgency.Critical
                    paused: running && card.hovered
                    from: 1
                    to: 0
                    duration: card.entry.timeout
                    onFinished: Notifs.hideToast(card.entry)
                }
            }
        }
    }
}
```

### 2.12 `modules/Clipboard.qml` and the clipboard stack (modify)

* delete line 5 (`import Quickshell.Hyprland`); add `import qs.services`;
* replace `toggle()` (lines 25–29) with:

```js
    // Ask Skarn where the pointer is, then open on that output next to it
    function toggle() {
        if (shown) { Popups.close(name); return; }
        Skarn.query("cursor", {}, reply => {
            const c = reply?.cursor;
            if (c && c.output && Skarn.outputs[c.output]) {
                root.screenName = c.output;
                root.panelPos = Qt.point(c.output_x + 12, c.output_y + 12);
            } else {
                root.screenName = Skarn.focusedOutput;
                root.panelPos = Qt.point(-1, -1);
            }
            Popups.open(root.name);
        });
    }
```

* delete the `Process { id: cursor … }` block (lines 51–66).

`screenName` is `Overlay`'s property (§2.11). The rest of the picker (`cliphist decode | wl-copy`,
`cliphist delete`, `cliphist wipe`, `scripts/clipboard.py`) is unchanged.

**The clipboard stack** needs, from Skarn, wlr-data-control v2 and ext-data-control v1 with
primary selection (RQ-PROTO-6): `wl-paste --watch cliphist store` records history,
`wl-clip-persist -c both` keeps selections of exited clients (both clipboard and primary), and the
picker's `wl-copy` sets the selection without a focused surface. All three start from
`[general] startup` (§2.20). Images copied by Skarn's screenshot tool are compositor-owned
selections that data-control clients see too, so they enter the history like any other copy.

### 2.13 `modules/Lock.qml`: lock, idle, DPMS (modify)

* line 32–34 → `function dpms(on) { Skarn.setOutputPower(on); }`;
* line 58 → `timeout: Number(Quickshell.env("QS_SKARN_LOCK_AFTER") || 300)`;
* line 63 → `timeout: Number(Quickshell.env("QS_SKARN_DPMS_AFTER") || 600)`.

Everything else stays: `WlSessionLock` (ext-session-lock-v1 v1, `qs:wayland/session_lock/manager.cpp:8`),
`IdleMonitor` (ext-idle-notifier-v1 v2 with `respectInhibitors` true, so a video that holds an
idle inhibitor keeps the screen awake), PAM through `pam/password.conf`. Skarn wakes outputs on
input by itself (RQ-DPMS-1), so the "on" call when `isIdle` falls is a second path, not the only
one. Requirements: RQ-PROTO-4, RQ-PROTO-5, RQ-DPMS-1.

### 2.14 Media keys: `services/Media.qml` (new)

```qml
pragma Singleton

import QtQuick
import Quickshell
import Quickshell.Services.Mpris

// The player the media keys act on: one that is playing, else one that can start playing
Singleton {
    readonly property var active: Mpris.players.values.find(p => p.isPlaying)
        ?? Mpris.players.values.find(p => p.canTogglePlaying) ?? null
}
```

Served by the `media` handler of §2.3 and bound in §2.20. MPRIS controls in the bar remain only
in the task hover preview (user decision U2, which is about the bar); this adds no widget. The
control centre's player (§2.21) lists every player itself.

### 2.15 `modules/Background.qml`, `common/Utils.qml` (modify)

* Background line 23 → `property Image front: null`: both layers start transparent, so the first
  wallpaper fades in over 400 ms instead of popping in (stands in for Hyprland's
  `quickshell-background` fade rule, `hypr:330-334`).
* Utils: delete `until()` (lines 40–50) and its comment; nothing else uses it (R-PORT §6).

### 2.16 Removed files

`bar/AgentsButton.qml`, `services/Agents.qml`, `scripts/agent-usage.py` (the Claude/Codex usage
button: user decision), `modules/Screenshot.qml`, `scripts/screenshot-finish.sh` (the native tool
replaces them; their behaviour is SHOT's reference, R-PORT §6), `scripts/window-icon.py` (icons
from the IPC). Removing `window-icon.py` also removes the shell's only use of `DISPLAY` and of
python-xlib.

### 2.17 State: DND and wallpaper

`Notifs.qml:22` and `Wallpaper.qml:27` use `Quickshell.statePath(…)`, which is
`<state dir>/<name>`. Quickshell names the state directory after the MD5 of the config path
(`qs:launch/launch.cpp:61-62`), so the port would start with an empty one
(`89495ef2ee7e1d510cbb2f5daef3f399`, R-PORT §0.8). The `StateDir` pragma (QD18) points it at the
existing `~/.local/state/quickshell/by-shell/f2c45aedd10fe4be03723644fa0a8c58/`, which holds
`dnd` and `wallpaper`. Alternatives, if the user prefers separate state: copy the two files into
the new directory once, and drop the pragma (§7).

### 2.18 Per-app audio

`Audio.streamsFor(pid, appClass, titles)` (`cfg:services/Audio.qml:61-74`) is unchanged; `pid`
comes from the IPC window (`app.pids`, §2.8), the class from `app_id`, titles from the windows.
Skarn's pid is the host pid of the client (Wayland: socket credentials; X11: `_NET_WM_PID`, else
XRes), which is what PipeWire's `application.process.id` carries for host applications. For
Flatpak applications the two may differ in pid namespace (unverified); the class and title
fallbacks of `streamsFor` still apply.

### 2.19 Hyprland-only behaviour that is lost, and what replaces it

| Behaviour (where) | In S1 | Replacement / later |
|-------------------|-------|---------------------|
| Blur behind bar, popups, overlays (`hypr:321-327`, `Theme.qml:13-15`) | Lost | Nearly opaque colours (QD13). Later: Skarn blur plus `ext-background-effect-v1`, which Quickshell 0.3.1 already binds (`BackgroundEffect.blurRegion`, R-QS §2.15) |
| Layer pop-in/fade (`hypr:199-200`), `fadePopups` (`BarPopup.qml:24`) | Replaced | QML fade-in on popups and overlays (§2.6, §2.11); no fade-out |
| Wallpaper fade on first map (`hypr:330-334`) | Replaced | §2.15 |
| Workspace slide and special-workspace animations (`hypr:204-207`) | Lost | WS may add animations later; not S1 |
| Window pop-in/out animations, shadows (`hypr:149-154, 189-191`) | Lost | Not shell-related |
| Focus follows mouse (`follow_mouse = 1`, `hypr:104`) | Kept as an option | `[input] focus_follows_mouse` (default off, U9, 00 A34, WM.19); §2.20 shows how to turn it on. The focused output follows the pointer anyway (`[workspaces] focus_follows_pointer`, RQ-IPC-8) |
| Directional focus `Super+arrows` (`hypr:280-283`) | Kept | `focus-window-direction` (IPC.6), bound in the user's config (§2.20) |
| `Super+LMB/RMB` drag (`hypr:297-302`) | Kept | Skarn's default pointer binds `Super+MouseLeft`/`Super+MouseRight` (U9, 00 A33, A34) |
| `Super+wheel` workspace scroll, 3-finger swipe (`hypr:297-302, 114-118`) | Later | Agreed follow-ups (U10); the bar's wheel on the pills scrolls workspaces meanwhile |
| Always-on-top (window rules) | Later | Agreed follow-up (U10) |
| `Super+V/P/J` float/pseudo/split, `Super+M` exit (`hypr:272-277`) | Dropped | Skarn is floating; exit stays `Super+Shift+E`; `Super+M` keeps Skarn's `toggle-maximize` |
| Window rule `suppress_event maximize` (`hypr:349-353`) | Lost | Not shell-related |
| Wine `.exe` icon for **native-Wayland** Wine windows (`window-icon.py:31-132`) | Lost unless Wine sets `xdg_toplevel_icon_v1` | Under XWayland Wine sets `_NET_WM_ICON`, which Skarn reads (RQ-IPC-11) |
| `HYPRLAND_INSTANCE_SIGNATURE`-based Quickshell.Hyprland objects | Gone | No imports left (acceptance of S1.QS.4) |

### 2.20 The user's `~/.config/skarn/config.toml`

> **Contract (A1, A2, A16, A19, A33, A34, U4, U11).** The snippet is **the user's config**, not
> Skarn's defaults: Skarn's own default binds (00 A33: `Super+1…9`, `Super+Shift+1…9`, `Super+Q`,
> `Super+M`, `Super+F`, `Super+N`, `Super+Shift+N`, `Super+Tab`, `Print`, `Super+Shift+E`,
> `Super+Return`, `Super` + left and right drag, …) stay in force, because `[binds]` is merged over
> them chord by chord, and nothing in them depends on Quickshell. The snippet adds the user's own
> binds (the launcher, the clipboard, the lock, the wallpaper picker, the control centre, the
> programs, the special workspace, `Super+0`, the media keys, directional focus) in the final
> spellings: `move-window-to-workspace` (whose `follow` defaults to true), `toggle-special-workspace`
> and the inline bind flags `repeat` and `when-locked`. `[workspaces] on_other_output` is left at its
> default `"swap"` (the user's choice), and `[screenshot]` needs only `path`: Enter copies and saves,
> Ctrl+C copies and saves (`copy_saves = true`) and OCR saves the image (`ocr_save = true`) by
> default. The Hyprland environment goes in `[general] env` (A16).

The port does not edit the user's config. S1.QS.5 writes the snippet below into
`port:README.md`; the user merges it and checks it with `skarn --check-config`, which marks every
bind `(default)` or `(config)`. Unchanged sections (`[outputs.*]`, `[decorations]`, `[capture]`) are
not repeated.

```toml
[general]
repeat_delay = 250
repeat_rate = 60
xwayland = true
portal = true
export_environment = true
# From Hyprland's env (hypr:68-69)
cursor_theme = "breeze_cursors"
cursor_size = 24
# From Hyprland's env (hypr:74, 77): for every program Skarn starts, and exported with the session
env = { QT_QPA_PLATFORMTHEME = "qt6ct", XDG_MENU_PREFIX = "arch-" }
# Run once the portal is ready (≤ 2 s). Order matters: the clipboard watchers first, then the shell,
# then the programs that wait for its tray and notification services.
startup = [
    "wl-clip-persist -c both",
    "wl-paste --watch cliphist store",
    "qs -c skarn",
    "gdbus wait --session --timeout 30 org.kde.StatusNotifierWatcher && arch-update --tray",
    "gdbus wait --session --timeout 30 org.freedesktop.Notifications && limine-snapper-notify",
    "gdbus wait --session --timeout 30 org.freedesktop.Notifications && limine-snapper-restore --notify",
]

[input]
# Keep the existing keys. Hyprland had follow_mouse = 1 (hypr:104); Skarn clicks to focus by
# default. To keep the Hyprland habit:
# focus_follows_mouse = true

[binds]
# Skarn's default binds stay (skarn --check-config lists them); these are added or replace them.
"Super+E" = { spawn = "dolphin" }
"Super+B" = { spawn = "helium-browser" }
"Super+Space" = { spawn = "qs -c skarn ipc call launcher toggle" }
"Super+C" = { spawn = "qs -c skarn ipc call clipboard toggle" }
"Super+W" = { spawn = "qs -c skarn ipc call wallpaper toggle" }
"Super+L" = { spawn = "qs -c skarn ipc call lock lock" }
"Super+A" = { spawn = "qs -c skarn ipc call controlcentre toggle" }
"Super+0" = { focus-workspace = 10 }
"Super+Shift+0" = { move-window-to-workspace = 10 }
"Super+S" = { toggle-special-workspace = "magic" }
"Super+Shift+S" = { move-window-to-workspace = "special:magic" }
# Hyprland's directional focus (hypr:280-283); replaces the defaults' Super+Up/Down (maximize/restore)
"Super+Left" = { focus-window-direction = "left" }
"Super+Right" = { focus-window-direction = "right" }
"Super+Up" = { focus-window-direction = "up" }
"Super+Down" = { focus-window-direction = "down" }
"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }
"XF86AudioLowerVolume" = { spawn = "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%-", repeat = true, when-locked = true }
"XF86AudioMute" = { spawn = "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle", when-locked = true }
"XF86AudioMicMute" = { spawn = "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle", when-locked = true }
"XF86AudioPlay" = { spawn = "qs -c skarn ipc call media playPause", when-locked = true }
"XF86AudioPause" = { spawn = "qs -c skarn ipc call media playPause", when-locked = true }
"XF86AudioNext" = { spawn = "qs -c skarn ipc call media next", when-locked = true }
"XF86AudioPrev" = { spawn = "qs -c skarn ipc call media previous", when-locked = true }

[screenshot]
path = "/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"
```

Notes:
* `Super+Shift+1` (a default) matches although Shift+1 types `!` on the `se` layout: Skarn matches
  the layout-independent latin keysym as well as the modified one (`SK:src/config/mod.rs:416-437`,
  R-SKARN §3.3).
* Hyprland repeated `XF86AudioMute`/`MicMute` while held (`hypr:307-308`); a held mute key then
  toggles many times, so `repeat` is only on the volume keys. Say if the old behaviour is wanted.
* Hyprland's `Super+M` (exit), `Super+V/P/J` (float, pseudo-tile, split) have no place in a
  floating compositor; Skarn's defaults keep `exit` on `Super+Shift+E` and `Super+M` on
  `toggle-maximize`.
* Without the bind options (if RQ-BIND-1 slips) drop `repeat`/`when-locked`: the keys then work
  unlocked and without repeat.
* `xrdb -merge ~/.Xresources` (`hypr:43`) is not needed: `~/.Xresources` sets `Xft.dpi: 144`, which
  equals the DPI Skarn publishes through XSETTINGS for scale 1.5 (`SK:docs/ARCHITECTURE.md:361-369`).
* The weather place for the control centre is set in the port's `settings.json`
  (`"weather": { "place": "…" }`, §2.21), not here.

### 2.21 The control centre (new, S1.QS.7)

> **Contract (U8, A37).** The user's specification, built in S1. Test seams, unset in the real
> session as QD23's are: `QS_SKARN_WEATHER_URL` (a URL, `file://` included, that replaces the
> Open-Meteo forecast request), `QS_SKARN_GPU_STATS` (a command printing
> `utilization,used_mib,total_mib` lines in place of `nvidia-smi`), `QS_SKARN_POWER_DRYRUN` (a
> file the power menu appends its verb to instead of acting).

**Opening.** `bar/ControlCentreButton.qml` at the right end of the bar (after the tray) toggles the
popup `controlcentre` (a `BarPopup`, §2.6, anchored above the button, 560 × 820 logical px); so does
`qs -c skarn ipc call controlcentre toggle`. It opens on the bar's own screen; Esc and a click
outside close it, as every popup.

**Layout**, top to bottom inside `controlcentre/ControlCentre.qml` (`Theme.gap` between cards, each
card a rounded `Theme.panel` rectangle):
1. a header row with the power button (`system-shutdown` icon) in the top-right corner;
2. the **clock card** (`ClockCard.qml`), full width: on the left a doughnut clock, on the right the
   date written out;
3. the **weather card** (`WeatherCard.qml`), full width;
4. two squares side by side: the **player** (`MediaCard.qml`) on the left, the **system monitor**
   (`MonitorCard.qml`) on the right.

**Clock card.** A ring (`Shape` with a `PathAngleArc`, 12 px wide, `Theme.accent` over a faint
track) whose sweep is 360° × seconds / 60, filling as the seconds pass: a 1 s `Timer` sets the
target and a 1000 ms linear `NumberAnimation` moves the arc, and at :00 the arc restarts from 0
without animation. In the hole `HH:mm` (large) and `dd/MM/yyyy` (smaller) below it. To the right
the date written out in English: the day with its ordinal suffix (`st` for 1, 21, 31; `nd` for 2,
22; `rd` for 3, 23; `th` otherwise, 11–13 included), the month's English name and the year:
"1st January 2026", "22nd March 2026", "13th May 2026". The timer runs only while the popup is
visible.

**Weather card** (`services/Weather.qml`, a singleton):
* **Place.** `settings.json` → `weather.place` (a name such as `"Stockholm"`), or `weather.latitude`
  and `weather.longitude` (which win when set). A name is resolved once through Open-Meteo's
  geocoding (`https://geocoding-api.open-meteo.com/v1/search?name=<place>&count=1&format=json`)
  and the result cached in the state directory (`weather-place.json`) until the name changes.
  `weather.units` is `"celsius"` (default) or `"fahrenheit"`.
* **Request.** `curl -fsS --max-time 10` in a `Process` with a `StdioCollector`:
  `https://api.open-meteo.com/v1/forecast?latitude=…&longitude=…&current=temperature_2m,relative_humidity_2m,weather_code,is_day&hourly=temperature_2m,weather_code&daily=temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=2&temperature_unit=…`.
  Every 15 minutes while the shell runs, and when the popup opens with data older than 15
  minutes; the last good answer is kept in the state directory (`weather.json`) and shown at start.
* **Shown.** The current temperature (large), today's high and low, the relative humidity in %,
  the condition's name, and the next 24 hourly temperatures from the current hour in a
  horizontally scrolling row (hour, a small condition icon, the temperature). Behind it an SVG
  (`controlcentre/weather/*.svg`, scaled to cover, under a 35 % dark scrim for contrast) chosen by
  the WMO code and `is_day`: 0 clear (day/night), 1–2 partly cloudy (day/night), 3 cloudy, 45 and 48
  fog, 51–57 drizzle, 61–67 and 80–82 rain, 71–77 and 85–86 snow, 95–99 thunderstorm.
* **Failures.** No place set: "Set weather.place in settings.json". A failed request: the cached
  data with "updated HH:mm" and a warning glyph; nothing cached: "Weather unavailable".

**Player** (`MediaCard.qml`, `Quickshell.Services.Mpris`):
* **Players.** `Mpris.players.values`, the playing ones first, then the others in their order. With
  more than one, a row of tabs (the player's `identity`) along the top. The selected tab is the
  one the user picked while that player exists, else the first playing one, else the first.
* **Look.** The album cover (`trackArtUrl`) fills the square at 1.5× its size, blurred
  (`MultiEffect`, `blur: 1.0`, `blurMax: 64`) under a dark scrim; over it the title and the
  artist, elided. Without art, `Theme.panel`.
* **Seek** on top: `common/Slider.qml` over `position / length`, refreshed by a 1 s timer calling
  `positionChanged()` while playing and visible; a drag sets `position` when `canSeek`, and the
  slider is disabled otherwise.
* **Controls**: shuffle (toggles `shuffle`, shown when `shuffleSupported`), previous, play/pause,
  next, loop (cycles `loopState` None → Playlist → Track, shown when `loopSupported`); each disabled
  when its `can…` property is false.
* **No player:** "Nothing playing".
* The bar keeps its MPRIS controls only in the task hover preview (U2); `services/Media.qml`
  (§2.14) is unchanged.

**System monitor** (`MonitorCard.qml`, `Dial.qml`, `services/SystemStats.qml`): four speed dials in
two columns, CPU and RAM on the first row, GPU and VRAM on the second. A dial is a 240° arc
(`Shape`) with the value as a filled arc and a needle, the percentage in the middle and the label
below (RAM and VRAM also "used / total GiB"); values animate over 300 ms. Sampled once a second
while the popup is visible, and not at all otherwise:
* CPU: `/proc/stat`'s `cpu` line through a `FileView` reloaded each tick; usage = 1 − Δidle / Δtotal
  (idle + iowait count as idle).
* RAM: `/proc/meminfo`: (MemTotal − MemAvailable) / MemTotal.
* GPU and VRAM: one long-running `nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total
  --format=csv,noheader,nounits -lms 1000` (`Process` + `SplitParser`, first GPU only), started when
  the popup opens and stopped when it closes, so nothing polls the GPU otherwise. Without
  `nvidia-smi`: `/sys/class/drm/card*/device/{gpu_busy_percent,mem_info_vram_used,mem_info_vram_total}`
  (AMD); without either, the GPU row is hidden.

**Power menu** (`PowerMenu.qml`, one instance in `shell.qml`, named `power` in `Popups`): the power
button closes the control centre and opens it. A full-screen layer surface on the IPC's focused
output (Overlay layer, exclusive keyboard, a dark scrim) with a centred row of five large buttons:
**Lock** (`lockRequested()`, which `shell.qml` connects to `lock.lock()`), **Log out**
(`Skarn.action("exit")`, the IPC's `exit`, class `session`), **Suspend** (`systemctl suspend`),
**Reboot** (`systemctl reboot`), **Power off** (`systemctl poweroff`). Log out, Reboot and Power off
ask for a second press within 3 s ("Press again to power off"). Arrows move, Enter presses, Esc or a
click on the scrim closes. With `QS_SKARN_POWER_DRYRUN` set, Suspend, Reboot and Power off append
their verb (`suspend`, `reboot`, `poweroff`) to that file instead of running `systemctl`; Lock and
Log out act as usual (in the scenarios they act on the private headless session).

**`debug` field** `controlCentre`: `{open, clock: {time, date, long}, weather: {place, temperature,
high, low, humidity, hours, background}, media: {players: [identity], selected}, stats: {cpu, ram,
gpu, vram}, power: bool}`.

### 2.22 The launcher (rewrite, S1.QS.8)

> **Contract (U8, A37).** The user's specification, built in S1. Test seam: `QS_SKARN_OPEN_URL` (a
> file the web search appends its URL to instead of opening it).

**Window.** `modules/Launcher.qml` stays an `Overlay` named `launcher` (§2.11: the IPC's focused
output, exclusive keyboard), now 960 × 620 logical px: the search field across the top, a left pane
(200 px) and the app grid filling the rest.

**Left pane** (`launcher/CategoryPane.qml`): "Favourites" (selected when the launcher opens), "All
Apps", a `Divider`, then the freedesktop main categories that have at least one app, in this
order and with these names: Audio & Video (`AudioVideo`, `Audio`, `Video`), Development, Education,
Games (`Game`), Graphics, Internet (`Network`), Office, Science, Settings, System, Utilities
(`Utility`), and "Other" for apps without a main category. An app is listed under each of its main
categories (`DesktopEntry.categories`, `services/Apps.qml`). Ctrl+Tab and Ctrl+Shift+Tab move
through the pane; a click selects.

**Grid** (`launcher/AppGrid.qml`): a `GridView` of 128 × 120 cells, a 56 px icon and the name on up
to two lines, sorted by name. Arrows move, Enter or a click launches (`DesktopEntry.execute()`) and
closes. A right click opens a menu (`MenuItem`s) with "Add to Favourites" or "Remove from
Favourites". **Favourites** are a JSON list of desktop-entry ids in the state directory
(`favourites.json`, a `FileView` with a `JsonAdapter`), in the order they were added; ids of apps
that no longer exist are skipped when shown and kept in the file. An empty Favourites tab says
"Right-click an app to add it here". `qs -c skarn ipc call launcher favourite <id>` toggles one
(for the tests).

**Search.** Typing goes to the search field. A non-empty query replaces the grid with every app
matching it, scored as today (`cfg:modules/Launcher.qml:21-33`), and shows a strip of rows above
the grid (`launcher/ResultStrip.qml`):
* **Calculator** (`services/Calc.qml`), when the query looks like arithmetic (digits, spaces, `.`,
  `,`, `+ - * / ^ % ( )`, with a digit and an operator), like a conversion (`<number> <unit> to|in|as
  <unit>`, case-insensitive), or starts with `=`: `qalc -t <query>` in a `Process`, 150 ms after the
  last key, killed after 2 s, its trimmed stdout the result (`1 + 5` → `6`, `10 km to m` → `10000 m`,
  `10 eur to sek` → `110,15 SEK` in the user's Swedish locale). An answer that contains "error" or
  repeats the query is no result. Currency rates come from qalc's own cache, refreshed at most once
  a day in the background with `qalc -e -t "1 EUR to SEK"` (a stamp in the state directory) when a
  conversion names a currency. Without `qalc` a small JavaScript evaluator handles plain arithmetic
  (numbers, `+ - * / ^ %`, parentheses; no `eval`), and conversions give no row.
* **Web search**: "Search the web for “…”", always last; it opens `settings.json`'s
  `launcher.searchUrl` (default `"https://duckduckgo.com/?q=%s"`, the query URL-encoded in place of
  `%s`) with `Qt.openUrlExternally`.

Enter picks the calculator row when there is one, else the first app, else the web row; Up from the
grid's first row selects the strip, Down from the strip goes back. **Picking the calculator row
copies the result** to the clipboard (`Quickshell.clipboardText = result`) and closes the launcher;
the strip shows "Enter copies". Esc clears a query first, then closes.

**`debug` field** `launcher`: `{open, pane, favourites: [id], categories: [name], query, calc:
result | null, web: url | null, results: [id] (first 20)}`; `qs -c skarn ipc call launcher query
<text>` sets the search text (for the tests).

---

## 3. Requirements on other areas (hard lists)

> **Contract (00 §0.3).** The contract's ledger names the package that satisfies each requirement
> below; none is dropped. Four are changed: RQ-IPC-3 (the `request` command on the IPC's wire,
> exit 3 when it cannot connect), RQ-PROTO-5 and RQ-DPMS-1 (IPC input actions and the typist are
> not activity and do not wake; physical, virtual-device and test-socket input are and do, A8),
> RQ-WS-2 (the **focused** output, A6). RQ-IPC-5…9 keep their semantics under 02's names (A24):
> `*-snapshot` events and whole-object deltas, fields without the `is_` prefix, `created_seq` for
> `seq`, `focus_seq` for `focus_timestamp`, `workspace` for `workspace_id`, `logical {x, y, width,
> height}`, `active_workspace`, `set-output-power {state, output}`. RQ-IPC-2's "cannot connect" exit
> is 3. RQ-IPC-11 is met with a pushed 64 px `path` for pixel sources (A15), RQ-IPC-10 by clipping
> (A13), RQ-IPC-13 more strongly (a slow subscriber's state is coalesced), RQ-WS-6 and RQ-BIND-1 in the
> spellings of A1 and A2, RQ-SHOT-2 through the portal (A29). The rows below are this area's
> original request, kept for the reasoning.

These are what the port and the harness need. Field and event names are proposals consistent with
R-ART §2.7 and niri's model (R-IPCC §2); if the IPC area names them differently the contract
picks one spelling and only `port:services/Skarn.qml` changes (QD2), but every **semantic** below is
required.

### 3.1 IPC

| # | Requirement |
|---|-------------|
| RQ-IPC-1 | Every child Skarn spawns (`[general] startup`, `spawn` binds, the portal) gets `SKARN_SOCKET` (the socket path) and `SKARN_EXE` (absolute path of Skarn's executable, from `current_exe()` at startup) through `child_env` (`SK:src/config/mod.rs:946-961`). The socket listens before the startup gate is armed (`SK:src/backend/mod.rs:266`). |
| RQ-IPC-2 | *Contract: changed or renamed, see 00 §0.3.* `skarn msg --json event-stream` connects, subscribes, and writes every event as one JSON object per line on stdout, flushing after each line. Exit 0 when Skarn closes the connection; exit 2 (message on stderr) when it cannot connect; exits on `EPIPE` on stdout and on `SIGTERM` without lingering. |
| RQ-IPC-3 | *Contract: changed or renamed, see 00 §0.3.* `skarn msg --json raw '<request JSON>'` sends the object as one request line (adding an `id` when missing) and prints the reply line verbatim: exit 0 for `{"ok":…}`, 1 for `{"error":…}`, 2 when it cannot connect. Sugar verbs may exist besides; `raw` must exist. |
| RQ-IPC-4 | *Contract: changed or renamed, see 00 §0.3.* **Snapshot then deltas.** The first events on a stream are, in this order, `outputs-changed`, `workspaces-changed`, `windows-changed`, each carrying the full list; afterwards every change of any field of RQ-IPC-6…8 is reported within one main-loop turn by an event of RQ-IPC-5 or by the corresponding full-list event. Unknown events and unknown fields may appear at any time (additive evolution). |
| RQ-IPC-5 | *Contract: changed or renamed, see 00 §0.3.* Events the port handles: `outputs-changed {outputs}`, `workspaces-changed {workspaces}`, `windows-changed {windows}`, `window-opened-or-changed {window}` (full object), `window-closed {id}`, `window-focus-changed {id \| null}`, `window-icon-changed {id, icon}` (or the change folded into `window-opened-or-changed`), `workspace-activated {id, output, focused}`, `workspace-urgency-changed {id, urgent}`, `output-focus-changed {output}`. Any output change (hotplug, scale, power, focus) may also be sent as `outputs-changed`. |
| RQ-IPC-6 | *Contract: changed or renamed, see 00 §0.3.* **Window**: `id` (string, equal to the window's ext-foreign-toplevel identifier), `seq` (u64: the order Skarn listed windows in; increasing, never reused), `app_id` (string, `""` when unset), `title` (string, `""` when unset), `pid` (u32 or null), `is_xwayland`, `workspace_id` (opaque scalar or null), `output` (name or null), `geometry {x, y, width, height}` (client area, global logical; the parked position for minimized and hidden windows), `is_focused`, `is_urgent`, `is_fullscreen`, `is_maximized`, `is_minimized`, `focus_timestamp` (monotonic ms or null), `icon` (RQ-IPC-11). Minimized windows and windows on hidden and special workspaces are listed. |
| RQ-IPC-7 | *Contract: changed or renamed, see 00 §0.3.* **Workspace**: `id` (opaque scalar, stable while it exists), `number` (u32 or null), `name` (string or null), `is_special`, `output` (name or null), `is_active` (shown on its output), `is_focused`, `is_urgent`. |
| RQ-IPC-8 | *Contract: changed or renamed, see 00 §0.3.* **Output**: `name` (equal to `wl_output.name`, which Quickshell's `ShellScreen.name` is, R-QS §2.13), `x, y, width, height` (logical), `scale`, `is_focused` (exactly one output, or none without outputs), `active_workspace_id`, `power` (`"on"`/`"off"`). "Focused" is WS/IPC's definition; the port uses it for overlays and toasts. |
| RQ-IPC-9 | *Contract: changed or renamed, see 00 §0.3.* Requests: `{"request":"cursor"}` → `{"x": f64, "y": f64, "output": string}` (global logical, output under the pointer); `{"request":"action","action":{"focus-window":{"id"}}}` (switches the window's workspace in, restores it if minimized, raises and focuses it); `{"close-window":{"id"}}` (graceful close); `{"output-power":{"output":"*"\|name,"on":bool}}`; the screenshot action of RQ-SHOT-1; `{"request":"layers"}` → namespace, output, layer, geometry, exclusive zone, keyboard interactivity (for the harness, §4.7). |
| RQ-IPC-10 | *Contract: changed or renamed, see 00 §0.3.* **Join support**: `app_id` and `title` are exactly the strings Skarn sends over wlr-foreign-toplevel-management and ext-foreign-toplevel-list (clipped by the same helper, `SK:src/capture/toplevels.rs:30-35`); `seq` orders windows the way PROTO announces wlr handles (RQ-PROTO-7). |
| RQ-IPC-11 | *Contract: changed or renamed, see 00 §0.3.* **Icon object** in every window: `source` (`"toplevel-name" \| "toplevel-buffer" \| "desktop-entry" \| "x11" \| "none"`), `name` (theme name, or an absolute path when a desktop entry's `Icon=` is one; null if none), `desktop_id` (e.g. `"org.kde.dolphin.desktop"` or null), `path` (an absolute path to a PNG of at least 32 px, content-addressed under `$XDG_RUNTIME_DIR/skarn/icons/`; required for `toplevel-buffer` and `x11`), written completely (atomic rename, off the main thread) before any event names it, kept while a window references it and 60 s after. X11 icons come from `_NET_WM_ICON` read by Skarn. |
| RQ-IPC-12 | Geometry-only changes (interactive moves and resizes) are coalesced to at most one event per window per main-loop turn. |
| RQ-IPC-13 | *Contract: changed or renamed, see 00 §0.3.* A slow subscriber may be disconnected; nothing else is required (the port reconnects and resynchronises through the snapshot). |
| RQ-IPC-14 | A same-uid, unsandboxed peer (Quickshell) is admitted to the read, window and output request classes under the default configuration. |

### 3.2 Wayland protocols and layer-shell fixes (PROTO)

| # | Requirement |
|---|-------------|
| RQ-PROTO-1 | **Layer-rooted popup grabs (L3).** `xdg_popup.grab` on a popup whose root is a layer surface takes a Smithay popup grab with `KeyboardFocusTarget::Layer` as root (today it returns early, `SK:src/shell.rs:1284-1289`). The grabbing popup gets the keyboard even when the layer is `keyboard_interactivity = none` (xdg-shell: "the top most grabbing popup will always have keyboard focus"); clicks on the same client's surfaces are delivered normally; a click elsewhere dismisses the popup (`popup_done`). |
| RQ-PROTO-2 | **Window popups over a bottom bar (L4).** Window popups (context menus) are constrained to the work area, or drawn and hit-tested above the Top layer, so a menu opened near the bottom edge is not hidden under the bar (today they are drawn under both upper layers and kept inside the output only, R-SKARN §1.3). With the bar at the bottom this is a daily annoyance, not a corner case. |
| RQ-PROTO-3 | **Re-fit on zone changes (L2).** Maximized windows are re-fitted when a layer unmaps or only changes its exclusive zone, so restarting `qs` does not leave them short. |
| RQ-PROTO-4 | `ext_session_lock_manager_v1` v1 per spec: `locked` after a lock frame was presented on every output (a powered-off output counts as blank); lock surfaces for outputs added while locked; still locked if the locker dies; while locked, only binds marked `when-locked` (RQ-BIND-1) and VT switching run. |
| RQ-PROTO-5 | *Contract: changed or renamed, see 00 §0.3.* `ext_idle_notifier_v1` v2 and `zwp_idle_inhibit_manager_v1` v1, inhibition fed into `set_is_inhibited`; synthetic input counts as activity (the `note_input_activity` hook of §4.4). |
| RQ-PROTO-6 | `zwlr_data_control_manager_v1` v2 and `ext_data_control_manager_v1` v1, both with primary selection; compositor-owned selections (screenshots) visible to them. |
| RQ-PROTO-7 | *Contract: changed or renamed, see 00 §0.3.* `zwlr_foreign_toplevel_manager_v1` v3: one handle per IPC-listed window, minimized and hidden-workspace windows included; on bind, existing windows are announced in ascending `seq`, later ones as they are listed, each followed at once by `title`, `app_id`, `state`, `output_enter` and `done`; strings equal to the IPC's (RQ-IPC-10); `activate` behaves as IPC `focus-window`, `close` as `close-window`. Regular (unsandboxed) clients only. |
| RQ-PROTO-8 | `hyprland_toplevel_export_manager_v1` v2: `capture_toplevel_with_wlr_toplevel_handle` with shm and dma-buf buffers, the first copy at once (`ignore_damage = 1`), later copies held until the window is damaged; frames for minimized windows (their last content) and windows on hidden workspaces; `failed` only for a dead handle or an unusable buffer (Quickshell ends that preview, `qs:wayland/screencopy/hyprland_screencopy/hyprland_screencopy.cpp:130-133`); `capture_toplevel` (the v1 address variant) answers `failed`. **Sharing indicator:** recommended default — export frames do not start the indicator, like Skarn's own thumbnails (`SK:src/capture/mod.rs:46-52`); a hover preview that lights "Sharing your screen" would be wrong for the user (§7). |
| RQ-PROTO-9 | *Contract: changed or renamed, see 00 §0.3.* Urgency sources (xdg-activation without a valid token, X11 `WM_HINTS` urgency) set IPC `is_urgent` and the workspace's ext-workspace `urgent` state. |

### 3.3 Workspaces (WS)

| # | Requirement |
|---|-------------|
| RQ-WS-1 | `ext_workspace_manager_v1` v1: one group per output with `output_enter`; each workspace in the group of the output it is on; `id` a stable string; `name` = configured name, else the number in decimal; `coordinates` = `[number]` for numbered workspaces, empty for special ones; state `active`, `urgent`, `hidden` (special); capability `activate` (+ `assign`); `activate` makes the workspace active **on its own group's output** (the pull semantics of the binds do not apply to a protocol activation of a workspace in its own group); `done` after every batch. |
| RQ-WS-2 | *Contract: changed or renamed, see 00 §0.3.* IPC `focus-window` of a window on a hidden workspace shows that workspace on its output and focuses the window. |
| RQ-WS-3 | *Contract: changed or renamed, see 00 §0.3.* Window membership, `is_special`, per-workspace `output` in the IPC (RQ-IPC-6, -7). |
| RQ-WS-4 | Fullscreen is per (output, workspace): a fullscreen window on a hidden workspace does not hide the bar. |
| RQ-WS-5 | Windows on hidden workspaces stay capturable (previews, portal window streams): the capture code's window placement gains the "hidden workspace" state (R-SKARN §7). |
| RQ-WS-6 | *Contract: changed or renamed, see 00 §0.3.* Bind actions `{ focus-workspace = N }`, `{ move-to-workspace = N }`, `{ toggle-special = "NAME" }`, `{ move-to-workspace = "special:NAME" }` (or the contract's spellings). |

### 3.4 Screenshot (SHOT)

| # | Requirement |
|---|-------------|
| RQ-SHOT-1 | A bind/IPC action that opens the interactive tool (`{ screenshot = "interactive" }` or the contract's spelling), let through the modal key filter (`SK:src/input.rs:140-151`) so pressing Print again cancels. |
| RQ-SHOT-2 | *Contract: changed or renamed, see 00 §0.3.* SHOT sends the "Screenshot copied / Text copied / No text found" notifications (QD25). |
| RQ-SHOT-3 | `[screenshot] path` with strftime (§2.20). |
| RQ-SHOT-4 | For the harness: the IPC screenshot request can write an output, a window or a region to a caller-chosen absolute path and replies after the file exists. |

### 3.5 Binds and DPMS

| # | Requirement |
|---|-------------|
| RQ-BIND-1 | *Contract: changed or renamed, see 00 §0.3.* Bind options `repeat = true` (key repeat at the keyboard's rate) and `when-locked = true` (runs while the session is locked), accepted in every inline-table action (owner: the area that owns `Action`, IPC per R-ART §2.7). |
| RQ-DPMS-1 | *Contract: changed or renamed, see 00 §0.3.* `output-power` powers outputs off and on; any key, button or pointer motion (real or synthetic) turns powered-off outputs back on; headless outputs implement it by presenting nothing and reading back black while off. |

---

## 4. Verification

### 4.1 Test layers

| Layer | Runs | Proves | Exists today |
|-------|------|--------|--------------|
| Unit tests | `cargo test` | pure logic (parsers, state machines, geometry, colour maths) | yes, throughout |
| In-process protocol harnesses | `cargo test` | a protocol's state machine against wayland-client clients on socket pairs, with a small `TestState` | `SK:src/capture/tests.rs`, `src/foreign/tests.rs`, `src/ui/seat_tests.rs`, `src/portal/tests.rs` |
| Renderer and UI previews | `skarn --test-renderer`, `skarn --ui-preview` | shaders, offscreen rendering, dialogs at 1/1.5/2 in SDR and PQ with pixel checks | `SK:src/render/selftest.rs`, `src/ui/preview.rs` |
| **Headless end-to-end** (new) | `make e2e` | the real binary with real clients: protocols across processes, IPC, the ported shell, pixels on screen | — |
| TTY checklist (user) | by hand | KMS, the real monitor, real devices and apps | — |

Each S1 package's acceptance names the lowest layer that proves it, plus an end-to-end scenario
when the behaviour crosses processes.

### 4.2 Headless backend

> **Contract (A7, A9).** Output power is WM.14's: `OutputSink::set_power(on)` with the `Headless` arm
> setting `HeadlessSink::powered` (nothing rendered, readback black while off). `src/synthetic.rs` is not
> built: TEST.2 is the seat pipeline (`src/input.rs`, `src/synthetic/{mod,keymap}.rs`, §4.4).

**CLI** (parsed in `SK:src/main.rs`, dispatched next to `--test-renderer` at `main.rs:251`; any
argument already selects quiet stderr-only logging, `main.rs:244, 161-164`):

```
skarn --headless [--output NAME=WxH[@HZ][,hdr]]... [--render-node PATH]
                 [--socket NAME] [--test-socket PATH] [--ready-fd FD]
```

| Option | Default | Meaning / errors |
|--------|---------|------------------|
| `--output` | one `HEADLESS-1=1920x1080@60` | Repeatable. `NAME` matches `[A-Za-z0-9-]{1,32}`, unique; `W`,`H` in 64…16384; `HZ` decimal, 1…500 (stored as mHz); `,hdr` advertises HDR (TD13). Outputs are laid out left to right from x = 0, top-aligned, unless `[outputs.NAME] position` says otherwise; `[outputs.NAME]` supplies `scale`, `transform`, `position`, `hdr`, `sdr_white`, `sdr_transfer`, `enabled` (`mode` and `vrr` are ignored with a debug line). Bad spec → exit 2. |
| `--render-node` | `$SKARN_DRM_DEVICE`, else the first `/dev/dri/renderD*` whose Vulkan device Skarn accepts | Must be a render node; missing or unusable → exit 1. |
| `--socket` | `ListeningSocketSource::new_auto()` (`SK:src/state.rs:413`) | Wayland socket name in `$XDG_RUNTIME_DIR` (`ListeningSocketSource::with_name`). Taken → exit 1. |
| `--test-socket` | none (no test verbs) | Absolute path of the test control socket (§4.3). Existing live socket → exit 1. |
| `--ready-fd` | none | Inherited fd; one line of JSON is written once ready, then it is closed: `{"wayland_display":"wayland-1","test_socket":"…"\|null,"ipc_socket":"…"\|null,"outputs":["HEADLESS-1"],"pid":1234}`. "Ready" = outputs mapped, globals created, XWayland started if configured, startup gate armed. |

Exit codes: 0 on `exit` bind, SIGTERM or SIGINT; 1 fatal initialisation (render node, Vulkan,
socket); 2 usage; 3 configuration error (TD4: the config file of `$XDG_CONFIG_HOME/skarn/` must
parse). `$XDG_RUNTIME_DIR` must be set, owned by the user and mode 0700, else exit 1.

**What headless does not do** (TD4): open libseat, udev or libinput; export the environment
(`export_environment` is forced off with an `info!` if the config says `true`); restart portal
frontends (`SKARN_PORTAL_NO_XDP_RESTART=1` in the portal child's environment); touch the system
bus. VT switching is a no-op with a debug line (`SK:src/input.rs:360-365`).

**Modules and types.**

| Path | Contents | Package |
|------|----------|---------|
| `src/backend/mod.rs` | `Backend.session: Option<LibSeatSession>` (`None` headless); `Backend::is_active()` (headless: `true`); `Backend::change_vt()` (headless: no-op); `Backend::is_headless()`; `seat_name()` returns `"headless"` headless; `run()` split into `run()` (KMS), `finish_startup(&mut Skarn, &EventLoop, &Config)` and `main_loop(Skarn, EventLoop)`, both shared with headless | S1.TEST.1 |
| `src/backend/device.rs` | `Device { node, render_node, surfaces, renderer, dmabuf_formats, kms: Option<KmsDevice> }`; `KmsDevice { drm_output_manager, gbm, scanner, registration_token, disabled_outputs }` (today's KMS fields, `device.rs:73-96`); KMS code paths reach them through `device.kms.as_mut()` | S1.TEST.1 |
| `src/backend/sink.rs` (new) | `OutputSink`, `HeadlessSink`, `SinkFrame` (below) | S1.TEST.1 (the enum and the `Drm` arm), S1.TEST.3 (the `Headless` arm) |
| `src/backend/surface.rs` | `SurfaceData.drm_output` → `sink: OutputSink`; `render_frame` calls `sink.render_frame(…)`; `vrr::apply` only for `Drm`; after `queue_frame` a headless sink arms the frame timer (TD3) | S1.TEST.1, S1.TEST.3 |
| `src/backend/headless.rs` (new) | `HeadlessOptions`, `HeadlessOutputSpec`, `HeadlessState`, `run(HeadlessOptions)`, `Skarn::add_headless_output(spec)`, `Skarn::remove_headless_output(name)` | S1.TEST.3 |
| `src/backend/testctl.rs` (new) | the test control socket (§4.3) | S1.TEST.4 |
| `src/input.rs`, `src/synthetic/{mod,keymap}.rs` (new) | the seat pipeline: source-aware input functions, `pointer_motion_to`, `on_user_activity`, `keycode_for`/`resolve_chord` (§4.4, Contract A9) | S1.TEST.2 |
| `src/capture/render.rs`, `src/capture/views.rs` | `self.backend.session.is_active()` → `self.backend.is_active()` (`render.rs:561, 750, 915`, `views.rs:1004`) | S1.TEST.1 |
| `src/input.rs` | `self.backend.session.change_vt` → `self.backend.change_vt` (`input.rs:362`) | S1.TEST.1 |

```rust
// src/backend/sink.rs
pub enum OutputSink {
    Drm(SkarnDrmOutput),
    Headless(HeadlessSink),
}

/// What a render produced, independent of the sink.
pub struct SinkFrame {
    /// Something was drawn (a frame must be queued).
    pub rendered: bool,
    /// Presentation states of the elements (for feedback and primary scanout outputs).
    pub states: RenderElementStates,
}

impl OutputSink {
    pub fn render_frame(&mut self, renderer: &mut VulkanRenderer, elements: &[SkarnRenderElement],
                        clear: Color32F, flags: FrameFlags) -> Result<SinkFrame, RenderFailure>;
    pub fn queue_frame(&mut self, data: FrameUserData) -> Result<(), RenderFailure>;
    pub fn frame_submitted(&mut self) -> Result<Option<FrameUserData>, RenderFailure>;
    pub fn reset_buffers(&mut self);
    pub fn format(&self) -> Fourcc;
    pub fn drm(&self) -> Option<&SkarnDrmOutput>;
    pub fn drm_mut(&mut self) -> Option<&mut SkarnDrmOutput>;
    pub fn headless_mut(&mut self) -> Option<&mut HeadlessSink>;
}

pub struct HeadlessSink {
    /// The "swapchain": one offscreen target the output renders into (Offscreen::create_buffer).
    target: VulkanTexture,
    /// Xrgb8888 in SDR; Abgr16161616f in HDR (TD13).
    format: Fourcc,
    size: Size<i32, Physical>,
    damage: OutputDamageTracker,
    /// The frame between queue_frame and its timer ("vblank").
    queued: Option<FrameUserData>,
    /// Fence of the last render; readbacks wait on it (as a sync_file in calloop).
    last_sync: Option<SyncPoint>,
    /// The frame timer while armed.
    pub(crate) frame_timer: Option<RegistrationToken>,
    /// DPMS (RQ-DPMS-1), set through OutputSink::set_power by WM.14 (Contract A7): while false
    /// nothing is rendered and readback is black.
    pub powered: bool,
    pub rendered: u64,
    pub presented: u64,
}
```

`HeadlessSink::render_frame` binds `target` and calls
`OutputDamageTracker::render_output(renderer, &mut framebuffer, 1, elements, clear)`, the path
`--ui-preview` already uses (`SK:src/ui/preview.rs:1093-1094`); `rendered` is "damage was not
empty". Every element is composited (no planes), as with `SKARN_DISABLE_DIRECT_SCANOUT`.

**Outputs.** `headless::run` builds `Backend { session: None, … }` and one `Device` for the render
node with `kms: None`, `renderer = VulkanRenderer::new(&render_node)` (`SK:src/render/mod.rs:257`),
`dmabuf_formats` = the renderer's dma-buf formats with explicit modifiers (as
`SK:src/backend/device.rs:215-219`), calls `capture.set_render_device` (`device.rs:190`), then for each
spec `add_headless_output`: create the `Output` (make `"SKN"`, model `"Headless"`, physical size at
96 dpi), its global, the single mode, apply `[outputs.NAME]`, map into the space, insert
`OutputId { node: render_node, crtc: from_u32(0xE000_0001 + n) }` and the EDID identity, create
`OutputColor` (no connector properties; HDR capabilities from `,hdr`: BT.2020, 1000 cd/m² peak,
400 frame-average, 0.0005 minimum), insert `SurfaceData { sink: Headless(…), connector:
from_u32(0xE100_0001 + n), … }`, request the desired colour state, `on_output_added`. The generic
tail of `connector_connected` (`device.rs:417-539`, from `output.change_current_state` on) becomes
`Skarn::finish_output_setup(...)`, shared by both. `remove_headless_output` runs the shared part of
`remove_output` (`device.rs:566-620`): `on_output_removed`, layer surfaces `closed`, unmap, timers
removed; no connector properties.

**Globals.** As `init_udev` does after the device (`SK:src/backend/mod.rs:442-465`): shm formats
from the renderer, the dma-buf global with default feedback on the render node, and
`DrmSyncobjState` on the render node's fd opened as `DrmDeviceFd` when
`supports_syncobj_eventfd` accepts it (expected to work on a render node; S1.TEST.3's acceptance
records which way it went), else explicit sync is off with a warning, as on KMS.

**Frame clock (TD3).** `render_surface` (`surface.rs:858`) is unchanged up to `queue_frame`. For a
headless sink it then inserts `Timer::from_duration(frame_duration(&output))` whose callback calls
`state.frame_finish(node, crtc, &mut None)`; `frame_finish` takes `presented_at = now` and
`Kind::Vsync` when there is no hardware time (`surface.rs:1056-1068`), gets the frame back from
`sink.frame_submitted()`, sends presentation feedback, and schedules the next render at 0.6 of a
frame as on KMS. `presented` is counted there. An idle output renders nothing and arms nothing.

**HDR (S1.TEST.5).** `apply_color_state` for a headless sink switches `format` (a new target of
`Abgr16161616f`, or back to `Xrgb8888`), resets the damage tracker and records the state; there are
no connector properties to commit and no failure memory beyond "the renderer cannot render FP16"
(then HDR is refused as unsupported). `hdr = "on" | "auto" | "off"` and `toggle-hdr` work as on
KMS.

**Threading.** Everything runs on the main loop except PNG encoding for readbacks (a worker thread
per request, at most two at once, `busy` otherwise) and the fence wait, which is a calloop source
on the sync_file. Nothing blocks the loop; a readback that never completes is answered `timeout`
after 10 s.

**Errors while running.** A headless render failure is logged and retried like a KMS
`RenderFailure::Other` (`surface.rs:1012-1021`); `DeviceInactive`/`TestFailed` cannot happen.
Device loss (Vulkan `DEVICE_LOST`) ends Skarn with exit 1: tests must not continue on a dead GPU.

### 4.3 The test control socket (headless only)

> **Contract (A9).** The input verbs (`pointer-move`, `pointer-button`, `axis`, `key`, `keysym`,
> `type`) call TEST.2's seat functions with `InputSource::Physical`: they behave exactly like a real
> keyboard and mouse, VT keysyms, binds, dialogs, the lock screen, activity and waking included.

Created only with `--headless --test-socket PATH`. Unix stream socket, mode 0600; peers whose
`SO_PEERCRED` uid differs from Skarn's are closed at once. Listener wrapped in `RetryingListener`
(`SK:src/client.rs:319-340`). UTF-8 JSON, one object per line, at most 64 KiB per line (longer → the
connection is closed). Requests carry an `id` (u64) echoed in the reply; replies may come out of
order (readbacks are asynchronous).

```json
{"id":1,"verb":"ping"}
{"id":1,"ok":{"version":"0.1.0","headless":true}}
{"id":2,"verb":"readback","output":"HEADLESS-1","path":"/tmp/…/a.png","rect":{"x":0,"y":1300,"width":2560,"height":140}}
{"id":2,"ok":{"width":3840,"height":210,"encoding":"srgb8"}}
{"id":3,"verb":"output-remove","output":"HEADLESS-9"}
{"id":3,"error":{"code":"no-such-output","message":"no headless output named HEADLESS-9"}}
```

```rust
// src/backend/testctl.rs
#[derive(Deserialize)]
pub struct TestLine { pub id: u64, #[serde(flatten)] pub request: TestRequest }

#[derive(Deserialize)]
#[serde(tag = "verb", rename_all = "kebab-case")]
pub enum TestRequest {
    Ping,
    OutputAdd { name: String, width: i32, height: i32,
                #[serde(default = "default_refresh_mhz")] refresh_mhz: i32,   // 60_000
                #[serde(default)] hdr: bool },
    OutputRemove { output: String },
    /// PNG of the output's last rendered frame: what the screen shows, Skarn's overlays and the
    /// pointer included. 8-bit sRGB for SDR outputs; 16-bit PQ/BT.2020 with cICP for HDR ones.
    /// `rect` is in logical coordinates of the output. `path` must be absolute.
    Readback { output: String, path: PathBuf, rect: Option<LogicalRect> },
    FrameCounters { output: String },                      // → {"rendered":u64,"presented":u64}
    /// Replies once every output went `quiet_frames` frame durations without scheduling a render.
    WaitIdle { #[serde(default = "three")] quiet_frames: u32,
               #[serde(default = "five_s")] timeout_ms: u64 },
    PointerMove { x: f64, y: f64 },                        // global logical
    PointerButton { button: u32, state: PressState },       // evdev BTN_* (272 left, 273 right, 274 middle)
    Axis { #[serde(default)] vertical: f64, #[serde(default)] horizontal: f64, v120: Option<i32> },
    Key { keycode: u32, state: PressState },                // evdev KEY_* code
    Keysym { name: String, #[serde(default)] mods: Vec<Modifier>, #[serde(default)] state: PressState },
    Type { text: String },                                  // ≤ 4 KiB, characters of the current keymap only
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PressState { Pressed, Released, #[default] Tap }   // tap = press then release

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Modifier { Super, Ctrl, Alt, Shift }
```

Error codes: `bad-request` (unparseable, unknown verb, bad field), `no-such-output`,
`output-exists`, `invalid-spec`, `path-not-absolute`, `io` (the file could not be written),
`busy` (two readbacks in flight), `timeout`, `no-keysym` (a keysym or character the current keymap
cannot produce). `Keysym` presses the modifiers first and releases them last; `Type` taps each
character (Shift for the upper level). Test configs set `[general] keyboard_layout = "us"` so the
mapping is stable.

### 4.4 Synthetic input

> **Contract (A8, A9).** Replaced. The draft's `SyntheticInput` `InputBackend` and `Skarn::inject_*`
> are not built; the one seat pipeline below serves the test socket, the IPC's input actions (IPC.9)
> and the virtual keyboard and pointer (IPC.10).

TEST.2 turns the generic handlers of `src/input.rs` (`on_keyboard_key::<B>`, `on_pointer_motion::<B>`,
`on_pointer_motion_absolute::<B>`, `on_pointer_button::<B>`, `on_pointer_axis::<B>`) into thin
adapters over backend-independent functions that take plain values and the source, as 02 §13.4
specifies them:

```rust
// src/input.rs (S1.TEST.2)
pub enum InputSource { Physical, Synthetic(SyntheticId) }   // SyntheticId: src/synthetic/mod.rs

impl Skarn {
    pub(crate) fn keyboard_key(&mut self, keycode: Keycode, state: KeyState, time_msec: u32,
                               time: Option<Duration>, source: InputSource, binds: bool);
    pub(crate) fn pointer_motion_relative(&mut self, delta: Point<f64, Logical>, delta_unaccel: Point<f64, Logical>,
                                          time_usec: u64, source: InputSource);
    pub(crate) fn pointer_motion_absolute(&mut self, location: Point<f64, Logical>, time_msec: u32,
                                          source: InputSource) -> Result<(), PointerLocked>;
    /// Moves the pointer to a global logical position, exactly (clamped to the outputs).
    pub(crate) fn pointer_motion_to(&mut self, location: Point<f64, Logical>, time_msec: u32, source: InputSource);
    pub(crate) fn pointer_button(&mut self, button: u32, state: ButtonState, time_msec: u32, source: InputSource);
    pub(crate) fn pointer_axis(&mut self, frame: AxisFrame, source: InputSource);
}

// src/synthetic/keymap.rs (S1.TEST.2)
pub struct KeyStroke { pub keycode: Keycode, pub mods: Vec<Keycode> }
pub fn resolve_chord(keymap: &xkb::Keymap, layout: u32, chord: &Chord) -> Result<KeyStroke, Unmapped>;
/// Evdev codes that produce `keysym` in the current keymap (level 0, else the level's modifiers).
pub fn keycode_for(keymap: &xkb::Keymap, layout: u32, keysym: Keysym) -> Option<KeyStroke>;

// src/hooks.rs (S1.TEST.2): called for Physical input (and by IPC.10 for virtual devices), never for
// IPC input actions or the typist. WM.14 appends the wake line, WM.15 the idle line (Contract A8).
impl Skarn { pub(crate) fn on_user_activity(&mut self, kind: ActivityKind); }   // ActivityKind = Key | Pointer
```

`pointer_motion_to` is extracted from `on_pointer_motion_absolute` (`input.rs:453-483`, everything
after the location is computed): the absolute handler maps [0, 1] over the outputs side by side
(`input.rs:437-452`), which is exact only for that layout, so warps bypass the mapping. Physical
events keep today's behaviour exactly (the existing input and seat tests pass unchanged), so binds,
the modal filter, global shortcuts, popup grabs and focus changes behave for the test socket as
with libinput. The IPC's input actions go through the same functions with
`InputSource::Synthetic` behind the gate of 02 §13.2 (never into Skarn's dialogs or a locked
session, in every mode).

### 4.5 The end-to-end harness (`e2e/`)

> **Contract (A25, 00 §1.7).** `src/ipc.rs` uses the `skarn-ipc` types and `Client` (IPC.1, IPC.8);
> until IPC.3 lands, scenarios that need the IPC print `SKIP: ipc`. HL-4 checks output removal through
> the Wayland registry and the test socket. With `SKARN_E2E_VALIDATION=1` headless Skarn runs under
> the Vulkan validation layer (the variables of 00 §1.7) and a scenario fails on any `VUID-` or
> hazard line in Skarn's log. **A32:** every test begins with `skarn_e2e::gate()?` (a quiet skip
> unless `SKARN_E2E=1`); `SessionBuilder::bind(chord, action)` adds to the harness's generated
> `[binds]` (a test never writes a second `[binds]` table, and Skarn's defaults, 00 A33, stay);
> `Session::still(output)` presses a per-output screenshot bind the harness generates
> (`"Super+Ctrl+Alt+Shift+<n>" = { screenshot = { target = { output = "<name>" }, clipboard = false,
> notify = false } }`, `[screenshot] path` in the private pictures directory) and reads the new PNG,
> so stills need SHOT.4, not the IPC's `screenshot` method. `src/quickshell.rs` and
> `SessionBuilder::quickshell()` are TEST.6's (00 §2.4); the port's scenarios are QS.6's, QS.7's and
> QS.8's. **A30:** `make e2e` refreshes `target/e2e-qs` from the port's `main` and points
> `SKARN_E2E_QS_CONFIG` at it.

```
e2e/
  Cargo.toml        # package skarn-e2e, publish = false; workspace member (root Cargo.toml `members`)
  README.md         # how to run, environment variables, skip rules, how to write a test
  src/lib.rs        # pub mod session, dirs, bus, testctl, ipc, image, tools, quickshell, services, probes
  src/session.rs    # SessionBuilder, Session (start, env, spawn, wait helpers, Drop: SIGTERM, then SIGKILL after 3 s)
  src/dirs.rs       # private XDG dirs (runtime 0700), environment allowlist (TD9)
  src/bus.rs        # PrivateBus: dbus-daemon with a generated config and no service dirs (the pattern of portal/tests/common/mod.rs:46-140)
  src/testctl.rs    # client of §4.3
  src/ipc.rs        # IPC client (skarn-ipc types) with a background thread recording the event stream
  src/image.rs      # PNG decode (png crate), pixel/region assertions, sRGB/PQ helpers
  src/tools.rs      # which(), require_tool() → Skip; SKARN_E2E_STRICT
  src/quickshell.rs # copy the port, replace pam/password.conf, start qs, `qs ipc call`, log scan
  src/services.rs   # fake org.freedesktop.Notifications (when qs is absent) and a fake MPRIS player (zbus)
  src/probes.rs     # helpers that run the e2e-probe binary and parse its JSON lines
  src/bin/e2e-solid-window.rs  # xdg toplevel painting one colour (wl_shm); --app-id --title --size --colour
                               # --icon-colour (xdg_toplevel_icon_v1 buffer) --fullscreen --maximized
                               # --request-activation (xdg-activation without a token) --change-colour-after MS
  src/bin/e2e-x11-window.rs    # X11 window (x11rb): WM_CLASS, _NET_WM_PID, _NET_WM_ICON of one colour, --urgent
  src/bin/e2e-pq-window.rs     # colour-managed surface (wp_color_management_v1, PQ/BT.2020) of a given luminance
  src/bin/e2e-probe.rs         # subcommands printing JSON lines: wlr-toplevels, ext-workspaces, lock
                               # (lock, wait `locked`, unlock), idle (notification after N ms), export-frame
                               # (hyprland-toplevel-export one frame → PNG), capture-output (ext-image-copy-capture → PNG)
  tests/headless.rs tests/ipc.rs tests/workspaces.rs tests/protocols.rs
  tests/screenshot.rs tests/port.rs tests/portal.rs
```

Dependencies: `serde`, `serde_json`, `png`, `tempfile`, `rustix`, `wayland-client 0.31.15`,
`wayland-protocols 0.32.13` and `wayland-protocols-wlr 0.3.12` (client, staging), the
hyprland-toplevel-export XML vendored in `e2e/protocols/` (client code through
`wayland-scanner`, like `protocols/`), `x11rb 0.13` (already in `Cargo.lock`), `zbus` (the portal's
version), `skarn-ipc` (IPC's types crate). Test clients are `[[bin]]` targets, so tests find them
through `env!("CARGO_BIN_EXE_e2e-solid-window")`.

**Locating Skarn.** `$SKARN_E2E_SKARN`, else `<target dir>/<profile>/skarn` derived from the test
executable's path; the portal the same way (`xdg-desktop-portal-skarn`). TD15's stale-binary
guard runs first.

**Isolation (TD9).** `Command::env_clear()`, then only: `HOME USER LOGNAME PATH LANG LANGUAGE
LC_ALL LC_CTYPE LC_MESSAGES TZ XDG_DATA_DIRS XDG_CONFIG_DIRS VK_ICD_FILENAMES VK_DRIVER_FILES
__EGL_VENDOR_LIBRARY_FILENAMES` from the harness's own environment, plus:

| Variable | Value |
|----------|-------|
| `XDG_RUNTIME_DIR` | `<tmp>/run` (0700) |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME` | `<tmp>/{config,state,cache,data}` |
| `DBUS_SESSION_BUS_ADDRESS` | the private bus |
| `DBUS_SYSTEM_BUS_ADDRESS` | `unix:path=<tmp>/run/no-system-bus` (never created: polkit agents, UPower and logind are unreachable) |
| `WAYLAND_DISPLAY` | for clients: the headless socket name; for Skarn: unset |
| `QT_QPA_PLATFORM` | `wayland` |
| `RUST_LOG` | `skarn=debug` for Skarn |
| `QT_QUICK_BACKEND` | `software` only when `SKARN_E2E_QT_SOFTWARE=1` |

Never passed on: `DISPLAY`, `WAYLAND_SOCKET`, `HYPRLAND_INSTANCE_SIGNATURE`, `SWAYSOCK`,
`I3SOCK`, `NIRI_SOCKET`, `SKARN_SOCKET`, `SKARN_EXE` (Skarn sets both for its children),
`PIPEWIRE_REMOTE`, `PULSE_SERVER`, `XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`,
`LIBEI_SOCKET`, `XDG_SESSION_ID`. The Skarn config the harness writes always contains
`export_environment = false`, `keyboard_layout = "us"`, `portal = false` (unless the test asks for
the portal) and `xwayland = false` (unless it asks for X11). An XWayland display number is still
taken from the global `/tmp/.X11-unix` namespace; it is free and never reaches the user's session
because `DISPLAY` is not passed on.

**Harness API** (the surface tests use):

```rust
pub struct SessionBuilder { /* … */ }
impl SessionBuilder {
    pub fn new() -> Self;                                    // one HEADLESS-1 3840x2160@60, scale 1.5 (the user's DP-1)
    pub fn output(self, name: &str, w: i32, h: i32, hz: u32) -> Self;
    pub fn hdr_output(self, name: &str, w: i32, h: i32, hz: u32) -> Self;
    pub fn config(self, toml: &str) -> Self;                 // appended to the generated config (never a [binds] table)
    pub fn bind(self, chord: &str, action_toml: &str) -> Self; // one entry of the generated [binds] (A32)
    pub fn xwayland(self) -> Self;
    pub fn portal(self) -> Self;                             // runs the portal on the private bus
    pub fn quickshell(self) -> Self;                         // copies the port and starts `qs -c skarn`
    pub fn start(self) -> Result<Session, Skip>;             // Err(Skip) when a required tool is missing
}
impl Session {
    pub fn env(&self) -> Vec<(OsString, OsString)>;          // the client environment
    pub fn spawn(&mut self, argv: &[&str]) -> Client;        // killed on drop
    pub fn solid_window(&mut self, app_id: &str, rgb: [u8; 3]) -> Client;
    pub fn ipc(&self) -> &Ipc;                               // request(), events(), wait_for(pred, timeout)
    pub fn ctl(&self) -> &TestCtl;                           // §4.3 verbs
    pub fn wait_window(&self, pred: impl Fn(&Window) -> bool) -> Window;
    pub fn wait_idle(&self);
    pub fn readback(&self, output: &str, rect: Option<LogicalRect>) -> Image;
    pub fn still(&self, output: &str) -> Image;              // native still of an output through a generated bind (A32)
    pub fn qs_call(&self, target: &str, func: &str, args: &[&str]) -> String;  // `qs -c skarn ipc call …`
    pub fn qs_state(&self) -> serde_json::Value;             // qs_call("debug", "state")
    pub fn park_pointer(&self);                              // pointer to (0, 0): no bar, no toasts there
}
pub const PATIENCE: Duration = Duration::from_secs(10);
```

**Artefacts.** Each session keeps `<tmp>/logs/{skarn,qs,<client>}.log` and every PNG it read back;
on failure the directory is kept and its path printed (`SKARN_E2E_KEEP=1` keeps it always).

**Skip rules (TD10).** A scenario lists its tools; missing ones make it print `SKIP: <tool> not
installed` and return. Installed here (checked): `qs`, `wl-copy`, `wl-paste`, `cliphist`,
`wl-clip-persist`, `dbus-daemon`, `wayland-info`, `tesseract`, `notify-send`, `Xwayland`,
`kitty`, `bwrap`, `qmllint`. Not installed: `grim`, `slurp`, `wtype`, `playerctl`, `lswt`; the
in-tree probes replace the first and last where the tests need them.

**Environment variables of the harness.** `SKARN_E2E_SKARN`, `SKARN_E2E_PORTAL` (binaries),
`SKARN_E2E_QS_CONFIG` (default `~/.config/quickshell/skarn`), `SKARN_E2E_RENDER_NODE`,
`SKARN_E2E_STRICT`, `SKARN_E2E_KEEP`, `SKARN_E2E_QT_SOFTWARE`, `SKARN_E2E_VALIDATION` (Contract, 00 §1.7), and
`SKARN_E2E` (the gate, A32). `make e2e` runs
`cargo build --bin skarn --bin xdg-desktop-portal-skarn`, refreshes `target/e2e-qs` from the port's `main` (A30),
then `SKARN_E2E=1 SKARN_E2E_QS_CONFIG=target/e2e-qs cargo test -p skarn-e2e -- --test-threads=4`.

### 4.6 Writing a test

```rust
// e2e/tests/port.rs
use skarn_e2e::{image::Rgb, *};

#[test]
fn bar_is_an_edge_to_edge_bar_at_the_bottom() -> Result<(), Skip> {
    let s = SessionBuilder::new().quickshell().start()?;          // HEADLESS-1 3840x2160, scale 1.5
    let bar = s.ipc().wait_for_layer(|l| l.namespace == "quickshell-bar", PATIENCE);
    assert_eq!(bar.output, "HEADLESS-1");
    assert_eq!((bar.geometry.x, bar.geometry.y, bar.geometry.width, bar.geometry.height), (0, 1440 - 34, 2560, 34));
    assert_eq!(bar.exclusive_zone, 34);

    s.park_pointer();
    s.wait_idle();
    // The bar's colour over the #1b1e20 background (Theme.bar, alpha 0.94)
    let strip = s.readback("HEADLESS-1", Some(LogicalRect::new(1000, 1440 - 20, 200, 6)));
    assert!(strip.fraction(|p| p.near(Rgb(32, 35, 37), 4)) > 0.9, "{}", strip.describe());
    Ok(())
}
```

Rules: wait on state (IPC events, `qs_state()`, `wait_idle`), never on sleeps longer than the
event they stand for; probe pixels away from text, icons and the pointer; give colour tolerances
(±4 for 8-bit SDR after blending; ±1 for opaque shm clients, which pass through bit-exact
(`SK:docs/HDR.md`)); one Skarn per test.

### 4.7 Scenario catalogue

> **Contract.** Owners are the contract's packages (00 §2), under A32's rule: a package owns a
> scenario only if it depends on the harness and on everything the scenario exercises. Names follow
> 02 (A24); WS-2 expects the swap (U4); IPC-5 and PR-5 use test-socket (physical) input for waking
> and activity (A8); SH-5 checks the roll-off of A18 on a still taken through a bind (A32); IPC-9 is
> new (A9); WS-6…WS-8, QS-16…QS-19 are new (U8, U9, U11, and the review's missing checks). The rows
> below are amended in place.

Owners in brackets write the scenarios in their packages. "qs" = needs the port.

**Headless and harness [TEST.6; HL-7 TEST.5]**

| Id | Scenario | Asserts |
|----|----------|---------|
| HL-1 | Start with two outputs (3840x2160@60 scale 1.5, 1920x1080@60) | ready line; `wayland-info` lists the globals of `SK:src/state.rs:435-494`, dma-buf with feedback; both `wl_output` names |
| HL-2 | Solid shm client, readback | its pixels are bit-exact; window at the centred position |
| HL-3 | Idle | `frame-counters` do not move for 1 s with nothing changing; a commit renders exactly one frame |
| HL-4 | `output-add` / `output-remove` | the `wl_output` global appears and goes (registry); layer surfaces on the removed output get `closed`; windows move to a remaining output |
| HL-5 | Synthetic input | a click focuses and raises the lower of two windows; `Super+Q` (bind) closes the focused one; `Ctrl+Alt+F2` does nothing and logs |
| HL-6 | `ext-image-copy-capture` via `e2e-probe capture-output` | PNG equals the readback without the pointer |
| HL-7 | Headless HDR output + PQ client | readback is 16-bit PQ; an sRGB client on it reads back at `sdr_white` (203 cd/m²) |
| HL-8 | Isolation | Skarn's `/proc/<pid>/environ` holds no inherited `HYPRLAND_*`/`DISPLAY`; no process of the session has the user's bus address |

**IPC [IPC-1…IPC-8 TEST.8; IPC-9 IPC.14]**

| Id | Scenario | Asserts |
|----|----------|---------|
| IPC-1 | Subscribe with two windows open | first events `outputs-snapshot`, `workspaces-snapshot`, `windows-snapshot`, `focus-changed`, then `done {snapshot: true}`; windows carry every RQ-IPC-6 field (02 §7.1) |
| IPC-2 | Open, retitle, close, focus | `window-opened`, `window-changed {changed: ["title"]}`, `window-closed`, `focus-changed` within one frame, each batch closed by `done`; `created_seq` increases |
| IPC-3 | Identity | window `id` equals the handle identifier `e2e-probe` reads from ext-foreign-toplevel-list |
| IPC-4 | Icons | `--icon-colour 00ff00`: `source = toplevel-buffer`, `path` PNG ≥ 32 px, green; X11 `_NET_WM_ICON` blue: `source = x11`, blue; kitty: `source = desktop-entry`, `desktop_id` set |
| IPC-5 | `cursor`, `set-output-power` | cursor after a warp; power off → `power:"off"`, readback black; an IPC `key` does not turn it on; a test-socket key does |
| IPC-6 | `skarn msg` CLI | `event-stream` exit 0 when Skarn exits; `request` prints the `ok` object, exit codes 0/1/3 |
| IPC-7 | Sandboxed peer | a peer inside `bwrap` with a fake `/.flatpak-info` is refused |
| IPC-8 | Slow subscriber | a client that stops reading has its state deltas coalesced and is closed only after 30 s without progress; Skarn's frame counters keep moving |
| IPC-9 | The input gate (new, Contract A9; IPC.14, which depends on IPC.11, WM.13 and SHOT.7) | IPC `key`/`type` answer `input-blocked` while the screenshot UI is up and while `e2e-probe lock` holds the session; test-socket keys still reach the dialog and the lock surface |

**Workspaces [WS-1…WS-3 TEST.8; WS-4, WS-5 QS.6; WS-6…WS-8 WM.19]**

| Id | Scenario | Asserts |
|----|----------|---------|
| WS-1 | `Super+2`, `Super+Shift+3` (test-socket keys) | IPC workspace events; the moved window's `workspace`; the focus follows it; its position kept when it comes back |
| WS-2 | Two outputs, workspace 2 shown on output B, `Super+2` with focus on A | workspace 2 moves to A and B shows what A showed before (`on_other_output = "swap"`, U4); `focus-window` of a window on a hidden workspace shows it on the focused output (A6) |
| WS-3 | `e2e-probe ext-workspaces` | one group per output, names, coordinates, `hidden` special workspace, `activate` + `commit` switches |
| WS-4 | Special toggle | `Super+S` shows and hides the special workspace; its windows are not in the port's apps (qs) |
| WS-5 | Fullscreen on a hidden workspace | the bar stays visible (readback) (qs) |
| WS-6 | Pointer binds (A34): test-socket `Super` held, button press on a window, motion, release; then the right button near its bottom-right corner | the window moved by the motion and the client saw no button event; the second drag grew it from its bottom-right corner; an IPC `pointer-button` with `Super` held moves nothing; nothing moves while `e2e-probe lock` holds the session |
| WS-7 | Focus follows mouse: `focus_follows_mouse = true`, two overlapping windows, test-socket motion onto the lower one, then onto the background | `focus-changed` names the lower window, whose stacking is unchanged (still lower); on the background the focus stays; with the default (false) motion changes nothing |
| WS-8 | Default binds (A33): a config without `[binds]` | `Super+3` shows workspace 3, `Super+Shift+2` moves the focused window to 2 and follows it, `Alt+F4` closes it, `Super+Shift+E` exits Skarn |

**Protocols [PR-1, PR-3 QS.6; PR-2, PR-6, PR-7, PR-9 TEST.8; PR-4 WM.13; PR-5 WM.15; PR-8 WM.9]**

| Id | Scenario | Asserts |
|----|----------|---------|
| PR-1 | Layer popup grab (qs: click the clock) | popup above the bar (readback: panel colour centred above the clock); Esc closes; click on the background closes; click on another bar button switches popups |
| PR-2 | Window menu near the bottom edge (a client with an xdg_popup) | popup not under the bar (readback) |
| PR-3 | `qs` killed while a window is maximized | window grows back to the full height |
| PR-4 | Session lock via `e2e-probe lock` | `locked` only after frames on both outputs; readback shows only lock surfaces; probe killed → still locked, black |
| PR-5 | Idle notify / inhibit | notification after the timeout; none while an inhibitor surface is visible; test-socket input resets it, IPC input does not (A8), and so does `SessionState.last_activity_ms` (A36); an `inhibit-idle` connection inhibits until it closes (A20) |
| PR-6 | Clipboard | `wl-copy x` then `wl-paste` = `x` with no focused client; `wl-paste --watch cliphist store` records it; `wl-clip-persist` keeps it after `wl-copy` exits |
| PR-7 | wlr-foreign-toplevel | order equals IPC `created_seq`; states; `activate` of a minimized window restores it |
| PR-8 | Toplevel export | `e2e-probe export-frame` of a red window gives red; a minimized and a hidden-workspace window still give frames; no sharing indicator (readback of the top-right corner) |
| PR-9 | Urgency | `--request-activation` without a token → window `urgent`, ext-workspace `urgent` |

**Screenshot [SH-1, SH-4 SHOT.10; SH-2, SH-3, SH-5, SH-6, SH-8 SHOT.7; SH-7 IPC.15]**

| Id | Scenario | Asserts |
|----|----------|---------|
| SH-1 | Print, drag a region over a red window, Enter; again with Ctrl+C | PNG at the configured strftime path, red; `wl-paste -t image/png` returns the same PNG; Ctrl+C also saves (A19) |
| SH-2 | Freeze | a client that turns blue 200 ms after Print still screenshots red |
| SH-3 | Annotations | a pen stroke in the second palette colour appears in the saved PNG |
| SH-4 | OCR | a client showing a PNG of `SKARN 123` → clipboard text contains `SKARN` (tesseract), and the image is saved (`ocr_save`, A19) |
| SH-5 | HDR tone mapping (headless HDR output, a PQ client with a paper-white patch at 203 cd/m² and a highlight at 1000 cd/m², beside an sRGB client) | the sRGB client's pixels are bit-exact (equal to an ext-image-copy-capture of it); HDR paper white ≈ 249 (0.950 linear); the highlight above it and at most 255, hue kept; with `tone_mapping = "clip"` both are 255 (A18) |
| SH-6 | Offscreen | frame counters of the output: the screenshot itself adds no presented frame beyond the UI's |
| SH-7 | IPC screenshot to a path; policy `portal` | file written before the reply; `capture-denied` under `clients = "portal"` |
| SH-8 | Print again cancels | UI gone, no file |

**The port [QS-1…QS-15, QS-19 QS.6; QS-16, QS-17 QS.7; QS-18 QS.8]** (all need `qs`)

| Id | Scenario | Asserts |
|----|----------|---------|
| QS-1 | Start | `qs_state().ipcReady`; qs log free of `ReferenceError`, `TypeError`, `is not defined`, `Cannot assign`, `qCritical` (allowlist: PipeWire unavailable, polkit agent registration failed, tray watcher) |
| QS-2 | Static | no `Quickshell.Hyprland`/`hyprctl` in the copy; `qmllint` on each file reports no errors other than unresolved `qs.*` imports |
| QS-3 | Bar geometry and colour | §4.6's test; a maximized window ends at `1440 - 34` |
| QS-4 | Tasks | two windows of one app id and one of another → two apps, the first with two windows; closing one updates within 100 ms; `focus_seq` order picks `latest` |
| QS-5 | Join and preview | `toplevel: true` for every window, also two windows with identical app id and title; `qs_call popup toggle task:<app>` → red pixels appear in the popup above the bar |
| QS-6 | Icons | windows with a toplevel icon buffer and an X11 icon: `icon` in `qs_state()` is a `file://` URL whose PNG has the client's colour |
| QS-7 | Popups | click the clock: calendar above the clock; Esc closes; click elsewhere closes; `popup` in `qs_state()` follows |
| QS-8 | Toasts | `notify-send` on the private bus → panel colour bottom-right above the bar; a fullscreen window → `fullscreenOnFocusedOutput` and no toast |
| QS-9 | Lock and idle | `QS_SKARN_LOCK_AFTER=2`, `QS_SKARN_DPMS_AFTER=4`: locked after ~2 s (no client colour in readback), outputs `power:"off"` after ~4 s, a key wakes them; typing a wrong password keeps the lock, `skarn-e2e` + Enter unlocks (test PAM, TD12) |
| QS-10 | Clipboard | `Super+C` with the pointer at (500, 300) on the second output opens the picker on that output at (512, 312); Enter puts the entry back (`wl-paste`) |
| QS-11 | Overlays on the focused output | launcher opens on the output IPC reports focused |
| QS-12 | Workspaces widget | `qs_state().workspaces` follows `Super+2`; wheel on the pills switches |
| QS-13 | DND and state | `qs_call notifications dnd` writes `dnd` in the StateDir; restarting `qs` keeps it |
| QS-14 | IPC restart | killing the `skarn msg … event-stream` child: `ipcReady` false, then true within 3 s |
| QS-15 | Media | fake MPRIS player on the private bus: `qs_call media playPause` calls `PlayPause` |
| QS-16 | Control centre (§2.21) | `qs_call controlcentre toggle` opens it above the bar on the output; with `QS_SKARN_WEATHER_URL` pointing at a fixture JSON (`e2e/fixtures/open-meteo.json`) and `weather.latitude/longitude` set: temperature, high, low, humidity, 24 hours and the fixture's background (`rain`) in `qs_state().controlCentre`; `clock.time` and `clock.date` are today's `HH:mm` and `dd/MM/yyyy`, and `clock.long` is today written out with the right ordinal suffix (the harness computes the expected string); two fake MPRIS players, the second playing: two tabs, the playing one selected, play/pause calls `PlayPause` on it; `QS_SKARN_GPU_STATS` printing `42,1024,32768`: `stats.gpu` 42, `stats.vram` 3 |
| QS-17 | Power menu | the power button opens a layer surface covering the focused output (IPC `layers`); Esc closes it; with `QS_SKARN_POWER_DRYRUN`, Suspend writes `suspend`; Reboot pressed once writes nothing, twice `reboot`; Log out pressed twice ends Skarn (the session's process exits 0) |
| QS-18 | Launcher (§2.22) | fixture desktop entries in the private `XDG_DATA_HOME`: the Favourites tab is selected; `qs_call launcher favourite <id>`, restart `qs`: still a favourite; `categories` are exactly the fixtures' main categories in the fixed order; `qs_call launcher query "1 + 5"` gives `calc` `6`, Enter, `wl-paste` prints `6`; `10 km to m` gives `10000 m` (SKIP: qalc); a query matching no app, Enter: `QS_SKARN_OPEN_URL` receives the search URL |
| QS-19 | Wallpaper (the review's missing check) | `qs_call wallpaper set <png of one colour>`: the Background readback turns that colour after the cross-fade; restarting `qs` keeps it (state directory) |

**Portal [portal, optional]**

| Id | Scenario | Asserts |
|----|----------|---------|
| PO-1 | `portal = true` on the private bus | startup commands run after `ready` (a `touch` marker) |
| PO-2 | ScreenCast of a window on a hidden workspace (debug build, `SKARN_PORTAL_AUTOPICK`) | frames arrive (RQ-WS-5) |
| PO-3 | RemoteDesktop: the test is the frontend on the private bus, and answers Skarn's dialog with keys | allowed, the session's key and button reach the window; closed, it is no session; refused with Escape, Start is cancelled and its key goes nowhere |

### 4.8 Cost, runtime and CI

| Package | Size | Lines (estimate) |
|---------|------|------------------|
| S1.TEST.1 backend split | M | 350 changed |
| S1.TEST.2 seat pipeline (Contract A9) | M | 400 |
| S1.TEST.3 headless backend | L | 800 |
| S1.TEST.4 test control socket | M | 450 |
| S1.TEST.5 headless HDR outputs | M | 250 |
| S1.TEST.6 harness crate, clients, HL scenarios | L | 1 800 |
| S1.TEST.7 checklist, Makefile, README | S | 300 |
| S1.QS.1–5 port | M | ~700 QML changed |
| S1.QS.6 port scenarios | M | 600 |

Runtime (estimate, not measured): Skarn headless starts in under a second (Vulkan device creation
dominates), `qs` in 1–2 s; a scenario takes 1.5–5 s; about 90 scenarios take 3–6 minutes with four
in parallel. A 3840x2160 readback is 33 MB of RGBA; tests crop with `rect`.

**Where it runs.** On this machine without a session: the NVIDIA render node `/dev/dri/renderD128`
is mode 0666 (R-SKARN §8), `dbus-daemon` and `qs` are installed. **CI later (TD14):** needs a GPU
runner, or lavapipe if `skarn --test-renderer` passes on it (unverified: dma-buf and DRM-modifier
extensions; lavapipe also has no render node, so the dma-buf feedback's main device would need a
vgem node).

### 4.9 TTY checklist (for the user)

> **Contract.** The checklist is 00 §3.2 (T1–T34 with T25b); S1.TEST.7 copies it into
> `docs/S1-TTY-CHECKLIST.md`. It carries every row that stood here (T1–T19), amended: T8 with the
> old flow's defaults (Enter and Ctrl+C save and copy, Ctrl+T copies text and saves the image, A19);
> T9 with "white stays white" (A18); T12 with `[lock] color`; T18 with the swap (U4) and the
> focused-output rule (A6); T19 with `skarn msg windows` and `focus-workspace`. T20–T30 are the IPC's
> and the screenshot's items; T25b the DPMS VT case; T31 pointer binds and focus follows mouse; T32
> the control centre; T33 the launcher; T34 the wallpaper picker and the mixer.

---

## 5. Work packages

> **Contract (00 §2).** The binding package tables are 00 §2.4 (TEST) and §2.5 (QS), with 00 §2.0's
> lanes and hot files and §2.8's waves. Changes against the tables below: TEST.2 is the seat pipeline
> (A9); TEST.3 has no output power (WM.14's, A7); TEST.4's input is physical; TEST.6 uses `skarn-ipc`
> and `SKARN_E2E_VALIDATION`, is gated behind `SKARN_E2E=1` and owns `e2e/src/quickshell.rs`
> (A32); TEST.5 owns HL-7; TEST.8 (new) writes the scenarios of packages that cannot own them (A32);
> QS.1 makes the port directory a git repository with per-package branches (A30), adds
> `Settings.qml` and `settings.json`, and checks only its own files; QS.2 is written against the
> IPC's wire (A24); QS.2–QS.4 are checked by `qmllint` and a manual run, their scenarios passing
> when QS.6 lands, and QS.4 runs the port-wide grep and `qmllint`; QS.5 writes the user's config
> over Skarn's defaults (A33); QS.6 also writes WS-4, WS-5, PR-1, PR-3 and QS-19; QS.7 (the
> control centre) and QS.8 (the launcher) are new (U8). The rows below are amended where they
> conflicted.

### 5.0 Rules, lanes and hot files

A package is done when its acceptance passes, `cargo test` and `cargo clippy` of the touched crates
pass, renderer changes keep `skarn --test-renderer` green, and every config key it adds is in
`config.example.toml`. The port packages edit only `~/.config/quickshell/skarn/` (a new directory;
`~/.config/quickshell/hyprland/` and `~/.config/skarn/config.toml` are never written).

Lanes: **T** `S1.TEST.1 → S1.TEST.3 → {S1.TEST.4, S1.TEST.5}`, `S1.TEST.2` ∥ `S1.TEST.1`,
`S1.TEST.6` after `S1.TEST.4` (its library can start earlier against `--ready-fd`), `S1.TEST.7`
last. **Q** `S1.QS.1` any time → `S1.QS.2` (after IPC's stream, CLI and icons; PROTO wlr-ftm and
toplevel export for previews) ∥ `S1.QS.3` (after WS's ext-workspace) ∥ `S1.QS.4` (after IPC cursor
and power, PROTO lock/idle/data-control) → `S1.QS.5` (after the contract fixes bind spellings) →
`S1.QS.6` (after `S1.TEST.6`). *Contract: the binding lanes and waves are 00 §2.0 and §2.8
(`qs`: QS.1 → QS.5 → QS.3 → QS.2 → QS.4 → QS.7; `qs-launcher`: QS.8; QS.6 in `harness`).*

| Hot file | Packages of this area | Also edited by | Kind |
|----------|-----------------------|----------------|------|
| `src/backend/{mod,device,surface,apply,hdr}.rs` | S1.TEST.1, S1.TEST.3, S1.TEST.5 | PROTO (DPMS in `surface.rs`/`device.rs`) | serialize |
| `src/input.rs` | S1.TEST.1 (`change_vt`), S1.TEST.2 (the seat pipeline, `pointer_motion_to`, `on_user_activity`) | IPC input, PROTO lock/idle, SHOT modal pass | serialize |
| `src/main.rs` | S1.TEST.2 (`mod synthetic`), S1.TEST.3 (`--headless`) | IPC (`msg`) | (A) `mod` lines; CLI arms serialize |
| `src/capture/{render,views}.rs` | S1.TEST.1 (`is_active`) | WS (hidden-workspace capture), PROTO (toplevel export) | serialize |
| `Cargo.toml` (root) | S1.TEST.4 (`serde_json`), S1.TEST.6 (`members += "e2e"`) | IPC (`serde_json`, `ipc` member) | (A) |
| `Makefile` | S1.TEST.7 (`e2e`) | — | serialize |
| `e2e/tests/<area>.rs` | S1.TEST.6 creates all seven files | every area appends its scenarios | (A) per file |

### 5.1 Verification packages

| Id | Package | Files | Depends on | Parallel with | Acceptance |
|----|---------|-------|------------|---------------|------------|
| S1.TEST.1 | Backend split: `Backend.session: Option`, `Device.kms: Option<KmsDevice>`, `OutputSink` with the `Drm` arm, `is_active`/`change_vt`/`is_headless`, `finish_startup`/`main_loop`/`finish_output_setup` extracted; **no behaviour change on KMS** | `src/backend/{mod,device,surface,apply,hdr,vrr}.rs`, `src/backend/sink.rs` (new), `src/capture/{render,views}.rs`, `src/input.rs` | — | S1.TEST.2, all port packages | `cargo test`, `cargo clippy`; `skarn --test-renderer`; TTY check T1 by the user |
| S1.TEST.2 | The seat pipeline (Contract A9): source-aware input functions, `pointer_motion_to` extracted, `src/synthetic/{mod,keymap}.rs` (`resolve_chord`, `keycode_for`), the hook `on_user_activity` | `src/synthetic/{mod,keymap}.rs` (new), `src/input.rs`, `src/hooks.rs` (A), `src/main.rs` (A) | S1.TEST.1, IPC.2 (files) | — | the existing input and seat tests pass unchanged; unit tests with the in-process seat harness (`SK:src/ui/seat_tests.rs` pattern): a `Super+Shift+E` through `keyboard_key` stops the loop, a warp moves the pointer exactly across two outputs stacked vertically, a click reaches a client surface, a keysym with Shift maps to the right code in `us` and `se` |
| S1.TEST.3 | Headless backend: CLI, `headless::run`, outputs from specs, `HeadlessSink` (SDR), frame timer, globals (dma-buf, syncobj), `add/remove_headless_output`, `--ready-fd`, forced `export_environment = false`, fatal config errors | `src/backend/headless.rs` (new), `src/backend/{sink,surface,device,mod}.rs`, `src/main.rs` | S1.TEST.1, S1.TEST.2 | S1.QS.* | by hand (no harness yet): `skarn --headless --output A=1920x1080@60 --ready-fd 3 3>ready.json` in a private `XDG_RUNTIME_DIR` prints the ready line; `WAYLAND_DISPLAY=… wayland-info` lists the globals; `kitty` starts on it; `examples/capture-probe --output A` writes a correct PNG; idle → no renders (debug log); the log says whether syncobj is on |
| S1.TEST.4 | Test control socket: all verbs of §4.3, readback (sync_file wait, worker PNG encode), counters, wait-idle, output add/remove, input verbs | `src/backend/testctl.rs` (new), `src/backend/{headless,sink}.rs`, `Cargo.toml` (A, `serde_json`) | S1.TEST.3 | S1.TEST.5 | unit tests of the parser (every verb, bad lines, 64 KiB cap, unknown verb); scenarios HL-2…HL-5 once S1.TEST.6 exists |
| S1.TEST.5 | Headless HDR outputs (`,hdr`, `apply_color_state` for the sink, 16-bit PQ readback) | `src/backend/{sink,hdr,headless}.rs` | S1.TEST.3 | S1.TEST.4 | HL-7; `toggle-hdr` switches the format; `hdr = "auto"` follows a PQ client |
| S1.TEST.6 | Harness crate `e2e/`: session, isolation, private bus, test-socket and IPC clients, image helpers, skip logic, stale-binary guard, validation mode, `e2e-solid-window`, `e2e-x11-window`, `e2e-pq-window`, `e2e-probe`, the seven test files with HL-1…HL-6, HL-8, the `SKARN_E2E` gate, `SessionBuilder::{bind, quickshell}`, `e2e/src/quickshell.rs` (00 A32) | `e2e/**` (new), `Cargo.toml` (A, member) | S1.TEST.4, IPC.8 (`skarn-ipc` with its `Client`, Contract A25) | — | `SKARN_E2E=1 cargo test -p skarn-e2e` runs HL-1…HL-6 and HL-8 green on this machine without a session (HL-7 is S1.TEST.5's, which then depends on S1.TEST.6), and without `SKARN_E2E` it starts nothing; a run from a terminal inside another compositor leaves that compositor untouched (HL-8); a missing `qs` skips port tests, `SKARN_E2E_STRICT=1` fails them |
| S1.TEST.7 | `make e2e`; `docs/S1-TTY-CHECKLIST.md` (§4.9); `e2e/README.md` | `Makefile`, `docs/S1-TTY-CHECKLIST.md` (new), `e2e/README.md` | S1.TEST.6 | — | `make e2e` from a clean tree builds and runs; review |

### 5.2 Port packages

| Id | Package | Files (under `~/.config/quickshell/skarn/`) | Depends on | Parallel with | Acceptance |
|----|---------|---------------------------------------------|------------|---------------|------------|
| S1.QS.1 | `git init` of the port directory (Contract A30); copy and mechanical port: copy `cfg:` (28 files unchanged); delete the six files; `shell.qml` (§2.3, without the `screenshot` and `media` handlers); Theme (§2.4); Bar (§2.5); BarPopup (§2.6); Toasts layout (§2.11); Background, Utils (§2.15); `services/Settings.qml`, `settings.json` (QD28); `debug` handler with what exists | all listed | — | S1.TEST.* | 00 §2.5 QS.1: the copy is complete; Hyprland imports only in the files QS.2–QS.4 rewrite; `qmllint` clean on its own files apart from `qs.*` imports. The port-wide grep is QS.4's; QS-2, QS-3 run in QS.6 |
| S1.QS.2 | IPC adapter and windows: `services/Skarn.qml`, `services/Windows.qml`, `bar/TaskButton.qml` (§2.7–2.9) | 3 files | IPC event stream, `request`, icons (RQ-IPC-1…12); PROTO wlr-ftm, toplevel export (RQ-PROTO-7, -8) for previews | S1.QS.3, S1.QS.4 | QS-1, QS-4, QS-5, QS-6, QS-14 |
| S1.QS.3 | Workspaces widget on ext-workspace (§2.10) | `bar/Workspaces.qml` | WS ext-workspace (RQ-WS-1) | S1.QS.2, S1.QS.4 | QS-12, WS-4 |
| S1.QS.4 | Overlays, polkit, toasts, clipboard, lock/DPMS, media (§2.11–2.14) | `common/Overlay.qml`, `modules/{Polkit,Toasts,Clipboard,Lock}.qml`, `services/Media.qml` | IPC cursor, power, focus (RQ-IPC-8, -9); PROTO lock, idle, data-control (RQ-PROTO-4…6); RQ-DPMS-1 | S1.QS.2, S1.QS.3 | QS-7…QS-11, QS-13, QS-15 |
| S1.QS.5 | The user's config snippet (§2.20) in `README.md`, with the contract's final action spellings | `README.md` (new) | WS, SHOT, bind spellings (RQ-WS-6, RQ-SHOT-1, RQ-BIND-1) | — | `skarn --check-config` of a scratch copy of `~/.config/skarn/config.toml` with the snippet merged lists every bind; the user merges it |
| S1.QS.6 | Port scenarios QS-1…QS-15, QS-19, WS-4, WS-5, PR-1, PR-3, test PAM (`e2e/src/quickshell.rs` is S1.TEST.6's, 00 A32) | `e2e/tests/{port,workspaces,protocols}.rs` (A) | S1.TEST.6, S1.QS.1–5 | — | all green with `make e2e` on this machine; then the user's TTY checklist (00 §3.2) |
| S1.QS.7 | The control centre (§2.21) | `bar/{Bar,ControlCentreButton}.qml`, `controlcentre/**`, `services/{SystemStats,Weather}.qml`, `shell.qml` (A); `e2e/tests/port.rs` (A) | S1.QS.4, S1.TEST.6 | S1.QS.8 | QS-16, QS-17; `qmllint`; TTY T32 |
| S1.QS.8 | The launcher (§2.22) | `modules/Launcher.qml`, `launcher/**`, `services/{Apps,Calc}.qml`, `shell.qml` (A); `e2e/tests/port.rs` (A) | S1.QS.4, S1.TEST.6 | S1.QS.7 | QS-18; `qmllint`; TTY T33 |

**Milestone test (headless):** `make e2e` green, every scenario of §4.7 whose owning package is
done. **Milestone test (human):** 00 §3.2 T1–T34 (with T25b).

---

## 6. Risks

| # | Risk | Likelihood / impact | Mitigation |
|---|------|---------------------|------------|
| K1 | The `(app_id, title)` join mispairs when two windows swap titles between two events, or never pairs when Skarn's wlr strings differ from the IPC's | Low / a wrong or missing preview for a moment | RQ-IPC-10 and RQ-PROTO-7 make both sides identical and ordered; QS-5 tests identical-title windows; a Quickshell patch exposing the ext-foreign-toplevel identifier on `Toplevel` would remove the join (§7) |
| K2 | Quickshell 0.3.x changes `WindowManager`, `ToplevelManager` or `PopupWindow` behaviour | Medium over time / a broken widget | QS scenarios catch it on upgrade; the port pins nothing, so run `make e2e` after a Quickshell update |
| K3 | Hover previews count as screen sharing and light the indicator | Medium if PROTO counts them / the pill appears on every hover | RQ-PROTO-8's recommended default; PR-8 checks it |
| K4 | The headless refactor regresses KMS | Medium / session breakage | S1.TEST.1 is behaviour-neutral by construction and gated on the user's T1 |
| K5 | NVIDIA without syncobj on the render node in headless: GPU clients (Qt) fall back and may show stale frames | Unknown / flaky pixel tests of qs | S1.TEST.3 records whether syncobj is on; `SKARN_E2E_QT_SOFTWARE=1` renders Qt on the CPU; port pixel checks use large solid regions |
| K6 | Real-time frame clock makes tests timing-sensitive | Medium / flakes | Tests wait on state (`wait-idle`, events), never fixed sleeps; `PATIENCE` 10 s |
| K7 | `qs` log lines change between versions, breaking QS-1's allowlist | Medium / false failures | The allowlist is data in `e2e/src/quickshell.rs`, easy to update |
| K8 | Bind options `repeat`/`when-locked` slip | Medium / volume keys neither repeat nor work locked | §2.20 notes the fallback |
| K9 | `wl-clip-persist` and Skarn's XWayland selection bridge fight over ownership | Low–medium / clipboard ping-pong | PR-6 with an X11 client; T10 by hand; drop `wl-clip-persist` if it misbehaves |
| K10 | PolkitAgent under Skarn cannot register (logind session of the TTY) | Low / no pkexec dialog | T15; unaffected by the port itself |
| K11 | lavapipe cannot run Skarn, so no GPU-less CI | High / CI needs a GPU runner | TD14; decided later |
| K12 | The IPC area names fields and events differently | High / adapter edits | QD2 confines edits to `services/Skarn.qml`; the contract fixes names before S1.QS.2 |
| K13 | Native-Wayland Wine windows lose their `.exe` icon | Medium for Wine users / generic icon | T6; a Wine that sets `xdg_toplevel_icon_v1` fixes it; no shell-side hack (user decision) |

---

## 7. Decisions the user may want to revisit

> **Contract (U6, 00 §0.4).** V1–V10 are accepted as proposed; V11 is changed by A9 (the test socket's
> input is physical, so the screenshot UI and the lock screen are tested headless without lifting the
> IPC's gate). V4's alternative would "pull" in the sense of U4, a swap by default.

| # | Decision | Alternative |
|---|----------|-------------|
| V1 | QD18: share the Hyprland config's state directory (DND and wallpaper stay in sync with it) | copy `dnd` and `wallpaper` once and let the two configs diverge |
| V2 | QD13: bar α 0.94, panels α 0.96 without blur | other values; or keep the old alphas and accept lower contrast until Skarn has blur |
| V3 | QD14: toasts bottom-right, newest nearest the bar | newest on top of the stack; or top-right |
| V4 | QD24: each bar shows only its own screen's workspaces | every bar shows every numbered workspace; a click pulls it to that screen (fits the pull semantics) |
| V5 | QD9: minimized windows stay in the taskbar (dimmed icon) | hide them as Hyprland hid `hidden` windows |
| V6 | QD17: media keys through a Quickshell handler | install `playerctl` and keep the Hyprland commands |
| V7 | §2.20: no repeat on the mute keys | repeat as Hyprland did |
| V8 | RQ-PROTO-8 recommendation: previews never light the sharing indicator | count them like other captures |
| V9 | QD23: two environment variables in the user's config for tests | a separate test copy of `Lock.qml` in the harness instead |
| V10 | QD8: live previews depend on a heuristic join | patch Quickshell to expose ext-foreign-toplevel identifiers (upstream contribution), removing the join |
| V11 | TD7: synthetic input may drive the screenshot UI and lock screen in headless mode only | never (then those flows are only checked by hand) |

---

## 8. Interfaces provided and consumed

> **Contract (00 §1.6).** 00 §1.6 is the binding list of hooks and cross-area functions. The rows
> below are amended to it.

| Interface | Provided by | Consumed by | Where specified |
|-----------|-------------|-------------|-----------------|
| `SKARN_SOCKET`, `SKARN_EXE` in children's environment | IPC | port | RQ-IPC-1 |
| `skarn msg --json event-stream`, `skarn msg --json request` | IPC.8 | port, harness | RQ-IPC-2, -3 |
| Event stream (snapshot, deltas), window/workspace/output objects | IPC | port (`services/Skarn.qml`), harness | RQ-IPC-4…8 |
| Requests `cursor`, `layers`, actions `focus-window`, `close-window`, `set-output-power` | IPC.4, IPC.6, WM.14 | port, harness | RQ-IPC-9 |
| Window `created_seq` (= `listing_serial`), identical strings | WM.2 + IPC.4 + WM.7 | port (join) | RQ-IPC-10, RQ-PROTO-7 |
| Icon object and PNG files | IPC | port | RQ-IPC-11 |
| `skarn-ipc` serde types crate | IPC | harness | §4.5 |
| Layer popup grab, window popups above the bar, zone re-fit | PROTO | port | RQ-PROTO-1…3 |
| ext-session-lock, idle-notify, idle-inhibit, data-control, primary selection | PROTO | port (`Lock.qml`, clipboard stack) | RQ-PROTO-4…6 |
| wlr-foreign-toplevel-management v3, hyprland-toplevel-export v2 | PROTO | port (previews), harness (`e2e-probe`) | RQ-PROTO-7, -8 |
| Urgency | PROTO | port | RQ-PROTO-9 |
| `on_user_activity(kind)` hook | S1.TEST.2 (created, called for physical input), IPC.10 (virtual devices) | WM.14 (wake), WM.15 (idle) | §4.4, Contract A8 |
| ext-workspace-v1 | WS | port (`Workspaces.qml`), harness | RQ-WS-1 |
| Workspace actions, hidden-workspace capture, per-workspace fullscreen | WS | port config, previews, portal | RQ-WS-2…6 |
| Screenshot action, notifications, `[screenshot] path`, IPC screenshot to a path | SHOT | port config, harness | RQ-SHOT-1…4 |
| Bind flags `repeat`, `when-locked`, `when-inhibited` | IPC.1 (`BindValue`), IPC.2 (parse), WM.13, WM.16 (key filter) | port config | RQ-BIND-1, Contract A2 |
| DPMS with wake on input | WM.14 (+ TEST.3's headless sink) | port (`Lock.qml`), harness | RQ-DPMS-1, Contract A7 |
| `InputSource`, the seat functions, `pointer_motion_to`, `resolve_chord`, `keycode_for` | S1.TEST.2 | IPC.9 (input actions), test socket | §4.4, Contract A9 |
| `skarn --headless`, `--ready-fd`, test control socket | S1.TEST.3, S1.TEST.4 | harness; every area's scenarios | §4.2, §4.3 |
| `e2e` harness API, test clients, probes | S1.TEST.6 | every area's acceptance tests | §4.5, §4.7 |
| `qs -c skarn ipc call debug state` | port (QD22) | harness (QS scenarios) | §2.3 |
| `OutputSink`, `KmsDevice`, `Backend::is_active()` | S1.TEST.1 | every backend-touching package (DPMS, HDR) | §4.2 |

---

## Appendix A. Sources read for this design

* Research: R-QS (all), R-PORT (all), R-SKARN (all), R-ART (all), R-IPCI (all), R-IPCC §2, §7, §8.
* The user's files (read only): all 48 files of `~/.config/quickshell/hyprland/`,
  `~/.config/hypr/hyprland.lua`, `~/.config/skarn/config.toml`, `~/.Xresources`,
  `~/.local/state/quickshell/by-shell/` (listing).
* Skarn: `docs/ARCHITECTURE.md`, `docs/HDR.md`, `docs/design/portal/00-contract.md` (house style),
  `git show pkg/M6.7:docs/PORTAL.md`; `src/main.rs`, `src/backend/mod.rs`,
  `src/backend/device.rs:55-645`, `src/backend/surface.rs:1-330, 576-1175`,
  `src/backend/hdr.rs:1-60` and its function list, `src/state.rs:230-560`,
  `src/input.rs:1-30, 120-300, 360-484`, `src/shell.rs:1270-1323`, `src/layer.rs:160-275`,
  `src/config/mod.rs:40-75, 160-375, 617-629, 940-1070`, `src/capture/mod.rs:40-75`,
  `src/capture/toplevels.rs:30-45`, `src/ui/preview.rs:1-80`, `src/render/mod.rs:240-275`,
  `src/client.rs:316-340`, `portal/tests/common/{mod,gpu}.rs` (harness patterns), `Makefile`,
  `Cargo.toml`, `config.example.toml:13-110`.
* Quickshell v0.3.1: `io/socket.{hpp,cpp}`, `io/process.{hpp,cpp}`, `io/ipchandler.hpp`,
  `wayland/toplevel/{qml.hpp,qml.cpp,wlr_toplevel.cpp}`, `window/popupwindow.{hpp,cpp}`,
  `windowmanager/{windowset.hpp,windowmanager.hpp,screenprojection.cpp}`,
  `wayland/screencopy/hyprland_screencopy/hyprland_screencopy.cpp`, `launch/launch.cpp:50-140`,
  `core/paths.cpp:70-340`, `core/desktopentry.hpp:309-313`, `core/qmlglobal.hpp:184-226`,
  `core/region.hpp:110`; installed module list `/usr/lib/qt6/qml/Quickshell/`.
* Smithay 0.7.0: `src/backend/input/mod.rs:78, 627-679`, `src/desktop/wayland/popup/manager.rs:40-120`;
  drm 0.14.1: `src/control/{mod.rs:83, crtc.rs:15-45}`.
* Tools present or absent: `command -v` for every tool named in §4.5; `pacman -Q` for wl-clipboard,
  cliphist, quickshell, tesseract.
