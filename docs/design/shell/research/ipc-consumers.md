# Skarn IPC research: what consumers use, how to secure it, and icons

Scope: (1) the requests, events and fields that real IPC consumers depend on; (2) how Hyprland, niri and sway restrict their IPC, and a proposed security model for Skarn; (3) how window icons are resolved and what Skarn's IPC should expose. Everything was read from source at the versions listed below; nothing in the Skarn repository was changed. Each row cites `KEY path:line`, and the keys resolve to URLs in §0.

---

## 0. Sources and versions

| Key | Project | Version read | URL |
|---|---|---|---|
| SK | Skarn (branch `portal`) | 35b43af | /mnt/HDD/Projects/Skarn |
| WB | Waybar | tag 0.15.0 (90b209a) | https://github.com/Alexays/Waybar/tree/0.15.0 |
| QS | Quickshell | tag v0.3.1 (1a4716c) | https://github.com/quickshell-mirror/quickshell/tree/v0.3.1 |
| AST | Astal (AstalHyprland, AstalWorkspace) | cbcd9f4 | https://github.com/Aylur/astal/tree/cbcd9f4 |
| ASTN | AstalNiri (unmerged PR Aylur/astal#70) | sameoldlab/astal `feat/niri` a564eaf | https://github.com/sameoldlab/astal/tree/feat/niri |
| E4 | end-4/dots-hyprland (Quickshell "ii") | 2f0c8bf | https://github.com/end-4/dots-hyprland |
| CAE | caelestia-dots/shell (Quickshell) | 20e625d | https://github.com/caelestia-dots/shell |
| DMS | AvengeMedia/DankMaterialShell (Quickshell + Go core) | 10e8086 | https://github.com/AvengeMedia/DankMaterialShell |
| NOC | noctalia-dev/noctalia-shell (now native C++, no Qt) | 2734393 | https://github.com/noctalia-dev/noctalia-shell |
| HPN | HyprPanel (AstalHyprland) | 1961ba8 | https://github.com/Jas-SinghFSU/HyprPanel |
| IRB | ironbar | b43fd1e | https://github.com/JakeStanger/ironbar |
| EWW | eww | 48f5aa8 | https://github.com/elkowar/eww |
| HWS | hyprland-workspaces (eww helper) | 03437b6 | https://github.com/FieldofClay/hyprland-workspaces |
| HSH | hyprshell (was hyprswitch) | 61ddaa3 | https://github.com/H3rmt/hyprshell |
| NSW | niriswitcher | f7f4ae7 | https://github.com/isaksamsten/niriswitcher |
| SWR | swayr | 6dca70c | https://git.sr.ht/~tsdh/swayr |
| HSHOT | Hyprshot | f95068d | https://github.com/Gustash/Hyprshot |
| GB | hyprwm/contrib (grimblast) | 57baf31 | https://github.com/hyprwm/contrib |
| SC | sway-contrib (grimshot, grimpicker, scripts) | e736288 | https://github.com/OctopusET/sway-contrib |
| GRIM | grim | 155adb1 | https://gitlab.freedesktop.org/emersion/grim |
| HPK | hyprpicker | 5c451cb | https://github.com/hyprwm/hyprpicker |
| OBS | obs-studio (linux-pipewire) | e9f043d | https://github.com/obsproject/obs-studio |
| HAW | hyprland-autoname-workspaces | 826c19d | https://github.com/hyprland-community/hyprland-autoname-workspaces |
| HSOME | hyprsome | a74d228 | https://github.com/sopa0/hyprsome |
| HNOME | hyprnome | b7c2137 | https://github.com/donovanglover/hyprnome |
| YDO | ydotool | 708e96f | https://github.com/ReimuNotMoe/ydotool |
| DOT | dotool | 27ec57e | https://git.sr.ht/~geb/dotool |
| WTY | wtype | d71be3a | https://github.com/atx/wtype |
| WLRCTL | wlrctl | c6bc608 | https://git.sr.ht/~brocellous/wlrctl |
| WVNC | wayvnc | b286ab9 | https://github.com/any1/wayvnc |
| LM | lan-mouse | f36b366 | https://github.com/feschber/lan-mouse |
| KDOT | kdotool | be03ce9 | https://github.com/jinliu/kdotool |
| XWL | Xwayland (xorg/xserver) | 1d815d0 | https://gitlab.freedesktop.org/xorg/xserver |
| FCX | fcitx5 | 27cca6e | https://github.com/fcitx/fcitx5 |
| HL | Hyprland | tag v0.56.2 (efb5099) | https://github.com/hyprwm/Hyprland/tree/v0.56.2 |
| HLW | hyprland-wiki | c04680a | https://github.com/hyprwm/hyprland-wiki |
| NIRI | niri | tag v26.04 (8ed0da4) | https://github.com/YaLTeR/niri/tree/v26.04 |
| SWAY | sway | tag 1.12 (8886939) | https://github.com/swaywm/sway/tree/1.12 |
| SWAY015 | sway | tag 0.15.2 | https://github.com/swaywm/sway/tree/0.15.2 |
| WP | wayland-protocols | 819004a | https://gitlab.freedesktop.org/wayland/wayland-protocols |
| WLR / WLRP | wlroots / wlr-protocols | 297e01d / bf4fc79 | https://gitlab.freedesktop.org/wlroots/ |
| XDP | xdg-desktop-portal | b2e6b7c | https://github.com/flatpak/xdg-desktop-portal |
| EI | libei | a9bf31d | https://gitlab.freedesktop.org/libinput/libei |
| REIS | reis (Rust EI/EIS) | e33b2d8 (v0.7.1) | https://github.com/ids1024/reis |
| SMI / SMIM | Smithay 0.7.0 (crates.io) / Smithay master | 0.7.0 / 79bbed5 | https://github.com/Smithay/smithay |
| CC | cosmic-comp | e5010c2 | https://github.com/pop-os/cosmic-comp |
| FP | flatpak | dcfc136 | https://github.com/flatpak/flatpak |
| GS | gnome-shell | 209865c | https://gitlab.gnome.org/GNOME/gnome-shell |
| KW | kwin | de127c1 | https://invent.kde.org/plasma/kwin |
| PWP | plasma-wayland-protocols | c5ac4db | https://invent.kde.org/libraries/plasma-wayland-protocols |

Specifications:
- XDG Base Directory: https://specifications.freedesktop.org/basedir/latest/
- EWMH: https://specifications.freedesktop.org/wm/latest/ar01s05.html
- Linux `include/uapi/asm-generic/socket.h` (`SO_PEERPIDFD 77`) and `net/core/sock.c` (`cred_to_ucred` uses `pid_vnr`).
- SO_PEERPIDFD patch series (Linux 6.5): https://lkml.iu.edu/2304.1/05416.html

---

## 1. Summary

**What consumers use**
1. **Everyone keys on window, workspace and output ids, and most need geometry.** The window fields used almost everywhere are: `id`, `app_id`/class, `title`, `workspace`, `output`, `floating`, `fullscreen`, and `at`/`size` (global logical coordinates). A second tier is in regular use: `pid`, `xwayland`, `pinned`, `mapped`/`hidden`, `initialClass`/`initialTitle`, focus history, and the foreign-toplevel identifier (§1.8).
2. **Hyprland consumers work around thin events by re-querying.** Hyprland events carry little data, so consumers fetch everything again after each one:
   - Waybar re-fetches `clients` on every title change (WB src/modules/hyprland/workspaces.cpp:556-600).
   - end-4 spawns five `hyprctl` processes on every raw event (E4 services/HyprlandData.qml:85-93, 98-158).
   - AstalHyprland carries the source comment "TODO: nag vaxry to make socket events and hyprctl more consistent" (AST lib/hyprland/src/hyprland.vala:214).
   
   niri's model is different: the full state is sent up front, then every event carries whole objects (NIRI docs/wiki/IPC.md:15-23). Its consumers keep state from the stream alone (WB src/modules/niri/backend.cpp:109-203). Skarn should copy the niri model.
3. **Consumers need to match IPC windows to Wayland toplevel handles.**
   - grimblast captures a window with `grim -T "$(hyprctl activewindow -j | jq .stableId)"`. Hyprland's `stableId` equals its ext-foreign-toplevel identifier (GB grimblast/grimblast:198-199, 244; HL src/protocols/ForeignToplevel.cpp:67-71; GRIM doc/grim.1.scd:59-60).
   - Noctalia turns on "exact identity" only for compositors whose foreign-toplevel identifier equals the IPC id (NOC src/compositors/workspace_backend.h:147-151). niri does this on purpose (NIRI src/window/mapped.rs:219-236).
   - Quickshell and end-4 use a Hyprland-specific protocol for the same join (QS src/wayland/hyprland/ipc/hyprland-toplevel-mapping-v1.xml; E4 services/HyprlandData.qml:39-45).
4. **The input features people actually use are narrow.**
   - Cursor position: `hyprctl cursorpos` for area pickers, a wallpaper transition origin, and a focus workaround (CAE modules/areapicker/Picker.qml:203-212; HPN src/services/wallpaper/index.ts:98-110; E4 modules/ii/sidebarLeft/SidebarLeft.qml:25-47).
   - Pointer warp: `hl.dsp.cursor.move`.
   - Keys to a window: `send_shortcut` and `send_key_state`, exposed as bindable actions (DMS quickshell/Common/KeybindActions.js:382-383, 463-464, 713-734).
   - General synthetic input goes through Wayland protocols (wtype, wlrctl, wayvnc, lan-mouse, fcitx5), uinput (ydotool, dotool), or the RemoteDesktop portal with EIS (lan-mouse, Xwayland XTEST).
5. **Screenshot tools need geometry and a way to capture.** They ask for the active window's rectangle, the rectangles of all visible windows, the monitors with scale and transform, and the focused output, then capture with grim or slurp. niri's in-IPC `ScreenshotWindow` replies *before* the file is written, so DMS opens a second event-stream connection to wait for `ScreenshotCaptured` (DMS core/internal/screenshot/niri_window.go:18-95).

**Security**
6. **None of Hyprland, niri or sway authenticates IPC peers beyond socket file permissions.** All three expose command execution over IPC:
   - Hyprland: `exec_cmd` and `eval` of Lua (HLW content/configuring/core/dispatchers.md:60; HLW …/using-hyprctl.md:17-21).
   - niri: `Spawn` and `SpawnSh` (NIRI niri-ipc/src/lib.rs:206-212).
   - sway: `exec` (SWAY sway/sway.5.scd:707).
   
   Hyprland reads `SO_PEERCRED` only to prompt before a plugin load (HL src/debug/HyprCtl.cpp:2247-2253; src/plugins/PluginSystem.cpp:17-45). Its own wiki says it cannot block IPC access and defers to the application sandbox (HLW …/permissions.md:10-11). Sway 0.15 had per-executable IPC policies and removed them in 2018 (SWAY015 sway/sway-security.7.txt:164-200; sway commit 7a964651).
7. **All three hide privileged Wayland globals from sandboxed clients, the virtual keyboard and pointer included.** This is done through wp-security-context (SWAY sway/server.c:98-151; NIRI src/niri.rs:2254-2343; HL src/Compositor.cpp:262-267). Skarn already does the same for capture (SK src/capture/policy.rs:96-107).
8. **Flatpak apps cannot see a socket in `$XDG_RUNTIME_DIR` by default.** Flatpak builds a fresh 0700 `/run/user/$UID` for each app (FP common/flatpak-run.c:2450-2456, 3830-3842), and even `--filesystem=host` leaves out `/run` and `/tmp` (FP doc/flatpak-metadata.xml:373-427). Only an explicit `xdg-run/<path>` grant exposes it (FP doc/flatpak-metadata.xml:562-570). A peer check using `SO_PEERCRED` or `SO_PEERPIDFD` plus `/proc/<pid>/root/.flatpak-info` is the defence-in-depth layer; this is exactly how xdg-desktop-portal identifies Flatpak callers (XDP shared/xdp-app-info-flatpak.c:626-681).

**Icons**
9. **No compositor IPC returns icons, so every consumer re-implements the app_id-to-`.desktop` heuristics.** Examples: WB src/AAppIconLabel.cpp:60-136; WB src/util/icon_loader.cpp:34-200; SWR swayr/src/util.rs:160-225; NSW src/niriswitcher/_wm.py:146-165; E4 services/AppSearch.qml:15-140; QS src/core/desktopentry.cpp:447-464; HSH crates/windows-lib/src/icon.rs:8-73, which even falls back to `/proc/<pid>/cmdline`. Skarn already has a stronger resolver (SK src/decor/icons.rs:412-466) and an xdg-toplevel-icon implementation. Its IPC should return icon name, desktop id, desktop file, resolved path, and pixels on request (§3.3).

---

## 2. Part 1: IPC consumers and exactly what they use

### 2.1 Waybar 0.15.0

| Module | Transport | Requests | Events subscribed | Fields read | Actions sent | Cite |
|---|---|---|---|---|---|---|
| hyprland/workspaces | HL `.socket.sock` (`j/…`) + `.socket2.sock` | `activeworkspace`, `monitors`, `workspaces`, `clients`, `workspacerules` | `workspacev2`, `activespecial`, `createworkspacev2`, `destroyworkspacev2`, `focusedmonv2`, `moveworkspacev2`, `renameworkspace`, `openwindow`, `closewindow`, `movewindowv2`, `urgent`, `configreloaded`; `windowtitlev2` and `activewindowv2` when the format needs them | ws: `id,name,monitor,windows`; monitor: `name`, `activeWorkspace.id`, `specialWorkspace.name`; rule: `workspaceString`/`defaultName`, `persistent`, `monitor`; client: `address,class,title,workspace` | `dispatch workspace N` / `name:X`, `focusworkspaceoncurrentmonitor`, `togglespecialworkspace` | WB src/modules/hyprland/workspaces.cpp:43,165,189-190,287,330-356,804-827; workspace.cpp:74-87; windowcreationpayload.cpp |
| hyprland/window | same | `activeworkspace`, `monitors`, `workspaces`, `clients` (full re-query on any event) | `activewindow`, `closewindow`, `movewindow`, `changefloatingmode`, `fullscreen` | ws: `id,windows,lastwindow,lastwindowtitle`; client: `address,floating,monitor,class,initialClass,title,initialTitle,fullscreen,grouped,workspace.id,mapped,swallowing,hidden` | none | WB src/modules/hyprland/window.cpp:27-31,113-230 |
| hyprland/windowcount | same | `activeworkspace`, `monitors`, `workspaces` | `fullscreen`, `workspace`, `focusedmon`, `openwindow`, `closewindow`, `movewindow` | `id,windows,hasfullscreen,activeWorkspace` | none | WB …/hyprland/windowcount.cpp:25-30,69-93 |
| hyprland/submap | socket2 | none | `submap` | payload | none | WB …/hyprland/submap.cpp:22,74 |
| hyprland/language | both | `devices` (plain text, parses `keymap:`) | `activelayout` | keyboard name, layout | none | WB …/hyprland/language.cpp:21,93-101 |
| niri/* (shared backend) | `$NIRI_SOCKET`, one `"EventStream"` connection; state rebuilt from events only | `EventStream` | `WorkspacesChanged`, `WorkspaceActivated`, `WorkspaceActiveWindowChanged`, `WorkspaceUrgencyChanged`, `KeyboardLayoutsChanged`, `KeyboardLayoutSwitched`, `WindowsChanged`, `WindowOpenedOrChanged`, `WindowClosed`, `WindowFocusChanged` | ws: `id,idx,name,output,is_active,is_focused,is_urgent,active_window_id`; win: `id,title,app_id,workspace_id,is_focused`; layouts: `names,current_idx` | `{"Action":{"FocusWorkspace":{"reference":{"Id":N}}}}` | WB src/modules/niri/backend.cpp:74-80,109-203; workspaces.cpp:20-23,41-103,155-162; window.cpp:16-19,35-78; language.cpp:17-18 |
| sway/workspaces | i3/sway IPC | `GET_TREE`, `RUN_COMMAND` | `workspace`, `window` | `type,name,num,output,focused,nodes,floating_nodes,app_id,window_properties.class,target_output` | `workspace …`, `mouse_warping none/container` around the switch | WB src/modules/sway/workspaces.cpp:72-76,367-372,459-467 |
| sway/window | same | `GET_TREE` | `window`, `workspace` | `id,name,app_id,window_properties.{class,instance},shell,marks,layout,focused,output` | none | WB …/sway/window.cpp:21,311 |
| sway/mode, scratchpad, language, bar | same | `GET_BAR_CONFIG`, `GET_INPUTS`, `GET_WORKSPACES`, `GET_TREE` | `mode`, `window`, `input`, `workspace`, `binding`, `bar_state_update`, `barconfig_update` | `change,pango_markup,input,…` | none | WB …/sway/mode.cpp:9; scratchpad.cpp:17,54; language.cpp:33-36; bar.cpp:17-50 |
| wlr/taskbar | wlr-foreign-toplevel-management (Wayland, not IPC) | none | title, app_id, output enter/leave, state, parent, closed | none | activate, close, (un)minimize, (un)fullscreen | WB src/modules/wlr/taskbar.cpp:32-79,525-545 |
| ext/workspaces | ext-workspace-v1 (Wayland) | none | protocol events | none | protocol requests | WB src/modules/ext/workspace_manager.cpp |

### 2.2 Toolkits and libraries

| Consumer | Transport | Requests | Events | Fields / API exposed to configs | Actions | Cite |
|---|---|---|---|---|---|---|
| Quickshell `Quickshell.Hyprland` | HL socket1 + socket2 | `j/status` (reads `configProvider` to detect a Lua config), `j/monitors`, `j/workspaces`, `j/clients`, `dispatch …` | `configreloaded`, `monitoraddedv2`, `monitorremoved`, `createworkspacev2`, `destroyworkspacev2`, `focusedmon`, `workspacev2`, `moveworkspacev2`, `renameworkspace`, `fullscreen`, `openwindow`, `closewindow`, `movewindowv2`, `windowtitlev2`, `activewindowv2`, `urgent`; all events also forwarded raw as `rawEvent` | monitor: `id,name,description,x,y,width,height,scale,activeWorkspace,focused`; workspace: `id,name,monitor,monitorID,hasfullscreen`; toplevel: `address,title,workspace,activated,urgent`; plus the whole JSON as `lastIpcObject`; `wayland` handle through hyprland-toplevel-mapping-v1 | `Hyprland.dispatch(string)`, `refreshMonitors/Workspaces/Toplevels()` | QS src/wayland/hyprland/ipc/connection.cpp:41-65,77-92,202-208,274-570,617,705,801; monitor.cpp:30-43; workspace.cpp:46-60; hyprland_toplevel.cpp:69-80; hyprland_toplevel.hpp:28-49 |
| Quickshell with niri | no built-in module; configs open `$NIRI_SOCKET` themselves | see DMS and noctalia below | | | | DMS quickshell/Services/NiriService.qml:16,258 |
| Quickshell window thumbnails | Wayland: `ScreencopyView` of a `Toplevel` needs wlr-foreign-toplevel-management + hyprland-toplevel-export-v1; outputs use ext-image-copy-capture or wlr-screencopy | | | | | QS src/wayland/screencopy/manager.cpp:25-53 |
| AstalHyprland (AGS v2, HyprPanel) | HL sockets | `j/monitors`, `j/workspaces`, `j/clients`, `j/activeworkspace`, `j/activewindow`, `j/binds`, `cursorpos` | `workspacev2`, `focusedmon`, `fullscreen`, `monitorremoved`, `monitoraddedv2`, `createworkspacev2`, `destroyworkspacev2`, `moveworkspacev2`, `renameworkspace`, `activespecial`, `activelayout`, `activewindowv2`, `openwindow`, `closewindow`, `movewindowv2`, `submap`, `changefloatingmode`, `urgent`, `minimize`, `windowtitlev2`, group events, `configreloaded` | client: `address,mapped,hidden,x,y,width,height,workspace,floating,monitor,class,title,initial_class,initial_title,pid,xwayland,pinned,fullscreen,fullscreen_client,swallowing,focus_history_id`; workspace: `id,name,monitor,has_fullscreen,last_client`; monitor: `id,name,description,make,model,serial,width,height,refresh_rate,x,y,active_workspace,special_workspace,reserved_{top,bottom,left,right},scale,transform,focused,dpms_status,vrr,actively_tearing,disabled,current_format,available_modes`; hyprland: `focused_{workspace,monitor,client}`, `binds`, `cursor_position` | `dispatch(d,args)`, `move_cursor(x,y)` → `movecursor`; client `kill()` (closewindow), `focus()`, `move_to(ws)` (movetoworkspacesilent), `toggle_floating()`; workspace `focus()`, `move_to(mon)`; monitor `focus()` | AST lib/hyprland/src/client.vala:6-29,58-75; workspace.vala:7-12,49-56; monitor.vala:4-29,69; hyprland.vala:77-123,170-212,214,317-451 |
| AstalNiri | niri socket | EventStream + many `msg` actions | `workspaces_changed`, `workspace_activated`, `workspace_active_window_changed`, `windows_changed`, `window_opened_or_changed`, `window_closed`, `window_focus_changed`, `window_urgency_changed`, `cast_started`, `casts_changed`, `cast_stopped`, `workspace_urgency_changed`, `overview_opened_or_closed`, `keyboard_layouts_changed`, `keyboard_layout_switched` | window: `id,title,app_id,workspace_id,is_urgent,is_focused,is_floating,layout`; workspace: `id,name,output,is_urgent,is_active,is_focused`; output: `name,make,model,serial,physical_size,modes,vrr_supported,vrr_enabled,logical`; `focused_{workspace,window,output}`, `overview` | wrappers for about 60 actions (`focus_window(id)`, `close_window(id)`, `center_window`, `focus_workspace_by_{id,index,name}`, `focus_monitor`, `do_screen_transition`, `fullscreen_window`, …) | ASTN lib/niri/window.vala:3-16; workspace.vala:8-16; output.vala:3-16; niri.vala:20-25,42-73; msg.vala:139-409 |
| AstalWorkspace | ext-workspace-v1 (Wayland) | | | compositor-neutral | | AST lib/workspace/protocols/ext-workspace-v1.xml, src/*.vala |
| ironbar | Hyprland / niri / sway clients behind one trait | niri: `EventStream`, `Action` | niri: `WorkspacesChanged`, `WorkspaceActivated`, `WorkspaceUrgencyChanged` | normalized `Workspace {id,index,name,monitor,visibility{visible,focused}}`; updates `Init/Add/Remove/Move/Focus{old,new}/Rename/Urgent` | `focus(id)`, next keyboard layout | IRB src/clients/compositor/mod.rs:144-155,193-222,234-260 |
| eww | no compositor module; scripts via `deflisten` | depends on script | | | | EWW docs/src/configuration.md:216-219 |
| hyprland-workspaces (eww helper) | hyprland-rs | `Monitors::get` (three times per event), `Workspaces::get`, `Workspace::get_active` | about 16 event handlers (window/workspace/monitor/layer/urgent/fullscreen) | prints JSON `{name, workspaces:[{name,id,active,on_screen,class}]}` on every change | none | HWS src/main.rs:27-38,51-70; README |
| HyprPanel | AstalHyprland | adds `cursorpos` (wallpaper transition origin), `keyword windowrulev2 float,…` (runtime rules), `j/workspacerules`, `j/devices` | | | | HPN src/services/wallpaper/index.ts:98-110; src/core/behaviors/hyprlandRules.ts:6-17 |

### 2.3 Quickshell-era shell configurations

| Shell | Compositors | Requests / commands | Events | Fields relied on | Actions | Notable patterns | Cite |
|---|---|---|---|---|---|---|---|
| end-4 "ii" | Hyprland | `hyprctl clients/monitors/layers/workspaces/activeworkspace -j`, `binds -j` (keybind cheat sheet), `cursorpos` | any raw event triggers `updateAll()` except `openlayer`, `closelayer`, `screencast` | client `at`(×18), `workspace`, `size`, `class`, `address`, `title`, `monitor`, `xwayland`, `fullscreen`, `floating`, `pid` | `hl.dsp.focus({workspace})` incl. relative `r±1`, `focus({window="address:…"})`, `window.close/move{workspace,follow}/move{x,y}/pin`, `workspace.toggle_special`, `global(…)`, runtime `hl.config({cursor={no_warps}})`, `cursor.move` save/restore workaround | window thumbnails joined through `toplevel.HyprlandToplevel.address` | E4 services/HyprlandData.qml:39-45,85-93,98-158; services/HyprlandKeybinds.qml:33; modules/ii/overview/OverviewWidget.qml:145,269-290; modules/ii/bar/Workspaces.qml:57-76; modules/waffle/taskView/TaskViewWindow.qml:19-24,65-146; modules/ii/sidebarLeft/SidebarLeft.qml:25-47 |
| caelestia | Hyprland | QS module + its own C++ plugin: `[[BATCH]]` messages, `j/descriptions` (options), `j/devices`; `hyprctl cursorpos -j`, `switchxkblayout all N`, `getoption input:kb_layout`, `devices` | raw events → refresh the matching model | `lastIpcObject.{specialWorkspace.name/id, fullscreen, floating, class, windows, size, at, pinned, xwayland, pid, initialTitle, initialClass, mapped, tags}` | focus / toggle-special workspace (Lua and legacy syntax both), runtime `hl.bind`/`keyword bindlni` for Caps/Num Lock → `global` | area picker hit-tests window rects against `cursorpos`, ordering by `pinned > fullscreen > floating` because there is no z-order | CAE services/Hypr.qml:44-53,104-117,124-143; modules/windowinfo/Details.qml:58-127; modules/areapicker/Picker.qml:37-65,203-212; plugin/src/Caelestia/Services/hyprextras.cpp:42,77-85,116-151; modules/bar/popouts/kblayout/KbLayoutModel.qml:31,161,181 |
| DankMaterialShell | niri, Hyprland (sway, mango and others in core) | niri: `EventStream` + `Action`s; Hyprland: QS module, `hyprctl workspacerules/reload/setcursor` | niri: `WorkspacesChanged`, `WorkspaceActivated`, `WorkspaceActiveWindowChanged`, `WindowFocusChanged`, `WindowsChanged`, `WindowClosed`, `WindowOpenedOrChanged`, `WindowLayoutsChanged`, `OutputsChanged`, `OverviewOpenedOrClosed`, `ConfigLoaded`, `KeyboardLayouts*`, `WorkspaceUrgencyChanged`, `WindowUrgencyChanged`, `ScreenshotCaptured`, `CastsChanged`/`CastStartedOrChanged`/`CastStopped` (privacy indicator) | niri: `workspace_id`, `title`, `output`, `is_focused`, `name`, `modes`, `logical.{x,y,scale,transform}`, `current_mode`, `layout`, `app_id`, `active_window_id`, `vrr_enabled`, `is_urgent`, `is_active`, `idx` | niri: `FocusWorkspace`, `FocusWindow`, `FocusMonitor`, `FocusColumn*`, `MoveWorkspaceToIndex`, `SetWorkspaceName`/`Unset…`, `ToggleOverview`/`CloseOverview`, `Screenshot`/`ScreenshotScreen`/`ScreenshotWindow`, `PowerOn/OffMonitors`, `DoScreenTransition`, `SwitchLayout`, `Quit`; Hyprland: focuswindow, closewindow, move to workspace, focusmonitor, rename, dpms, exit | bindable actions include `movecursor`, `movecursortocorner`, `sendshortcut`, `sendkeystate` | DMS quickshell/Services/NiriService.qml:16,258,383-437,753-770,795-950,1635; Services/HyprlandService.qml:60-66,320,577-697; Common/KeybindActions.js:382-383,463-464,713-734 |
| noctalia (v5 native) | niri, Hyprland, sway, mango, KDE, dwl, labwc, ext-workspace | niri: `EventStream`, `Action`; Hyprland: `j/status`, `j/monitors`, `j/workspaces`, `j/clients`, `j/devices`, `j/workspacerules` | niri: `WorkspacesChanged`, `WindowsChanged`, `Overview*`, `WindowOpenedOrChanged`, `WindowLayoutsChanged`, `WindowClosed`, `WindowFocusChanged`, `WorkspaceActivated`, `KeyboardLayout*`; Hyprland: `workspacev2`, `createworkspacev2`, `destroyworkspacev2`, `focusedmonv2`, `moveworkspacev2`, `renameworkspace`, `openwindow`, `closewindow`, `movewindowv2`, `activewindowv2`, `urgent`, `activelayout`, `configreloaded` | backend interface: `Workspace{id,name,coordinates,index,active,urgent,occupied}`, `WorkspaceWindow{windowId,workspaceKey,appId,title,x,y,outputName}`, keyboard `{names,currentIndex}`, `focusedWindowId`, overview state | niri `FocusWindow`, `CloseWindow`, `PowerOn/OffMonitors`, `SwitchLayout Next`; Hyprland `focuswindow` **plus** `alterzorder top` (focus does not raise), `movetoworkspacesilent mon:` | `hasExactWindowIdentity()` is true only when ext-foreign-toplevel identifiers equal IPC ids (niri yes) | NOC src/compositors/workspace_backend.h:16-43,147-158; niri/niri_workspace_backend.h:44; niri/niri_workspace_backend.cpp:302-330,349-374; niri/niri_output_backend.cpp:51,87,119; niri/niri_keyboard_backend.cpp:63,91; hyprland/hyprland_workspace_backend.cpp:205-220,358; hyprland/hyprland_runtime.cpp:234; compositor_platform.cpp:919-958 |

### 2.4 Window switchers and overviews

| Tool | Transport | Requests | Events | Fields | Actions | Cite |
|---|---|---|---|---|---|---|
| hyprshell | hyprland-rs | `Clients::get`, `Workspaces::get`, `Monitors::get`, `Client/Workspace/Monitor::get_active`, `Binds::get`, `Version::get`, `Keyword::get/set` | workspace, active-window, active-monitor, monitor add/remove, fullscreen, config-reloaded | client `at,size,class,workspace.id,monitor,focus_history_id,title,floating,pid,address` (sorted MRU by `focus_history_id`) | `FocusWindow(address)` + `BringActiveToTop`, `CloseWindow`, workspace, runtime bind/unbind with `Release` flags (switcher on modifier release), layer rules, temporarily setting `input:follow_mouse` | HSH crates/exec-lib/src/collect.rs:97-117; windows-lib/src/sort.rs:110-114; exec-lib/src/switch.rs:26-31,88-94; kill.rs:40; binds.rs:50-107; util.rs:50-80 |
| niriswitcher | niri | EventStream; one-shot `Action`s | `WorkspacesChanged`, `WindowsChanged`, `WindowClosed`, `WindowOpenedOrChanged`, `WindowFocusChanged`, `WorkspaceActivated`, `WorkspaceUrgencyChanged`, `WindowUrgencyChanged` | window `id,app_id,workspace_id,title` (tracks its own `last_focus_time`); ws `id,idx,name,output,is_active,is_focused` | `FocusWindow`, `CenterWindow`, `CloseWindow` | NSW src/niriswitcher/_wm.py:43-93,113-145,183-190,227,287-325 |
| swayr | sway IPC | `GET_TREE` | window/workspace | `app_id`/`window_properties.class`, `name`, `pid`, `rect` | `[con_id=…] focus` and others | SWR swayr/src/tree.rs:312-331 |
| end-4 overview / task view | see §2.3 | | | `at/size`, relative placement, xwayland badge | focus, close, pin, move to workspace or position | E4 modules/ii/overview/*.qml |

### 2.5 Screenshot, recording and colour pickers

| Tool | What it asks the compositor | Capture path | Cite |
|---|---|---|---|
| Hyprshot | `monitors -j` (`x,y,width,height,transform,scale,name,activeWorkspace.id`; computes the logical size with transform arithmetic), `activeworkspace -j` (`id`), `clients -j` (`at,size,title,workspace.id` of windows on visible workspaces, fed to `slurp -r`), `activewindow -j` (`at,size`) | grim `-g`, slurp, hyprpicker `-r -z` to freeze | HSHOT hyprshot:75-79,114-127,136-145,179-216 |
| grimblast | `activewindow -j` (`class`, `stableId`), `monitors -j` (`focused`, `name`, `activeWorkspace`, `specialWorkspace.name`), `workspaces -j` (`hasfullscreen`, `id`), `clients -j` (`workspace.id`, `fullscreen`, `at`, `size`, `stableId`), `eval hl.layer_rule(… no_anim)` for slurp | `grim -T <stableId>` (ext-foreign-toplevel identifier) or `-o` or `-g` | GB grimblast/grimblast:125,156,196-199,212,224-244; GRIM doc/grim.1.scd:59-60 |
| grimshot (sway) | `get_tree`: focused node `rect,app_id`; visible nodes with `pid`; `get_outputs` `focused,name` | grim + slurp | SC grimshot/grimshot:207-232 |
| caelestia area picker | `cursorpos -j`, client `at/size` + `pinned/fullscreen/floating` ordering | Quickshell `ScreencopyView` (Wayland capture) | CAE modules/areapicker/Picker.qml:37-65,203-230 |
| DMS screenshot (Go) | Hyprland: `activewindow` `at,size`, `monitors` `name,x,y,width,height,scale,focused`; niri: `workspaces` (`is_focused`→`output`), `ScreenshotWindow{id,write_to_disk,show_pointer,path}` + a second connection waiting for `ScreenshotCaptured{path}`, because niri replies before writing and always copies to the clipboard | its own Wayland capture, or niri's action | DMS core/internal/screenshot/compositor.go:102-190,348-365; niri_window.go:18-130 |
| hyprpicker | **no IPC**: layer-shell + ext-image-copy-capture + ext-image-capture-source + ext-foreign-toplevel-list + cursor-shape | Wayland | HPK CMakeLists.txt:107-115 |
| grimpicker (sway-contrib) | none (`slurp -p` then `grim -g - -t ppm`) | Wayland via grim | SC grimpicker/grimpicker:81-83 |
| OBS (linux-pipewire) | none: `org.freedesktop.portal.ScreenCast` (SelectSources, OpenPipeWireRemote, AvailableCursorModes, restore token) | portal + PipeWire | OBS plugins/linux-pipewire/screencast-portal.c:73,104-117,206 |
| wlrobs / grim / wl-screenrec | Wayland capture protocols (Skarn allows them under `clients = "unsandboxed"`) | Wayland | SK src/capture/policy.rs:20-24 (wlrobs source itself not independently checked) |

### 2.6 Automation, rules and workspace-per-monitor scripts

| Tool | Uses | Cite |
|---|---|---|
| hyprland-autoname-workspaces | handlers for window opened/closed/moved, active window, workspace added/moved/changed/deleted, fullscreen, title; `Clients::get`, `Client::get_active`; action `RenameWorkspace(id, name)` | HAW src/renamer/mod.rs:217-229,307 |
| hyprsome (per-monitor workspaces) | `Monitors::get` (`id,focused,x,y`), `Clients::get`, `Client::get_active`; `workspace`, `movetoworkspace[silent]`, `FocusMonitor`, `MoveFocus` | HSOME src/hyprland_ipc/monitor.rs:18-40; workspace.rs:2-5 |
| hyprnome | `Monitors::get`, `Workspaces::get` (`id`, `monitor`), `Workspace::get_active`, `Client::get_active`; change or move to workspace | HNOME src/hyprland.rs:9-47 |
| sway-contrib `autoname-workspaces.py` | `window` events, `get_tree` (`app_id`, `window_class`), `rename workspace` | SC autoname-workspaces.py:50,120 |
| `inactive-windows-transparency.py` | `window` events, per-window `opacity` command | SC inactive-windows-transparency.py:29-40,90 |
| `layout-per-window.py` | `window` events, `get_inputs`, `input <id> xkb_switch_layout N` | SC layout-per-window.py:30-37,76 |
| `firefox-focus-monitor.py` | `window::focus`/`window::title`; runtime `bindsym …` / `unbindsym` to steal Escape from one window | SC firefox-focus-monitor.py:1-14,42-44,97-100 |
| `switch-top-level.py` | `binding` events, `get_tree`, `[con_id=…] focus` | SC switch-top-level.py:40,89 |
| `swaystack.py` | `get_workspaces`, `rename workspace`, `workspace N` | SC swaystack.py:29-50 |
| HyprPanel | runtime window rules (`keyword windowrulev2 float, title:…`) | HPN src/core/behaviors/hyprlandRules.ts:6-17 |

### 2.7 Input tools and IPC input features

| Tool / feature | Mechanism | What it needs | Cite |
|---|---|---|---|
| ydotool | **uinput** via the `ydotoold` daemon; socket `$XDG_RUNTIME_DIR/.ydotool_socket`, default mode `0600`; "absolute" mouse move is emulated as `REL -INT32_MAX` then a relative move | `/dev/uinput` access | YDO Daemon/ydotoold.c:73-74,176-179,265; Client/tool_mousemove.c:154-157; manpage/ydotool.1.scd:71-79 |
| dotool | **uinput** directly; udev rule gives group `input` write access | `input` group | DOT README.md:4; 80-dotool.rules:1-2; dotool.go:9,21 |
| wtype | **virtual-keyboard-unstable-v1** (uploads its own keymap) | compositor global | WTY main.c:67-68,109 |
| wlrctl | virtual-keyboard + **wlr-virtual-pointer** + wlr-foreign-toplevel-management + wlr-output-management; commands `keyboard type`, `pointer click/move/scroll`, `toplevel focus/close/minimize/…/find/waitfor` | compositor globals | WLRCTL protocol/*.xml; wlrctl.1.scd:21-88 |
| wayvnc | virtual-keyboard + wlr-virtual-pointer + **ext-transient-seat-v1** + capture protocols | compositor globals | WVNC protocols/*.xml; src/main.c:38,399,435; README.md:7-11 |
| lan-mouse | emulation backends tried in order: wlroots (virtual pointer and keyboard) → **libei** (RemoteDesktop portal `ConnectToEIS`, persisted restore token) → xdg-desktop-portal `Notify*` → X11 | protocols or portal | LM input-emulation/src/lib.rs:102-126; wlroots.rs:17-22; libei.rs:87-116; xdg_desktop_portal.rs:30-40 |
| Xwayland XTEST | forwards X11 XTEST (xdotool and similar) to **EIS** via `LIBEI_SOCKET` or the portal (`-enable-ei-portal`) | EIS | XWL hw/xwayland/man/Xwayland.man:59-66; hw/xwayland/xwayland-xtest.c:242,318; EI src/libei-socket.c:78 |
| fcitx5 (input-method-v2 frontend) | uses **zwp_virtual_keyboard_manager_v1** to forward keys | compositor global | FCX src/frontend/waylandim/waylandimserverv2.cpp:40,54-79 |
| kdotool | KWin scripting over D-Bus (`org.kde.kwin.Scripting.loadScript`); window control only | D-Bus | KDOT src/lib.rs:147-148 |
| Hyprland `send_shortcut` / `send_key_state` | IPC dispatcher; temporarily moves `wl_keyboard` focus to the target surface, sends mods + key directly (no virtual device, bypasses binds), restores focus; X11 windows need special handling | IPC | HL src/config/shared/actions/ConfigActions.cpp:1530-1618; HLW content/configuring/core/dispatchers.md:77-78 |
| Hyprland `cursor.move` / `move_to_corner`, `hyprctl cursorpos` | IPC; `cursorpos` returns `{x,y}` in global layout coordinates, with **no permission check** | IPC | HL src/debug/HyprCtl.cpp:1291-1304,2014; HLW …/dispatchers.md:165; HLW …/using-hyprctl.md:254 |
| sway `seat <s> cursor move|set x y`, `cursor press|release <button>` | IPC command (no key typing, no position query; `GET_SEATS` has no cursor position) | IPC | SWAY sway/sway-input.5.scd:241-252; sway/sway-ipc.7.scd:1338-1370 |
| niri | **no** cursor query and **no** input injection over IPC; only `PickWindow` and `PickColor` interactive requests | none | NIRI niri-ipc/src/lib.rs:80-122 |

### 2.8 Combined requirements for Skarn's IPC

The priority column is my assessment from how many independent consumers use the feature.

**Window object**

| Field | Hyprland / niri / sway name | Consumers | Priority |
|---|---|---|---|
| `id` (opaque u64, never reused) | `address` (a raw heap pointer! HL src/debug/HyprCtl.cpp:389,425) / `id` / con `id` | all bars, switchers, overviews | Must |
| `foreign_toplevel_identifier` | `stableId` / `id` decimal | grimblast `grim -T`, noctalia exact identity, Quickshell/end-4 thumbnails | Must |
| `app_id` (current) | `class` / `app_id` / `app_id` or `window_properties.class` | WB, NSW, SWR, NOC, CAE, HSHOT (title), grimshot | Must |
| `initial_app_id`, `initial_title` | `initialClass`, `initialTitle` | WB window (icon fallback), CAE | Should |
| `title` | all | all | Must |
| `pid` | `pid` / `pid` / `pid` | CAE, HSH (icon via cmdline), grimshot (`select(.pid?)`), AstalH | Must |
| `xwayland` (+ X11 `class`, `instance`) | `xwayland` / none / `shell` | CAE, E4, AstalH, WB sway | Should |
| geometry `{x,y,width,height}` global logical, **frame** and **client** rects (Skarn draws a server-side titlebar) | `at`,`size` / `layout.*` / `rect` | HSHOT, GB, grimshot, CAE, DMS, E4, HSH, AstalH, NOC | Must |
| `workspace_id` | `workspace{id,name}` / `workspace_id` | nearly all | Must |
| `output` | `monitor` / none / `output` | WB, QS, HSH, E4 | Must |
| `floating` | `floating` / `is_floating` | WB (solo), CAE, HSH, AstalH/N | Should (always true in Skarn, but keep for compatibility) |
| `fullscreen`, `maximized`, `minimized` | `fullscreen`,`fullscreenClient` / none | WB, GB, CAE, AstalH; minimize: AstalH `minimize` | Must |
| `focused`, `urgent` | via events / `is_focused`,`is_urgent` | WB niri, QS, AstalN, NSW, DMS | Must |
| `focus_timestamp` / MRU rank | `focusHistoryID` / `focus_timestamp` | HSH (sort), NSW (reimplements), AstalH | Must (Skarn already has `cycle-window` LRU) |
| `stacking_index` / z-order | none (CAE guesses) | CAE picker, NOC `alterzorder` | Should, since a floating compositor needs it for hit-testing |
| `pinned` / sticky | `pinned` | CAE, E4 | Nice |
| `mapped`, `visible` | `mapped`,`hidden`,`visible` | WB window, CAE, grimshot `.visible` | Should |
| `tags` | `tags` | CAE ignore filter | Nice |
| `icon` object (§4.3) | none anywhere | every consumer re-derives it | Must |
| `sandbox {engine, app_id}` | none | useful for icon and desktop mapping and privacy UIs | Should (Skarn has it: SK src/client.rs:68-69) |

**Workspace object**

`id` (stable), `index` on its output, `name`, `output`, `active` (shown on its output), `focused`, `urgent`, `active_window_id`, `window_count`, `has_fullscreen`, `persistent`.

- WB src/modules/niri/workspaces.cpp:41-103
- WB src/modules/hyprland/workspaces.cpp:287
- QS src/wayland/hyprland/ipc/workspace.cpp:46-60
- AST lib/hyprland/src/workspace.vala:7-12
- ASTN lib/niri/workspace.vala:8-16
- IRB src/clients/compositor/mod.rs:144-155
- NOC src/compositors/workspace_backend.h:16-24
- GB grimblast/grimblast:233

**Output object**

`name`, `description`, `make`, `model`, `serial`, logical `x,y,width,height`, physical mode `w,h,refresh`, `scale`, `transform`, `focused`, `active_workspace_id`, `power`/dpms, `vrr`, available modes, reserved areas (exclusive zones). HDR state is Skarn-specific.

- QS src/wayland/hyprland/ipc/monitor.cpp:30-43
- AST lib/hyprland/src/monitor.vala:4-29
- ASTN lib/niri/output.vala:3-16
- HSHOT hyprshot:75-79,183-195
- DMS core/internal/screenshot/compositor.go:125-190

**Other state**

- **Cursor:** `{x,y,output}`, plus window-under-cursor or window-at-point (HL `cursorpos`; CAE; HPN; E4; AstalH `cursor_position`).
- **Keyboard:** layout names, current index, per-device caps/num lock state, layout-switch action (WB language modules; CAE KbLayoutModel.qml; NOC keyboard backends; IRB).
- **Binds:** list of binds (E4 HyprlandKeybinds.qml:33; AstalH `binds`); runtime bind registration with a "triggered" event (HSH, CAE, SC firefox-focus-monitor); mode or submap events (WB submap and mode).
- **Layers:** list of layer-shell surfaces (E4 HyprlandData.qml:127; niri `Layers`).
- **Capture state:** events for capture/cast started and stopped, used as a privacy indicator (DMS NiriService.qml:431-437; HL `screencastv2` HLW content/ipc/_index.md:69-70).
- **Config:** reloaded event (WB, QS, CAE, DMS `ConfigLoaded`); options read (CAE `descriptions`).

**Actions**

- **Windows:** focus by id, with raise on by default and an optional pointer warp (NOC `focusWindowById(warpPointer)`); close; kill (SIGKILL); move to workspace (follow or silent); move/resize to a rect; center; toggle fullscreen, maximize and minimize; raise/lower z-order; pin.
- **Workspaces:** focus by id, index, name or relative ±1 (E4 Workspaces.qml:74-76); move to output; rename.
- **Outputs:** focus; power on/off; temporary configuration; screen transition (DMS).
- **Keyboard:** switch layout.
- **Cursor:** warp.
- **Keys:** send to a window (`send_shortcut` semantics); synthetic input (§3).
- **Capture:** screenshot of screen, window or area; pick window; pick colour.
- **Session:** spawn, reload, quit.
- **Batch:** several requests per round trip (CAE plugin/src/Caelestia/Services/hyprextras.cpp:77-85).

### 2.9 Design lessons from those consumers

| # | Lesson | Evidence |
|---|---|---|
| L1 | Send full state on subscribe, and events carrying whole objects (niri model). Never make clients re-query after an event. | niri docs/wiki/IPC.md:15-23 vs WB hyprland/workspaces.cpp:556-600, window.cpp:113-230; E4 HyprlandData.qml:85-93; AST hyprland.vala:214; HWS main.rs:51-70 |
| L2 | Opaque ids that are never reused, not pointers. | HL HyprCtl.cpp:389,425 (`rc<uintptr_t>(w.get())`) |
| L3 | Put the ext-foreign-toplevel identifier in the window object, or make it derivable from the id. | GB grimblast:198-199,244; NOC workspace_backend.h:147-151; NIRI mapped.rs:219-236; WP staging/ext-foreign-toplevel-list/…:193-215 |
| L4 | Typed, versioned schema with a compatibility promise; never change the request syntax. Hyprland's Lua switch forced every consumer to branch. | QS connection.cpp:77-88; CAE Hypr.qml:44-53; DMS HyprlandService.qml:590-697; HSH binds.rs:62-107; NOC hyprland_runtime.cpp:234; NIRI docs/wiki/IPC.md:62-75 |
| L5 | Reply only after an action has finished (screenshots especially); the clipboard must be optional. | DMS niri_window.go:18-22,59-95 |
| L6 | Focus should raise (a floating compositor) unless told not to. | NOC hyprland_workspace_backend.cpp:205-220 |
| L7 | Expose stacking order and a "window at point" query. | CAE Picker.qml:37-65 |
| L8 | Batching plus request ids on a persistent connection. | CAE hyprextras.cpp:77-85 |
| L9 | Asynchronous server; bounded per-subscriber queues. Hyprland's command socket is synchronous (a stalled client freezes it for up to 5 s), and both Hyprland and niri drop an event subscriber after 64 queued events. | HLW content/ipc/_index.md:21-23; HL HyprCtl.cpp:2231-2268, EventManager.cpp:169-175; NIRI src/ipc/server.rs:42,113-131 |
| L10 | A `watch <query>` CLI mode that prints the whole JSON on every change, for eww `deflisten`; helper binaries exist only because that mode is missing. | HWS README, main.rs:27-38; EWW configuration.md:216-219 |
| L11 | Give geometry in global logical coordinates plus each output's scale and transform, so scripts do not redo transform arithmetic. | HSHOT hyprshot:75-79,189 |
| L12 | Runtime keybind registration with IPC notification, plus a bind listing for cheat sheets. | HSH binds.rs:72-107; CAE Hypr.qml:112-117; SC firefox-focus-monitor.py:97-100; E4 HyprlandKeybinds.qml:33 |

---

## 3. Part 2: Input injection, privileged actions and the security model

### 3.1 How Hyprland, niri and sway protect their IPC

| | Hyprland 0.56.2 | niri 26.04 | sway 1.12 |
|---|---|---|---|
| Socket | `$XDG_RUNTIME_DIR/hypr/<HIS>/.socket.sock` and `.socket2.sock`; instance directory `mkdir(…, S_IRWXU)` (HL src/Compositor.cpp:192,211,224; src/debug/HyprCtl.cpp:2331; src/managers/EventManager.cpp:21) | `$XDG_RUNTIME_DIR/niri.<wayland-display>.<pid>.sock` directly in the runtime dir; **falls back to `env::temp_dir()`** (NIRI src/ipc/server.rs:79-86,147-153) | `$XDG_RUNTIME_DIR/sway-ipc.<uid>.<pid>.sock`; **falls back to `/tmp`** (SWAY sway/ipc-server.c:125-145) |
| Peer check | `SO_PEERCRED` pid recorded only to prompt on `plugin load` (HL HyprCtl.cpp:2247-2253; src/plugins/PluginSystem.cpp:17-45; binary via `/proc/<pid>/exe`, src/helpers/MiscFunctions.cpp:765) | none (`accept`, then serve; server.rs:88-96) | none (ipc-server.c:147-160) |
| Command execution over IPC | `exec_cmd`, `exec_raw`, `eval` (Lua), `kill`, `signal` (HLW …/dispatchers.md:60,108,121; using-hyprctl.md:17-21) | `Spawn`, `SpawnSh` (niri-ipc/src/lib.rs:206-212) | `exec` via `RUN_COMMAND` (sway.5.scd:707; sway-ipc.7.scd:88) |
| Synthetic input over IPC | `send_shortcut`, `send_key_state`, `cursor.move`, `move_to_corner`; `cursorpos` read (all ungated) | none | `seat cursor move/set/press/release` |
| Screenshots over IPC | none (grim via Wayland) | `Screenshot*` actions, `PickColor`, `PickWindow` | none |
| Slow or stuck clients | command socket synchronous, 5 s `poll` per connection; socket2 subscriber dropped after 64 queued events | async; subscriber dropped when its 64-event buffer is full | not checked |
| Sandboxed Wayland clients | privileged globals filtered for security-context clients (HL src/Compositor.cpp:262-267) | `client_is_unrestricted` filter on session-lock, security-context, input-method, **virtual keyboard**, **virtual pointer**, foreign-toplevel, ext-workspace, output-management, screencopy (NIRI src/niri.rs:2254-2343) | `is_privileged()` list includes `virtual_keyboard`, `virtual_pointer`, `transient_seat`, capture, data-control and layer-shell; a TODO to make it configurable (SWAY sway/server.c:98-151) |
| Wayland-side permissions | `hl.permission` for `screencopy` (ASK), `cursorpos` (ASK, **protocols only**), `plugin` (ASK), `keyboard` (ALLOW, covers virtual keyboards), `input-capture` (ASK); "Hyprland itself cannot enforce [IPC blocking]; consult the documentation for your application sandbox" (HLW …/permissions.md:10-11,53-80; HL src/protocols/ImageCopyCapture.cpp:308; src/managers/screenshare/CursorshareSession.cpp:116; src/managers/input/InputManager.cpp:1127-1133,1244-1251) | none | none |

**History (sway).** Sway 0.15 had `permit`/`reject` feature policies (`ipc`, `screenshot`, `keyboard`, …) keyed by executable path from `/proc/<pid>/exe`, and per-executable `ipc <exe> { command|tree|outputs|… enabled|disabled }` blocks. Its own man page conceded that "any program that can execute swaymsg could circumvent its own security policy by simply invoking swaymsg" (SWAY015 sway/sway-security.7.txt:14-15,61-124,164-200). The page was removed on 2018-05-11 ("We will need to overhaul this for 1.0", commit 7a964651) and never came back.

**Other desktops' precedents**

| Desktop | Mechanism | Cite |
|---|---|---|
| GNOME Shell | `Eval` works only in unsafe mode; `Screenshot` and other methods are limited to an allow-list of well-known D-Bus names (Settings, MediaKeys, the GNOME portal), otherwise `ACCESS_DENIED` | GS js/ui/shellDBus.js:28-32,72-75; js/ui/screenshot.js:2848-2851; js/misc/util.js:399-409 |
| KWin | `org.kde.KWin.ScreenShot2` restricted to apps whose `.desktop` declares `X-KDE-DBUS-Restricted-Interfaces`; the image is written to a **caller-supplied pipe fd**; the caller's pid is used to hide its own windows | KW src/plugins/screenshot/screenshotdbusinterface2.cpp:229-240,287-310; https://phabricator.kde.org/D29407; https://invent.kde.org/plasma/kwin/-/merge_requests/759 |
| COSMIC | the EIS sender socket (a socketpair) goes only to D-Bus callers owning `org.freedesktop.impl.portal.desktop.cosmic` or `com.system76.CosmicOSK` | CC src/dbus/ei.rs:11-14,26-62; src/libei.rs:1-60 |

### 3.2 Can sandboxed apps see a compositor socket?

- Flatpak creates `/run/user/$UID` inside the sandbox with `--perms 0700` and sets `XDG_RUNTIME_DIR` to it (FP common/flatpak-run.c:2420,2450-2456). It binds a per-app shared runtime dir over it (FP common/flatpak-run.c:3830-3842). The Wayland socket is passed separately, with a wp-security-context attached (FP common/flatpak-run-wayland.c:171-213). Skarn classifies those clients by that context (SK src/client.rs:20-35,206-226).
- `--filesystem=host` still leaves out `/run` and `/tmp` (FP doc/flatpak-metadata.xml:373-427). A host `$XDG_RUNTIME_DIR/skarn/…` socket becomes visible only through `--filesystem=xdg-run/<path>` (FP doc/flatpak-metadata.xml:562-570). The `/tmp` fallbacks of sway and niri are invisible too, since Flatpak's `/tmp` is private.
- **Identifying a sandboxed peer from the host side** (the xdg-desktop-portal method):
  - Open `/proc/<pid>/root` and look for `.flatpak-info`. A missing file means a host process. EACCES on a FUSE root is "not Flatpak"; any other error fails closed (XDP shared/xdp-app-info-flatpak.c:626-681).
  - Snap: `/proc/<pid>/cgroup` contains `/snap.` (XDP shared/xdp-app-info-snap.c:143-148,173).
  - The order is flatpak → snap → linyaps → host (XDP shared/xdp-app-info.c:326-366), and xdp works from a pidfd to avoid PID reuse (XDP shared/xdp-utils.c:180-260,872-890,948+).
- **Peer credentials:**
  - `SO_PEERCRED` returns the credentials in effect at `connect()`, with the pid translated into the reader's pid namespace (`cred_to_ucred`: `ucred->pid = pid_vnr(pid)`, Linux net/core/sock.c). Skarn therefore sees the host pid of a Flatpak'd peer.
  - `SO_PEERPIDFD` (value 77, Linux ≥ 6.5) returns a pidfd, so the `/proc` check cannot race with PID reuse (include/uapi/asm-generic/socket.h; LKML patch series linked in §0).
  - rustix 1.1.4 (in Skarn's Cargo.lock) has `socket_peercred` but no peer-pidfd helper, so a raw `getsockopt(fd, SOL_SOCKET, 77)` is needed.

### 3.3 Security trade-offs of offering input injection and screenshots on a user socket

1. **Same-uid, unsandboxed code already has most of this power.** Skarn's capture policy says the same thing: "an unsandboxed process can already read the user's files and ptrace its siblings" (SK src/capture/policy.rs:20-24). Such code can:
   - edit `config.toml` to add `{ spawn = … }` binds (SK config.example.toml:200-230);
   - capture the screen under the default `[capture] clients = "unsandboxed"`;
   - bind the virtual keyboard or pointer on sway, niri and Hyprland;
   - use uinput when the user is in the `input` group (DOT 80-dotool.rules:1-2).
   
   The IPC is equivalent to shell access in all three reference compositors (§3.1). The real boundary is therefore **sandboxed vs unsandboxed**, not "which binary". Per-executable ACLs are not a boundary, as sway 0.15's own man page admitted.
2. **What IPC injection adds on top of Wayland isolation.** It lets a script drive other applications' UI at once: clicking "Allow" in a browser prompt, typing into a terminal. It could also drive *Skarn's own* consent UI (the capture picker and portal dialogs). Skarn's design notes already flag this: "Skarn has no virtual-keyboard/virtual-pointer/EIS protocols today; if any is added later it must not be able to drive the modal (open question)" (SK docs/design/portal/02-compositor-ui-and-private-protocol.md:258-266). Injecting while the session is locked could also type into the lock screen.
3. **Keylogging.** No reference IPC streams raw key or pointer events. Only binds and "binding" events are exposed (WB sway/bar.cpp:36; SC switch-top-level.py:40). Input capture is a separate portal (XDP data/org.freedesktop.portal.InputCapture.xml:538). Skarn should never add a key or pointer event stream.
4. **Screenshots over IPC must not bypass the capture policy.** Hyprland's `cursorpos` permission covers only the Wayland path, while `hyprctl cursorpos` is ungated (HL src/debug/HyprCtl.cpp:1291; src/protocols/ImageCopyCapture.cpp:308). Skarn must not repeat that inconsistency: with `[capture] clients = "portal"`, IPC screenshots must be refused as well.
5. **Denial of service and stuck state.** Examples: a stalled reader (Hyprland freezes), unbounded event queues, very large `type` strings, and keys or buttons left pressed when a client dies (stuck modifiers). EIS devices, like any virtual device, need release-on-disconnect.
6. **Privacy of read-only data.** Titles hold URLs, subjects and file names. Skarn already hides ext-foreign-toplevel-list from sandboxed clients (SK src/capture/policy.rs:104-107), so the IPC's read-only queries must follow the same rule.

### 3.4 Standard Wayland mechanisms for synthetic input

| Mechanism | What it is | Who uses it | Smithay support | Cite |
|---|---|---|---|---|
| `zwp_virtual_keyboard_v1` | client uploads a keymap and sends keys and modifiers; "should present an error when an untrusted client requests a new keyboard" | wtype, wlrctl, wayvnc, lan-mouse (wlroots backend), fcitx5 IM-v2 frontend | **Smithay 0.7 has it**, with a per-client filter (`VirtualKeyboardManagerState::new(dh, filter)`) | WLR protocol/virtual-keyboard-unstable-v1.xml:90-111; SMI src/wayland/virtual_keyboard/mod.rs:96-108 |
| `zwlr_virtual_pointer_v1` (v2 adds an output mapping) | relative and absolute motion, buttons, axes | wlrctl, wayvnc, lan-mouse | **not in Smithay 0.7**; niri has its own 563-line implementation, GPL-3.0 and so compatible with GPL-3.0-or-later Skarn | WLRP unstable/wlr-virtual-pointer-unstable-v1.xml:25-60,140-148; NIRI src/protocols/virtual_pointer.rs |
| `ext_transient_seat_v1` | a temporary per-client seat for virtual devices | wayvnc | not in Smithay 0.7 | WVNC protocols/ext-transient-seat-v1.xml:26-34 |
| RemoteDesktop portal + **EIS** (libei) | portal asks consent, `ConnectToEIS` returns an fd, input then flows EI↔EIS; after connecting, the `Notify*` methods error out; `persist_mode` and `restore_token` supported | lan-mouse (libei), Xwayland XTEST, plus any portal client | **Smithay master** has `backend::libei` (default feature `backend_libei`, built on `reis`); **0.7.0 does not**. `reis` 0.7.1 (MIT) has a `calloop` feature and a demo server. cosmic-comp uses Smithay git `e3d461a` for it | XDP data/org.freedesktop.portal.RemoteDesktop.xml:41-65,466-512; EI README.md:1-12,110-150,240-253; SMIM Cargo.toml:92,105, src/backend/libei/mod.rs:1-37; REIS Cargo.toml:3,12,51; CC Cargo.toml:94-110,148-149 |
| uinput | kernel virtual device, below the compositor | ydotool, dotool | not applicable | YDO, DOT |

### 3.5 Recommendations for Skarn

**R1. Socket placement and peer admission**
- Socket at `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`, in a directory Skarn creates `0700`. Export `SKARN_SOCKET`.
- **Refuse to start the IPC** when `XDG_RUNTIME_DIR` is unset, not owned by the user, or not `0700` (Base Dir spec: "MUST be owned by the user … access mode MUST be 0700"). Do not copy the `/tmp` fallbacks of sway and niri.
- Admission on `accept`:
  1. `SO_PEERCRED` uid ≠ Skarn's euid → close.
  2. `SO_PEERPIDFD` (fallback: pid), then open `/proc/<pid>` and confirm the pidfd is still that process.
  3. `root/.flatpak-info` present → **Sandboxed**; `cgroup` contains `/snap.` → **Sandboxed**; any unexpected `/proc` error → **Sandboxed** (fail closed, mirroring XDP xdp-app-info-flatpak.c:626-681).
  4. Otherwise **Regular**.
  5. Record pid and `comm` for logs, as Skarn already does for Wayland clients (SK src/client.rs:154-199).
- **Sandboxed peers are refused entirely, read-only queries included**, consistent with `may_list_toplevels` (SK src/capture/policy.rs:104-107). An optional `[ipc] sandboxed-allow = ["<flatpak app id>", …]` could grant read-only access to a sandboxed bar, keyed by the app id in `.flatpak-info`.
- Document that users must not grant `xdg-run/skarn` to Flatpaks.

**R2. Capability classes, each with a config switch** (a pragmatic, flat version of sway 0.15's features, keyed by peer class rather than executable)

| Class | Requests | Default, Regular peer | Sandboxed | Proposed config | Notes |
|---|---|---|---|---|---|
| `read` | state queries, `event-stream`, `watch` | allow | deny | always on while `[ipc] enable = true` | same exposure as ext-foreign-toplevel-list |
| `window` | focus/raise, close, move/resize, minimize/maximize/fullscreen, workspace ops, output focus | allow | deny | `[ipc] allow` list | |
| `output` | power on/off, temporary config | allow | deny | | |
| `cursor` | cursor position, window at point | allow | deny | | Hyprland leaves it ungated too; low risk |
| `input` | warp, click, scroll, key, `type`, send-to-window | allow, with R3 rails | deny | `[ipc] input = true|false` | parity with Hyprland and sway, which the user expects |
| `capture` | screenshot (output, window, area), pick colour, pick window | **follows `[capture] clients`**: allow under `"unsandboxed"`, refuse (or route through the picker) under `"portal"` | deny | inherits | must not bypass SK src/capture/policy.rs:96-102 |
| `exec` | spawn, reload-config | allow | deny | | equivalent to the `{ spawn }` binds |
| `session` | quit, VT switch | allow | deny | | |

Keep a hardening profile available: `[ipc] allow = ["read","window","cursor"]`, `input = false`.

**R3. Rails for synthetic input** (IPC, virtual devices and EIS alike: route all three through one internal "synthetic device" path so there is a single policy point)
- **Never deliver synthetic input to Skarn's own modal UI** (capture picker, portal dialogs, any consent prompt) or to a locked session. While such a grab is active, input requests fail with a "busy" error. This closes the open question at SK docs/design/portal/02-…md:265.
- **Two modes:**
  - `send-keys --window <id>`: Hyprland `pass` semantics, delivered straight to that surface with no bind processing (HL ConfigActions.cpp:1530-1600).
  - `seat input`: goes through the normal input pipeline, including Skarn binds; optionally mark it synthetic and skip binds via `bind-synthetic = false`.
- **`type <text>` is paced by the compositor** using its own temporary keymap (the wtype approach, WTY main.c), with a size cap (for example 4 KiB). One type job per connection at a time.
- **Release everything the connection pressed** when it closes, times out, or its capability is revoked.
- **Token-bucket rate limit per connection** (for example 1000 synthetic events/s sustained, burst 200). Log the first event of each injection burst with peer `comm` and pid. Optionally show an indicator like the existing capture pill (SK config.example.toml:327-332).

**R4. Screenshots over IPC**
- Reply only when the image exists. Return it as an fd or on stdout (KWin's pipe-fd model, KW screenshotdbusinterface2.cpp:287-310), or as a path the caller chose.
- No forced clipboard (unlike niri, DMS niri_window.go:18-22).
- Option to hide the requester's own windows (KWin `pidToHide`).
- Emit a capture event, since DMS and Hyprland consumers build privacy indicators from these (DMS NiriService.qml:431-437).

**R5. Resource limits** (lesson L9)
- Fully non-blocking server; request size cap (for example 64 KiB) and JSON depth cap; a limit on connections per uid.
- Per-subscriber queue with **coalescing** (replace pending state events for the same object) before disconnecting. Hyprland and niri simply drop a subscriber at 64 events.

**R6. Should Skarn also implement the Wayland protocols and EIS?**
- **virtual-keyboard-unstable-v1: yes, soon.** It is cheap because Smithay 0.7 includes it with a filter. It unlocks wtype, wlrctl, wayvnc, lan-mouse and (with input-method-v2, also in Smithay 0.7) fcitx5. Filter: Regular clients and the portal only (never Sandboxed, Dialog or XWayland, same as sway, niri and Hyprland). Switch: `[input] virtual-devices = true`.
- **wlr-virtual-pointer-unstable-v1: yes**, a clean-room implementation (about 500 lines, from the protocol XML; niri's GPL code is reference only). Same filter.
- **libei / EIS: yes, as phase 2.** It is the standard behind the RemoteDesktop and InputCapture portals and Xwayland XTEST. Options: `reis` with its `calloop` feature on Smithay 0.7, or moving to Smithay git for `backend_libei`, as cosmic-comp did.
  - Hand EIS socketpairs **only to xdg-desktop-portal-skarn** over the existing private protocol, since the portal is already Skarn's trusted socketpair client (SK src/client.rs:9-11). Then add RemoteDesktop to the portal, which is currently out of scope (SK docs/design/portal/00-contract.md:198,2365).
  - Optionally offer a `LIBEI_SOCKET` for Xwayland XTEST behind a default-off switch, since any X11 client could use it.
- The IPC `input` class should be built on the same synthetic-device core, so all four paths share R3.

---

## 4. Part 3: Icons over IPC

### 4.1 How compositors, bars and switchers resolve icons today

| Implementation | Algorithm | Cite |
|---|---|---|
| Waybar `hyprland/window`, `niri/window` (AAppIconLabel) | for each data dir: recursive search for a file ending in `<app_id>.desktop` (exact, then lower-case), then the same for the alternative id (`initialClass`); read `Icon=`; otherwise the theme has `<id>`, `<id>-desktop`, the first word before a space or `-`; absolute `Icon=` loaded as a file | WB src/AAppIconLabel.cpp:60-136,153-172 |
| Waybar `wlr/taskbar` (IconLoader) | `<prefix>/{,applications/,applications/kde/,applications/org.kde.}<id>{,.desktop}`; `g_desktop_app_info_search` preferring `StartupWMClass == app_id`; lower-case; last reverse-DNS segment; notes "Wayfire sends a list of app-id's in space separated format" | WB src/util/icon_loader.cpp:34-90,172-200 |
| swayr | builds a map from `StartupWMClass`, reverse-DNS tail and desktop file stem to the icon file path; lookup with the version suffix stripped and lower-case | SWR swayr/src/util.rs:160-225; tree.rs:312-331 |
| niriswitcher | `Gio.DesktopAppInfo.new(app_id+".desktop")`, lower-case, then a scan of all apps matching `Name` or `StartupWMClass` | NSW src/niriswitcher/_wm.py:146-165 |
| Quickshell `DesktopEntries.heuristicLookup` | by id, then `StartupWMClass` (exact, then case-insensitive) | QS src/core/desktopentry.cpp:447-464 |
| end-4 `guessIcon` | desktop entry by id, hand-written substitutions (`Code`→`visual-studio-code`, `footclient`→`foot`, `steam_app_N`→`steam_icon_N`, …), theme checks on case, reverse-DNS, kebab variants, then fuzzy search | E4 services/AppSearch.qml:15-35,98-140 |
| hyprshell | theme name = class, lower-case, desktop cache, **`/proc/<pid>/cmdline` basename** fallback, then `application-x-executable` | HSH crates/windows-lib/src/icon.rs:8-73 |
| **Skarn titlebar** | see §4.2 | SK src/decor/icons.rs, mod.rs |

**Standards**
- **xdg-shell `set_app_id`:** best practice is the `.desktop` basename (WP stable/xdg-shell/xdg-shell.xml:702-729).
- **xdg-toplevel-icon-v1:**
  - `set_name` must be resolved with XDG icon-theme lookup, with pixel buffers as the fallback;
  - a null or empty icon resets to "its default icon (usually the icon of the application, derived from its desktop-entry file, or a placeholder)";
  - `icon_size` events advertise the preferred sizes;
  - (WP staging/xdg-toplevel-icon/xdg-toplevel-icon-v1.xml:70-90,94-115,152-190).
- **X11 `_NET_WM_ICON`:** "array of 32bit packed CARDINAL ARGB … first two cardinals are width, height"; `_NET_WM_PID` is set by the client (EWMH, see §0).
- **KDE plasma-window-management:** sends a `themed_icon_name_changed` event when an icon name exists. Otherwise it sends `icon_changed` and the client calls `get_icon(fd)` to receive pixels ("Common examples are Xwayland windows which have a pixmap based icon") (PWP src/protocols/plasma-window-management.xml:228-233,287-310). This is the precedent for "name, else pixels on request".

### 4.2 How Skarn resolves window icons today

| Step | Behaviour | Cite |
|---|---|---|
| Source record | `IconSource { name: Option<String>, buffers: Vec<(edge, Image)>, app_id }` in order of preference; refreshed after a commit that changed the xdg-toplevel-icon state, and on X11 class changes | SK src/decor/mod.rs:472-481,1114-1135; src/xwayland.rs:431,553-554,720 |
| 1. Toplevel icon name | used if non-empty and **without `/`** (a client-supplied path is never followed); theme lookup | SK src/decor/mod.rs:726-733 |
| 2. Toplevel icon buffers | smallest buffer ≥ the slot size, otherwise the largest; pixels copied on `add_buffer` (so Chromium freeing its buffer does not crash it); `wl_shm`, square, edge ≤ 1024; advertised sizes 16, 22, 24, 32, 48, 64 | SK src/decor/mod.rs:734-744,496-498,959-971; src/decor/toplevel_icon.rs:1-19,46-48,203-229 |
| 3. app_id through `.desktop` | `DesktopIndex::icon_for`: for each candidate (`app_id`, `app_id` without `.desktop`, `app_id` without its last `-suffix`), try in order: exact id or stem, case-insensitive id or stem, `StartupWMClass` (lower-case), stem == last reverse-DNS segment, last segment of the stem == last segment; `Icon=` may be a theme name **or an absolute path** (followed) | SK src/decor/icons.rs:412-466,131-138 |
| app_id of X11 windows | WM_CLASS class, else instance; **`_NET_WM_ICON` is not read**, and Smithay 0.7 `X11Surface` has no icon accessor (only `title/class/instance/startup_id/pid`, plus `get_client_pid` via XRes) | SK src/window.rs:139-160; SMI src/xwayland/xwm/surface.rs:352-372,935 |
| Desktop index | built lazily once from `$XDG_DATA_HOME`, `$XDG_DATA_DIRS` and both Flatpak export dirs (one level of subdirectories, `kde-foo` ids); keeps only `id, stem, Icon, Name, StartupWMClass` (**not the file path**); dropped only on theme or size change, so **it is never rescanned for newly installed apps** | SK src/decor/icons.rs:5-17,309-363,365-399,496-557,123-128 |
| Theme | `[decorations] icon_theme`, else `gsettings` icon-theme, else `kdeglobals [Icons] Theme=`, else `hicolor`; fallbacks `hicolor`, `Adwaita`, `breeze`; `freedesktop-icons` lookup at scale 1 | SK src/decor/icons.rs:31-32,45-61,131-150,153-188 |
| Decoding and caches | PNG kept at native size (premultiplied BGRA); SVG rasterized to size with resvg; caches keyed by (name or app_id, px), including misses, capped at 512 entries | SK src/decor/icons.rs:34-43,72-110,190-307 |
| App name | `Name=` (untranslated) through the same matching, already used by the picker and shortcuts UI | SK src/decor/icons.rs:112-116,422-427; src/ui/picker.rs:1058,1140 |
| Nothing found | no icon is drawn (no placeholder) | SK src/decor/mod.rs:848-883 |

**Gaps that matter for the IPC**
- (a) The resolved desktop id or path is not recorded (`lookup` returns only the field).
- (b) No `_NET_WM_ICON`.
- (c) The **sandbox's authoritative app id** (`ClientRole::Sandboxed(SecurityContext).app_id`, SK src/client.rs:68-69) is not used, although Flatpak exports desktop files under exactly that id and Skarn scans those directories (SK src/decor/icons.rs:351-354). A Flatpak client can set any `app_id`, but it cannot forge its sandbox id.
- (d) The index goes stale after new installs.
- (e) The Wayland client pid is computed but not stored: `accept_client` keeps only `comm` (SK src/client.rs:173-178).
- (f) The theme is Skarn's guess, which may differ from the bar's own theme.

### 4.3 What Skarn's IPC should return

**In every window object** (cheap, no pixels):

```json
"icon": {
  "source": "toplevel-name" | "toplevel-buffer" | "desktop-entry" | "x11" | "none",
  "name": "org.mozilla.firefox",        // theme icon name, or absolute path when Icon= is a path; null if none
  "desktop_id": "org.mozilla.firefox.desktop",
  "desktop_file": "/var/lib/flatpak/exports/share/applications/org.mozilla.firefox.desktop",
  "app_name": "Firefox",
  "path": "/usr/share/icons/hicolor/64x64/apps/firefox.png",  // Skarn's own resolution at a default size; null for buffer-only
  "has_pixels": true,                   // pixels can be fetched (toplevel buffers, X11 icon, or a rasterized file)
  "serial": 7                           // increases on change; consumers re-fetch pixels
}
```

**Plus a request** `window-icon { id, size, scale }` → `{ width, height, png: <base64> }`. Alternatively write the PNG to `$XDG_RUNTIME_DIR/skarn/icons/<serial-hash>.png` and return that path, which any toolkit can load as a file (QML `file://`, GTK `set_from_file`). An fd variant follows KDE's `get_icon(fd)` model. Emit `WindowIconChanged { id, icon }`.

**Why each field is there**
- **`name`** is what toolkits consume natively: `Quickshell.iconPath(name)` (QS src/core/qmlglobal.hpp:218-224) and GTK `set_from_icon_name` (WB src/AAppIconLabel.cpp:168). It lets the bar use *its* own theme (gap f).
- **`path`** helps consumers that cannot resolve themes and shows what Skarn itself drew.
- **`desktop_id` and `desktop_file`** let docks and launchers pin, relaunch and read actions. They also remove the need for every bar's heuristics (§4.1).
- **`app_name`** is what switchers display (NSW `get_display_name()`).
- **Pixels on request** are the only way to expose xdg-toplevel-icon buffers and X11 icons, and they keep window lists small (the plasma-window-management precedent).

**Changes needed in Skarn to support this**
- Keep the matched `DesktopEntry` (with its path) in lookup results. Resolve desktop ids for **Sandboxed clients from the security-context app id first**, then fall back to the client's `app_id`.
- Rescan the index on a miss (rate-limited) or watch the `applications/` directories.
- Read `_NET_WM_ICON` for XWayland windows through Skarn's X11 connection.
- Un-premultiply before PNG encoding: images are premultiplied BGRA (SK src/decor/icons.rs:221-277). The `png` crate is already a dependency and can also encode.
- Store the peer pid, and a pidfd, in `ClientState` for the IPC `pid` field.
- For non-square or large requests, rasterize SVGs at the requested size, as the existing `render_svg` does (SK src/decor/icons.rs:279-307).

---

## 5. Not verified or out of scope

- AstalNiri exists only on an unmerged branch (PR #70). Its API may change before a merge.
- wlrobs and deskflow/input-leap sources were not read; wlrobs is cited only through Skarn's own comment.
- Whether any Flathub application requests `xdg-run/hypr` or `xdg-run/niri` was not surveyed.
- Rate-limit numbers in R3 and R5 are suggestions, not measurements.
- Quickshell's own Wayland protocol needs (hyprland-toplevel-export, focus-grab, global-shortcuts) are covered by another task and are only mentioned here where they affect IPC identity (QS src/wayland/screencopy/manager.cpp:25-53).