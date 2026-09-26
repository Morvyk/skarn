# Wayland compositor IPC inventory (sources checked 2026-09-25)

This is a research-only report. I cloned each project at its latest tag into `/tmp/claude-1000/-mnt-HDD-Projects-Skarn/1f23c9f6-25da-4f63-bf23-439b8841f9c6/scratchpad/shell/ipc-survey/`. I did not touch the repository or any running session.

## 0. Sources and short names

Citations below use `KEY path:line`. All paths are relative to that project's clone.

| Key | Project, tag | Notes |
|---|---|---|
| HL | github.com/hyprwm/Hyprland **v0.56.2** (efb5099) | Has two config back-ends. `hyprland.lua` selects the Lua manager, otherwise the hyprlang ("legacy") one is used (HL src/config/ConfigManager.cpp:33-50). This changes how `dispatch`, `keyword` and `eval` behave. |
| HW | github.com/hyprwm/hyprland-wiki @ c04680a (2026-09-18) | Documents the Lua era. The hyprlang-era dispatcher page comes from commit 84b5e06 (2026-03-28), the last version before the Lua rewrite in e99eac8. |
| NI | github.com/YaLTeR/niri (now niri-wm/niri) **v26.04** (8ed0da4) | Includes the `niri-ipc` crate, version 26.4.0 |
| SW | github.com/swaywm/sway **1.12** | |
| I3 | github.com/i3/i3 **4.25.1** | |
| KW | invent.kde.org/plasma/kwin **v6.7.5** | |
| KGA | invent.kde.org/frameworks/kglobalaccel v6.30.0 | |
| RV | codeberg.org/river/river **v0.4.8** | The window-manager protocol version. It has **no riverctl**. |
| RC | codeberg.org/river/river-classic **v0.3.17** | The old monolithic river: riverctl, river-control, river-status |
| WF | github.com/WayfireWM/wayfire **v0.11.0** | |
| WB | github.com/Alexays/Waybar 0.15.0 | Used only as evidence of what real clients use |
| QS | git.outfoxxed.me/quickshell/quickshell v0.3.1 | Used only as evidence of what real clients use |
| KDT | github.com/jinliu/kdotool v0.3.0 | Used only as evidence of what real clients use |

---

## 1. Hyprland 0.56.2

### 1.1 Transport

| Aspect | Detail | Source |
|---|---|---|
| Instance signature | `HYPRLAND_INSTANCE_SIGNATURE` = `{gitcommit}_{unixtime}_{random}`. It is exported to children. | HL src/Compositor.cpp:206-208 |
| Instance directory | `$XDG_RUNTIME_DIR/hypr/$HIS/`. It contains `hyprland.lock` (pid and wayland socket name), which `hyprctl instances` enumerates. | HL src/Compositor.cpp:192,217,766; hyprctl/src/main.cpp:82-160 |
| Request socket | `.socket.sock`, SOCK_STREAM, listen backlog 10 | HL src/debug/HyprCtl.cpp:2321-2346 |
| Request framing | Plain text, one request per connection: `[flags]/command args`. The server reads in 1023-byte chunks until a short read. Flag letters before `/` are `j` (JSON), `r` (refresh state), `a` (all), `c` (config). | HL HyprCtl.cpp:2062-2092, 2268-2278 |
| Request model | **Handled synchronously on the compositor main loop.** The server polls up to 5 s for data ("unclosed connections will cause Hyprland to freeze"). The reply write retries 20×100 µs, then gives up. The server closes the connection after replying. | HL HyprCtl.cpp:2170-2200, 2264; HW content/ipc/_index.md |
| Peer credentials | SO_PEERCRED pid is recorded (used by the permission system) | HL HyprCtl.cpp:2245-2255 |
| Batching | `hyprctl --batch "a; b"` sends `[[BATCH]]`. Commands are split on `;` (except inside `[]`). Replies are joined with `\n\n\n`. | HL HyprCtl.cpp:1309-1333 |
| Streaming exception | `rollinglog -f` keeps the connection open, served from a detached thread | HL HyprCtl.cpp:2205-2230 |
| Event socket | `.socket2.sock`, non-blocking | HL src/managers/EventManager.cpp:14-40 |
| Event framing | `EVENT>>DATA\n`. DATA is **truncated to 1024 bytes** and newlines in it are replaced with spaces. Fields are comma-separated and **not escaped**, so titles containing commas are ambiguous. | HL EventManager.cpp:126-131 |
| Subscribe | Connecting is subscribing: every event goes to every client, with no filter and **no initial state snapshot**. | HL EventManager.cpp:58-95, 162-192 |
| Back-pressure | Each client has a queue. At **64 queued events the client is disconnected.** | HL EventManager.cpp:169-178 |
| Versioning | Nothing is formally promised. Changed payloads are added as `...v2` events and the v1 events are kept. The Lua `hl.dsp.*` tables are "not guaranteed to be stable at all". | HW content/ipc/_index.md; HW content/configuring/core/dispatchers.md |

### 1.2 hyprctl requests

Registered at HL HyprCtl.cpp:2004-2043. "Exact" requests are matched by full name. The rest are prefix-matched.

| Request / args | `-j` output (fields) | Source (HyprCtl.cpp unless noted) |
|---|---|---|
| `version` | `branch, commit, version, dirty, commit_message, commit_date, tag, commits, buildAquamarine, buildHyprlang, buildHyprutils, buildHyprcursor, buildHyprgraphics, systemAquamarine…systemHyprgraphics, abiHash, flags[]` | 1089; src/helpers/SystemInfo.cpp:102-121 |
| `status` | `configProvider` ("lua" or "hyprlang"), `backend` ("drm" or "wayland") | 1093; SystemInfo.cpp:47-55 |
| `systeminfo` (`-c` appends the config) | text only | 1097 |
| `monitors [all]` | Monitor[] (see 1.3) | 223-274, 313 |
| `workspaces` / `activeworkspace` | Workspace[] / Workspace | 487-508, 579, 592 |
| `workspacerules` | `[{workspaceString, enabled, monitor?, default?, persistent?, gapsIn?[4], gapsOut?[4], borderSize?, border?, rounding?, decorate?, shadow?, defaultName?, onCreatedEmpty?}]` | 522-560, 613 |
| `clients` (`-a` includes unmapped) / `activewindow` | Window[] / Window or `{}` | 376-424, 458, 633 |
| `layers` | `{MON: {levels: {"0".."3": [{address,x,y,w,h,alpha,namespace,pid}]}}}` | 647-676 |
| `devices` | `{mice:[{address,name,defaultSpeed,scrollFactor}], keyboards:[{address,name,rules,model,layout,variant,options,active_layout_index,active_keymap,capsLock,numLock,main}], tablets:[{address,type:"tabletPad",belongsTo{address,name}} or {address,name} or {address,type:"tabletTool"}], touch:[{address,name}], switches:[{address,name}]}` | 748-862 |
| `cursorpos` | `{x,y}` as integers in global layout coordinates | 1291-1307 |
| `binds` | `[{locked,mouse,release,repeat,longPress,non_consuming,auto_consuming,has_description,modmask,submap,submap_universal,key,keycode,catch_all,description,allow_input_capture,dispatcher,arg}]` | 1026-1075 |
| `globalshortcuts` | `[{name:"appid:id",description}]` | 1000 |
| `submap` | `"name"` (`"default"` if none) | 1983 |
| `locked` | `{locked:bool}` (session-lock state) | 1967 |
| `configerrors` | `[string]` | 725 |
| `getoption <section.opt>` | `{option, <type>:value, set:bool}`, where type is `int`, `bool`, `float`, `vec2`, `str`, `custom`, `css`, `gradient` or `font_weight` | 1647-1730 |
| `descriptions` | JSON describing every config option: name, description, type | 1979 |
| `getprop <window> <prop>` | `{prop:value}`. Props are about 40 window-rule props, e.g. `opacity*`, `*_border_color`, `min/max_size`, `no_*`, `rounding`, `idle_inhibit`, `immediate`, `xray`, `persistent_size`, `stay_focused`. | 1463-1645 |
| `decorations <window>` | `[{decorationName,priority}]` | 1734 |
| `animations` | `[[{name,overridden,bezier,enabled,speed,style}],[{name,X0,Y0,X1,Y1}]]` | 927 |
| `rollinglog [-f]`, `splash` | text | 987, 1287 |
| `plugin load\|unload\|list` | list returns `[{name,author,handle,version,description}]`. `load` replies asynchronously through a promise. | 1815-1890 |
| `dispatch <d> [args]` | `ok` or an error. **hyprlang mode:** looks up the legacy dispatcher name. **Lua mode:** runs `return hl.dispatch(<args>)`. | 1126-1158 |
| `keyword <k> <v>` | Legacy only. Under Lua it returns "keyword can't work with non-legacy parsers. Use eval." | 1160-1258 |
| `eval <lua>` / `repl [lua]` | Lua only. `ok` or the error. `repl` prints `tostring()` of the result. | 1110-1124; HW …/using-hyprctl.md |
| `reload [full-reset]` | ok | 1260 |
| `kill` | Enters click-to-kill mode (like xkill) | 1281 |
| `setcursor <theme> <size>` | ok | 1335 |
| `switchxkblayout <dev\|main\|current\|active\|all> <next\|prev\|N>` | ok | 1359-1432 |
| `seterror <color> <msg>` / `seterror disable` | ok | 1434 |
| `notify <icon> <ms> <color> [fontsize:N] <msg>` / `dismissnotify [N]` | ok | 1892, 1947 |
| `output create\|add <headless\|wayland\|auto> [name]` / `output remove\|destroy <name>` | ok | 1760-1813 |
| `reloadshaders [path]` | ok, or `{"ok":bool}` | 1991 |
| Client-side only: `instances`, `hyprpaper …`, `hyprsunset …` | These are forwarded to other daemons or read from lock files | hyprctl/src/main.cpp:483, 526-529 |

### 1.3 JSON object schemas

- **Window** (`clients`, `activewindow`; HyprCtl.cpp:386-424):
  - Identity: `address` (a hex pointer that can be reused), `stableId` (a counter; Window.cpp:182), `pid`, `xwayland`.
  - State: `mapped`, `hidden`, `visible`, `acceptsInput`.
  - Geometry: `at[x,y]` and `size[w,h]`. These are the animation *goal* geometry.
  - Placement: `workspace{id,name}`, `monitor`.
  - Titles: `class`, `title`, `initialClass`, `initialTitle`.
  - Modes: `floating`, `pinned`, `pinFullscreened`, `fullscreen` (internal mode 0-3), `fullscreenClient`, `fullscreenHandler`, `allowedOverFullscreen`.
  - Grouping and history: `grouped[addr]`, `tags[]`, `swallowing`, `focusHistoryID`.
  - Other: `inhibitingIdle`, `xdgTag`, `xdgDescription`, `contentType`, `tearingHint`.
  - **There is no icon field.**
- **Workspace** (HyprCtl.cpp:497-508): `id, name, monitor, monitorID, windows (count), hasfullscreen, lastwindow, lastwindowtitle, ispersistent, tiledLayout`.
- **Monitor** (HyprCtl.cpp:229-274):
  - Identity: `id, name, description, make, model, serial`.
  - Geometry and mode: `width, height, physicalWidth, physicalHeight, refreshRate, x, y`.
  - Workspaces: `activeWorkspace{id,name}, specialWorkspace{id,name}`.
  - Layout: `reserved[4], scale, transform, focused`.
  - Power and sync: `dpmsStatus, vrr`.
  - Scanout and tearing diagnostics: `solitary, solitaryBlockedBy[], activelyTearing, tearingBlockedBy[], directScanoutTo, directScanoutBlockedBy[]`.
  - Other: `disabled, currentFormat, mirrorOf, availableModes["WxH@R.RRHz"], colorManagementPreset, sdrBrightness, sdrSaturation, sdrMinLuminance, sdrMaxLuminance, hardwareCursorsInUse`.

### 1.4 Dispatchers (all 71 legacy names)

The legacy names are in the map at HL src/config/legacy/DispatcherTranslator.cpp:797-867. They are registered for `dispatch` at HL src/managers/KeybindManager.cpp:39-113. Argument syntax comes from HW@84b5e06 content/Configuring/Dispatchers.md. The Lua spellings are from HW content/configuring/core/dispatchers.md.

| Legacy name | Args | Lua `hl.dsp.*` equivalent |
|---|---|---|
| exec / execr | `[rules] cmd` / raw cmd | `exec_cmd(cmd,{rules})` / `exec_raw` |
| killactive / closewindow | – / window | `window.close{window}` |
| forcekillactive / killwindow | – / window (SIGKILL) | `window.kill` |
| signal / signalwindow | sig / `window,sig` | `window.signal` |
| togglefloating / setfloating / settiled | [window] | `window.float{action}` |
| workspace | workspace selector | `focus{workspace}` |
| focusworkspaceoncurrentmonitor | ws | `focus{workspace,on_current_monitor}` |
| renameworkspace | `id name` | `workspace.rename` |
| fullscreen | `mode(0 full / 1 max) [toggle\|set\|unset]` | `window.fullscreen{mode,action}` |
| fullscreenstate | `internal client [action]` (-1..3) | `window.fullscreen_state` |
| movetoworkspace / movetoworkspacesilent | `ws[,window]` | `window.move{workspace,follow}` |
| pseudo | [window] | `window.pseudo` |
| movefocus | l/r/u/d | `focus{direction}` |
| movewindow | dir or `mon:X [silent]` | `window.move{direction\|monitor}` |
| swapwindow / swapnext | dir or window / [prev] | `window.swap{direction\|target\|next\|prev}` |
| centerwindow | [1 = respect reserved area] | `window.center` |
| resizeactive / resizewindowpixel | resizeparams / `params,window` | `window.resize{x,y,relative}` |
| moveactive / movewindowpixel | resizeparams / `params,window` | `window.move{x,y,relative}` |
| cyclenext | `[prev] [tiled\|floating] [visible] [hist]` | `window.cycle_next` |
| focuswindow / focuswindowbyclass | window selector | `focus{window}` |
| focusurgentorlast / focuscurrentorlast | – | `focus{urgent_or_last}` / `focus{last}` |
| focusmonitor | monitor | `focus{monitor}` |
| movecursor / movecursortocorner | `x y` / 0-3 | `cursor.move{x,y}` / `cursor.move_to_corner` |
| movecurrentworkspacetomonitor / moveworkspacetomonitor | mon / `ws mon` | `workspace.move{workspace,monitor}` |
| swapactiveworkspaces | `mon1 mon2` | `workspace.swap_monitors` |
| togglespecialworkspace | [name] | `workspace.toggle_special` |
| pin | [window] (floating only) | `window.pin` |
| bringactivetotop (deprecated) / alterzorder | – / `top\|bottom[,window]` | `window.alter_zorder` |
| tagwindow | `[+-]tag [window]` | `window.tag` / `clear_tags` |
| setprop | `window prop value` | `window.set_prop` |
| toggleswallow | – | `window.toggle_swallow` |
| togglegroup / changegroupactive / movegroupwindow | – / b,f,index / b | `group.toggle` / `group.next/prev/active` / `group.move_window` |
| lockgroups / lockactivegroup | lock/unlock/toggle | `group.lock` / `group.lock_active` |
| moveintogroup / moveintoorcreategroup / moveoutofgroup / movewindoworgroup | dir / dir / [window] / dir | `window.move{into_group\|into_or_create_group\|out_of_group\|direction,group_aware}` |
| denywindowfromgroup | on/off/toggle | `window.deny_from_group` |
| setignoregrouplock | **no-op, deprecated** (DispatcherTranslator.cpp:861) | – |
| workspaceopt | **returns an error, deprecated** (DispatcherTranslator.cpp:356) | – |
| pass | window | `pass{window}` |
| sendshortcut | `mods, key\|code:N\|mouse:N, [window]`. **Synthetic key or button delivered to a window.** | `send_shortcut` |
| sendkeystate | `mods, key, down\|repeat\|up, window` | `send_key_state` |
| submap | name or `reset` | `submap(name)` |
| layoutmsg | layout-specific message | `layout(msg)` |
| mouse | used by mouse binds (drag/resize) | `window.drag()` / `window.resize{}` |
| dpms | `on\|off\|toggle [mon]` | `dpms{monitor,action}` |
| forceidle | seconds | `force_idle` |
| global | `appid:name` (GlobalShortcuts portal) | `global` |
| event | data. Emits `custom>>data` on socket2. | `event` |
| forcerendererreload | – | `force_renderer_reload` |
| exit | – | `exit()` |
| releaseinputcapture | – | `release_input_capture` |
| (Lua only) | | `no_op()`, `reload_config()` |

Selectors:
- **Window** selectors: class regex, `initialclass:`, `title:`, `initialtitle:`, `tag:`, `pid:`, `address:`, `activewindow`, `floating`, `tiled`.
- **Workspace** selectors: `N`, `±N`, `m±N`/`m~N`, `r±N`, `e±N`, `name:X`, `previous[_per_monitor]`, `empty[m][n]`, `special[:name]`.

### 1.5 socket2 events (from source; data format after `>>`)

| Event | Data | Source |
|---|---|---|
| workspace / workspacev2 | `NAME` / `ID,NAME` | src/output/Monitor.cpp:1505; src/state/WorkspacePlacementController.cpp:224 |
| focusedmon / focusedmonv2 | `MON,WSNAME` / `MON,WSID` | src/desktop/state/FocusState.cpp:287 |
| activewindow / activewindowv2 | `CLASS,TITLE` / `ADDR` (empty value means no focus) | FocusState.cpp:139-244; src/desktop/view/Window.cpp:1457 |
| fullscreen | `0\|1` | src/managers/fullscreen/FullscreenController.cpp:485 |
| monitoradded(v2) / monitorremoved(v2) | `NAME` / `ID,NAME,DESC` | Monitor.cpp:387-398 |
| createworkspace(v2) / destroyworkspace(v2) | `NAME` / `ID,NAME` | src/desktop/Workspace.cpp:72-82 |
| moveworkspace(v2) | `NAME,MON` / `ID,NAME,MON` | WorkspacePlacementController.cpp:230-377 |
| renameworkspace | `ID,NEWNAME` | Workspace.cpp:543 |
| **changeworkspaceid** (not in the wiki) | `OLDID,NEWID` | Workspace.cpp:560 |
| activespecial(v2) | `NAME,MON` / `ID,NAME,MON` (empty value means closed) | Monitor.cpp:1567-1689 |
| activelayout | `KBNAME,LAYOUT` | src/managers/input/InputManager.cpp:1189,1290,1731 |
| openwindow | `ADDR,WSNAME,CLASS,TITLE` | Window.cpp:2369 |
| closewindow / kill | `ADDR` | Window.cpp:2574; InputManager.cpp:953 |
| movewindow(v2) | `ADDR,WSNAME` / `ADDR,WSID,WSNAME` | Window.cpp:579 |
| windowtitle(v2) | `ADDR` / `ADDR,TITLE` | Window.cpp:1452 |
| changefloatingmode | `ADDR,0\|1` | src/layout/LayoutManager.cpp:47 |
| urgent | `ADDR` | Window.cpp:1371 |
| pin | `ADDR,0\|1` | src/config/shared/actions/ConfigActions.cpp:265 |
| minimized | `ADDR,0\|1`, only when a foreign-toplevel client *requests* it | src/protocols/ForeignToplevelWlr.cpp:126 |
| openlayer / closelayer | `NAMESPACE` | src/desktop/view/LayerSurface.cpp:218-227 |
| submap | `NAME` (empty value means default) | ConfigActions.cpp:1667 |
| screencast / screencastv2 | `STATE,OWNER` / `STATE,OWNER,NAME` | src/managers/screenshare/ScreenshareSession.cpp:140-148 |
| togglegroup / moveintogroup / moveoutofgroup / lockgroups | `0\|1,ADDRS…` / `ADDR` / `ADDR` / `0\|1` | src/desktop/view/Group.cpp:66; ConfigActions.cpp:1280-1341 |
| ignoregrouplock | **Listed in the wiki but never emitted** (its dispatcher is a no-op) | HW content/ipc/_index.md vs DispatcherTranslator.cpp:861 |
| configreloaded | empty | src/config/lua/ConfigManager.cpp:854; src/config/legacy/ConfigManager.cpp:1074 |
| bell | `ADDR` or empty (xdg-system-bell) | src/protocols/XDGBell.cpp:16-46 |
| custom | user data from the `event` dispatcher | ConfigActions.cpp:1269 |

### 1.6 Extension surfaces (plugin and eval style)

- **Lua in-process events** via `hl.on(name, fn)`. These payloads are rich objects rather than the comma strings of socket2 (HW …/advanced-configuration/events.md:29-65):
  - Config: `config.props_refreshed`, `config.reloaded`, `config.unload`
  - Lifecycle: `hyprland.start`, `hyprland.shutdown`
  - Input and binds: `input.keyboard.key` (keycode, timestamp, state), `keybinds.submap`
  - Layers: `layer.opened`, `layer.closed`
  - Monitors: `monitor.added`, `monitor.removed`, `monitor.focused`, `monitor.layout_changed`
  - Screen sharing: `screenshare.state`
  - Windows: `window.active` (with focus reason), `window.bell`, `window.class`, `window.close`, `window.destroy`, `window.fullscreen`, `window.kill`, `window.minimize`, `window.move_to_workspace`, `window.open`, `window.open_early`, `window.pin`, `window.title`, `window.update_rules`, `window.urgent`
  - Workspaces: `workspace.active`, `workspace.created`, `workspace.move_to_monitor`, `workspace.removed`, `workspace.special_active`
- **Lua queries** (reachable from outside via `hyprctl repl/eval`), from HW …/lua-utilities.md:26-51:
  - Windows: `hl.get_active_window`, `get_windows`, `get_window(sel)`, `get_urgent_window`, `get_last_window`
  - Workspaces: `get_workspaces`, `get_workspace`, `get_active_workspace`, `get_active_special_workspace`, `get_last_workspace`, `get_workspace_windows`
  - Monitors: `get_monitors{all}`, `get_monitor`, `get_active_monitor`, `get_monitor_at{x,y}`, `get_monitor_at_cursor`
  - Other: `get_cursor_pos`, `get_layers`, `get_current_submap`, `get_config`, `version`, `get_loaded_plugins`, `is_key_down`
  - Runtime helpers: `hl.timer`, `hl.config{…}` (runtime set), `hl.bind`
- **Plugin C++ API** (HL src/plugins/PluginAPI.hpp):
  - hyprctl commands: `registerHyprCtlCommand` / `unregisterHyprCtlCommand` (332-339), `invokeHyprctlCommand` (191)
  - Dispatchers: `addDispatcherV2` / `removeDispatcher` (288-295)
  - Lua: `addLuaFunction` (357)
  - Events: `addEvent` (a custom Lua event bus, 371)
  - Layouts: `addTiledAlgo` / `addFloatingAlgo` (214-215)
  - Other: `createFunctionHook` (239), `addWindowDecoration` (265), `addConfigValueV2` (348)
  - Compatibility: ABI hash check (392)
- **Wayland-side companions that shells use.** QS maps wlr foreign-toplevel handles to Hyprland window addresses with `hyprland_toplevel_mapping_manager_v1.get_window_for_toplevel[_wlr]`, which returns `window_address` (QS src/wayland/hyprland/ipc/hyprland-toplevel-mapping-v1.xml:37-100).

---

## 2. niri v26.04 (niri-ipc 26.4.0)

### 2.1 Transport

| Aspect | Detail | Source |
|---|---|---|
| Socket | `$XDG_RUNTIME_DIR/niri.{WAYLAND_DISPLAY}.{pid}.sock`, exported as `NIRI_SOCKET` | NI src/ipc/server.rs:81; src/main.rs:196-199; niri-ipc/src/socket.rs:12 |
| Framing | Newline-delimited JSON, one line per request and one line per `Reply = Result<Response,String>` (`{"Ok":…}` / `{"Err":"…"}`). Several requests per connection, processed in order. | NI niri-ipc/src/lib.rs:1-32,132; server.rs:187-231 |
| Async handling | Each client is a future on the calloop scheduler. Reads are line-based and the buffer is not kept between requests. | NI server.rs:187-200 |
| Consistency | "Requests are always processed separately. Time passes between requests." There is no transaction or batch. | NI lib.rs:12-19 |
| Subscribe | `"EventStream"` replies `Handled`. After that the connection **stops reading requests** and only streams events, so a second socket is needed to send requests. | NI lib.rs:7-10, 92-106 |
| Initial snapshot | **Yes.** On subscribe, the full current state is replayed as events: `WorkspacesChanged`, `WindowsChanged`, `KeyboardLayoutsChanged`, `OverviewOpenedOrClosed`, `ConfigLoaded`, `CastsChanged`. After that only deltas arrive. | NI server.rs:246-253; niri-ipc/src/state.rs:97-106 |
| Client-side state helper | `EventStreamState` / `EventStreamStatePart::{replicate,apply}` | NI state.rs:1-106 |
| Back-pressure | A bounded channel of **64 events** per stream. When it is full the client is disconnected ("reading events too slowly"). | NI server.rs:40-42, 115-138 |
| Versioning | JSON: no renaming of fields or variants and no removal of non-optional fields. New fields and variants are added, so clients must tolerate unknowns. Human-readable output is unstable. The crate follows the niri version and should be pinned exactly (`=26.4.0`). | NI docs/wiki/IPC.md "Backwards Compatibility"; niri-ipc/README.md |
| Schema | Optional `json-schema` feature derives schemars `JsonSchema` for every type | NI lib.rs:46-50 |

### 2.2 Request → Response

From NI lib.rs:67-127 (Request) and 137-168 (Response).

| Request | Response |
|---|---|
| Version | Version(String) |
| Outputs | Outputs(Map name→Output) |
| Workspaces | Workspaces(Vec<Workspace>) |
| Windows | Windows(Vec<Window>) |
| Layers | Layers(Vec<LayerSurface>) |
| KeyboardLayouts | KeyboardLayouts |
| FocusedOutput / FocusedWindow | Option<Output> / Option<Window> |
| PickWindow (interactive) | PickedWindow(Option<Window>) |
| PickColor (interactive) | PickedColor(Option<{rgb:[f64;3]}>) |
| Action(Action) | Handled |
| Output{output, action: OutputAction} | OutputConfigChanged(Applied\|OutputWasMissing) |
| EventStream | Handled, then events |
| ReturnError | Err (for testing) |
| OverviewState | OverviewState{is_open} |
| Casts | Casts(Vec<Cast>) |

### 2.3 Actions (all 141 variants, grouped; line = NI niri-ipc/src/lib.rs)

`id?` means the action defaults to the focused window when no id is given.

| Group | Variants and fields |
|---|---|
| Session and misc | Quit{skip_confirmation} 196; PowerOffMonitors 202; PowerOnMonitors 204; Spawn{command:[String]} 206; SpawnSh{command} 212; DoScreenTransition{delay_ms?} 218; ToggleKeyboardShortcutsInhibit 287; ShowHotkeyOverlay 775; ToggleDebugTint / DebugToggleOpaqueRegions / DebugToggleDamage 805-809; ToggleOverview / OpenOverview / CloseOverview 912-916; LoadConfigFile{path?} 939 |
| Screenshots | Screenshot{show_pointer, path?} 224 (interactive UI); ScreenshotScreen{write_to_disk, show_pointer, path?} 238; ScreenshotWindow{id?, write_to_disk, show_pointer, path?} 259 |
| Screencast control | SetDynamicCastWindow{id?} 880; SetDynamicCastMonitor{output?} 892; ClearDynamicCastTarget 900; StopCast{session_id} 904 |
| Window state | CloseWindow{id?} 290; FullscreenWindow{id?} 302; ToggleWindowedFullscreen{id?} 314; MaximizeColumn 751; MaximizeWindowToEdges{id?} 753; ToggleWindowFloating / MoveWindowToFloating / MoveWindowToTiling {id?} 811-827; MoveFloatingWindow{id?, x:PositionChange, y:PositionChange} 842; ToggleWindowRuleOpacity{id?} 868; Toggle/Set/UnsetWindowUrgent{id} 918-930; CenterWindow{id?} 464 |
| Focus a window | FocusWindow{id} 322; FocusWindowInColumn{index} 328; FocusWindowPrevious 336; FocusWindowDown/Up 366-368; FocusWindow{Down,Up}OrColumn{Left,Right} 370-376; FocusWindowOrWorkspaceDown/Up 378-380; FocusWindowTop/Bottom 382-384; FocusWindowDownOrTop / UpOrBottom 386-388; FocusWindowOrMonitorUp/Down 358-360; FocusFloating / FocusTiling / SwitchFocusBetweenFloatingAndTiling 835-839 |
| Focus a column | FocusColumnLeft/Right/First/Last/RightOrFirst/LeftOrLast 338-348; FocusColumn{index} 350; FocusColumnOrMonitorLeft/Right 362-364 |
| Layout moves | MoveColumnLeft/Right/ToFirst/ToLast 390-396; MoveColumnLeftOrToMonitorLeft / RightOrToMonitorRight 398-400; MoveColumnToIndex{index} 402; MoveWindowDown/Up 410-412; MoveWindowDownOrToWorkspaceDown / UpOrToWorkspaceUp 414-416; ConsumeOrExpelWindowLeft/Right{id?} 422-434; ConsumeWindowIntoColumn / ExpelWindowFromColumn 442-444; SwapWindowRight/Left 446-448; ToggleColumnTabbedDisplay 450; SetColumnDisplay{Normal\|Tabbed} 452; CenterColumn 458; CenterVisibleColumns 472 |
| Sizes | SetWindowWidth / SetWindowHeight{id?, change:SizeChange} 675-691; ResetWindowHeight{id?} 707; SwitchPresetColumnWidth[Back] 715-717; SwitchPresetWindowWidth[Back]{id?} 719-727; SwitchPresetWindowHeight[Back]{id?} 735-743; SetColumnWidth{change} 761; ExpandColumnToAvailableWidth 767 |
| Workspaces | FocusWorkspaceDown/Up 474-476; FocusWorkspace{reference} 478; FocusWorkspacePrevious 484; MoveWindowToWorkspaceDown/Up{focus} 486-495; MoveWindowToWorkspace{window_id?, reference, focus} 508; MoveColumnToWorkspaceDown/Up{focus} 528-537; MoveColumnToWorkspace{reference, focus} 546; MoveWorkspaceDown/Up 559-561; MoveWorkspaceToIndex{index, reference?} 567; SetWorkspaceName{name, workspace?} 583; UnsetWorkspaceName{reference?} 599 |
| Monitors | FocusMonitorLeft/Right/Down/Up/Previous/Next 607-617; FocusMonitor{output} 619; MoveWindowToMonitor{Left,Right,Down,Up,Previous,Next} 625-635; MoveWindowToMonitor{id?, output} 641; MoveColumnToMonitor{Left..Next} 653-663; MoveColumnToMonitor{output} 665; MoveWorkspaceToMonitor{Left..Next} 777-787; MoveWorkspaceToMonitor{output, reference?} 793 |
| Keyboard | SwitchLayout{Next\|Prev\|Index(u8)} 769 |

Helper types:
- `SizeChange` = SetFixed(i32) / SetProportion(f64) / AdjustFixed / AdjustProportion (951). The CLI parses `10`, `+10`, `10%`, `-10%`.
- `PositionChange` has the same variants with f64 values (965).
- `WorkspaceReferenceArg` = Id(u64) / Index(u8) / Name (979).

### 2.4 OutputAction (NI lib.rs:1018-1100)

`Off`, `On`, `Mode{mode: Automatic|Specific{width,height,refresh?}}`, `CustomMode{mode}`, `Modeline{clock, hdisplay, hsync_start, hsync_end, htotal, vdisplay, vsync_start, vsync_end, vtotal, hsync_polarity, vsync_polarity}`, `Scale{Automatic|Specific(f64)}`, `Transform{Normal|90|180|270|Flipped|Flipped90|Flipped180|Flipped270}`, `Position{Automatic|Specific{x,y}}`, `Vrr{vrr, on_demand}`.

These changes are temporary: they are not written to the config and are forgotten when the config changes.

### 2.5 Types (all fields)

| Type | Fields | Line |
|---|---|---|
| Window | `id:u64, title?, app_id?, pid?:i32, workspace_id?, is_focused, is_floating, is_urgent, layout:WindowLayout, focus_timestamp?:Timestamp{secs,nanos}`. The timestamp is debounced and intended for most-recently-used switchers. **There is no icon.** | 1297-1342 |
| WindowLayout | `pos_in_scrolling_layout?:(col,tile), tile_size:(f64,f64), window_size:(i32,i32), tile_pos_in_workspace_view?:(f64,f64), window_offset_in_tile:(f64,f64)`, in logical pixels | 1367 |
| Workspace | `id:u64` (stable), `idx:u8` (position on its monitor, changes), `name?, output?, is_urgent, is_active, is_focused, active_window_id?` | 1408-1447 |
| Output | `name, make, model, serial?, physical_size?:(mm,mm), modes:[Mode], current_mode?:idx, is_custom_mode, vrr_supported, vrr_enabled, logical?:LogicalOutput` | 1204 |
| Mode | `width, height, refresh_rate` (mHz), `is_preferred` | 1236 |
| LogicalOutput | `x, y, width, height, scale, transform` | 1250 |
| KeyboardLayouts | `names:[String], current_idx:u8` | 1449 |
| LayerSurface | `namespace, output, layer: Background\|Bottom\|Top\|Overlay, keyboard_interactivity: None\|Exclusive\|OnDemand`. No geometry and no pid. | 1459-1497 |
| Cast | `stream_id, session_id, kind: PipeWire\|WlrScreencopy, target: Nothing\|Output{name}\|Window{id}, is_dynamic_target, is_active, pid?, pw_node_id?` | 1499-1570 |
| Overview / PickedColor | `{is_open}` / `{rgb:[f64;3]}` | 173, 181 |

### 2.6 Events (NI lib.rs:1571-1700)

| Event | Payload |
|---|---|
| WorkspacesChanged | `workspaces` (full replacement) |
| WorkspaceUrgencyChanged | `id, urgent` |
| WorkspaceActivated | `id, focused` |
| WorkspaceActiveWindowChanged | `workspace_id, active_window_id?` |
| WindowsChanged | `windows` (full replacement) |
| WindowOpenedOrChanged | `window` (full object; a focused window implies all others are unfocused) |
| WindowClosed | `id` |
| WindowFocusChanged | `id?` |
| WindowFocusTimestampChanged | `id, focus_timestamp?` |
| WindowUrgencyChanged | `id, urgent` |
| WindowLayoutsChanged | `changes: [(id, WindowLayout)]` |
| KeyboardLayoutsChanged / KeyboardLayoutSwitched | `keyboard_layouts` / `idx` |
| OverviewOpenedOrClosed | `is_open` |
| ConfigLoaded | `failed` (always sent on connect) |
| ScreenshotCaptured | `path?` |
| CastsChanged / CastStartedOrChanged / CastStopped | `casts` / `cast` / `stream_id` |

There is no output-hotplug event and no layer event.

### 2.7 CLI

`niri msg [--json] outputs|workspaces|windows|layers|keyboard-layouts|focused-output|focused-window|pick-window|pick-color|action <kebab-action>|output <name> <action>|event-stream|version|request-error|overview-state|casts` (NI src/cli.rs:63-112).

Actions are derived from the same enum through clap, so the CLI and the JSON API cannot drift apart.

**Not present in niri IPC:**
- Cursor position and warp
- Synthetic input
- Keybind list, add or remove
- Get or set a config option
- Session lock state
- Idle inhibit
- DPMS state query
- Output hotplug event

---

## 3. sway 1.12 and i3 4.25.1 (i3-ipc)

### 3.1 Transport

| Aspect | Detail | Source |
|---|---|---|
| Socket | `$SWAYSOCK` and `$I3SOCK` (both set). Default `$XDG_RUNTIME_DIR/sway-ipc.{uid}.{pid}.sock`. Also `sway --get-socketpath`. | SW sway/ipc-server.c:99-141; sway/sway-ipc.7.scd:9-15 |
| Framing | Binary header: `"i3-ipc"` magic + u32 length + u32 type, both **native endian**, followed by a JSON payload | SW sway-ipc.7.scd:17-32; I3 docs/ipc:48-78 |
| Model | One reply per message, replies in order, pipelining allowed | I3 docs/ipc:105-120 |
| Events | Same framing with the message type's high bit set (0x80000000 + n). Events are never interleaved inside a reply. After subscribing, reply ordering relative to events is not guaranteed; i3 recommends a separate connection. | I3 docs/ipc:915-935 |
| Subscribe | `SUBSCRIBE ["workspace","window",…]` → `{"success":bool}`. Subscribing to `tick` immediately sends `{"first":true,"payload":""}`. There is **no state snapshot**; clients use GET_* calls. | SW ipc-server.c:730-780 |
| Barrier | `SEND_TICK payload` → a `tick` event to all subscribers, so a client can confirm it has received every event up to that point | SW sway-ipc.7.scd:1073-1090 |
| Batching | RUN_COMMAND accepts several commands separated by `,` (keeps criteria) or `;` (resets criteria). The reply is an array of `{success, error?, parse_error?}`, one per command. | SW sway/sway.5.scd:47-49; sway-ipc.7.scd:88-113 |
| Back-pressure | sway: the per-client write buffer grows by doubling. **Above 4 MB the client is disconnected.** i3: messages are queued; if nothing has been written for **10 s** the client is killed. | SW ipc-server.c:945-955; I3 docs/ipc:933-941 |
| Versioning | "For all replies, any properties not listed are subject to removal." i3 changes the magic string only for a breaking change and warns against undocumented tree properties. | SW sway-ipc.7.scd:37-38; I3 docs/ipc:57-59, 365-368 |
| CLI | `swaymsg [-m monitor] [-p pretty] [-q] [-r raw] [-s socket] [-t type] [--] cmd` | SW swaymsg/swaymsg.1.scd:13-39 |

### 3.2 Message types

| # | Name | Reply | sway | i3 |
|---|---|---|---|---|
| 0 | RUN_COMMAND | [{success,error,parse_error}] | ✓ | ✓ |
| 1 | GET_WORKSPACES | [{num,name,visible,focused,urgent,rect,output}] (sway also returns the node fields) | ✓ | ✓ |
| 2 | SUBSCRIBE | {success} | ✓ | ✓ |
| 3 | GET_OUTPUTS | see 3.4 | ✓ | ✓ |
| 4 | GET_TREE | root node (3.3) | ✓ | ✓ |
| 5 | GET_MARKS | [string] | ✓ | ✓ |
| 6 | GET_BAR_CONFIG | ids, or a bar config | ✓ | ✓ |
| 7 | GET_VERSION | {major,minor,patch,human_readable,loaded_config_file_name} | ✓ | ✓ |
| 8 | GET_BINDING_MODES | [string] | ✓ | ✓ |
| 9 | GET_CONFIG | {config: raw text} | ✓ | ✓ |
| 10 | SEND_TICK | {success} | ✓ | ✓ |
| 11 | SYNC | sway: always `{success:false}`; i3: X11 sync to a window | stub | ✓ |
| 12 | GET_BINDING_STATE | {name} | ✓ | ✓ |
| 100 | GET_INPUTS | [{identifier,name,vendor,product,type,xkb_active_layout_name,xkb_layout_names,xkb_active_layout_index,scroll_factor,libinput{send_events,tap,tap_button_map,tap_drag,tap_drag_lock,accel_speed,accel_profile,natural_scroll,left_handed,click_method,click_button_map,middle_emulation,scroll_method,scroll_button,scroll_button_lock,dwt,dwtp,calibration_matrix}}] | ✓ | – |
| 101 | GET_SEATS | [{name,capabilities,focus,devices[]}] | ✓ | – |

Sources: SW sway-ipc.7.scd:40-86, 1127-1363; I3 docs/ipc:62-78.

### 3.3 GET_TREE node fields

Source: SW sway-ipc.7.scd:309-431; i3 in I3 docs/ipc:369-460.

- **All nodes:** `id, name, type (root|output|workspace|con|floating_con), border, current_border_width, layout (splith|splitv|stacked|tabbed|output), orientation, percent, rect, window_rect, deco_rect, geometry, urgent, sticky, marks[], focused, focus[] (child ids in focus order), nodes[], floating_nodes[]`.
- **Workspaces:** `representation` (e.g. `H[foot firefox]`).
- **Containers:** `fullscreen_mode` (0 none, 1 workspace, 2 global), `floating` (auto_off/user_on), `scratchpad_state`.
- **sway windows:**
  - Identity: `app_id, pid, foreign_toplevel_identifier` (matches ext-foreign-toplevel-list; SW sway/ipc-json.c:589), `tag`.
  - State: `visible, shell` (xdg_shell or xwayland).
  - Idle: `inhibit_idle, idle_inhibitors{user,application}`.
  - Sandbox: `sandbox_engine, sandbox_app_id, sandbox_instance_id`.
  - Undocumented extras: `content_type`, `max_render_time`, `allow_tearing` (keys found in ipc-json.c).
- **XWayland and i3 windows:** `window` (X11 id), `window_properties{title,class,instance,window_role,window_type,transient_for}`.
- i3 also has `actual_deco_rect` and `window_type`.
- **No node has an icon field.**

### 3.4 GET_OUTPUTS fields

Source: SW sway-ipc.7.scd:199-249 plus ipc-json.c keys.

`name, make, model, serial, active, dpms` (deprecated), `power, primary` (always false), `scale, subpixel_hinting, transform, current_workspace, modes[{width,height,refresh,picture_aspect_ratio}], current_mode, rect, hdr`.

Undocumented extras: `adaptive_sync_status, max_render_time, allow_tearing, non_desktop, scale_filter, features`.

### 3.5 Events

| Event (type) | Payload and `change` values | Source |
|---|---|---|
| workspace (0x80000000) | `{change: init\|empty\|focus\|move\|rename\|urgent\|reload, current, old}` with full nodes | SW sway-ipc.7.scd:1512-1549 |
| output (…01) | `{change:"unspecified"}` (sway); a RandR change (i3) | 1605-1617 |
| mode (…02) | `{change: mode_name, pango_markup}` | 1619-1632 |
| window (…03) | `{change: new\|close\|focus\|title\|fullscreen_mode\|move\|floating\|urgent\|mark, container: full node}` | 1643-1679 |
| barconfig_update (…04) | bar config | 1738 |
| binding (…05) | `{change:"run", binding{command, event_state_mask[], input_code, symbol, input_type}}` | 1744-1772 |
| shutdown (…06) | `{change:"exit"}` | 1792 |
| tick (…07) | `{first, payload}` | 1806-1825 |
| bar_state_update (…14, sway only) | `{id, visible_by_modifier}` | 1827 |
| input (…15, sway only) | `{change: added\|removed\|xkb_keymap\|xkb_layout\|libinput_config, input}` | 1852-1880 |

### 3.6 Runtime command set (RUN_COMMAND)

Line numbers are in SW sway/sway.5.scd, sway-output.5.scd (`out:`) and sway-input.5.scd (`in:`). "i3" means the command also exists in i3 (I3 docs/userguide §§2281-3193).

| Domain | Commands |
|---|---|
| Criteria (prefix `[…]`) | all, app_id, class, con_id, con_mark, floating, id, instance, pid, shell, tag, tiling, title, urgent, window_role, window_type, workspace, sandbox_engine/app_id/instance_id (1022-1107) |
| Focus | `focus up\|right\|down\|left`, `focus prev\|next [sibling]`, `focus child\|parent`, `focus output <dir\|name>`, `focus tiling\|floating\|mode_toggle`, and `[criteria] focus` (125-151) – i3 |
| Window state | `kill` (808), `floating enable\|disable\|toggle` (119), `fullscreen [enable\|disable\|toggle] [global]` (154), `sticky` (365), `border …` (106-113), `opacity [set\|plus\|minus] v` (876, sway only), `inhibit_idle focus\|fullscreen\|open\|none\|visible` (166, sway only), `max_render_time` (196), `allow_tearing` (220), `shortcuts_inhibitor` (338), `urgent enable\|disable\|allow\|deny` (922), `mark` / `unmark` (822, 918), `title_format` (378) |
| Move and resize | `move <dir> [px]` (234), `move [absolute] position x y \| center \| cursor` (239-249), `move … to mark` (252), `move … to workspace <name\|prev\|next\|…\|back_and_forth>` (255-268), `move … to output` (271-274), `move … to scratchpad` (278), `resize shrink\|grow …` (305), `resize set …` (313-327), `swap container with id\|con_id\|mark` (369) |
| Layout | `layout …` (178-193), `split…` (349-362), `gaps …` (159), `default_orientation`, `workspace_layout` |
| Workspaces | `workspace [--no-auto-back-and-forth] [number] name`, `workspace prev\|next\|prev_on_output\|next_on_output\|back_and_forth` (927-948), `rename workspace [old] to new` (302), `move workspace to output …` (281-290), `workspace <name> output <outputs>` (959), `workspace <name> gaps …` (951) |
| Scratchpad | `scratchpad show` (334), `move scratchpad` – i3 |
| Binds and modes (runtime) | `bindsym` / `bindcode` / `unbindsym` (431, 908), `bindswitch` / `unbindswitch` (507, 900), `bindgesture` / `unbindgesture` (538, 903), `mode <name>` (830) |
| Outputs | `output <name> mode\|modeline\|position\|scale\|scale_filter\|subpixel\|background\|transform\|disable\|enable\|toggle\|power on\|off\|toggle\|dpms\|max_render_time\|adaptive_sync\|render_bit_depth\|color_profile\|allow_tearing\|hdr` (out:27-223) |
| Input | `input <id> xkb_layout\|xkb_variant\|xkb_options\|xkb_switch_layout <n\|next\|prev>\|repeat_*\|map_to_output\|<all libinput knobs>` (in:46-213) |
| Seat and **synthetic pointer** | `seat <s> cursor move\|set x y`, `seat <s> cursor press\|release buttonN` (**deprecated**: "use the virtual-pointer Wayland protocol"), `hide_cursor`, `idle_inhibit`, `pointer_constraint`, `shortcuts_inhibitor`, `xcursor_theme` (in:237-317) |
| Session and config | `exit` (116), `reload` (297), `nop` (293), `exec` / `exec_always` (707-710), `set $var` (863), `swaynag_command`, `xwayland`, `bar …` |
| i3 only | `restart` (in-place, keeps layout), `append_layout`, `open`, `debuglog`, `shmlog`, `title_window_icon` (I3 docs/userguide:2980-3100) |

sway also offers no cursor-position query, no keyboard input injection, no layer-surface listing and no screenshot command.

---

## 4. KWin 6.7.5 (D-Bus and scripting)

### 4.1 Transport

- Session D-Bus. Service `org.kde.KWin` (KW src/dbusinterface.cpp:41-47).
- Standard D-Bus introspection, typed signatures and signals. There is no snapshot and no custom back-pressure; buffering is left to dbus-daemon.
- Sensitive interfaces are gated by the caller's `.desktop` key `X-KDE-DBUS-Restricted-Interfaces`, checked by PID (KW src/utils/serviceutils.h:25-71; src/plugins/screenshot/screenshotdbusinterface2.cpp:245-265).
- Versioning is done by an interface name suffix (`ScreenShot2`, `WindowView1`) plus a `Version` property with "Available since version N" notes.
- **Window lifecycle events are not on D-Bus.** They exist only in scripting (4.5) and in the Wayland protocol `org_kde_plasma_window_management`. That protocol carries title, app_id, pid, geometry, state, virtual desktops, `themed_icon_name_changed`, `icon_changed` and `get_icon(fd)`. **`get_icon(fd)` serializes a QIcon onto an fd from a thread pool; it is the only case found where icon pixels cross an IPC boundary** (KW src/wayland/plasmawindowmanagement.cpp:511-523).
- Only KWin implements `xdg-toplevel-icon-v1` among the compositors surveyed (KW src/wayland/xdgtoplevelicon_v1.cpp).

### 4.2 D-Bus objects commonly scripted

| Object path : interface | Members |
|---|---|
| `/KWin` : `org.kde.KWin` (KW src/org.kde.KWin.xml) | `reconfigure()`, `killWindow()` (interactive), `setCurrentDesktop(i)→b`, `currentDesktop()→i`, `nextDesktop()`, `previousDesktop()`, `supportInformation()→s`, `activeOutputName()→s`, `showDebugConsole()`, `replace()`, `queryWindowInfo()→a{sv}` (interactive pick), `getWindowInfo(uuid)→a{sv}`, prop `showingDesktop`, `showDesktop(b)`, signals `reloadConfig`, `showingDesktopChanged` |
| getWindowInfo map (KW dbusinterface.cpp:117-151) | `resourceClass, resourceName, desktopFile, role, caption, clientMachine, localhost, type, x, y, width, height, desktops, minimized, fullscreen, keepAbove, keepBelow, noBorder, skipTaskbar, skipPager, skipSwitcher, maximizeHorizontal, maximizeVertical, uuid, activities, layer, excludeFromCapture, hasTransientParent, pid` |
| `/VirtualDesktopManager` : `org.kde.KWin.VirtualDesktopManager` | Props `count, current (rw), rows (rw), navigationWrappingAround (rw), desktops a(iss)`. Methods `createDesktop(u pos, s name)`, `setDesktopName(id, name)`, `removeDesktop(id)`. Signals `countChanged, rowsChanged, currentChanged(id), navigationWrappingAroundChanged, desktopDataChanged, desktopCreated, desktopRemoved` |
| `/org/kde/KWin/ScreenShot2` : `org.kde.KWin.ScreenShot2` (restricted) | Prop `Version`. Methods `CaptureWindow(handle)`, `CaptureActiveWindow`, `CaptureArea(x,y,w,h)`, `CaptureScreen(name)`, `CaptureActiveScreen`, `CaptureInteractive(kind)`, `CaptureWorkspace`. Every method takes `(options a{sv}, pipe h)` and returns `{type:"raw", width, height, stride, format (QImage::Format), windowId/screen, scale}`. Options: `include-cursor, include-decoration, include-shadow, native-resolution, hide-caller-windows` (xml lines 64-365) |
| `/ColorPicker` : `org.kde.kwin.ColorPicker` | `pick()→QColor` (KW src/plugins/colorpicker/colorpicker.h:39) |
| service `org.kde.keyboard` `/Layouts` : `org.kde.KeyboardLayouts` | `switchToNextLayout, switchToPreviousLayout, setLayout(u)→b, getLayout()→u, getLayoutsList()→[(short,display,long)]`, signals `layoutChanged(u), layoutListChanged` (KW src/keyboard_layout.h:80-100; .cpp:185-199) |
| `/org/kde/KWin/InputDevice` : `InputDeviceManager` and per-device `/…/InputDevice/<sys>` : `InputDevice` | `devicesSysNames, ListPointers, ListKeyboards, ListTouch`, signals `deviceAdded/Removed`. Each device has **105** Q_PROPERTYs, mostly rw libinput settings (KW src/org.kde.KWin.InputDeviceManager.xml; backends/libinput/device.h) |
| `/Effects` : `org.kde.kwin.Effects` | `activeEffects, loadedEffects, listOfEffects, loadEffect, unloadEffect, toggleEffect, reconfigureEffect, isEffectLoaded, isEffectSupported, …` |
| `/Plugins` : `org.kde.KWin.Plugins` | `LoadedPlugins, AvailablePlugins, LoadPlugin, UnloadPlugin` |
| `/Compositor` : `org.kde.kwin.Compositing` | `active, compositingType, …, reinitialize`, signal `compositingToggled` |
| `/Scripting` : `org.kde.kwin.Scripting` and `/Scripting/ScriptN` : `org.kde.kwin.Script` | `loadScript(path, plugin)→id`, `loadDeclarativeScript`, `isScriptLoaded`, `unloadScript`, `start`; per script `run`, `stop` (KW src/scripting/scripting.h:317-350). **This is how external tools eval JS** (KDT src/lib.rs:147-189 generates, loads, runs and deletes a script per call). |
| `/org/kde/KWin/EIS/RemoteDesktop` (restricted) | `connectToEIS(caps)→fd,cookie`, `disconnect` (libei input injection, used by xdg-desktop-portal-kde) (KW src/plugins/eis/eisbackend.h:45-46) |
| Others | `/org/kde/KWin/NightLight`, `/WindowsRunner` (krunner), `/Session` (`setState, loadSession, aboutToSaveSession, finishSaveSession, quit, closeWaylandWindows`), `/VirtualKeyboard`, `/org/kde/KWin/HighlightWindow`, `/org/freedesktop/a11y/Manager` (KeyboardMonitor), `/FTrace` |
| kglobalaccel `/component/kwin` : `org.kde.kglobalaccel.Component` | `invokeShortcut(name)` (KGA src/org.kde.kglobalaccel.Component.xml:59) triggers any of KWin's **75** named actions, e.g. "Window Close", "Window Maximize", "Window Fullscreen", "Window Above Other Windows", "Switch to Desktop N", "Window to Screen N" (KW src/useractions.cpp:814+) |

### 4.3 Scripting API: `workspace` object (KW src/scripting/workspace_wrapper.h)

- **Properties:** `desktops` (41), `currentDesktop` rw (46), `virtualDesktopNavigationWrapsAround`, `activeWindow` rw (**focus**, 60), `desktopGridSize/Width/Height`, `workspaceWidth/Height/Size`, `activeScreen`, `screens`, `screenOrder`, `currentActivity` rw, `activities`, `virtualScreenSize/Geometry`, `stackingOrder` (142), **`cursorPos`** (149), `windows` (651).
- **Signals:** `windowAdded`, `windowRemoved`, `windowActivated`, `desktopsChanged`, `desktopLayoutChanged`, `screensChanged`, `screenOrderChanged`, `currentActivityChanged`, `activitiesChanged`, `activityAdded/Removed`, `virtualScreenSizeChanged/GeometryChanged`, `currentDesktopChanged(prev, cur, output)`, `virtualDesktopNavigationWrapsAroundChanged`, `cursorPosChanged`.
- **Invokables:** `currentDesktopForScreen`, `setCurrentDesktopForScreen` (per-output desktops), `screenAt(pos)`, `tilingForScreen`, `rootTile`, `clientArea(opt, …)`, `createDesktop`, `removeDesktop`, `moveDesktop`, `supportInformation`, `raiseWindow`, `getClient(id)`, `windowAt(pos, count)`, `isEffectActive`, `constrain` / `unconstrain` (z-order constraints), `windowList()`, `sendClientToScreen(w, out)`, `showOutline` / `hideOutline`.
- **Slots (about 70 actions):** `slotSwitchDesktop{Next,Previous,Right,Left,Up,Down}`, `slotSwitchTo{Next,Prev,Right,Left,Above,Below}Screen`, `slotWindowTo{…}Screen`, `slotToggleShowDesktop`, `slotWindowMaximize[Vertical|Horizontal]`, `slotWindowMinimize`, `slotWindowRaise/Lower/RaiseOrLower`, `slotActivateAttentionWindow`, `slotWindowMove{Left..Down}`, `slotWindowExpand/Shrink{Horizontal,Vertical}`, `slotWindowQuickTile{Left..BottomRight}`, `slotSwitchWindow{Up..Left}`, `slotIncreaseWindowOpacity` / `slotLowerWindowOpacity`, `slotWindowOperations`, `slotWindowClose`, `slotWindowMove`, `slotWindowResize`, `slotWindowAbove/Below`, `slotWindowOnAllDesktops`, `slotWindowFullScreen`, `slotWindowNoBorder`, `slotWindowExcludeFromCapture`, `slotWindowTo{Next,Previous}Desktop`, `slotWindowToDesktop{Right,Left,Up,Down}` (lines 535-640).
- **Global functions:** `readConfig`, `callDBus`, `registerShortcut`, `registerUserActionsMenu` (scripting.h:113-145).

### 4.4 Scripting API: `Window` (KW src/window.h Q_PROPERTY lines 123-619)

- **Read-only:**
  - Geometry: `bufferGeometry, clientGeometry, pos, size, x, y, width, height, rect, output`.
  - Identity: `resourceName, resourceClass, windowRole, internalId (uuid), pid, desktopFileName, tag, description, icon (QIcon)`.
  - Window-type flags: `desktopWindow, dock, toolbar, menu, normalWindow, dialog, splash, utility, dropdownMenu, popupMenu, tooltip, notification, criticalNotification, appletPopup, onScreenDisplay, comboBox, dndIcon, windowType`.
  - Lifecycle: `managed, deleted, popupWindow, outline, stackingOrder, active`.
  - Capabilities: `fullScreenable, closeable, minimizable, maximizable, moveable, moveableAcrossScreens, resizeable, specialWindow, wantsInput, providesContextHelp`.
  - Titles and hierarchy: `caption, captionNormal, transient, transientFor, modal`.
  - Size limits and state: `iconGeometry, minSize, maxSize, move, resize, decorationHasAlpha, maximizeMode`.
  - Misc: `hasApplicationMenu, applicationMenuActive, unresponsive, colorScheme, layer, hidden, inputMethod`.
- **Read-write:** `opacity, skipsCloseAnimation, fullScreen, desktops, onAllDesktops, activities, skipTaskbar, skipPager, skipSwitcher, keepAbove, keepBelow, minimized, demandsAttention, frameGeometry` (move and resize), `noBorder, tile, excludeFromCapture`.
- **Methods:** `closeWindow()` (1422), `setMaximize(v, h)` (1107).

**KWin D-Bus does not offer:** window list or window events (these need scripting or the Plasma Wayland protocol), cursor position or warp, synthetic input outside restricted EIS, output configuration (that is kscreen via the kde-output-management Wayland protocol), DPMS, lock state or layer-surface list.

---

## 5. river

### 5.1 river-classic 0.3.17 (riverctl, river-control, river-status)

- **Transport:** there is no socket. Clients use Wayland protocols on the Wayland display:
  - `zriver_control_v1.add_argument(string)*` followed by `run_command(seat)`, answered by a callback `success(output)` or `failure(msg)`. This is argv-style with one reply per command (RC protocol/river-control-unstable-v1.xml:19-81).
  - `zriver_status_manager_v1` (v4) exposes per-output status (`focused_tags` u32 bitmask, `view_tags` array, `urgent_tags`, `layout_name`, `layout_name_clear`) and per-seat status (`focused_output`, `unfocused_output`, `focused_view(title)`, `mode(name)`) (RC protocol/river-status-unstable-v1.xml:19-145).
  - Objects follow standard Wayland semantics: state is sent on bind, so there is an implicit snapshot. The protocol is versioned with `since=`.
- **riverctl commands** (RC doc/riverctl.1.scd):

| Group | Commands |
|---|---|
| Windows | close 43, focus-view [-skip-floating] dir 53, move dir delta 59, resize h/v delta 63, snap dir 67, swap dir 83, toggle-float 87, toggle-fullscreen 90, zoom 93 |
| Outputs and session | exit 46, focus-output 49, send-to-output [-current-tags] 71, spawn 78, output-layout / default-layout / send-layout-cmd 97-104 |
| Tags (workspace equivalent) | set-focused-tags, set-view-tags, toggle-focused-tags, toggle-view-tags, spawn-tagmask, focus-previous-tags, send-to-previous-tags (125-152) |
| Modes and binds | declare-mode, enter-mode, map [-release\|-repeat\|-layout N], map-pointer, map-switch, unmap, unmap-pointer, unmap-switch (189-259) |
| Rules | rule-add, rule-del, list-rules (277-347) |
| Config | default/output-attach-mode, allow-tearing, background-color, border-*, focus-follows-cursor, hide-cursor, set-cursor-warp, set-repeat, xcursor-theme (355-428) |
| Input | list-inputs, list-input-configs, keyboard-layout, keyboard-layout-file, `input <name> …` libinput knobs, map-to-output (436-535) |

### 5.2 river 0.4.8

**riverctl, river-control and river-status are gone.** Window-management policy lives in a separate WM client that uses `river_window_manager_v1` (v5) (RV README.md; protocol/river-window-management-v1.xml).

- **Atomic model.** The server sends events and then `manage_start`. The WM replies with requests and `manage_finish`. Afterwards, `render_start` and `render_finish` handle rendering state. `manage_dirty` forces a cycle (xml 37-120).
- **Window facts sent to the WM:** `app_id, title, parent, dimensions, dimensions_hint, decoration_hint, unreliable_pid` (since v2, "must not be used for anything security sensitive"), `identifier` (since v4; unique, never reused, must equal the ext-foreign-toplevel identifier), `presentation_hint, capture_sessions(count)`, and the request events `maximize/fullscreen/minimize/pointer_move/pointer_resize/show_window_menu_requested` (xml 326-1143).
- **WM actions:** `close, propose_dimensions, hide, show, use_csd/ssd, set_borders, set_tiled, fullscreen/exit_fullscreen, inform_*`, and node `set_position / place_top / place_bottom / place_above / place_below` (z-order); seat `focus_window, focus_shell_surface, clear_focus`, **`pointer_position` event and `pointer_warp` request**, `op_start_pointer`, `set_xcursor_theme`; `exit_session` (v4); `session_locked` / `session_unlocked` (xml 242-313, 1499-1826).
- **Companion protocols:**
  - `river-xkb-bindings-v1`: key bindings owned by the WM, plus `modifiers_watch`.
  - `river-xkb-config-v1`: keymaps, `set_layout_by_index/by_name`, a `layout` event, caps/num lock.
  - `river-input-management-v1`: seats and device assignment.
  - `river-libinput-config-v1`: every libinput knob with support/default/current events.
  - `river-layer-shell-v1`: layer focus policy.
- **User-facing IPC:** whatever the chosen WM provides. River itself promises "We do not break window managers" (RV README.md).

---

## 6. Wayfire 0.11.0 (ipc and ipc-rules plugins)

### 6.1 Transport

| Aspect | Detail | Source |
|---|---|---|
| Socket | `$XDG_RUNTIME_DIR/wayfire-$WAYLAND_DISPLAY-.socket`, exported as `WAYFIRE_SOCKET`. Override with `_WAYFIRE_SOCKET`. Fallback `/tmp/wayfire-…-pid.socket`. | WF plugins/ipc/ipc.cpp:347-364 |
| Framing | u32 length (native endian) + JSON. Requests are `{"method": "...", "data": {...}}`; replies are JSON objects (`{"result":"ok"}` or `{"error": "..."}`). Maximum message size 1 MiB. | WF ipc.cpp:148, 229-232, 316-324, 380-384 |
| Model | Non-blocking client fds, handled on the main loop | WF ipc.cpp:91-118 |
| Back-pressure | `write_exact` treats any `write()<=0`, **including EAGAIN on the non-blocking fd**, as fatal and shuts the client down. A slow reader is dropped as soon as its socket buffer fills. | WF ipc.cpp:294-334 |
| Discovery | Built-in `list-methods`. Methods are namespaced by plugin, e.g. `window-rules/…`, `vswitch/…`, `wm-actions/…`. Loaded plugins register and unregister their methods dynamically. | WF plugins/ipc/wayfire/plugins/ipc/ipc-method-repository.hpp:121 |
| Subscribe | `window-rules/events/watch {events?:[…]}`. With no list, all auto-registered events are sent. Names ending in `#` are custom plugin events. Compositor signals are connected only while someone listens (ref-counted). There is **no snapshot**. | WF plugins/ipc-rules/ipc-events.hpp:25, 180-220 |
| Blocking hook | `view-pre-map` (opt-in) plus `window-rules/unblock-map`: an external client can hold a window's map transaction to apply rules first | WF ipc-events.hpp:20-35 |
| Versioning | `wayfire/configuration` returns `wayfire-version`, `api-version` (plugin ABI), plugin paths. No IPC compatibility statement was found. | WF plugins/ipc-rules/ipc-utility-methods.hpp:59-67 |
| Client library | pywayfire (github.com/WayfireWM/pywayfire, v4.0) | tags |

### 6.2 Methods (all registered names)

| Method | Params and notes | Source |
|---|---|---|
| list-methods | – | ipc-method-repository.hpp:121 |
| window-rules/list-views, view-info{id}, get-focused-view | View JSON (6.4) | ipc-rules.cpp:28,31,37 |
| window-rules/list-outputs, output-info{id}, get-focused-output | `{id, name, geometry, workarea, wset-index, workspace{x,y,grid_width,grid_height}}` | ipc-rules.cpp:29,32,38; ipc-rules-common.hpp:24-33 |
| window-rules/list-wsets, wset-info{id} | `{index, name, output-id, output-name, workspace{…}}` | ipc-rules.cpp:30,33; common.hpp:224-233 |
| window-rules/get_cursor_position | `{pos{x,y}}` | ipc-rules.cpp:34 |
| window-rules/configure-view | `{id, output_id?, geometry?{x,y,width,height}, sticky?, tiled-edges?, fullscreen?}` | ipc-rules.cpp:35, 266-330 |
| window-rules/focus-view{id}, close-view{id} | | ipc-rules.cpp:36,39 |
| window-rules/set-view-property / get-view-property | `{id, property, value}`: arbitrary typed per-view properties | ipc-rules.cpp:40-41, 142-240 |
| window-rules/events/watch, window-rules/unblock-map | see 6.1 | ipc-events.hpp:25-26 |
| input/list-devices, input/configure-device | | ipc-input-methods.hpp:16-17 |
| wayfire/configuration, create-headless-output{width,height}, destroy-headless-output, get-config-option{option}, list-config-options, set-config-options{section/opt: value…}, reload-config-metadata, reload-plugins, get-keyboard-state, set-keyboard-state{layout-index} | runtime config get and set | ipc-utility-methods.hpp:33-42 |
| vswitch/set-workspace{x, y, output-id, view-id?}, vswitch/send-view{x, y, view-id} | workspaces form a grid | vswitch.cpp:576-592, 641-643 |
| wm-actions/set-minimized, set-always-on-top, set-fullscreen, set-sticky {view_id, state}; send-to-back, bring-to-front | minimize, z-order, pin | wm-actions.cpp:421-426, 444-445 |
| wf/alpha/set-view-alpha, get-view-alpha | opacity | single_plugins/alpha.cpp:54-55 |
| wsets/set-output-wset, wsets/send-view-to-wset | workspace sets | single_plugins/wsets.cpp:34-35 |
| simple-tile/get-layout, set-layout, set-show-maximized | | tile/tile-plugin.cpp:441-443 |
| command/register-binding{binding, mode?: press\|release\|repeat, exec-always?, call-method?+call-data? \| command?}, unregister-binding{binding-id}, clear-bindings | **Runtime keybinds.** When neither call-method nor command is given, the binding is tied to the client's lifetime and firing it sends `{"event":"command-binding","binding-id":N}` to that client. | single_plugins/command.cpp:321-323, 337-405 |
| Activators (triggered by calling the name) | `scale/toggle`, `scale/toggle_all`, `expo/toggle`, `cube/activate`, `cube/rotate_left/right`, `grid/slot_*`, `grid/restore`, `wm-actions/toggle_showdesktop`, `wayfire-shell/toggle_menu` | scale.cpp:1492; expo.cpp:784; cube.cpp:775-777; grid.cpp:57-105; wm-actions.cpp:415; wayfire-shell.cpp:603 |
| stipc/* (**test plugin**) | `feed_key{key,state}`, `feed_button`, `move_cursor`, `touch`, `touch_release`, `tablet/*`, `run`, `ping`, `get_display`, `layout_views`, `create/destroy_wayland_output`, `delay_next_tx`, `get_xwayland_pid/display` | plugins/ipc/stipc.cpp:291-309, 451-470 |

### 6.3 Events

Source: ipc-events.hpp:132-157. Each event's payload is `{event, view|output|…}` with full JSON objects.

- **View events:** `view-mapped`, `view-unmapped`, `view-set-output`, `view-geometry-changed`, `view-wset-changed`, `view-focused`, `view-title-changed`, `view-app-id-changed`, `view-tiled`, `view-minimized`, `view-fullscreen`, `view-sticky`, `view-always-on-top`, `view-workspace-changed`.
- **Other built-in events:** `plugin-activation-state-changed`, `output-gain-focus`, `keyboard-modifier-state-changed`, `output-added`, `output-removed`, `output-layout-changed`, `output-wset-changed`, `wset-workspace-changed`.
- **Opt-in and dynamic:** `view-pre-map` (opt-in), `command-binding`, and `<name>#` custom events.

### 6.4 View JSON fields (ipc-rules-common.hpp:181-211)

- Identity: `id, pid, title, app-id, parent`.
- Geometry: `base-geometry, geometry, bbox, min-size, max-size`.
- Placement: `output-id, output-name, wset-index`.
- Classification: `role` (toplevel, unmanaged, desktop-environment), `layer` (background, bottom, workspace, top, unmanaged, overlay, dew), `type` (toplevel, x-or, unmanaged, background, panel, overlay).
- State: `last-focus-timestamp, mapped, tiled-edges, fullscreen, minimized, activated, sticky, focusable, always-on-top`.
- `list-views` includes layer-shell views (role `desktop-environment`).
- **There is no icon field.**

---

## 7. Merged capability matrix

**Legend.**
- "–" means not available over IPC.
- KWin: **D:** = D-Bus; **S:** = scripting (in-process JS or QML, reachable externally only via `loadScript`); **P:** = Wayland protocol.
- river: **RC** = river-classic riverctl or status; **R4** = river 0.4 WM protocol (available only to the WM process).
- Use column: **●●●** = consumed by stock bar or shell integrations (verified in the source of WB 0.15.0 or QS 0.3.1, marked [WB] or [QS]). **●●** = common in keybinds, scripts and third-party tools (my judgment). **●** = niche or debug (my judgment).

### 7.1 Windows: query and properties

| Capability | Hyprland | niri | sway (/i3) | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| List windows | `clients` (-a) | `Windows` | `GET_TREE` (walk) | D: – (only getWindowInfo by uuid); S: `workspace.windowList()`; P: plasma-window-management | RC: – (river-status gives only the focused title); R4: `window` events | `window-rules/list-views` | ●●● [WB][QS] |
| Focused window | `activewindow` | `FocusedWindow` | tree `focused` | S: `workspace.activeWindow` | RC: `focused_view(title)` | `get-focused-view` | ●●● [WB] |
| Get window by id | via selector (`getprop` only) | – (filter Windows) | `[con_id=]` criteria | D: `getWindowInfo(uuid)` | – | `view-info{id}` | ●● |
| Interactive pick | – (`kill` mode only) | `PickWindow` | – | D: `queryWindowInfo` | – | – | ● |
| Stable id | `address` (pointer), `stableId` | `id` u64 | `id` + `foreign_toplevel_identifier` | `internalId` uuid | R4: `identifier` (= ext-foreign-toplevel) | `id` | ●●● |
| Title / app id | `title`, `class`, `initialTitle`, `initialClass` | `title`, `app_id` | `name`, `app_id` / `window_properties.class` | `caption`, `resourceClass`, `desktopFileName` | R4 `title`, `app_id` | `title`, `app-id` | ●●● |
| PID | `pid` | `pid` | `pid` | `pid` | R4 `unreliable_pid` | `pid` | ●● |
| **Icon** | – | – | – | S: `icon` (QIcon); P: `themed_icon_name` + `get_icon(fd)` | – | – | ●●● (bars resolve app_id → .desktop Icon= client-side: WB src/util/icon_loader.cpp:34-46) |
| Geometry | `at`, `size` (goal) | `layout.*` (tile and window sizes, view-relative position) | `rect`, `window_rect`, `deco_rect`, `geometry` | `frameGeometry`, `clientGeometry`, … | R4 `dimensions` | `geometry`, `base-geometry`, `bbox` | ●● |
| Workspace / output of window | `workspace{id,name}`, `monitor` | `workspace_id` | tree parent | `desktops`, `output` | RC `view_tags` | `wset-index`, `output-id`, workspace via events | ●●● |
| Floating / fullscreen / maximized | `floating`, `fullscreen` (0-3), `fullscreenClient` | `is_floating` (fullscreen not exposed) | `type=floating_con`, `fullscreen_mode` | `fullScreen`, `maximizeMode` | R4 requested and informed states | `tiled-edges`, `fullscreen` | ●● |
| Minimized | – (event only) | – | – | `minimized` | R4 minimize_requested | `minimized` | ●● |
| Urgent | event only (not in JSON) | `is_urgent` | `urgent` | `demandsAttention` | RC `urgent_tags` | – | ●●● [WB][QS] |
| Pinned / sticky | `pinned` | – | `sticky` | `onAllDesktops` | – | `sticky` | ●● |
| XWayland / shell | `xwayland` | – | `shell` | S: window type flags | – | `type: x-or` | ● |
| Focus recency | `focusHistoryID` | `focus_timestamp` | `focus[]` order | `stackingOrder` | – | `last-focus-timestamp` | ●● (Alt-Tab) |
| Tags / marks | `tags[]`, `grouped[]` | – | `marks[]` | `tag` | – | view properties (typed kv) | ● |
| Idle inhibiting | `inhibitingIdle` | – | `inhibit_idle`, `idle_inhibitors` | – | – | – | ● |
| Extra | `contentType`, `xdgTag`, `swallowing`, `tearingHint` | `pos_in_scrolling_layout` | sandbox_*, `tag`, `max_render_time` | `skipTaskbar`, `keepAbove`, `layer`, `excludeFromCapture` | R4 `presentation_hint`, `capture_sessions` | `role`, `layer`, `focusable` | ● |

### 7.2 Windows: actions

| Action | Hyprland | niri | sway (/i3) | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| Focus | `focuswindow <sel>` | `FocusWindow{id}` | `[criteria] focus` | S: `workspace.activeWindow=`; D: KRunner WindowsRunner | RC `focus-view dir`; R4 `focus_window` | `focus-view{id}` | ●●● |
| Directional focus / cycle | `movefocus`, `cyclenext` | many Focus* | `focus dir` | S slots `slotSwitchWindow*` | RC `focus-view` | – | ●●● |
| Close (graceful) | `killactive` / `closewindow` | `CloseWindow{id?}` | `kill` | S: `closeWindow()`; kglobalaccel "Window Close" | RC `close`; R4 `close` | `close-view` | ●●● |
| Kill (SIGKILL) | `forcekillactive` / `killwindow`, `signalwindow`, `kill` (click mode) | – | – | D: `killWindow()` (click mode) | – | – | ●● |
| Move (absolute / relative) | `moveactive` / `movewindowpixel` (exact or delta or %), `centerwindow` | `MoveFloatingWindow{x,y}` (fixed or %), `CenterWindow` | `move position x y` / `center` / `cursor`, `move dir px` | S: `frameGeometry=` | RC `move`, `snap`; R4 node `set_position` | `configure-view{geometry}` | ●● |
| Resize | `resizeactive` / `resizewindowpixel` | `SetWindowWidth/Height`, `SetColumnWidth`, presets | `resize grow/shrink/set` | S: `frameGeometry=` | RC `resize`; R4 `propose_dimensions` | `configure-view{geometry}` | ●● |
| Float toggle | `togglefloating` / `setfloating` / `settiled` | `ToggleWindowFloating`, `MoveWindowToFloating/Tiling` | `floating toggle` | n/a (quick tile slots) | RC `toggle-float` | `configure-view{tiled-edges}` | ●● |
| Fullscreen | `fullscreen 0`, `fullscreenstate` | `FullscreenWindow`, `ToggleWindowedFullscreen` | `fullscreen [global]` | S: `fullScreen=` | RC `toggle-fullscreen`; R4 `fullscreen` | `set-fullscreen`, `configure-view{fullscreen}` | ●● |
| Maximize | `fullscreen 1` | `MaximizeWindowToEdges`, `MaximizeColumn` | – | S: `setMaximize(v,h)`, slots | R4 inform_maximized | `configure-view{tiled-edges=15}` | ●● |
| Minimize | – | – | – (scratchpad is the analogue) | S: `minimized=`, `slotWindowMinimize` | – | `wm-actions/set-minimized` | ●● |
| Pin / sticky | `pin` | – | `sticky toggle` | S: `onAllDesktops=` | – | `set-sticky` | ●● |
| Opacity | `setprop <w> opacity …` | `ToggleWindowRuleOpacity` | `opacity set\|plus\|minus` | S: `opacity=` | – | `wf/alpha/set-view-alpha` | ● |
| Z-order | `alterzorder top\|bottom` | – | – | S: `raiseWindow`, `keepAbove/Below`, `constrain` | R4 `place_top/bottom/above/below` | `bring-to-front`, `send-to-back`, `set-always-on-top` | ●● |
| Move to workspace | `movetoworkspace[silent] ws,win` | `MoveWindowToWorkspace{window_id,reference,focus}` | `move container to workspace` | S: `desktops=`, slots | RC `set-view-tags`, `toggle-view-tags` | `vswitch/send-view` | ●●● |
| Move to output | `movewindow mon:X` | `MoveWindowToMonitor{id,output}` | `move container to output` | S: `sendClientToScreen` | RC `send-to-output` | `configure-view{output_id}` | ●● |
| Swap | `swapwindow`, `swapnext` | `SwapWindowLeft/Right` | `swap container with …` | – | RC `swap` | – | ●● |
| Set window property | `setprop` / `getprop` (about 40 props) | – | `mark`, `title_format`, `border`… | S: rw props | – | `set/get-view-property` | ● |
| Urgent set | – | `Set/Unset/ToggleWindowUrgent` | `urgent enable` | S: `demandsAttention=` | – | – | ● |
| Groups / tabs | 12 group dispatchers | `ToggleColumnTabbedDisplay`, Consume/Expel | `layout tabbed` | – | – | – | ●● |

### 7.3 Workspaces

| Capability | Hyprland | niri | sway (/i3) | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| List | `workspaces` (+ `workspacerules`) | `Workspaces` | `GET_WORKSPACES` | D: `VirtualDesktopManager.desktops`; S: `workspace.desktops` | RC: 32-bit tag masks (`focused_tags`, `view_tags`, `urgent_tags`) | `list-wsets` + per-output grid | ●●● [WB][QS] |
| Active | `activeworkspace`, `monitors[].activeWorkspace` | `is_active`, `is_focused` | `focused`, `visible` | D: `current`; S: `currentDesktopForScreen` | RC `focused_tags` | `output-info.workspace{x,y}` | ●●● |
| Switch | `workspace <sel>`, `focusworkspaceoncurrentmonitor` | `FocusWorkspace{Id\|Index\|Name}`, Up/Down/Previous | `workspace name\|prev\|next\|back_and_forth` | D: `setCurrentDesktop(i)`, `current=`; S: `currentDesktop=` | RC `set-focused-tags`, `toggle-focused-tags`, `focus-previous-tags` | `vswitch/set-workspace{x,y,output-id}` | ●●● [WB] |
| Create | implicit on switch; persistent via rules | implicit (dynamic) | implicit | D: `createDesktop(pos,name)` | n/a (fixed tags) | n/a (config grid) | ● |
| Rename | `renameworkspace id name` | `SetWorkspaceName`, `UnsetWorkspaceName` | `rename workspace a to b` | D: `setDesktopName` | – | – | ●● |
| Remove | automatic | automatic | automatic | D: `removeDesktop` | – | – | ● |
| Reorder | – | `MoveWorkspaceToIndex`, Up/Down | – | S: `moveDesktop` | – | – | ● |
| Move to output | `moveworkspacetomonitor`, `movecurrentworkspacetomonitor`, `swapactiveworkspaces` | `MoveWorkspaceToMonitor{output,reference}` | `move workspace to output` | S: per-screen desktop | – | `wsets/set-output-wset` | ●● |
| Special / scratchpad | `togglespecialworkspace`, `movetoworkspace special:x`, `activespecial` events | – | `scratchpad show`, `move scratchpad`, `scratchpad_state` | – | – | – | ●● [WB sway scratchpad] |

### 7.4 Outputs

| Capability | Hyprland | niri | sway | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| List and info | `monitors [all]` | `Outputs`, `FocusedOutput` | `GET_OUTPUTS` | D: `activeOutputName`; S: `screens`; (kscreen) | R4 `river_output_v1` position and dimensions | `list-outputs`, `output-info`, `get-focused-output` | ●●● [QS] |
| Focus output | `focusmonitor` | `FocusMonitor*` | `focus output` | S slots | RC `focus-output` | – | ●● |
| Mode / custom / modeline | `keyword monitor …` (legacy) / Lua `hl.monitor` | `Output{Mode\|CustomMode\|Modeline}` | `output mode\|modeline` | – (kscreen-doctor) | – (wlr-randr) | `set-config-options` (output section) | ●● |
| Scale / transform / position | as above | `Scale` / `Transform` / `Position` | `output scale\|transform\|position` | – | – | config options | ●● |
| VRR | monitor rule; `vrr` field | `Vrr{vrr,on_demand}`; `vrr_supported/enabled` | `adaptive_sync`; `adaptive_sync_status` | – | – | config | ● |
| DPMS / power | `dpms on\|off\|toggle [mon]`; `dpmsStatus` | `PowerOff/OnMonitors`, `Output{Off\|On}` | `output power`; `power` field | – | – (wlr-output-power-management) | – | ●● |
| Enable / disable | monitor rule `disable` | `Output Off/On` | `output enable\|disable\|toggle` | – | – | config | ● |
| Mirror | monitor rule `mirror`; `mirrorOf` | – | – | – | – | – | ● |
| Virtual / headless output | `output create/remove` | – | – | – | – | `create/destroy-headless-output` | ● |
| HDR / color / tearing | `colorManagementPreset`, `sdr*`, `activelyTearing` | – | `hdr`, `color_profile`, `render_bit_depth`, `allow_tearing`, `max_render_time` | – | RC `allow-tearing` | – | ● |

### 7.5 Input

| Capability | Hyprland | niri | sway | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| Device list | `devices` | – | `GET_INPUTS`, `GET_SEATS` | D: InputDeviceManager and per-device InputDevice | RC `list-inputs`, `list-input-configs` | `input/list-devices` | ●● |
| Device config at runtime | `keyword device[…]` / Lua | – | `input <id> …` | D: InputDevice rw props (105) | RC `input <name> …`; R4 libinput-config | `input/configure-device` | ●● |
| Keyboard layouts query | `devices.keyboards[].layout/active_keymap/active_layout_index` | `KeyboardLayouts` | `xkb_layout_names`, `xkb_active_layout_*` | D: `getLayoutsList`, `getLayout` | R4 xkb-config `layout` | `wayfire/get-keyboard-state` | ●●● [WB language modules] |
| Switch layout | `switchxkblayout <dev\|all> next\|prev\|N` | `SwitchLayout{Next\|Prev\|Index}` | `input <id> xkb_switch_layout` | D: `setLayout`, `switchToNext/Previous` | R4 `set_layout_by_index/name` | `set-keyboard-state{layout-index}` | ●●● |
| Cursor position | `cursorpos` | – | – | S: `workspace.cursorPos` (+ signal) | R4 `pointer_position` | `get_cursor_position` | ●● |
| Warp / move cursor | `movecursor x y`, `movecursortocorner` | – | `seat - cursor set\|move` (deprecated) | – (EIS only) | R4 `pointer_warp`; RC `set-cursor-warp` (policy only) | `stipc/move_cursor` (test plugin) | ●● |
| Synthetic key press | `sendshortcut`, `sendkeystate` (to a window), `pass` | – | – | D: EIS `connectToEIS` (restricted) | – | `stipc/feed_key` (test plugin) | ●● (most people use wtype or ydotool) |
| Synthetic click / scroll | `sendshortcut … mouse:272` (button to a window) | – | `seat cursor press\|release buttonN` (button4-7 = scroll; deprecated) | D: EIS | – | `stipc/feed_button`, touch, tablet | ● |
| Type text | – | – | – | EIS | – | – | ● |
| List keybinds | `binds` (full JSON), `globalshortcuts` | – (`ShowHotkeyOverlay` UI only) | – (`GET_CONFIG` raw text; `GET_BINDING_MODES`) | KGA D-Bus (components and shortcuts) | – | – | ●● |
| Add / remove keybinds at runtime | `keyword bind/unbind` (legacy) / `eval hl.bind` (Lua) | – | `bindsym` / `unbindsym` / `bindswitch` / `bindgesture` via RUN_COMMAND | S: `registerShortcut`; KGA `setShortcut` | RC `map` / `unmap` / `map-pointer` / `map-switch`; R4 xkb-bindings | `command/register-binding` (client-owned, delivers an event), `unregister-binding`, `clear-bindings` | ●● |
| Invoke a named action | `dispatch <name>` | `Action` | RUN_COMMAND | KGA `invokeShortcut(name)` (75 KWin actions) | RC riverctl | activators `scale/toggle` etc. | ●●● |
| Submaps / modes | `submap` dispatcher and request, `submap` event, `binds[].submap` | – | `mode`, `GET_BINDING_STATE`, `mode` event | – | RC `declare-mode`, `enter-mode`, status `mode` | – | ●●● [WB] |
| Shortcut inhibit toggle | – | `ToggleKeyboardShortcutsInhibit` | `seat … shortcuts_inhibitor` | – | – | – | ● |

### 7.6 Config

| Capability | Hyprland | niri | sway | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| Reload | `reload [full-reset]` | `LoadConfigFile{path?}` (also switches file) | `reload` | D: `reconfigure()` | – (init is a script) | `reload-plugins`, `reload-config-metadata` | ●● |
| Get option | `getoption` (typed JSON + `set`) | – | `GET_CONFIG` (raw text only) | S: `readConfig` (script's own) | – | `get-config-option`, `list-config-options` | ●● |
| Set option at runtime | `keyword` (legacy), `eval hl.config{}` (Lua) | – | any config command via RUN_COMMAND | KConfig + `reconfigure` | RC riverctl | `set-config-options` | ●● |
| Option schema / descriptions | `descriptions` | – (json-schema of the IPC only) | – | – | – | `list-config-options` | ● |
| Config errors | `configerrors`, `seterror` | `ConfigLoaded{failed}` event | RUN_COMMAND error objects; swaynag | – | – | method errors | ●● |
| Eval / scripting | `eval`, `repl` (Lua) | – | – | D: `loadScript` + `run` (JS) | – | – | ●● |
| Plugins | `plugin load/unload/list` | – | – | D: Plugins `LoadPlugin` / `UnloadPlugin`; Effects load/toggle | – | `reload-plugins`; `list-methods` | ● |

### 7.7 Session, layers, capture, misc

| Capability | Hyprland | niri | sway | KWin | river | Wayfire | Use |
|---|---|---|---|---|---|---|---|
| Exit | `exit` | `Quit{skip_confirmation}` | `exit` | D: Session `quit` (session manager use) | RC `exit`; R4 `exit_session` | – | ●● |
| Lock state | `locked` | – | – | – (org.freedesktop.ScreenSaver is outside KWin) | R4 `session_locked/unlocked` | – | ●● |
| Idle inhibit / force idle | `inhibitingIdle` field, `forceidle` | – | `inhibit_idle` cmd and fields | – | – | – | ● |
| Layer surfaces | `layers` (+ geometry, pid), `openlayer/closelayer` | `Layers` (ns, output, layer, kb mode) | – | – | – | `list-views` role `desktop-environment` | ●● |
| Screenshot | – (external: screencopy / hyprland-toplevel-export) | `Screenshot`, `ScreenshotScreen`, `ScreenshotWindow` (+ path) | – | D: ScreenShot2 (window, area, screen, interactive, workspace → fd) | – | – | ●● |
| Screenshot event | – | `ScreenshotCaptured{path}` | – | – | – | – | ● |
| Screencast state | `screencast(v2)` events | `Casts` + `CastsChanged` / `CastStartedOrChanged` / `CastStopped`, `StopCast`, dynamic target | – | – | R4 `capture_sessions` count | – | ●● (privacy indicators) |
| Color picker | – | `PickColor` | – | D: ColorPicker `pick()` | – | – | ● |
| Version | `version`, `status` | `Version` | `GET_VERSION` | D: `supportInformation` | – | `wayfire/configuration` | ●● |
| OSD / notifications | `notify`, `dismissnotify` | – | (swaynag, external) | – | – | – | ● |
| Custom / user events | `dispatch event <data>` → `custom>>` | – | `SEND_TICK` payload | – | – | `name#` custom events | ● |
| Overview / exposé | – | `ToggleOverview`, `OverviewState` + event | – | Effects `toggleEffect` / kglobalaccel | – | `scale/toggle`, `expo/toggle` | ●● |
| Spawn | `exec` (+ rules), `execr` | `Spawn`, `SpawnSh` | `exec` | – | RC `spawn` | `stipc/run` | ●●● |
| Show desktop | – | – | – | D: `showDesktop(b)` | – | `wm-actions/toggle_showdesktop` | ● |

### 7.8 Events matrix

| Event class | Hyprland socket2 | niri | sway/i3 | KWin | river | Wayfire |
|---|---|---|---|---|---|---|
| Window opened | `openwindow` | `WindowOpenedOrChanged` | window `new` | S `windowAdded`; P | R4 `window` | `view-mapped` |
| Window closed | `closewindow`, `kill` | `WindowClosed` | window `close` | S `windowRemoved` | R4 `closed` | `view-unmapped` |
| Focus changed | `activewindow(v2)` | `WindowFocusChanged` | window `focus` | S `windowActivated` | RC `focused_view` | `view-focused` |
| Title / app id changed | `windowtitle(v2)` / – | `WindowOpenedOrChanged` | window `title` | S per-window signals | R4 `title` / `app_id` | `view-title-changed`, `view-app-id-changed` |
| Window moved to workspace / output | `movewindow(v2)` | `WindowOpenedOrChanged` | window `move` | S | RC `view_tags` | `view-workspace-changed`, `view-wset-changed`, `view-set-output` |
| Geometry changed | – | `WindowLayoutsChanged` | – | S | R4 `dimensions` | `view-geometry-changed` |
| Float / fullscreen / pin / min / urgent | `changefloatingmode`, `fullscreen`, `pin`, `minimized`, `urgent` | `WindowUrgencyChanged` | window `floating`, `fullscreen_mode`, `urgent`, `mark` | S | R4 *_requested | `view-tiled`, `view-fullscreen`, `view-sticky`, `view-minimized`, `view-always-on-top` |
| Workspace created / destroyed | `createworkspace(v2)`, `destroyworkspace(v2)` | `WorkspacesChanged` | workspace `init`, `empty` | D `desktopCreated`, `desktopRemoved` | – | – |
| Workspace activated | `workspace(v2)`, `focusedmon(v2)` | `WorkspaceActivated`, `WorkspaceActiveWindowChanged` | workspace `focus` | D `currentChanged`; S `currentDesktopChanged` | RC `focused_tags` | `wset-workspace-changed`, `output-wset-changed` |
| Workspace renamed / moved / urgent | `renameworkspace`, `moveworkspace(v2)`, `changeworkspaceid` | `WorkspacesChanged`, `WorkspaceUrgencyChanged` | `rename`, `move`, `urgent` | D `desktopDataChanged` | RC `urgent_tags` | – |
| Special workspace | `activespecial(v2)` | – | – | – | – | – |
| Output added / removed / changed | `monitoradded(v2)`, `monitorremoved(v2)` | – (only via Outputs polling) | `output` (unspecified) | S `screensChanged` | R4 `output`, `removed` | `output-added`, `output-removed`, `output-layout-changed`, `output-gain-focus` |
| Keyboard layout | `activelayout` | `KeyboardLayoutSwitched`, `KeyboardLayoutsChanged` | input `xkb_layout`, `xkb_keymap` | D `layoutChanged`, `layoutListChanged` | R4 xkb `layout` | `keyboard-modifier-state-changed` (modifiers) |
| Input device hotplug | – | – | input `added`, `removed`, `libinput_config` | D `deviceAdded`, `deviceRemoved` | R4 `input_device` | – |
| Submap / mode | `submap` | – | `mode` | – | RC `mode` | – |
| Binding fired | – (Lua `input.keyboard.key`) | – | `binding` | – | R4 xkb binding `pressed` | `command-binding` |
| Config reloaded | `configreloaded` | `ConfigLoaded{failed}` | workspace `reload`, barconfig | D `reloadConfig` | – | – |
| Layers | `openlayer`, `closelayer` | – | – | – | – | `view-mapped` (DE role) |
| Screencast / screenshot | `screencast(v2)` | Cast* events, `ScreenshotCaptured` | – | – | R4 `capture_sessions` | – |
| Lock / shutdown | – | – | `shutdown` | – | R4 `session_locked` | – |
| Custom / barrier | `custom`, `bell` | – | `tick` | `showingDesktopChanged` | – | `name#`, `plugin-activation-state-changed` |

### 7.9 Transport comparison

| | Hyprland | niri | sway / i3 | KWin | river-classic / 0.4 | Wayfire |
|---|---|---|---|---|---|---|
| Endpoint and discovery | `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` and `.socket2.sock`; multiple instances via lock files | `$NIRI_SOCKET` | `$SWAYSOCK` / `$I3SOCK`, `--get-socketpath` | session bus `org.kde.KWin` (+ `org.kde.keyboard`, `org.kde.kglobalaccel`) | Wayland globals | `$WAYFIRE_SOCKET` |
| Encoding | text commands, ad-hoc text or JSON replies (`-j`), comma-separated events | JSON (serde enums: `{"Action":{"FocusWorkspace":{"reference":{"Index":2}}}}`) | binary header + JSON | D-Bus typed | Wayland wire | u32 length + JSON |
| Framing | one request per connection, close | newline-delimited, many per connection | length-prefixed, pipelined | D-Bus | Wayland | length-prefixed |
| Errors | free-text strings | `{"Err":"..."}` | `{success:false,error,parse_error}` per command | D-Bus errors | `failure(msg)` | `{"error":"..."}` |
| Batching | `--batch` (`;`) | none | `,` and `;` chains | none | none (R4 manage sequence is atomic) | none |
| Subscribe | separate socket, all events | `EventStream` on a dedicated connection | `SUBSCRIBE [names]` on any connection | D-Bus signal match rules | Wayland objects | `events/watch [names]` |
| Initial snapshot | no | **yes** (full state as events) | no (tick `first` only) | no (read properties) | yes (Wayland bind semantics) | no |
| Slow subscriber | disconnect at 64 queued | disconnect at 64 queued | sway: disconnect at 4 MB; i3: 10 s stall | dbus-daemon limits | Wayland buffer rules (client killed on overflow) | disconnect on first EAGAIN |
| Payload limits | events truncated to 1024 B, newlines stripped | none | none (4 MB buffer) | – | – | 1 MiB |
| Compatibility promise | none; v2-suffixed events | additive JSON, no renames or removals; pin crate version | undocumented fields may be removed; magic string changes only on breaking changes | interface name suffix + `Version` property | protocol `since=` versions; "we do not break WMs" | none found |
| Introspection | `descriptions` (options) | schemars JSON Schema feature | – | D-Bus introspection | protocol XML | `list-methods` |
| Access control | peer pid logged, Hyprland permission system | none (socket fs perms) | none (a TODO comment in SUBSCRIBE) | `X-KDE-DBUS-Restricted-Interfaces` | WM global advertised only to the WM | none |

### 7.10 Evidence of what real clients use

| Client | Compositor | Uses | Source |
|---|---|---|---|
| WB 0.15.0 | Hyprland | Requests: `workspaces`, `activeworkspace`, `clients`, `monitors`, `workspacerules`, `devices`; dispatchers: `workspace`, `focusworkspaceoncurrentmonitor`, `togglespecialworkspace`. Events: `activelayout, activespecial, activewindow(v2), changefloatingmode, closewindow, configreloaded, createworkspacev2, destroyworkspacev2, focusedmon(v2), fullscreen, movewindow(v2), moveworkspacev2, openwindow, renameworkspace, submap, urgent, windowtitlev2, workspace(v2)` | WB src/modules/hyprland/*.cpp |
| WB | niri | Events `WorkspacesChanged, WorkspaceActivated, WorkspaceActiveWindowChanged, WorkspaceUrgencyChanged, WindowsChanged, WindowOpenedOrChanged, WindowClosed, WindowFocusChanged, KeyboardLayoutsChanged, KeyboardLayoutSwitched`; action `FocusWorkspace` | WB src/modules/niri/*.cpp |
| WB | sway | `GET_TREE`, `GET_WORKSPACES`, `GET_INPUTS`, `GET_BAR_CONFIG`, `RUN_COMMAND`; subscribes to workspace, window, mode, input, binding, barconfig_update, bar_state_update | WB src/modules/sway/*.cpp |
| WB | river-classic | river-status (output and seat) and river-control | WB src/modules/river/*.cpp |
| WB | Wayfire | `list-views, list-outputs, list-wsets, get-focused-view, get-focused-output, vswitch/set-workspace, events/watch` with view-*, output-*, wset-* events | WB src/modules/wayfire/*.cpp |
| QS 0.3.1 | Hyprland | `j/status` (to detect Lua vs hyprlang, which changes the dispatch syntax), `j/workspaces`, `j/clients`, `j/monitors`; events `configreloaded, monitoraddedv2, monitorremoved, createworkspacev2, destroyworkspacev2, focusedmon, workspacev2, moveworkspacev2, renameworkspace, fullscreen, openwindow, closewindow, movewindowv2, windowtitlev2, activewindowv2, urgent`. It also carries code to tolerate events arriving before `openwindow`. Exposes `Hyprland.dispatch()` and `rawEvent`. | QS src/wayland/hyprland/ipc/connection.cpp:77-805; qml.hpp:22-89 |
| QS | sway/i3 | `GET_WORKSPACES`, `GET_OUTPUTS`, `RUN_COMMAND`; subscribes to workspace and output | QS src/x11/i3/ipc/controller.cpp:34-306 |
| QS | generic | wlr-foreign-toplevel (toplevels), ext-workspace-v1 (WindowManager module), screencopy through hyprland-toplevel-export, ext-image-copy-capture or wlr-screencopy. **No niri module in v0.3.1.** | QS src/wayland/toplevel, windowmanager/module.md, screencopy |
| KDT | KWin | Per-call generated JS through `org.kde.kwin.Scripting.loadScript`, run, then unload | KDT src/lib.rs:147-189; README |

---

## 8. Observations for the Skarn IPC design (taken from the inventory above)

1. **Nobody sends icons over the IPC socket.**
   - Hyprland, niri, sway, Wayfire and river give an app id / class. Bars then look up `.desktop` files on their own side (WB icon_loader.cpp).
   - Only KWin serves icons, through its Plasma Wayland protocol: a themed name first, pixels on demand through an fd (KW plasmawindowmanagement.cpp:511-523). KWin is also the only one implementing xdg-toplevel-icon-v1.
   - A "fetch the icon" feature beyond `app_id` + `desktop_entry` would go further than every compositor surveyed. The KWin pattern (themed name, else pixels on a side channel) is the precedent.
2. **Initial snapshot on subscribe exists only in niri** (and implicitly in the Wayland-protocol designs).
   - Hyprland, sway, i3 and Wayfire all force a subscribe-then-query race. QS carries code to tolerate Hyprland events that arrive before `openwindow` (QS connection.cpp:548-575).
3. **Every socket IPC disconnects slow subscribers:** Hyprland and niri at 64 queued events, sway at 4 MB, i3 after a 10 s stall, Wayfire on the first EAGAIN. None offers resume or coalescing.
4. **Stable window identity:**
   - sway (`foreign_toplevel_identifier`) and river 0.4 (`identifier`) expose ext-foreign-toplevel-list identifiers.
   - Hyprland needed a separate Wayland protocol (hyprland-toplevel-mapping-v1) because its `address` is a reusable pointer.
   - niri's `id` explicitly promises no ordering and no guarantee against wrapping.
5. **Escaping and truncation hazards** are all in Hyprland socket2: comma-joined titles without escaping, 1024-byte truncation, newline stripping. JSON streams (niri, sway, Wayfire) avoid this.
6. **Synchronous request handling** on the compositor thread is documented as a freeze risk in Hyprland (5 s poll).
7. **Batching:** only Hyprland (`--batch`) and i3/sway (command chains) have it. niri documents the race between requests (focus-then-close may close the wrong window) and solves it by letting actions take an explicit `id` rather than by batching. river 0.4 makes window-management state atomic per manage sequence.
8. **Runtime keybinds owned by an IPC client** with an event on trigger, removed when the client disconnects, exist only in Wayfire (`command/register-binding`).
9. **Synthetic input** is weak everywhere:
   - Hyprland sends keys and buttons *to a window* (`sendshortcut`/`sendkeystate`) and can warp the cursor (`movecursor`).
   - sway's seat cursor commands are deprecated in favour of virtual-pointer.
   - KWin only offers restricted EIS (libei).
   - Wayfire's is a test plugin.
   - niri and river-classic have none.
   - The Wayland-standard routes are virtual-keyboard, wlr-virtual-pointer and libei.
10. **Schema and introspection:** niri derives a JSON Schema from the same Rust enums that the CLI (`niri msg`) and the server use, so the three cannot drift apart. Wayfire has `list-methods`. Hyprland has `descriptions` for config options only. For a Rust/Smithay compositor, niri's model is the closest match: a serde enum crate with an exact-version pin, additive-only JSON evolution, a snapshot-then-delta event stream, and one connection per stream.