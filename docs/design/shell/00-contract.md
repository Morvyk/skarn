# 00 — Skarn shell, milestone S1: the authoritative contract

This is the one document every S1 implementer follows. It reconciles the four subsystem designs of
milestone S1 with each other and with the user's decisions:

| Doc | Subsystem | Referred to as |
|-----|-----------|----------------|
| `01-wm-protocols-workspaces.md` | workspaces (model, actions, `[workspaces]`), the rename of the capture "workspace" to "all outputs", ext-workspace-v1, wlr-foreign-toplevel-management v3, hyprland-toplevel-export v2, layer-shell fixes L1–L5, ext-session-lock, ext-idle-notify + idle-inhibit, DPMS + wlr-output-power, xdg-activation + urgency, selections (compositor-owned, primary, ext/wlr data-control), keyboard-shortcuts-inhibit, single-pixel-buffer | **01** (area WM) |
| `02-ipc.md` | the socket, JSON Lines wire, the `skarn-ipc` crate, queries, actions, the event stream, security, the synthetic-input core with `zwp_virtual_keyboard_v1` and `zwlr_virtual_pointer_v1`, window icons (with X11 `_NET_WM_ICON`), screenshots over the IPC, runtime binds, `skarn msg` | **02** (area IPC) |
| `03-screenshot.md` | the native screenshot tool: offscreen stills from the composited scene, freeze, tone mapping, the export grid, the editor in Skarn's UI kit, the worker (PNG, save, OCR), clipboard, notifications | **03** (area SHOT) |
| `04-quickshell-port-and-testing.md` | the port of the user's Quickshell shell to `~/.config/quickshell/skarn`, the headless backend, the test control socket, the `e2e/` harness, the scenario catalogue, the TTY checklist | **04** (areas QS and TEST) |
| `research/` | the six research reports the designs cite: `s1-skarn.md` ([skarn], [SKG], R-SKARN), `s1-quickshell.md` ([qs], [QS], R-QS), `s1-port.md` ([port], [PORT], R-PORT), `s1-prior-art.md` ([prior], [PRIOR], R-ART), `ipc-compositors.md` ([ipcc], [COMP], R-IPCC), `ipc-consumers.md` ([ipcu], [CONS], R-IPCI) | — |

**Precedence.** Section 0 of this contract wins over everything, then the rest of this contract,
then the design doc that owns the subsystem. Where a design doc's section is overridden, the section
starts with a **Contract** note naming the amendment. The portal contract
(`docs/design/portal/00-contract.md`) stays in force for everything S1 does not change; S1 changes
it in one place (A26).

**References.** `file:line` references in this contract are to the Skarn tree at `c3ec632`
(branch `portal`) and were checked by reading the code. 01 and 04 cite `35b43af`, 02 `7dc4f35`
and 03 `c3ec632`. Between `35b43af` and `c3ec632` only `src/config/mod.rs` past line 968 (up to 36
lines lower now), `src/main.rs` past line 5 (2 lines lower), `src/portal/supervisor.rs`,
`src/portal/tests.rs`, `config.example.toml` and five portal-crate files changed; every other file
the designs cite is identical. `smithay:` is `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/`.

**Contents.** §0 user decisions, amendments, the requirement ledger, accepted defaults, follow-ups ·
§1 global rules (threading, security, configuration, the action and bind vocabulary, naming, shared
interfaces, testing, formatting and process) · §2 work packages and implementation waves · §3 S1
exit criteria and the TTY checklist · §4 conflict log.

---

## 0. Lead decisions and amendments (final — these override everything below and 01–04)

Written on 2026-09-25, after the user decided the questions the four drafts raised, and revised on
2026-09-26 after three adversarial reviews of the contract (consistency, feasibility, requirements)
and the user's answers to them (U8–U11, A31–A37; §4 rows 50–80). Where anything later in this
contract, or in 01–04, disagrees with this section, this section wins.

### 0.1 The user's decisions

| # | Decision | Consequence |
|---|----------|-------------|
| U1 | **S1** = Skarn's shell protocols, a complete IPC, workspaces, the native screenshot tool, and the Quickshell port in `~/.config/quickshell/skarn`, which the user starts with `[general] startup = ["qs -c skarn"]`. **S2** (not designed now) = a panel drawn by Skarn, fed by a supervised Rust helper, switched by a config key `panel = true \| false` (`false` draws nothing). | S1 keeps the S2 hooks the drafts already have: `IpcState::insert_internal` (02 §25.4), the `skarn-ipc` `client` feature and `Replica`. Nothing else of S2 is built. |
| U2 | **The port:** one full-width bar at the **bottom**; the workspace pills stay; MPRIS controls only in the task hover preview; the Agents button, service and script go; Print runs Skarn's native screenshot; live hover previews through hyprland-toplevel-export on wlr-foreign-toplevel handles. | 04 §1.1 QD12, QD17, QD19–QD21 as written; WM.7 and WM.9 are required for S1. "MPRIS only in the hover preview" is about **the bar**: the control centre of U8 has its own player. |
| U3 | **The screenshot** is native, rendered by Skarn's renderer offscreen from the composited scene, saved as SDR PNG only. **Tone mapping keeps white white:** SDR-tagged surfaces come out bit-exact, exactly as in any other screenshot; only HDR-tagged surfaces are tone-mapped, each in the shader, with the identity below a knee and a smooth roll-off above it that brings the content's peak (capped at the display's peak) to 1.0, so HDR paper white lands at or just under 1.0. `"clip"` stays available. **The old flow's defaults stay:** Enter copies and saves; OCR copies the text and saves the image (`ocr_save = true`). Default path `$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png`; the user's config sets `/mnt/HDD/Pictures/Screenshots/`. | A18 (the curve) replaces 03 §6 and SH-14…SH-16; A19 sets the defaults. |
| U4 | **Workspaces:** focusing a workspace shown on another output brings it to the focused output, and the other output shows what the focused output showed before: 01's `on_other_output = "swap"`, which is what the user meant by "pull". `"pull"` and `"jump"` stay as config values. **Activating a window on a hidden workspace shows that workspace on the focused output.** | 01 W5 and W13 as written; 02's "pulled" means swap by default (A5); 04's RQ-WS-2 changes (§0.3). |
| U5 | **The IPC is complete:** everything in 02 — the niri-style snapshot then whole-object deltas, the security classes, the synthetic-input core with the virtual keyboard and `zwlr_virtual_pointer_v1`, icons including X11 `_NET_WM_ICON`, screenshots, `skarn msg`. | 02 is built in full, as amended here (16 packages). |
| U6 | **Every other "decision the user may want to revisit"** in 02 §24, 01 §20, 03 §19 (except items 1–3, which U3 decides) and 04 §7 is **accepted as the drafts propose**, unless the drafts conflict with each other or with U1–U5. | §0.4 lists each one and the few that a conflict changed. |
| U7 | **Out of S1** (follow-ups, §0.5): pinned or sticky windows and window rules (`app_id` → workspace and the like); EIS/libei and a RemoteDesktop portal; an HDR companion file for screenshots; blur and animations. | A10 removes pinning from the IPC. U10 adds to the list. |
| U8 | **The user's control centre and launcher extensions are built in S1**, in the port (they never existed in the Hyprland config). *Control centre:* at the bottom two squares, left an MPRIS player (the album cover oversized and blurred behind it; shuffle, back, play/pause, forward, loop; a seek slider on top; tabs when there are several players, playing ones first), right a minimal system monitor with speed dials in two columns (CPU and RAM usage; GPU and VRAM usage, from `nvidia-smi` on this RTX 5090); above both a wide card with the weather (current temperature, high and low, humidity, hourly temperatures, an SVG background for the weather; Open-Meteo, configurable location); above that a wide card with a doughnut clock (the ring fills as the seconds pass, `HH:MM` in the hole and `dd/MM/yyyy` below it in smaller text) and to its right the date written out ("1st January 2026"); in the top-right corner a power button opening a fullscreen grid (lock, log out = Skarn's IPC `exit`, suspend, reboot, power off). *Launcher:* a left pane with "Favourites" (the default tab, persisted) and "All Apps", a divider, then every XDG category; a search bar on top that also does web search, arithmetic (`1 + 5`) and unit and currency conversions (`10 eur to sek`), copying the result to the clipboard; the rest is the app grid. | A37; packages QS.7 (control centre) and QS.8 (launcher), 04 §2.21–2.22; scenarios QS-16…QS-18; TTY T32, T33. |
| U9 | **Pointer binds and focus follows mouse are in S1:** `Super` + left drag moves a window and `Super` + right drag resizes it (the titlebar move and edge resize grabs, reused), written in `[binds]`; `[input] focus_follows_mouse` (default **off**: click to focus). | A34; package WM.19; scenarios WS-6, WS-7; TTY T31. |
| U10 | **Agreed follow-ups, not in S1:** `Super` + wheel workspace scrolling (wheel binds in general), the three-finger touchpad workspace swipe, always-on-top, and the four of U7. | §0.5. |
| U11 | **Skarn's default key bindings are universal and made for a floating compositor**, not a copy of the user's Hyprland binds: "this isn't a tiling window manager so hotkeys are different than hyprland. also they should be universal since I'm not the only person who will use this. workspaces should be switched with super + 1-9." | A33 (the default set, `default_binds()` and `config.example.toml`); package WM.18. The port's README (QS.5) adds the user's own binds (launcher, clipboard, lock, wallpaper, …) as **the user's config**; Skarn's defaults never depend on Quickshell. |

### 0.2 Amendments

Each amendment names what it overrides. "Owner" is the package (§2) that builds it.

**A1 — One action vocabulary, one set of spellings.** `skarn_ipc::Action` (02 §9) is the only
action type: `[binds]`, the IPC methods `action` and `batch`, and `skarn msg` all use it, with the
three forms of 02 §9.1 (a string; a one-key table whose value is a table of fields; a one-key table
whose value is the primary field). The canonical names are the ones in §1.4; there are no aliases
except `center-window` for `centre-window` and the existing bind spellings, which keep working. In
particular:
* `move-window-to-workspace` (not 01's and 04's `move-to-workspace`), with `follow` **default
  `true`** (01 W20, the user's Hyprland habit; 02 had `false`); `move-window-to-output` defaults to
  `follow = true` as well, so the two agree.
* `toggle-special-workspace` (not `toggle-special`), primary field `name`, default `"special"`.
* `set-output-power` (not `output-power`), primary field `state` (`"on" | "off" | "toggle"`),
  `output` default `"*"`; `"toggle"` turns every output on if any is off, else every one off
  (01 §11.3).
* `focus-workspace-previous` is dropped: `{ focus-workspace = "previous" }` does it (01 §3.4).
* The window a window action acts on is `id` (an ext-foreign-toplevel identifier), never 01's
  `window`.
* `screenshot` takes 02's target spellings (A17); 03's `"region"`, `"output"`, `"window"`, `"all"`
  are not accepted.
* New: `inhibit-idle` (A20) and `toggle-shortcuts-inhibit` (01 W20); `move-window-interactive` and
  `resize-window-interactive` (A34).
* Removed: `pin-window` (A10).
* Synthetic-input actions (`pointer-move`, `pointer-move-relative`, `pointer-button`,
  `pointer-scroll`, `key`, `send-keys`, `type`, `release-input`) are **IPC only**: a bind using one
  is a config error with its line and column (`Action::bindable()`, owner IPC.1).
* `move-window-interactive` and `resize-window-interactive` are **pointer binds only** (A34): on a
  key chord they are a config error with its line and column, and the IPC answers them with
  `invalid-params` (`Action::pointer_only()`, owner IPC.1).

`skarn-ipc` (IPC.1) defines every variant, WM's and SHOT's included, with its fields, primary field
and class; the semantics belong to the package §1.4 names. Overrides 01 §4.1 and §21.3 row 1,
02 §9.3 where it differs, 03 §14.2, 04 §2.20 and RQ-WS-6.

**A2 — Bind flags are inline: `repeat`, `when-locked`, `when-inhibited`.** A `[binds]` value is an
action, optionally with any of three flags as extra keys of the same table:
`"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }`.
A bind whose action is written as a string gets flags through the table form of that action
(`{ exit = {}, when-locked = true }`). The flags are properties of binds, not of actions: they are
parsed by `skarn_ipc::bind::BindValue` (owner IPC.1), which removes the three keys before the rest
of the table is parsed as an `Action`, so the IPC's one-key rule for actions is untouched and the
IPC never accepts them. The string `"none"` as a bind value is `BindValue::Unbind` (IPC.1): it
removes a default bind of that chord (A33). 01's wrapper form `{ action = …, locked = true,
inhibited = true }` is not accepted. `when-locked` (01's `locked`) lets the bind fire while the session is locked;
`when-inhibited` (01's `inhibited`) while keyboard shortcuts are inhibited;
`toggle-shortcuts-inhibit` always behaves as `when-inhibited`. `repeat` repeats the action at the
keyboard's `repeat_delay`/`repeat_rate` while the chord is held: a calloop timer armed on the
press, cancelled on the release, on any other key press, and when the session locks or a dialog
opens. `Keybind` (`src/config/mod.rs:380`) gains `locked`, `inhibited`, `repeat` (owner IPC.2);
the key filter applies `when-locked` (WM.13) and `when-inhibited` and `repeat` (WM.16). Overrides
01 W22 and §4.4, resolves RQ-BIND-1.

**A3 — The workspace reference grammar lives in `skarn-ipc`.** `WorkspaceRef` with its `FromStr`,
`Display` and serde forms (02 §9.2 plus 01 §3.4's `"e±N"`, `"r±N"` scopes) is defined in
`ipc/src/action.rs` (IPC.1); `src/workspace/reference.rs` (WM.3) resolves it. `"id:K"` is **not** in
the string grammar: the IPC's workspace ids are already references (A4). The model's API takes
`WorkspaceTarget = Ref(WorkspaceRef) | Id(WorkspaceId)`, the second for internal callers such as
`activate_window`. Overrides 01 §3.4 (`Id` variant, "id:K"), 01 §21.3 row 3.

**A4 — Workspace ids on the wire are reference strings.** A workspace's IPC id is `"3"` or
`"special:magic"` (02 I12, §7.2), which is also its ext-workspace `id`. 01's internal
`WorkspaceId(u64)` is never sent. Overrides 01 W3's "the IPC gets the internal id".

**A5 — `focus-workspace` follows `[workspaces] on_other_output`**, default `"swap"` (U4). 02 §9.3's
"a workspace shown on another output is **pulled**" means: handled as 01 §3.8 `focus` step 4 says
for the configured mode. The `output` field of `focus-workspace` makes that output the focused
output for the operation.

**A6 — A window on a hidden workspace is shown on the focused output** when it is activated
(xdg-activation, wlr-ftm `activate`, IPC `focus-window`, `restore-window`, the picker): 01 W13 and
§3.12 as written (U4). 04's RQ-WS-2 ("on its own output") is replaced by this.

**A7 — WM owns DPMS.** Output power is 01 §11 (`src/power.rs`, WM.14): `Skarn::set_output_power`,
`set_all_outputs_power`, `output_power`, `PowerCause { Ipc, Protocol, Bind, Wake }`,
wlr-output-power-management v1, the 1 Hz frame-callback pacer. 02 §19.6 (`src/backend/power.rs`,
`PowerOwner`, `PowerError`) is not built; IPC.7 keeps only `configure-output` and `config-get`
(A27). WM.14 adds the `set-output-power` arm to `run_action`. The output hook goes through the
backend's `OutputSink` (TEST.1): `OutputSink::set_power(on)`. **WM.14 owns both arms**: the `Drm`
arm (`DrmCompositor::clear()`/`reset_buffers`, kept off across a VT return and the output
manager's fallback commits, 01 §11.1) and the `Headless` arm, with the field
`HeadlessSink::powered` (default true) that WM.14 adds and that headless rendering and the test
socket's readback honour (nothing rendered, readback black). TEST.3 only guarantees that headless
outputs render and read back. `OutputPower`, `PowerCause` and `Skarn::output_power` exist from
WM.2 as placeholders (A31). Overrides 02 I30 (ownership only), §19.6, §25.3 last row, 01 §21.3
row 4.

**A8 — User activity and waking, one rule.** A new hook `Skarn::on_user_activity(kind:
ActivityKind)` (`ActivityKind = Key | Pointer`, in `src/hooks.rs`, owner TEST.2) is called by the
seat pipeline for input whose source is `InputSource::Physical`, and by the virtual keyboard and
virtual pointer (IPC.10); **never** for IPC input actions or the typist (02 §13.4, accepted in §0.4).
WM.15 appends the idle line (`IdleNotifierState::notify_activity`, throttled to 16 ms, 01 §10);
WM.14 appends the wake line (`[idle] wake_on_key` / `wake_on_pointer`, both default `true`, for every
output that is off, whoever turned it off). On a headless seat the test control socket's input is
`Physical` (A9), so the idle and wake scenarios run headless. 01 §10's direct call in
`process_input_event`, 02 §19.6's `wake_outputs()`, and 04's `note_input_activity` are this hook.
The typist is a virtual-keyboard client, but its keyboard is registered as `SourceKind::Typist` and
the gated virtual-keyboard `Dispatch` skips the hook for it (02 §13.7). WM.15's body also records
the time of the activity for `SessionState.last_activity_ms` (A36). Resolves RQ-PROTO-5 and
RQ-DPMS-1 (§0.3).

**A9 — One seat pipeline, one synthetic-input core.** The refactor of `src/input.rs` into
backend-independent, source-aware functions (02 §13.4: `keyboard_key`, `pointer_motion_relative`,
`pointer_motion_absolute`, `pointer_button`, `pointer_axis`, with
`InputSource = Physical | Synthetic(SyntheticId)`), plus 04's `pointer_motion_to` (an exact warp)
and a keysym→keycode lookup (`src/synthetic/keymap.rs`: 02's `resolve_chord`, 04's
`keycode_for`), is its own package, **TEST.2**, early in the DAG. It creates `src/synthetic/` with
`mod.rs` (`pub type SyntheticId = u32;`, the module docs) and `keymap.rs`. The IPC's core (gate,
sources, buckets, held keys; 02 §13.1–13.3) is added to `src/synthetic/mod.rs` by IPC.9. 04's
`src/synthetic.rs` (`SyntheticInput` as a Smithay `InputBackend`, `Skarn::inject_*`) is **not**
built: the test control socket (TEST.4) calls the source-aware functions with
`InputSource::Physical`, because on a headless seat the test socket *is* the keyboard and the
mouse. Consequently 04's TD7 ("synthetic input also reaches Skarn's modal UI and the lock screen in
headless mode") is no exception any more: test-socket input reaches dialogs and lock surfaces as
physical input does, and the IPC's gate stays closed for IPC input in every mode (so the gate is
tested headless too). Overrides 02 §13.4's package (S1.ipc.9 → TEST.2 for the refactor), 04 TD5,
TD7, §4.4, §5.1 (TEST.2's scope).

**A10 — No pinned windows in S1.** `pin-window` is removed from the catalogue; `Window.pinned` is
removed from the IPC's window object; `window_pinned` and `set_window_pinned` are not required from
WM; every "(and pinned ones)" in 02 reads as nothing. Adding them later is additive (02 §5).
Overrides 02 §7.1, §9.3, §20.1 rows "Pinned / sticky", §25.1, 01 §21.3 row 5.

**A11 — The hooks of 01 §16.3 are the hooks of S1.** WM.2 creates, with empty bodies and doc
comments naming their callers: `on_window_opened`, `on_window_changed(window, WindowChange)`,
`on_focus_changed`, `on_workspaces_changed`, `on_focused_output_changed`,
`on_output_power_changed(output, on)`, `on_lock_changed(locked)`,
`on_idle_inhibit_changed(inhibited)`, `on_output_bound`. WM.2 adds the call sites of the first
three and the last; WM.4, WM.13, WM.14 and WM.15 add the call sites of the others. Other areas add
body lines only (append-only, D8 of the portal contract). The IPC marks windows through
`on_window_opened`/`on_window_changed`/`on_focus_changed` instead of the call-site marks of
02 §19.3 rows 3–4, so IPC packages do not edit `src/shell.rs` for marks. Further hooks: TEST.2
`on_user_activity` (A8); IPC.3 `on_ipc_connection_closed(conn)` (WM.15 releases the connection's
idle inhibitor, SHOT.4 cancels its screenshots); IPC.5 `on_config_reloaded(result)`; IPC.9
`on_modal_changed(modal)` (called where the first dialog opens and the last one closes); SHOT.4
`on_screenshot_taken(&ScreenshotTaken)`. Names: the lock query is `Skarn::is_locked()` (01), not
02's `session_locked()` or 03's `session_locked()`/`on_session_locked()`. WM.2 also lands the
placeholders of A31 (`is_locked`, `lock_view`, `output_power`, `idle_inhibited`, …), so that
IPC.4 and SHOT.4 compile before WM.13, WM.14 and WM.15. Overrides 02 §19.3 (the rows the hooks
cover), §25.3, 03 §20.2 row 4.

**A12 — Window facts belong to WM.2.** `src/window.rs` gains (WM.2): `set_urgent`/`is_urgent`
(01 §12.4), `focus_stamp` (a global counter bumped when a window becomes the active window, 02 I14),
`last_focused` (`Duration`, clock time) and `set_inhibits_idle`/`inhibits_idle` (maintained by
WM.15). The toplevel tracker gains `listing_serial` (01 W27; WM.2, not WM.7). The IPC reads them:
`Window.created_seq = listing_serial`, `Window.focus_seq = focus_stamp`, `Window.last_focused_ms`,
`Window.urgent`, `Window.idle_inhibiting`. X11 `WM_HINTS` urgency is read by WM.12. 02 §19.4's own
urgency store and `IpcWindowData::{created_seq, focus_seq, last_focused_ms}` are not built
(`IpcWindowData` keeps `initial_title`, `initial_app_id`, `tags`, the icon state and `x11_pid`).
Overrides 02 §19.2 counters, §19.4, S1.ipc.4's urgency scope.

**A13 — Titles and app ids on the IPC are clipped like the toplevel lists'.** `Window.title`,
`app_id`, `initial_title`, `initial_app_id` pass through `capture::toplevels::clip`
(`src/capture/toplevels.rs:65-78`, 1024 bytes at a character boundary), so they are byte for byte
what ext-foreign-toplevel-list and wlr-foreign-toplevel-management send, and the port's
`(app_id, title)` join (04 QD8) compares equal strings. Overrides 02 §7.1 ("not clipped; capped at
16 KiB"). Resolves RQ-IPC-10.

**A14 — The workspace API exists before the workspaces do.** WM.3 lands `WorkspaceState` as a
`Skarn` field (`src/workspace/mod.rs`) with the read accessors of 01 §3.17
(`managed_windows`, `window_workspace`, `workspace_output`, `focused_output`, `shown_workspaces`,
`window_placement`, `workspace_infos`) answering from the model, which stays empty until WM.4 wires
outputs and windows into it; until then `focused_output()` is the output under the pointer and
`managed_windows()` is `space.elements().chain(minimized)`. IPC.4 and SHOT.4 build on these, not on
WM.4. WM.4 fills the model and adds the mutating API. A31 applies the same pattern to the lock, power
and idle queries.

**A15 — Window icons carry a pushed path for pixel sources.** `WindowIcon` (02 §14.2) gains
`path: Option<String>`: for the sources `toplevel-buffer` and `x11` only, a 64 px PNG rendered on
`skarn-icons` into the content-addressed cache (02 §14.4) when the pixels change; the
`window-changed`/`window-icon-changed` that names it is published only after the file is renamed
into place. A file a live window's descriptor names is never collected, and it survives 60 s after
the last window naming it closed. `window-icon` requests stay for other sizes. `name` is never a
path (a desktop entry's absolute `Icon=` is `file`). Resolves RQ-IPC-11 (owner IPC.13).

**A16 — `SKARN_EXE`, and `[general] env`.** `child_env` (`src/config/mod.rs:946`) gains
`SKARN_EXE`, the absolute path of Skarn's executable, read once at start from `/proc/self/exe` with
a trailing `" (deleted)"` removed when the stripped path exists (a rebuilt binary replaced in
place). It reaches every spawned program and the portal like `SKARN_SOCKET` (owner IPC.3). The port
runs `skarn msg` through it, because Skarn is run from the development tree (04 QD5). Resolves
RQ-IPC-1. IPC.3 also adds **`[general] env = { NAME = "value", … }`**: variables for every program
Skarn starts (`child_env`), and exported with the session environment when
`export_environment = true` (beside `export_cursor`, `src/config/mod.rs:1003`, through the same
`Supervisor` calls, so they are put back at exit). A name must be non-empty and hold no `=` or
NUL, and names Skarn sets itself (`WAYLAND_DISPLAY`, `DISPLAY`, `XDG_SESSION_TYPE`,
`XDG_CURRENT_DESKTOP`, `XDG_SESSION_DESKTOP`, `SKARN_SOCKET`, `SKARN_EXE`, `XCURSOR_THEME`,
`XCURSOR_SIZE`) are refused;
each error names its line and column. A reload applies it to programs started afterwards. This is
where the user's `QT_QPA_PLATFORMTHEME=qt6ct` and `XDG_MENU_PREFIX=arch-` go (04 §2.20).

**A17 — One screenshot interface.** 03 §3 is the compositor API; 02 §15.4 (`ShotRequest`,
`screenshot_start`, `ShotTicket`, `ShotResult`) is replaced by it: the IPC method calls
`Skarn::screenshot(ScreenshotRequest, Some(reply))`, cancellation is `screenshot_cancel(id)`, and
the hook `on_ipc_connection_closed` reaches `screenshot_connection_closed(conn)`. **The `screenshot`
action** (`Action::Screenshot(ScreenshotAction)`, IPC.1; 03's `ScreenshotSpec` and `BindTarget`
are not built) goes through `run_action` like every action, from a bind and from the IPC `action`
method alike; SHOT.4 replaces its arm (A22), which calls
`screenshot_action(&ScreenshotAction, Requester, Option<ScreenshotReply>) ->
Result<ScreenshotId, ScreenshotError>`:
* `ActionOrigin::Bind`: `Requester::Bind`, no reply; the arm answers `Done(Ok({}))` at once, and
  errors are logged (and notified when `[screenshot] notify` is on).
* `ActionOrigin::Ipc { conn, peer }`: `Requester::Ipc(IpcPeer)` built in the arm from the admitted
  peer; the arm allocates a job (`IpcState::new_job(conn)`, IPC.3) and passes a reply that calls
  `IpcState::complete(job, result.map(|done| ActionReply { screenshot: Some(done.info()), .. }))`,
  then answers `ActionStart::Pending(job)`; an `Err` at accept is `Done(Err(…))`. The `capture`
  class was already checked by `run_action`; `[capture] clients` and the peer's class are checked
  by `screenshot_action` from that `Requester` (03 §15).
* `ActionOrigin::SyntheticBind { conn, .. }`: the connection's peer as requester, no reply,
  `Done(Ok({}))`.

In a `batch` the action stays `not-batchable` (02 §9.7). On the wire:
* **Targets** (the method's `target` and the action's primary field `target`): `"interactive"`
  (default), `"focused-output"`, `"focused-window"`, `"all-outputs"`, `{"output": name}`,
  `{"window": id}`, `{"region": {x, y, width, height}}` (global logical). `edit: bool`
  (default `false`) with `focused-output`, `focused-window` or `all-outputs` opens the editor with
  that preselected (03's `InteractiveStart::{Output, Window, AllOutputs}`); `edit` with any other
  target is `invalid-params`.
* **The `screenshot` method** (02 §15.1) takes `target`, `edit`, `cursor`, `freeze`,
  `save: "none" | "config" | {"file": abs, "overwrite": bool}` (default `"config"` without `fd`,
  `"none"` with it), `fd`, `clipboard` (default `false`), `notify` (default `false`), and 02's
  `decorations` and `hide_caller` (both default `false`, A36): `decorations` with a window target
  takes the frame (Skarn's titlebar and border) instead of the client area, and is
  `invalid-params` with any other target; `hide_caller` leaves the surfaces of the peer's own
  Wayland clients (same pid) out of output, region and all-outputs stills. A non-interactive
  request with nothing to deliver is `invalid-params`. The reply is `{"screenshot":
  ScreenshotInfo}`, the same object as the action's `ActionReply.screenshot`.
* **The `screenshot` action** (a bind, or the IPC `action` method) takes `target`, `edit`, `cursor`,
  `freeze` and the booleans `save`, `clipboard`, `notify`, which override `[screenshot]` key by key
  (03 §14.2); it behaves as a bind (03 §3.4 first row). `"screenshot"` alone is
  `{ screenshot = "interactive" }`. An output target in TOML is written
  `{ screenshot = { target = { output = "DP-1" } } }`.
* **The reply and the event carry `ScreenshotInfo`** = `{id, action: "done" | "copy" | "save" |
  "ocr", width, height, scale, target, region: {x, y, width, height} (f64 logical), path, bytes,
  clipboard: null | "image" | "text", text, hdr_content, requester: "bind" | {"ipc": Peer},
  time_ms}`. `screenshot-taken {screenshot}` goes to subscribers of the `capture` topic with `text`
  always `null`. This merges 02 §15.2 and 03 §3.8; `tone_mapped` is `hdr_content`. `ScreenshotDone`
  carries every field of it (it gains `requester`, `target` and `time_ms`), and `ScreenshotTaken`,
  the hook's payload, is `ScreenshotDone` without `text` and `pixels` (`done.taken()`); both have
  `info() -> skarn_ipc::ScreenshotInfo` (SHOT.4, 03 §3.2), which the action's reply, IPC.15's
  method reply and IPC.15's event all use.
* **Pixels for `pick-color`:** `Deliveries` gains `memory: bool`; with it, for regions of at most
  64 × 64 pixels, `ScreenshotDone` gains `pixels: Option<Vec<u8>>` (RGBA8, straight alpha) and
  nothing else is delivered (owner SHOT.4). 02 §15.6 uses it.
* **Errors** are 02's codes plus 03 §3.5's (A21); 03's `invalid-request` is `invalid-params` on the
  wire, and `ScreenshotError.code` is a `skarn_ipc::ErrorCode` (03 keeps no enum of its own). A
  region wider than the renderer's limit is exported at a lowered scale (03 SH-17), never
  `too-large`.

**A18 — The tone curve: "white stays white".** Replaces 03 §6 in full, SH-14, SH-15's use, SH-16's
packing and 03 §19 item 1; 03 §6 has the text.
* **Scope.** Only the native screenshot's stills (03 §4.1, §4.2) use it, and only for surfaces whose
  description `is_hdr()` (`src/color/mod.rs:198`: PQ, HLG, extended linear or sRGB, or an SDR
  curve tagged with a range above reference white). Every other surface keeps today's conversion,
  so SDR content is bit-exact: an sRGB surface is a passthrough (`is_passthrough`,
  `src/color/mod.rs:315`), and every other SDR description converts exactly as in an
  ext-image-copy-capture (portal D30). The display, protocol captures, the portal's Screenshot and
  PickColor, thumbnails and mirrors keep D30's clip.
* **Where.** In the shader, per surface, right after the decode to cd/m² (`rgb = decode(…) *
  params.z`, `shaders/color.glsl:156`), before the primaries matrix, on m = max(R, G, B); the RGB
  triple is scaled by one factor (hue and saturation kept in linear light), then converted and
  clipped per channel as today.
* **The curve.** With L_ref the conversion's reference white (`sdr_peak` in
  `conversion()`, `src/color/math.rs:264-301`: the source's reference white for PQ and HLG, the SDR
  white for SDR-relative sources), x = m / L_ref, the knee k = `tone_mapping_knee` (default
  **0.90**), w = L_w / L_ref, S = (w − k) / (1 − k):
  ```
  y = x                                                  for x ≤ k
  s = (x − k) / (1 − k)
  y = k + (1 − k) · min(1, s · (1 + s / S²) / (1 + s))   for x > k
  RGB ← RGB · y / x
  ```
  y(k) = k with slope 1 (C¹ at the knee), y is strictly increasing on [k, w], y(w) = 1 exactly, and
  anything above the stated peak clips at 1.0. Paper white (x = 1) lands at
  (1 + k)/2 + (1 − k)/(2S²): **0.950 linear, 249/255** after the capture's gamma 2.2 for k = 0.9 and
  any peak from 400 to 10 000 cd/m².
* **The peak.** L_w = min(content peak, cap): the content peak is 03 SH-15 (a) unchanged
  (`max_cll`, else mastering `max_luminance`, else the transfer's peak); the cap is
  `tone_mapping_peak` when > 0, else the display peak of the output the still is of
  (`OutputColor::display_peak()`, 03 §5.3: configured or EDID maximum in HDR mode, ≈ 1015 cd/m² on
  the user's DP-1; `DEFAULT_MAX_LUMINANCE` = 1000, `src/backend/hdr.rs:88`, in SDR mode). With
  w ≤ 1.01 there is no roll-off (plain clip).
* **Parameters to the shader.** `color_params2.w` = 1.0 turns it on; `color_matrix[0].w` = L_ref,
  `color_matrix[1].w` = k, `color_matrix[2].w` = S. The block stays 240 bytes
  (`src/render/pipeline.rs:121`).
* **Configuration.** `[screenshot] tone_mapping = "rolloff" | "clip"` (default `"rolloff"`; 03's
  `"perceptual"` is gone), `tone_mapping_knee` (0.5 ..= 0.98, default 0.90), `tone_mapping_peak`
  (0 or 100 ..= 10 000, default 0 = the display's peak).
* **Rust names.** `HdrToSdr = Clip | Rolloff { knee: f32, peak_cap: f32 }`,
  `color::math::Rolloff { lref: f32, knee: f32, s_peak: f32 }` with `new(lref, peak, knee) ->
  Option<Rolloff>`, `map(nits) -> nits`, `map_rgb`; `Conversion.tone: Option<Rolloff>`.

**A19 — Screenshot defaults (U3).** `[screenshot]` defaults: `path =
"$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"`, `save = true`, `clipboard = true`,
`notify = true`, **`copy_saves = true`** (new key: Copy, Ctrl+C, also saves the image, as the old
flow's Ctrl+C did, R-PORT §6), **`ocr_save = true`** (OCR also saves the image, without
annotations, 03 SH-28). Enter/✓ (Done) saves and copies; Ctrl+S saves only; Ctrl+T runs OCR,
copying the text and saving the image. The user's config sets
`path = "/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"` (04 §2.20). Overrides 03 SH-24,
§3.4's Copy/OCR rows, §14.1's defaults, §19 items 2 and 3.

**A20 — Idle: what the IPC shows and holds.** Smithay 0.7 keeps a notification's idle state
private (`smithay:src/wayland/idle_notify/mod.rs:72-97`, `is_idle` is not `pub`), and idleness only
exists relative to a timeout a client chose, so 02's boolean `SessionState.idle` is replaced by
Skarn's own record of activity: `SessionState` has `locked`, `idle_inhibited` and
**`last_activity_ms`** (A36: the IPC clock time of the last physical or virtual-device input, null
before the first; published at most once a second), from which a client derives any idle time; a
client that wants notifications binds ext-idle-notify. New action **`inhibit-idle`** (class `output`, primary `state` = `"toggle"`,
optional `reason`): an IPC connection holds at most one inhibitor (`IdleInhibitOwner(conn)`),
released when the connection closes (the `on_ipc_connection_closed` hook); binds share one owner,
`IdleInhibitOwner(0)` (a caffeine toggle). Owner WM.15 (01 W39, §10). Overrides 02 §7.9's
`SessionState`, §20.1 row 7.7 "control ✗".

**A21 — Error codes are one enum.** `skarn_ipc::ErrorCode` (02 §4.5) gains 01 §4.2's
`no-outputs`, `invalid-name`, `name-taken`, `wrong-workspace-kind`, `invalid-reference`, and 03
§3.5's `locked`, `session-inactive`, `invalid-region`, `outputs-changed`, `render-failed`,
`encode-failed`, `write-failed`, `file-exists`, `fd-write-failed`, `ocr-unavailable`, `ocr-failed`.
Renaming a workspace that is special is `wrong-workspace-kind` (not 02's `invalid-params`).

**A22 — `run_action` lives in `src/ipc/actions.rs`** (IPC.2 moves it from `src/input.rs:289`). Its
`match` is exhaustive over `Action`; every variant whose package has not landed answers
`unsupported` with `data.feature`. The package that owns a variant's semantics replaces that one arm
(an append-only edit, §2.0): WM.4 the workspace arms, `move-window-to-*`, `focus-output`; WM.14
`set-output-power`; WM.15 `inhibit-idle`; WM.16 `toggle-shortcuts-inhibit`; SHOT.4 `screenshot`
(A17: through `screenshot_action`, with a reply for IPC origins); IPC.6, IPC.7, IPC.9, IPC.11 the
rest. The arms of `move-window-interactive` and `resize-window-interactive` (A34) are IPC.2's and
stay `invalid-params` ("pointer binds only"): pointer binds do not go through `run_action`.
Overrides 01 §4.1 "Dispatch" and 03 §14.2's `run_action` line (`src/input.rs:289`).

**A23 — Each subsystem owns its config table.** New tables are structs in the subsystem's module:
`[workspaces]` in `src/workspace/config.rs` (WM.3), `[lock]` in `src/lock.rs` (WM.13), `[idle]` in
`src/power.rs` (WM.14: only `wake_on_key` and `wake_on_pointer`), `[ipc]` in `src/ipc/config.rs`
(IPC.3), `[screenshot]` in `src/screenshot/config.rs` (SHOT.2). `Config` (`src/config/mod.rs:48`)
gains one field per table, `config.example.toml` one section, `--check-config` one line: all three
append-only. Keys added to existing tables are one field each: `[input] shortcuts_inhibit` (WM.16),
`[input] virtual_devices` (IPC.10), `[capture] indicator_previews` (WM.9), `[general] env` (IPC.3,
A16), `[general] default_binds` (WM.18, A33), `[input] focus_follows_mouse` (WM.19, A34). A key is
added by the package that uses it (01 WM.3's "parse every key early" is dropped).

**A24 — The port speaks the IPC's wire.** `port:services/Skarn.qml` (04 §2.7) is rewritten against
02: requests are `{"method": …, "params": …}` sent with `skarn msg --json request '<JSON>'` (not
`raw`); events and fields are 02's (§0.3 has the mapping). Only that file and the field reads in
`Windows.qml`, `TaskButton.qml`, `Clipboard.qml`, `Lock.qml` and `shell.qml`'s `debug` handler change
(04 QD2 holds; 04 §2.7 has the adapter as rewritten). 04 §3.1's
field and event names are superseded; their semantics are kept or changed as §0.3 says.

**A25 — The headless harness talks to Skarn through `skarn-ipc`.** TEST.6's `e2e/src/ipc.rs` uses
the `skarn-ipc` types and `Client` (IPC.1, IPC.8); until IPC.3 lands, scenarios that need the IPC
are skipped with `SKIP: ipc`. HL-4 checks output removal through the Wayland registry and the test
socket, not through IPC events.

**A26 — The capture "workspace" is "all outputs"** (01 §2, WM.1, first). The portal contract gains
amendment **A16** (not 01 §2.5's "A7", which exists): "S1: the capture source of every output
composed is called the all-outputs source in code, the XML element names and the docs; the wire,
the persisted `"workspace"` restore kind and the `skarn-workspace` mapping id are unchanged."

**A27 — Config over the IPC is one package.** `config-get` (with `Serialize` on every config type,
02 §18.3) moves from IPC.4 to IPC.7, next to `configure-output` (02 §19.7). Config types added
after IPC.7 derive `Serialize` themselves.

**A28 — Key filter order.** One order for every key (`src/input.rs:1-16`'s module docs are
updated by WM.13 and extended by WM.16 and IPC.14): 1. VT switch keysyms (physical input only);
2. the lock (while locked: `when-locked` binds, everything else to the focused lock surface);
3. Skarn's dialogs (`passes_modal`: `exit`, `vt`, `stop-sharing`, `screenshot`); 4. shortcuts
inhibit (while active: `when-inhibited` binds and `toggle-shortcuts-inhibit`, everything else to
the client); 5. `[binds]` (with `repeat`); 6. runtime binds (02 §16); 7. portal global shortcuts;
8. the client. IPC key presses skip 1, and skip 5–7 unless `binds: true` (02 I22); virtual
keyboards and the typist never enter the filter. Merges 01 §14.1 and 02 §16. Pointer binds (A34)
are not keys: they are matched in the button path, and only for physical input (the test socket
included), never while the session is locked or one of Skarn's dialogs is up, and never on a window
whose surface holds an active shortcuts inhibitor.

**A29 — Notifications are the portal's.** 03 §13 (`skarn_notifier_v1`, portal-only, appended to
`protocols/protocols/skarn-portal-v1.xml`) is built as written (SHOT.8, SHOT.9); no `notify-send`
fallback (03 §19 item 10). The port sends no screenshot notifications (04 QD25); RQ-SHOT-2 is
SHOT's.

**A30 — Where port packages commit.** The port lives outside the repository. QS.1 creates
`~/.config/quickshell/skarn/` and makes it a git repository (`git init`, unless the directory is
already under version control) with the branch `main`; QS packages commit there with the house
commit style. **Branches:** each QS package works on a branch `pkg/S1.QS.<n>` of the port
repository, created from its `main`, in a `git worktree` under its lane's target directory
(`/mnt/HDD/Projects/Skarn/target/lanes/<lane>/port`), never in `~/.config/quickshell/skarn`
itself; the lead merges it into `main` with `git merge --no-ff` in `~/.config/quickshell/skarn`,
whose working tree stays on `main` between packages (it is what the user's session runs). **What
the harness tests:** `make e2e` exports `SKARN_E2E_QS_CONFIG=target/e2e-qs`, which it refreshes from
the port's `main` (`git -C ~/.config/quickshell/skarn archive main | tar -x -C target/e2e-qs`); a
QS package testing its own branch points `SKARN_E2E_QS_CONFIG` at its port worktree. The live
directory is never tested mid-package. No package writes `~/.config/quickshell/hyprland/` or
`~/.config/skarn/config.toml`. The scenarios of QS.6, QS.7 and QS.8 are repository commits
(`e2e/tests/port.rs`).

**A31 — Early placeholders for the lock, power and idle queries.** Like A14 for workspaces, WM.2
lands the items other areas read before their owners merge, each with a doc comment naming the
package that replaces its body:
* `src/lock.rs`: `LockView` (01 §9.1's fields), `pub fn lock_view(_: &Output) -> Option<LockView> {
  None }`, `Skarn::is_locked(&self) -> bool { false }`. WM.13 replaces the bodies and adds the rest
  of 01 §9.
* `src/power.rs`: `OutputPower { On, Off }`, `PowerCause`, `Skarn::output_power(&self, _: &Output)
  -> OutputPower { OutputPower::On }`. WM.14 replaces the body and adds the rest of 01 §11.
* `src/idle.rs`: `IdleInhibitOwner(pub u64)`, `IdleInhibitorInfo`, `Skarn::idle_inhibited(&self) ->
  bool { false }`, `idle_inhibitors(&self) -> Vec<IdleInhibitorInfo> { Vec::new() }`,
  `last_activity_ms(&self) -> Option<u64> { None }`. WM.15 replaces the bodies and adds the rest of
  01 §10.
* the `mod lock; mod power; mod idle;` lines in `src/main.rs`.

The owners replace bodies and add items; they never create these names a second time. IPC.4
(`SessionState`, `Output.power`, `Focus.keyboard = "lock"`), IPC.5 and SHOT.4 (the `locked` error)
read them from WM.2 on; a placeholder's answer is what a session without that feature would say.

**A32 — The end-to-end suite runs only when asked, and scenarios have owners that can run them.**
* Every test of `e2e/tests/*.rs` begins with `skarn_e2e::gate()?`, which returns a skip (printing
  `gated: SKARN_E2E=1 runs it`, and passing) unless `SKARN_E2E=1`. `make e2e` builds `skarn` and
  the portal and then runs `SKARN_E2E=1 cargo test -p skarn-e2e -- --test-threads=4`. So
  `cargo test --workspace` compiles the harness and runs its unit tests, not the suite; the
  stale-binary guard (04 TD15) and `SKARN_E2E_STRICT` act only behind the gate.
* A package owns a scenario only if it depends on TEST.6 and on every package the scenario
  exercises. Scenarios whose natural owner merges before the harness are TEST.8's (listed in its
  row); scenarios that need later packages belong to the latest of them (the rows of §2 and
  04 §4.7 name every owner). The port's scenarios are written by QS.6, QS.7 and QS.8; QS.2–QS.4
  are checked by `qmllint` and a manual run and pass their scenarios when QS.6 lands.
* `Session::still(output)` does not use the IPC: the harness's generated `[binds]` holds one bind
  per output, `"Super+Ctrl+Alt+Shift+<n>" = { screenshot = { target = { output = "<name>" },
  clipboard = false, notify = false } }`, with `[screenshot] path` in the session's private
  pictures directory; `still` presses it through the test socket and reads the new PNG. Tests add
  binds with `SessionBuilder::bind(chord, action)`, never a second `[binds]` table, and the defaults
  of A33 stay in force.

**A33 — Skarn's default binds (U11).** `default_binds()` (`src/config/mod.rs:681`, owner WM.18)
returns one universal set for a floating compositor, the same list `config.example.toml`'s
`[binds]` shows (a unit test compares them):

| Chord | Action | |
|-------|--------|-|
| `Super+Shift+E` | `"exit"` | leave Skarn |
| `Super+Shift+R` | `"reload-config"` | |
| `Super+Return` | `{ spawn = "${TERMINAL:-kitty}" }` | a terminal: `$TERMINAL`, else kitty |
| `Super+Q`, `Alt+F4` | `"close-window"` | |
| `Super+M` | `"toggle-maximize"` | |
| `Super+Up` / `Super+Down` | `{ maximize-window = "on" }` / `{ maximize-window = "off" }` | |
| `Super+F` | `"toggle-fullscreen"` | |
| `Super+N` / `Super+Shift+N` | `"minimize-window"` / `"restore-window"` | |
| `Super+Tab` | `"cycle-window"` | |
| `Super+1` … `Super+9` | `{ focus-workspace = 1 }` … `9` | |
| `Super+Shift+1` … `Super+Shift+9` | `{ move-window-to-workspace = 1 }` … `9` | the window goes there and the focus follows it (A1) |
| `Super+Page_Up` / `Super+Page_Down` | `{ focus-workspace = "-1" }` / `"+1"` | the output's previous and next workspace |
| `Super+Shift+Left` / `Super+Shift+Right` | `{ move-window-to-output = "left" }` / `"right"` | |
| `Print` | `"screenshot"` | the editor (03) |
| `Shift+Print` / `Alt+Print` | `{ screenshot = "focused-output" }` / `{ screenshot = "focused-window" }` | at once |
| `Super+H` | `{ toggle-hdr = "*" }` | HDR on the output under the pointer |
| `Super+Escape` | `"toggle-shortcuts-inhibit"` | take the keyboard back from a VM or remote desktop |
| `Super+Shift+Escape` | `"stop-sharing"` | |
| `Super+MouseLeft` / `Super+MouseRight` | `"move-window-interactive"` / `"resize-window-interactive"` | A34 (added by WM.19) |

* Nothing in the set needs Quickshell, a sound server or a particular launcher: media and volume
  keys, a launcher, a lock screen, special workspaces and `Super+0` are the user's to add (the
  port's README does, as the user's config, 04 §2.20).
* **`[binds]` is merged over the defaults**, chord by chord (canonical chords, `Chord::canonical`):
  an entry replaces the default of the same chord, `"none"` removes it (A2), and
  **`[general] default_binds = false`** starts from no defaults (what a non-empty `[binds]` meant
  before S1). `exit` stays reachable: when nothing is bound to `exit` after the merge,
  `Super+Shift+E = "exit"` is put back (replacing that chord's bind) and an error is logged, as
  `compile_binds` does today.
* `--check-config` prints each bind with `(default)` or `(config)`.

Replaces the built-in single `Super+Shift+E` bind (`src/config/mod.rs:680-712`) and
`config.example.toml`'s "a `[binds]` table replaces the built-in bindings" (`:205-209`); 01 §4.6
is the user's config, not a default.

**A34 — Pointer binds and focus follows mouse (U9).** Owner WM.19, in `src/pointer_binds.rs`:
* **Chords.** A `[binds]` chord whose key is `MouseLeft`, `MouseRight`, `MouseMiddle`, `MouseBack`
  or `MouseForward` (case-insensitive; `BTN_LEFT` … `BTN_EXTRA`) is a pointer chord. It needs at
  least one modifier, and its action must be `move-window-interactive` or
  `resize-window-interactive`; anything else on it is a config error with its line and column
  (wheel binds and other pointer actions are follow-ups, U10). `compile_binds` routes pointer
  chords to `Vec<PointerBind>`.
* **Press.** In TEST.2's `pointer_button`, before the focus-on-click, a press from
  `InputSource::Physical` whose held modifiers and button match a pointer bind fires it when the
  pointer is over a window (its surface or Skarn's decoration of it; layer surfaces, the background
  and override-redirect windows never), the session is not locked, no Skarn dialog is up, no pointer
  or keyboard grab is active and the window's surface holds no active shortcuts inhibitor. The
  window is focused and raised, the press and its release are **not** sent to the client, and:
  `move-window-interactive` starts the titlebar move grab (`Skarn::begin_move`, with the drag
  threshold, so a click alone moves nothing, and a maximized window restored under the pointer
  once dragged); `resize-window-interactive` starts `Skarn::begin_resize` with the edges of the
  window's quarter the pointer is in (top-left quarter → top and left edges, …). A fullscreen
  window, or a maximized one for a resize, is not grabbed and the press goes to the client as
  usual. The grab ends on the bind's button release. IPC `pointer-button` and virtual pointers never
  match pointer binds.
* **Focus follows mouse.** `[input] focus_follows_mouse = false` (default: click to focus). When
  true, after pointer motion, if the window under the pointer (surface or decoration) is not the
  window holding the keyboard focus, it gets the keyboard focus without being raised
  (`activate_window_no_raise`, WM.4); over the background or a layer surface the focus stays (sloppy
  focus). Not while a button is held, a pointer or keyboard grab is active, an `exclusive` layer
  surface or one of Skarn's dialogs has the keyboard, or the session is locked; a window appearing
  under a still pointer does not take the focus. A click still raises. It is independent of
  `[workspaces] focus_follows_pointer` (the focused output, 01 W10).

Overrides 01 §4.6's "Skarn has no pointer binds" and 04 §2.19's "Lost" rows for these items.

**A35 — `skarn msg` waits for replies that wait for the user.** The CLI applies no default
timeout to a request whose reply comes after a person or a job acts: the methods `screenshot`,
`pick-color` and `pick-window`, and `action` (or a `batch`) carrying `screenshot`, `send-keys`,
`type` or `kill-window`, whether sent through a named command or `request`; `--timeout MS` still
applies when given. So the port's `qs ipc call screenshot region`, which sends the `screenshot`
action through `skarn msg --json request`, keeps its connection (and so its screenshot) until the
editor closes. Because its requester is an IPC peer, that path shows the editor captioned
"Screenshot for skarn" with the 500 ms guard (03 §15); the user's `Print` is Skarn's own bind
(A33). Overrides 02 §17.2's timeout list.

**A36 — The IPC keeps 02's screenshot options and an activity clock.** Against the first
contract, which left them out without the user's agreement:
* `decorations` (the frame, for window targets) and `hide_caller` (the peer's own surfaces left out
  of output, region and all-outputs stills) are method parameters (A17). SHOT.4 builds them:
  `ScreenshotRequest` gains `frame: bool` (the window scene then includes Skarn's titlebar and
  border of that window, and `SourceGeometry` is the frame rectangle; the interactive window snap
  already uses the frame) and `hide_pid: Option<i32>` (every surface of a Wayland client whose
  credentials pid equals it is left out of the scene; XWayland clients are not matched). A program
  that runs `skarn msg` as a child is not the caller; a client that wants to hide itself calls the
  IPC itself (`skarn-ipc`'s `Client`).
* `SessionState.last_activity_ms` (A20): WM.15's body of `on_user_activity` records the time; the
  publisher (IPC.5) sends `session-changed` for it at most once a second.

Overrides 02 §15.1's and 03 §19 items 8 and 11's exclusions, and 02 §7.9's missing `idle`.

**A37 — The control centre and the launcher (U8).** Built in the port by QS.7 and QS.8 as 04 §2.21
and §2.22 describe. The choices the user left open, taken here: the control centre is a bar popup
opened by a button at the right end of the bar and by `qs -c skarn ipc call controlcentre toggle`;
the weather location, units and the web-search URL live in the port's `settings.json` (created by
QS.1 with `services/Settings.qml`, read through a `FileView` and `JsonAdapter`); the weather place is found by IP geolocation once (the user's choice, 2026-09-26: a lookup service sees the IP; the result is cached in the state directory and a place set in `settings.json` overrides it), and the weather comes
from Open-Meteo through `curl`, refreshed every 15 minutes while the shell runs and cached in the
state directory; GPU and VRAM come from one long-running `nvidia-smi --query-gpu=… -lms 1000`
process that runs only while the control centre is open (AMD's sysfs counters as a fallback, the
GPU dials hidden when neither exists); arithmetic and conversions are `qalc` (libqalculate:
units and currencies with its cached exchange rates, refreshed at most daily), with a JavaScript
evaluator for plain arithmetic when `qalc` is missing; results go to the clipboard through
`Quickshell.clipboardText`; favourites are a JSON list of desktop-entry ids in the state directory.
The power menu's log out is the IPC action `exit`; suspend, reboot and power off are `systemctl`,
and log out, reboot and power off ask for a second press within 3 s. Test seams, unset in the real
session like 04 QD23: `QS_SKARN_WEATHER_URL`, `QS_SKARN_GPU_STATS`, `QS_SKARN_POWER_DRYRUN`,
`QS_SKARN_OPEN_URL`.

### 0.3 The port's requirements: the ledger

Every requirement of 04 §3, with the package that satisfies it. None is dropped; four are changed.

| RQ | Satisfied by | As built |
|----|--------------|----------|
| RQ-IPC-1 | IPC.3 | `SKARN_SOCKET` (02 §3.3) and `SKARN_EXE` (A16) in `child_env`; the socket listens before the startup gate is armed (02 §3.2) |
| RQ-IPC-2 | IPC.8 | `skarn msg --json event-stream`: one JSON line per event, flushed; exit 0 when Skarn closes the stream, **3** (not 2) when it cannot connect (02 §17.1); the port restarts on any exit |
| RQ-IPC-3 | IPC.8 — **changed** | `skarn msg --json request '<JSON>'` sends `{"method": …, "params": …}` (an `id` is added) and prints the reply's `ok` object; exit 0 ok, 1 error reply (code and message on stderr), 3 cannot connect |
| RQ-IPC-4 | IPC.5 | on subscribe: `outputs-snapshot`, `workspaces-snapshot`, `windows-snapshot`, `focus-changed`, …, `done {snapshot: true}`; then deltas, each batch closed by `done` (02 §10.2–10.3) |
| RQ-IPC-5 | IPC.5 — **renamed** | `outputs-changed` → `outputs-snapshot`, `output-added`/`-changed`/`-removed`; `workspaces-changed` → `workspaces-snapshot`, `workspace-created`/`-changed`/`-removed` (`workspace-activated` and `workspace-urgency-changed` are `workspace-changed` with `"active"`/`"urgent"` in `changed`); `windows-changed` → `windows-snapshot`; `window-opened-or-changed` → `window-opened`/`window-changed`; `window-closed` as is; `window-focus-changed` and `output-focus-changed` → `focus-changed {focus}`; `window-icon-changed {id, icon}` as is |
| RQ-IPC-6 | IPC.4 | window fields (02 §7.1): `id`, `created_seq` (04's `seq`), `app_id`, `title`, `pid`, `xwayland` (`is_xwayland`), `workspace` (`workspace_id`, a reference string or null), `output`, `geometry` (for a minimized window or one on a hidden workspace: where it returns to, its workspace output's origin plus its parked offset), `focused`, `urgent`, `fullscreen`, `maximized`, `minimized` (the `is_` prefixes go), `focus_seq` (04's `focus_timestamp`; larger is more recent), `icon`; minimized, hidden and special windows are listed |
| RQ-IPC-7 | IPC.4 | workspace fields (02 §7.2): `id` (a reference string), `number`, `name`, `special` (`is_special`), `output`, `active`, `focused`, `urgent` |
| RQ-IPC-8 | IPC.4 | output fields (02 §7.3): `name`, `logical {x, y, width, height}` (04's flat `x, y, width, height`), `scale`, `focused`, `active_workspace` (04's `active_workspace_id`), `power` |
| RQ-IPC-9 | IPC.4 (`cursor`, `layers`), IPC.6 (`focus-window`, `close-window`), WM.14 (`set-output-power`, 04's `output-power {on}`), SHOT.4 (`screenshot`, with its reply through the action, A17) | `cursor` replies `{cursor: {x, y, output, output_x, output_y, …}}` |
| RQ-IPC-10 | WM.2 + IPC.4 | `created_seq` = `listing_serial`, the order wlr handles are announced in (WM.7); strings clipped identically (A13) |
| RQ-IPC-11 | IPC.13 | the icon object of 02 §14.2 plus `path` for pixel sources (A15); `desktop_id`; `file` for an absolute `Icon=` (04 read `name`) |
| RQ-IPC-12 | IPC.5 | geometry-only changes at most every 50 ms per window during a move or resize (02 §10.4) |
| RQ-IPC-13 | IPC.5 | stronger: a slow subscriber's state deltas are coalesced; it is closed only after 30 s without progress (02 §10.5) |
| RQ-IPC-14 | IPC.3 | `[ipc] allow` defaults to all nine classes |
| RQ-PROTO-1 | WM.10 | 01 §8.3 (L3) |
| RQ-PROTO-2 | WM.10 | 01 §8.4 (L4: work-area constraint) |
| RQ-PROTO-3 | WM.10 | 01 §8.2 (L2) |
| RQ-PROTO-4 | WM.13 (+ IPC.2 parses `when-locked`) | 01 §9 |
| RQ-PROTO-5 | WM.15 — **changed** | inhibition as 01 §10; IPC input actions and the typist are not activity (02 §13.4, A8); physical, virtual-device and test-socket input is |
| RQ-PROTO-6 | WM.11 | 01 §13 |
| RQ-PROTO-7 | WM.7 (+ WM.2 `listing_serial`) | 01 §6; `activate` = `activate_window` (A6), `close` = `close-window` |
| RQ-PROTO-8 | WM.8, WM.9 | 01 §7; previews do not light the sharing indicator (`[capture] indicator_previews = false`) |
| RQ-PROTO-9 | WM.12 (+ WM.2 store) | 01 §12 |
| RQ-WS-1 | WM.6 | 01 §5 |
| RQ-WS-2 | WM.4 — **changed** | shown on the **focused** output (U4, A6) |
| RQ-WS-3 | WM.4, IPC.4 | |
| RQ-WS-4 | WM.4 | 01 W11 |
| RQ-WS-5 | WM.5 | 01 §3.14 |
| RQ-WS-6 | IPC.1 (spellings), WM.4 (semantics) | `{ focus-workspace = N }`, `{ move-window-to-workspace = N }`, `{ toggle-special-workspace = "magic" }`, `{ move-window-to-workspace = "special:magic" }` (A1) |
| RQ-SHOT-1 | SHOT.4 (+ WM.18: `Print` is a default bind, A33) | `"Print" = "screenshot"` or `{ screenshot = "interactive" }`; passes the modal filter, Print again cancels (03 SH-23) |
| RQ-SHOT-2 | SHOT.8, SHOT.9 | through the portal (A29); needs `[general] portal = true` (the user's setting) |
| RQ-SHOT-3 | SHOT.2 | 03 §10 |
| RQ-SHOT-4 | SHOT.4, IPC.15 | `screenshot {target, save: {"file": …}}` replies after the file is renamed into place |
| RQ-BIND-1 | IPC.2 (parse), WM.13 (`when-locked`), WM.16 (`repeat`, `when-inhibited`) | A2 |
| RQ-DPMS-1 | WM.14 (both `OutputSink::set_power` arms and `HeadlessSink::powered`, A7) — **changed** | physical, virtual-device and test-socket input wakes outputs; IPC input actions do not (02 §24 item 9, A8); a headless output that is off renders nothing and reads back black |

### 0.4 The drafts' open decisions, as decided

Accepted as proposed (U6) unless the Status column says otherwise.

| Draft item | Decision | Status |
|------------|----------|--------|
| 01 §20.1 | `on_other_output = "swap"` | accepted (U4) |
| 01 §20.2 | activation of a window on a workspace shown elsewhere moves the focus there; a hidden one is shown on the focused output | accepted (U4) |
| 01 §20.3 | `"+1"`/`"-1"` = existing workspaces of the focused output | accepted |
| 01 §20.4 | `previous` per output | accepted |
| 01 §20.5 | `suspend_hidden = true` | accepted |
| 01 §20.6 | window captures continue while locked | accepted |
| 01 §20.7 | the sharing indicator shows on the lock screen | accepted |
| 01 §20.8 | export previews do not light the indicator | accepted |
| 01 §20.9 | layer popups take the keyboard on grab even with `keyboard_interactivity = none` | accepted |
| 01 §20.10 | wake on key and pointer by default | accepted (A8) |
| 01 §20.11 | `exit` does not work while locked unless `when-locked` | accepted (flag renamed, A2) |
| 01 §20.12 | a new window on a hidden workspace stays hidden and marks it urgent | accepted |
| 01 §20.13 | no window rules, no pinned windows | accepted (U7) |
| 02 §24.1 | all nine classes on by default | accepted |
| 02 §24.2 | sandboxed peers refused; `sandboxed_read` opt-in | accepted |
| 02 §24.3 | IPC key presses do not trigger binds unless `binds: true` | accepted |
| 02 §24.4 | X11 icons: `.desktop` before `_NET_WM_ICON` | accepted |
| 02 §24.5 | typing pace 2 ms | accepted |
| 02 §24.6 | one connection may carry requests and events | accepted |
| 02 §24.7 | window ids are the 32-character identifiers | accepted |
| 02 §24.8 | Hyprland workspace ids and selectors | accepted (A3, A4) |
| 02 §24.9 | physical input wakes; IPC input and typing neither wake nor count as activity; virtual devices do | accepted (A8) |
| 02 §24.10 | frame callbacks at 1 Hz while off | accepted (01 §11.1 agrees) |
| 02 §24.11 | runtime binds only on safe chords; modifier-key binds never swallow | accepted |
| 02 §24.12 | IPC screenshots follow `[capture] clients`; clipboard and notify off unless asked; `hide_caller` default false | accepted (`hide_caller` is in S1, A36) |
| 02 §24.13 | no runtime config writes except `configure-output` | accepted |
| 02 §24.14 | `focus.window` keeps the last window under a launcher | accepted |
| 02 §24.15 | `close-window` without an id acts on the keyboard focus | accepted |
| 02 §24.16 | no Hyprland IPC emulation | accepted |
| 03 §19.1–3 | tone mapping, Ctrl+C, OCR saving | **decided by U3** (A18, A19) |
| 03 §19.4 | `png_compression = "balanced"` | accepted |
| 03 §19.5 | `cursor = false`, no toggle in the UI | accepted |
| 03 §19.6 | multi-output regions at the largest scale | accepted |
| 03 §19.7 | outputs changing cancel the UI | accepted |
| 03 §19.8 | window target = client area, window snap = frame | accepted; the IPC's `decorations` asks for the frame (A36) |
| 03 §19.9 | `freeze = false` captures at confirmation | accepted |
| 03 §19.10 | notifications only through the portal | accepted (A29) |
| 03 §19.11 | no `hide_caller`, no HDR companion, no blur/pixelate/highlighter, no moving or deleting single annotations | accepted (U7 for the companion), except that `hide_caller` is in S1 (A36) |
| 03 §19.12 | default `path` in the pictures directory; the user sets `/mnt/HDD/…` | accepted (U3) |
| 03 §19.13 | interactive IPC screenshots allowed under `clients = "portal"` | accepted |
| 03 §19.14 | no indicator for IPC stills | accepted |
| 03 §19.15 | black-and-white selection border | accepted |
| 03 §19.16 | the screenshot bind toggles the UI, does nothing while another dialog is up | accepted |
| 03 §19.17 | the roll-off only for the native tool | accepted (A18) |
| 04 §7 V1 | share the Hyprland config's state directory | accepted |
| 04 §7 V2 | bar α 0.94, panels α 0.96 | accepted |
| 04 §7 V3 | toasts bottom-right, newest nearest the bar | accepted |
| 04 §7 V4 | each bar shows its own screen's workspaces | accepted |
| 04 §7 V5 | minimized windows stay in the taskbar | accepted |
| 04 §7 V6 | media keys through a Quickshell handler | accepted |
| 04 §7 V7 | no repeat on the mute keys | accepted |
| 04 §7 V8 | previews never light the indicator | accepted |
| 04 §7 V9 | two environment variables for the idle timeouts | accepted |
| 04 §7 V10 | previews depend on the join | accepted |
| 04 §7 V11 | synthetic input may drive the screenshot UI and lock screen headless | **changed by A9**: the test socket's input is physical input of the headless seat, so these flows are tested headless without lifting the IPC's gate |

### 0.5 Follow-ups (not in S1)

Agreed with the user (U7, U10):
* Pinned or sticky windows, window rules (`app_id` → workspace, opacity) (U7).
* Always-on-top (U10).
* `Super` + wheel workspace scrolling, and wheel binds in general (`"Super+WheelDown" = {
  focus-workspace = "+1" }`, a pointer chord kind next to A34's buttons) (U10). Until then the
  bar's wheel on the workspace pills scrolls workspaces (04 §2.10).
* The three-finger touchpad workspace swipe (libinput gestures) (U10).
* EIS/libei and a RemoteDesktop portal (U7; 02 §13.9 is the design to start from).
* An HDR companion file (JPEG XL, AVIF or PNG with cICP) next to the SDR PNG (U7).
* Blur (with `ext-background-effect-v1`, which Quickshell 0.3.1 binds) and animations (U7).

Later by construction:
* S2: the native panel and its supervised helper (U1).
* A Quickshell patch exposing ext-foreign-toplevel identifiers on `Toplevel` (04 V10, accepted),
  and CI on a GPU runner (04 TD14, accepted).

---

### 0.6 Implementation log (lead amendments made while building)

Deviations accepted from package reports; later packages follow these over the text above.

* **L1 (wave 1, WM.1).** The portal contract's amendment for the all-outputs rename is **A20**, not
  A16 (A16–A19 were taken by the M6 review fixes); read A26 and the WM.1 row accordingly.
  capture-probe writes `all-outputs-NNNN.png`; portal-probe's commands are renamed without aliases.
* **L2 (wave 1, IPC.1).** `skarn-ipc`'s model and reply structs are **not** `#[non_exhaustive]`
  (Skarn builds them with struct literals); compatibility rests on `#[serde(default)]` and ignoring
  unknown fields. `Request::class()` is `None` for `batch` and the open methods: the server uses
  `Request::classes() -> ClassSet` (a batch's is the union of its actions'; `subscribe`'s is read,
  plus cursor when the cursor topic is asked for). The `schema` feature (schemars) is **not built**:
  `skarn msg schema` needs it added first (IPC.8 adds it or reports it). `BindValue` refuses
  IPC-only actions at parse time with the value's line and column.
* **L3 (wave 1, WM.2).** Smithay 0.7 does not call `SeatHandler::focus_changed` when the keyboard
  focus is cleared, so `on_focus_changed(None)` is also called where Skarn clears it (no windows
  left; a click on the empty desktop). `IdleInhibitorInfo` is
  `enum { Surface { window: Option<ToplevelId> }, Ipc { owner: IdleInhibitOwner, reason: String } }`;
  the focus stamp is bumped by `window::stamp_focus(window, now)` (a static counter,
  `window::next_focus_stamp()`); `GEOMETRY` is reported only when the committed size changes
  (`WindowState::committed_size`); `on_window_changed` calls `capture.toplevels_changed()` for
  `TITLE|APP_ID` (one path).
* **L4 (wave 1, SHOT.1).** The roll-off's strict-monotonicity test holds in f32 for peaks up to
  about 4000 cd/m²; at 10 000 it only requires no fall beyond last-bit rounding. The pinned D30
  conversions live in `src/color/testdata/d30-conversions.txt`.
* **L5 (wave 1, QS.1).** The port repository starts with an empty root commit on `main`, then a
  verbatim-copy commit, then the port; `pragma ComponentBehavior: Bound` is used where qmllint
  needs it.
* **L6 (wave 2, WM.3).** `Member` has `minimized: bool`; WM.4's minimize/restore call
  `WorkspaceSet::minimize(window, offset)` / `unminimize(window) -> Option<offset>`, not `park`. A
  removed output's slot leaves `outputs()` at once but `output_area(name)` reads it until
  `forget_output`: the shell takes output areas from `output_area()`. `departed[N]` is also kept
  when the last output goes. Changes are ordered as `Change::Hide`/`Change::Moved`'s doc comments
  say (WM.4's `apply_workspace_changes` follows them). A following `move_family` focuses the
  target without back-and-forth. `target_for_new_window(&mut self) -> (WorkspaceId, Vec<Change>)`.
  `WorkspaceState::new(dh, config)` takes the DisplayHandle for WM.6's global. `WorkspaceInfo<W =
  Window>` is generic.
* **L7 (wave 2, WM.8).** Export sessions: `FrameResource::Export(Box<dyn ExportFrame>)` until WM.9
  adds the generated type; `SessionResource::Export { manager, client }`; `Session.origin:
  Option<ExtImageCaptureSourceV1>`. `stop_all` stops only sessions that count as sharing
  (`is_sharing`): previews that do not light the indicator keep running on stop-sharing.
  `PendingFrame.size` records the captured buffer size.
* **L8 (wave 2, WM.10).** Until WM.4, "the focused output" in the layer code is the output of the
  keyboard focus, else the one under the pointer (`focus_ordered_outputs`, which WM.4 replaces);
  L2's re-fit covers maximized windows whose first output is the output. A window popup gets the
  whole output while any window is fullscreen on it.
* **L9 (wave 2, IPC.2).** `ActionOrigin::Bind` carries no chord; `JobId(pub u64)` is defined in
  `src/ipc/mod.rs` (IPC.3 may replace it); `IpcError` is an alias of `skarn_ipc::ErrorBody`. Until
  later packages, `id` on close/minimize/restore answers unsupported `window-ids`, spawn `cwd`/`env`
  answers `spawn-cwd-env`, `toggle-hdr` other than a name or `"*"` answers `output-references`.
  Window actions with nothing focused now answer `no-focused-window` (binds log it at debug). A
  pointer-only action on a key chord is logged and skipped in `compile_binds` (WM.19 makes it an
  error with position).
* **L10 (wave 2, IPC.8).** `skarn msg schema` is not built (needs schemars derives and hand impls for
  the custom-serde types): deferred to IPC.16 or a follow-up. `ClientError::Connect(PathBuf,
  io::Error)` exists (exit 3 before `hello` is answered, 4 after); `Client::connect_with(path, name,
  timeout)`, `hello()`; `cli::main(&[String])` and a testable `cli::run`. `--timeout 0` = none;
  `--pretty` implies `--json`; global options come before the command; `screenshot -o - --json`
  writes the ok object to stderr.
* **L11 (wave 2, IPC.12).** `X11Event::Pid { pid: Option<u32> }`; X11 icons are kept per xid in
  `XWaylandState.helper` (`X11HelperLink`) and report `WindowChange::ICON`; conversion to `Image` is
  IPC.13's. `Skarn::x11_client_pid` and `x11_kill_client` take callbacks.
* **L12 (wave 2, SHOT.5).** Setting a colour hold also cancels a running `hdr = "auto"` fall-back
  timer; `display_peak` uses the output's current state (`is_hdr()`).
* **L13 (process).** Agents never connect to the user's running displays (`DISPLAY=:0`,
  `WAYLAND_DISPLAY` of the session): ignored tests that need X run only against a private Xwayland
  or Xvfb, or are left to the TTY checklist.
* **L14 (wave 3, WM.11).** `XwmHandler::send_selection` serves Skarn's owned selection before
  asking Wayland clients (Smithay drops a refused fd). Extra API: `Skarn::owned_selection(target)`,
  `write_owned_selection`, and generic helpers shared with the harness. `set_owned_selection`
  returns 0 and changes nothing above `MAX_OWNED_BYTES`; fds that cannot be non-blocking or polled
  are closed at once.
* **L15 (wave 3, TEST.1).** `switch_vt` lives in `src/ipc/actions.rs` and calls
  `backend.change_vt`. `OutputSink::frame_submitted` returns `Result<Option<FrameUserData>,
  (RenderFailure, String)>`; `RenderFailure` is `pub`. The output setup tail is split around the
  KMS-only steps (`device::map_new_output`). Signal handlers are installed in `finish_startup`
  (headless gets them too). `DeviceAddError::NoSession`; `init_udev` takes the session. TTY check T1
  (no behaviour change on KMS) is the user's.
* **L16 (wave 4, IPC.3).** `config::ipc_env(socket, exe)` is appended by `Skarn::child_env`
  (config::child_env keeps 4 arguments); `[general] env` names are interned `EnvName`s; a removed
  env variable goes back to the inherited value or "" at reload. `ActionOrigin::Ipc { conn, peer }`
  exists. The portal's and dialog clients' `ClientState.pid` stay None (the state is created before
  the spawn). `PeerInfo` has no pidfd. Received fds belong to the byte range of their recvmsg.
  `send-keys`, `type` and `screenshot` are not batchable; an X11 `kill-window` in a batch is
  detached (IPC.6 may refuse it). A 5 s timer closes stalled readers while the IPC is on.
* **L17 (wave 4, SHOT.2).** `PathEnv` lives in `src/screenshot/config.rs` (SHOT.3 re-exports it).
  `screenshot_action` is not stubbed: the IPC.2 arm answers `unsupported` until SHOT.4. The
  `text_sizes`/`widths` cross-check reports the `[screenshot]` table's position. Unknown `$NAME`s or
  an unclosed `${` in `path` are config errors. `ScreenshotConfig::hdr_to_sdr(display_peak)` is
  ready for SHOT.4.
* **L18 (wave 4, TEST.2).** `KeyFilter::press_synthetic(key, binds, suppressed)` instead of new
  struct fields. The seat functions drop synthetic presses, motion and scroll while a modal dialog
  is up (releases pass), besides IPC.9's gate. `Skarn::clamp_to_layout` clamps absolute synthetic
  motion to the nearest output point. `keycode_for`/`resolve_chord` simulate xkb levels and prefer
  keycodes ≤ 255. Until IPC.9, a synthetic key firing a bind runs as `ActionContext::bind()`. The
  real-Skarn seat harness is `src/input/seat_tests.rs` (needs a render node; skips without one).
* **L19 (wave 5, WM.18).** Default binds are the `DEFAULT_BINDS` TOML constant in
  `src/config/mod.rs`, compared with the example's `[binds]` by a test (and by
  `ipc/tests/action_syntax.rs`); WM.19 adds its pointer defaults to both. `Keybind.origin:
  BindOrigin`. Defaults come first in sorted chord order. `--check-config` prints chords through
  `Chord::describe()` (xkb names, e.g. `Super+Prior`). A pointer-only action on a key chord neither
  replaces nor removes that chord's default. Note: portal global shortcuts now conflict with more
  Skarn chords (Super+1..9, Print, Alt+F4); users free one with `"none"`.
* **L20 (wave 5, IPC.4).** `CaptureState::stop_listed_session(id) -> bool`. Session lists and
  `Window.captured` count only sessions that share (not silent previews). The active window is
  settled per turn in `ipc_refresh`. `Output.vrr.active` is the desired state (the applied one is
  IPC.7's). The hooks call `Skarn::ipc_window_opened`, `ipc_focus_changed`, `ipc_window_closed` in
  `src/ipc/host.rs`, where IPC.5 adds its marks. `ConfigInfo` is ok/0 until IPC.5's
  `on_config_reloaded`. `binds` lists `[binds]` and portal shortcuts (runtime binds IPC.14). Under a
  modal dialog, `window-at`/`cursor` answer `over = dialog`. Focus names the regular workspace, not a
  special one shown over it.
* **L21 (wave 5, IPC.9).** `ActionOrigin::SyntheticBind { conn }` (no chord). An unregistered
  synthetic id runs binds as `ActionContext::bind()`. Releasing a key the source does not hold is
  ignored. Rate charging: releases are free; a press charges only modifiers the source does not
  already hold. Non-finite coordinates and unparsable chords are `invalid-params`.
* **L22 (wave 5, SHOT.3).** `OcrPlan { env, cwd }` and `SavePlan::Template { env: PathEnv, .. }`
  are filled by SHOT.4 on the main thread. `rasterise`/`text_at` take a `FontSpecTemplate`.
  `Worker::start<D>(handle, on_event)` is generic. Saving is `Staged::write` then `commit` (drop
  removes the temporary file). `ScreenshotError { code, message }` lives in `request.rs`.
* **L23 (wave 5, TEST.3).** `--test-socket` is parsed but served by TEST.4. Headless targets are
  Argb8888 in practice. The frame timer fires at the render's target time. `schedule_render_now`
  wakes the loop when headless. `RenderFailure::DeviceLost` (headless only) stops the loop;
  `main_loop` returns `Result<(), String>`. `init_render_globals` is shared. A headless `,hdr` output
  has HDR capabilities but `hdr_capable = false` (TEST.5 switches it). A reload does not re-apply
  `[outputs.NAME]` to headless outputs. `Skarn::with_socket(.., Option<&str>)`.
* **L24 (wave 6, WM.4).** The compositor side of workspaces is in `src/workspace/{shell,actions}.rs`.
  `MinimizedWindow.location` stays (global position at minimize; the model holds the real restore
  offset). `run_workspace_action(&WorkspaceAction, ActivationSource) -> Result<ActionReply,
  ErrorBody>`; `move_window_to_workspace` takes `&WorkspaceTarget`. `move-window-to-output` with
  follow moves without follow, then activates the window. `clamp_to_work_area` keeps only the
  frame's top-left inside the work area. Parked windows get a capture place flagged minimized until
  WM.5's `WindowPlace::hidden`. `layer_output` uses the focused output.
* **L25 (wave 6, IPC.10).** `[input] virtual_devices` creates/removes both manager globals (no
  shared filter); the predicate `may_use_virtual_devices` is in `src/synthetic/mod.rs` (IPC.11 may
  move it to policy.rs). The focus bounce does not re-send selection focus (Smithay, L3). Existing
  virtual devices keep working after `virtual_devices = false`.
* **L26 (wave 6, IPC.13).** `WindowIconReply.path: Option<String>` (null for no icon; `skarn msg`
  prints "No icon"). `IconInputs` has `toplevel_name` and `entry_icon`; `IconSource` has `x11_class`.
  Pixel sources give only `path`. The `skarn-icons` thread starts even with `[ipc] enable = false`
  (titlebars use its desktop index). `IconLoader::load_for_app_id` is gone (titlebars use `chain()`).
  An icon-theme change does not bump the icon serial.
* **L27 (wave 6, SHOT.6).** `UiCommand::Host(String)` moves a dialog to its preferred output;
  `Ui::model_changed()` became `Ui::refreshed(changed)`; `Ui.now` times wheel answers. `TextEdit`
  keeps a sticky column. `icon_button(IconButton { glyph, kind, selected, enabled })`. The `Copy`
  glyph is two portrait sheets.
* **L28 (wave 6, TEST.4).** Readback orientation follows Skarn's renderer (Smithay's
  `Transform::transform_*_in` are the opposite for 90°/270°). `wait-idle` counts from the request.
  Readback rects must lie inside the output. `output-add` replies `{output, enabled}`.
* **L29 (wave 6, QS.5).** The port README's `focus_follows_mouse` line stays commented until WM.19.
* **L30 (wave 7, WM.12).** `Skarn::spawn_env()` = `child_env()` + a fresh granted activation token
  (`XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID`); `Skarn::spawn`/`spawn_in` use it (binds, startup,
  IPC spawn); the portal gets `child_env()` only; inherited tokens are removed. X11 urgency follows
  only changes of the `WM_HINTS` flag (also read at map).
* **L31 (wave 7, WM.6/WM.7).** One predicate `may_manage_windows` covers ext-workspace and
  wlr-foreign-toplevel-management. Per-turn steps are `Skarn::workspace_protocol_refresh` and
  `Skarn::ftm_refresh` (after `capture_refresh`). `ExtWorkspaceState::update<D>(state, snapshot)`
  is an associated function; ftm's `update` takes an output closure. ftm states come from the
  toplevel's pending state. A manager bound late gets its handles at the next update in the same
  turn.
* **L32 (wave 7, WM.14).** `OutputSink::set_power(on, &mut VulkanRenderer) -> Result<(),
  RenderFailure>`; only a key going down on an idle keyboard wakes; predicate
  `may_control_output_power`; `apply_surface_config` re-clears powered-off CRTCs after a mode
  change. TTY T25/T25b (NVIDIA DPMS) are the user's.
* **L33 (wave 7, IPC.5).** `subscribe` is answered at the end of the loop turn. Outputs are rebuilt
  per turn only while someone follows the outputs topic. Keyboard and cursor changes are found by
  cheap per-turn checks (no marks in input.rs). A changed bind is re-sent as `bind-added`.
* **L34 (wave 7, IPC.6).** `reload_config` wraps `try_reload_config() -> Result<(), String>` (which
  calls `on_config_reloaded`). Tag changes report `WindowChange::empty()`. Move/resize/centre put
  the window on top. Geometry actions on a fullscreen window answer `unsupported`
  (`fullscreen-geometry`). `fullscreen-window` on another output moves the window to that output's
  active workspace.
* **L35 (wave 7, IPC.11).** The typist has its own virtual-keyboard global (role `Typist`,
  `may_use_typist_keyboard`), exempt from the flood guard; `KEYS_PER_KEYMAP` = 243; the queue lives
  on the main thread; text over 4096 bytes is `too-large`.
* **L36 (wave 7, SHOT.4).** Interactive/edit targets answer `unsupported` until SHOT.7; the
  clipboard delivery answers `unsupported` alone and is skipped beside save/fd until SHOT.10;
  notify is a debug line until SHOT.8. `screenshot_render_stills(.., hide_pid)`. `frame` on a
  hidden/minimized window falls back to the client area. `Deliveries::memory` for images up to
  64×64.
* **L37 (wave 7, TEST.6).** Scenarios are `skarn_e2e::scenario! { fn … }` blocks; run with
  `SKARN_E2E=1 cargo test -p skarn-e2e` (TEST.7 adds `make e2e`). The session HOME is private; long
  `$TMPDIR`s fall back to /tmp. A finished session kills Skarn's process tree. HL-8 checks that the
  parent's activation token never reaches the session (Skarn's own tokens are expected, L30).
* **L38 (wave 8, WM.9).** hyprland-toplevel-export is vendored in `protocols/` (with a README of
  its source and licence); the generated frame implements `ExportFrame` (L7 stays). A dma-buf whose
  modifier the renderer refuses fails the frame instead of raising `invalid_buffer`.
  `[capture] indicator_previews` (default false).
* **L39 (wave 8, WM.13).** Locking uses the real headless Skarn in its tests. `OutputContent.lock`
  carries the lock state to the renderer. `LockState` reads `config.lock` when it locks or
  abandons (a reload applies at the next lock). While locking, a 500 ms timer and `lock_refresh`
  (per turn, before `refresh_focus`) check progress. Keys with no lock surface focused are
  swallowed (`KeyAction::Swallowed`; `KeyFilter { locked, lock_focused }`). Dialogs are suspended
  while locked (`Ui.suspended`). The port's lock scenarios are QS.4/QS.6's. TTY T11, T12 are the
  user's.
* **L40 (wave 8, SHOT.8).** `skarn_notifier_v1`: serials live in each object's user data; app name
  and icon are clipped to 256 bytes; relative or non-UTF-8 paths are sent empty; an fd-only
  delivery notifies "Screenshot taken"; OCR outcomes win over a save. Thumbnails keep the newest 8.
  The wire test allows interfaces appended after the old ones (`S1_APPENDED`).
* **L41 (wave 8, TEST.5).** Headless HDR needs `Abgr16161616f` among offscreen formats; no 10-bit
  fall-back.
* **L42 (wave 8, TEST.7).** `make e2e` exports the port's `main` to `$(CARGO_TARGET_DIR)/e2e-qs`
  (skipped when `SKARN_E2E_QS_CONFIG` is set). Variables: `QS_PORT`, `QS_BRANCH`, `E2E_THREADS`,
  `E2E_ARGS`.
* **L43 (wave 8, TEST.8).** `e2e-solid-window` gains `popup` and self-requested activation tokens.
  "Within one frame" is checked as "in the same batch". IPC-5 waits for `power: "off"` after the
  flip in flight.
* **L44 (wave 8, QS.3).** `shell.qml` gains `import Quickshell.WindowManager` and the debug
  `workspaces` field (sorted as the pills are).
* **L45 (wave 9, IPC.7).** Every config type serialises in its file spellings (new types must
  derive Serialize: the JSON round-trip test enforces it). `configure-output` overrides live in
  `Backend.output_overrides`, re-apply only the named output, answer `unsupported`
  (`configure-output-headless`) headless, refuse disabling the last enabled output, and are cleared
  by a successful reload. `config-get` also lists every existing output under `outputs`.
* **L46 (wave 9, WM.5).** Hidden-window suspension runs at the end of `capture_refresh` and resumes
  only windows Skarn suspended for being hidden. An export stream counts as captured until it idles
  out (5 s).
* **L47 (wave 9, WM.15).** Idle inhibitors are counted per surface; activity inside the 16 ms
  throttle is passed on by a trailing timer; `idle_inhibitors()` lists holders even while locked.
  An inhibit-idle fired by an IPC connection's synthetic bind belongs to that connection. The port's
  IdleMonitor e2e is QS.4/QS.6's.
* **L48 (wave 9, WM.16).** While a Skarn dialog is up, the dialog step alone decides (dialog-passing
  binds fire even under an inhibitor). A repeat stops when lock, dialog or VT state changes.
  `KeyAction::RepeatBind(Action)`. The seat's inhibited state is Skarn's own record.
  `ShortcutsInhibit::inhibits(surface)` (lead) lets pointer binds keep off an inhibiting window.
* **L49 (wave 9, WM.19).** A Skarn-started move/resize grab ends on the release of the button that
  started it. Pointer chords refuse bind flags. A pointer-only action on a key chord is a parse
  error. `ActivationSource::Pointer`. The inhibitor check was wired to WM.16 at merge (L48).
* **L50 (wave 9, SHOT.7).** `screenshot_ui_prepare` returns `Prepared`; output changes are caught
  in `Dialog::refresh` (idle callback). Border and dim are physical-pixel solids. The toolbar hides
  during drags; handles show with the selection tool only; a wheel notch is 45 logical px. Copy is
  disabled until SHOT.10 (Ctrl+C still saves when `copy_saves`).
* **L51 (wave 9, SHOT.9).** Show-in-folder falls back to `xdg-open <dir>` also when `ShowItems`
  fails; the capabilities cache clears when a Notify fails; at most 64 remembered notifications;
  D-Bus calls time out after 30 s; failure reasons are cut to 1024 bytes.
* **L52 (wave 9, QS.2).** `Windows.iconFor` also uses the icon's `file`; the
  `fullscreenOnFocusedOutput` debug field is QS.4's.
* **L53 (fix-qs, after wave 10).** Four blockers QS.4 found with the real port, fixed:
  closing a layer surface and unlocking no longer kill the client (`crate::dead_roles`: commits on a
  surface whose layer or lock role object is gone pass Smithay's role checks; a null buffer on a
  released lock surface is set aside); reads of the keyboard focus go through
  `Skarn::keyboard_focus()` and focus changes from inside `SeatHandler::focus_changed` through
  `defer_while_keyboard_busy` (the keyboard-lock deadlock); a popup grab that arrives before the
  popup has a parent (Qt sends `xdg_popup.grab` before `zwlr_layer_surface_v1.get_popup`) is kept
  and carried out when the layer shell gives it its parent. Every grab refusal is logged at debug.
  Known limits: a click on the port's own wallpaper does not close a bar popup (Smithay's popup grab
  keeps same-client clicks); keys typed right as the lock screen appears can be lost by Qt.
* **L54 (waves 10-12 and fix-final).** Runtime binds are step 6 of the key filter
  (`press_runtime`; a bind on a bare modifier only notifies; owner-only `bind-triggered`); the
  pickers answer `locked`, `busy`, `outputs-changed`; pick-color's x/y is the pixel centre and its
  still is a `screenshot-taken`. `version.features` lists every built feature (virtual devices only
  while `[input] virtual_devices` is on). A layer surface whose client disconnects is unmapped at
  once (QS.6). The e2e port sessions run offline: `QS_SKARN_OFFLINE=1`, the Open-Meteo fixture, a
  fixed GPU line, a private `QS_SKARN_WALLPAPER_DIR`, web searches and power actions written to
  files (`SessionBuilder::quickshell_env`); bar buttons are found through the port's debug `bars`.
  Test peers shut their sockets down on disconnect (a spawned child can hold a copy). For cliphist
  to keep screenshots, `wl-paste --type image --watch cliphist store` runs beside the text watcher.

## 1. Global rules

### 1.1 Threading: nothing blocks the compositor loop

* **The main thread** (calloop) never waits for a client, a disk, a child process, another thread
  or the GPU. Fences are calloop sources (`capture_watch`'s pattern); pipes and sockets are
  non-blocking `Generic` sources; timers replace sleeps. The only synchronous work allowed is what
  Skarn already does: atomic KMS commits (HDR switches, and now DPMS off/on and
  `configure-output` modesets, 01 §16.2), reading the config file, and bounded CPU work
  (scene builds, diffs, serialisation with the budgets of 02 §10.4).
* **Worker threads** are named, started lazily, talk to the main thread only through
  `calloop::channel` (results) and non-blocking `mpsc`/pipes (commands), and are told to stop,
  never joined, at exit. No thread waits for the main thread while the main thread waits for it.

| Thread | Owner | Blocks on |
|--------|-------|-----------|
| `skarn-ipc-admit` (≤ 4) | IPC.3 | `/proc/<pid>/root` of a peer in another mount namespace; 1 s deadline, fail closed |
| `skarn-icons` | IPC.13 | `.desktop` scans, theme lookups, image decode, PNG encode and write |
| `skarn-x11` | IPC.12 | X11 round trips on a second connection to XWayland |
| `skarn-typist` | IPC.11 | Wayland round trips to Skarn (served by the main loop), sleeps between keys |
| `skarn-screenshot` (nice +5) | SHOT.3 | annotation raster, PNG encode, file and fd writes, `tesseract` (killed after 30 s) |
| test-socket readback encoders (≤ 2) | TEST.4 | PNG encode of readbacks (headless only) |

* **Per-turn work** runs in the order of 01 §16.1 extended by the IPC:
  `dispatch → space.refresh → layer cleanup → popups.cleanup → workspace_refresh → lock_refresh →
  refresh_focus → capture_refresh → wm_protocols_refresh → idle_refresh → ipc_refresh (with
  synthetic_refresh) → color_management.flush_information → reap_children → flush_clients`
  (`src/backend/mod.rs:269-293` today). Each new step returns at once when nothing is dirty.

### 1.2 Security

* **Client classes** stay those of the portal contract (`src/capture/policy.rs:63`): Portal, Regular,
  Dialog, Sandboxed, XWayland (Denied). 02 adds the role `ClientRole::Typist` (the in-process
  virtual-keyboard client, IPC.11), which is `Denied` for capture and the toplevel list.
  `src/capture/policy.rs` is the one place for visibility predicates (`may_capture`,
  `may_list_toplevels`, and new `may_manage_windows`, `may_control_selection`, `may_lock`, 01 §15).
* **Who sees the new globals:**

| Global | Portal | Regular | Dialog | Sandboxed | XWayland | Owner |
|--------|:------:|:-------:|:------:|:---------:|:--------:|-------|
| `ext_workspace_manager_v1` | – | ✓ | – | – | – | WM.6 |
| `zwlr_foreign_toplevel_manager_v1` | – | ✓ | – | – | – | WM.7 |
| `hyprland_toplevel_export_manager_v1` | ✓ | per `[capture] clients` | – | – | – | WM.9 |
| `ext_session_lock_manager_v1` | – | ✓ | – | – | – | WM.13 |
| `zwlr_output_power_manager_v1` | – | ✓ | – | – | – | WM.14 |
| `ext_data_control_manager_v1`, `zwlr_data_control_manager_v1` | – | ✓ | – | – | – | WM.11 |
| `zwp_primary_selection_device_manager_v1` | ✓ | ✓ | ✓ | ✓ | bridged | WM.11 |
| `ext_idle_notifier_v1`, `zwp_idle_inhibit_manager_v1` | ✓ | ✓ | ✓ | ✓ | – | WM.15 |
| `xdg_activation_v1` | ✓ | ✓ | ✓ | ✓ | – | WM.12 |
| `zwp_keyboard_shortcuts_inhibit_manager_v1`, `wp_single_pixel_buffer_manager_v1` | ✓ | ✓ | ✓ | ✓ | – | WM.16 |
| `zwp_virtual_keyboard_manager_v1`, `zwlr_virtual_pointer_manager_v1` | – | ✓ with `[input] virtual_devices` | – | – | – | IPC.10 (the typist always) |
| `skarn_notifier_v1` | ✓ | – | – | – | – | SHOT.8 |

* **The IPC** admits only peers with Skarn's uid, refuses sandboxed peers (Flatpak, Snap, or
  unidentifiable) unless `[ipc] sandboxed_read` lists their app id for the `read` class, checks one
  of nine classes per method and action, and writes an audit log (02 §12). The socket's directory is
  0700, the socket 0600, and an unsafe `XDG_RUNTIME_DIR` switches the IPC off.
* **Synthetic input** (IPC input actions, the virtual keyboard and pointer, the typist) goes
  through one gate (02 §13): closed while the session is locked or one of Skarn's dialogs is up
  (the screenshot editor included); a closing gate releases every held key and button; synthetic
  keys never switch VTs; IPC keys trigger binds only with `binds: true`. Nothing a client sends can
  click, type into or dismiss Skarn's dialogs or the lock screen.
* **Captures:** screenshots never contain Skarn's overlays (03 SH-5); non-interactive IPC
  screenshots and `pick-color` follow `[capture] clients`; interactive IPC screenshots need the
  user's confirmation in Skarn's UI, guarded 500 ms; a locked session refuses screenshots and
  cancels an open editor; output captures show the lock screen, window captures continue (01 W35).
* **The test control socket** exists only with `skarn --headless --test-socket PATH` (04 §4.3):
  same-uid peers, never on KMS. Its input is physical input of the headless seat (A9).
* **Files an IPC peer names** are absolute, opened `O_NOFOLLOW`, `O_CREAT|O_EXCL` unless
  `overwrite` (03 §15). Runtime files live under `$XDG_RUNTIME_DIR/skarn/` (0700): the socket,
  `icons/`, `screenshots/` (notification thumbnails).

### 1.3 Configuration conventions

* Every table is `#[serde(default, deny_unknown_fields)]`; validated strings are `try_from`
  newtypes; every error names the key's line and column, and a bad value fails the whole file, as
  an unknown key does today.
* A new table is a struct in its subsystem's module (A23); `Config` gains one field, `Default`
  one line, `config.example.toml` one commented section, `--check-config` (`src/main.rs`) one
  line per table: all append-only. From IPC.7 on every config type derives `Serialize` mirroring
  its `Deserialize` (for `config-get`), and a test round-trips `config.example.toml` through JSON.
* A key is applied on reload unless its section says otherwise: `[screenshot]` from the next
  screenshot (an open editor keeps its snapshot); `[workspaces]` rules update names and homes, move
  no workspace; `[ipc] enable` opens or closes the socket; `[input] virtual_devices` hides or shows
  the globals.
* A package that adds a key adds it to `config.example.toml` and to `--check-config`, and
  `skarn --check-config config.example.toml` passes.
* Nothing in S1 writes the user's config. The port's config snippet (04 §2.20, as amended in 04)
  goes into the port's `README.md` (QS.5).

### 1.4 The action and bind vocabulary

One type, `skarn_ipc::Action` (IPC.1), in three written forms (02 §9.1). Fields are snake_case,
names kebab-case. **Bold** is the primary field. "Id" = `id: WindowId`, optional: the window
holding the keyboard focus (02 §9.3). "IPC only" actions are refused in `[binds]` (A1). Every
action's reply is an `ActionReply` (02 §9.8).

| Action | Fields | Class | Semantics owner |
|--------|--------|-------|-----------------|
| `exit` | – | session | existing (IPC.2 moves it) |
| `vt` | **`vt`** | session | existing |
| `reload-config` | – | exec | existing; replies `{config}` (IPC.6) |
| `spawn` | **`command`**, `cwd`, `env` | exec | existing; `cwd`/`env` IPC.6 |
| `emit-event` | **`name`**, `data` | window | IPC.6 |
| `focus-window` | **`id`**, `app_id`, `title`, `raise` = true, `warp_pointer` = false | window | IPC.6 (through WM's `activate_window`, `activate_window_no_raise`) |
| `focus-window-direction` | **`direction`** | window | IPC.6 |
| `focus-window-previous` | – | window | IPC.6 |
| `cycle-window` | – | window | existing (WM.4 scopes it to the focused output) |
| `close-window` | **`id`** | window | existing / IPC.6 |
| `kill-window` | **`id`**, `signal` = "kill" | window | IPC.6 (X11 through IPC.12) |
| `move-window` | **`id`**, `x`, `y`, `relative` | window | IPC.6 |
| `resize-window` | **`id`**, `width`, `height` | window | IPC.6 |
| `set-window-geometry` | **`id`**, `x`, `y`, `width`, `height` | window | IPC.6 |
| `centre-window` (alias `center-window`) | **`id`** | window | IPC.6 |
| `maximize-window` | **`state`** = toggle, `id` | window | IPC.6 |
| `toggle-maximize` | – | window | existing |
| `fullscreen-window` | **`state`** = toggle, `id`, `output` | window | IPC.6 |
| `toggle-fullscreen` | – | window | existing |
| `minimize-window` | **`state`** = on, `id` | window | existing / IPC.6 |
| `restore-window` | **`id`** | window | existing (WM.4 for hidden workspaces) |
| `raise-window`, `lower-window` | **`id`** | window | IPC.6 |
| `set-window-urgent` | **`state`** = on, `id` | window | IPC.6 (WM.2's store) |
| `tag-window` | **`tag`**, `state` = toggle, `id` | window | IPC.6 |
| `move-window-to-workspace` | **`workspace`**, `id`, `follow` = **true** | window | WM.4 |
| `move-window-to-output` | **`output`**, `id`, `follow` = **true** | window | WM.4 (to that output's active workspace) |
| `focus-workspace` | **`workspace`**, `output` | window | WM.4 (A5) |
| `toggle-special-workspace` | **`name`** = "special", `output` | window | WM.4 |
| `rename-workspace` | **`name`** (string or null; `""` clears too), `workspace` | window | WM.4 |
| `move-workspace-to-output` | **`output`**, `workspace` | window | WM.4 |
| `focus-output` | **`output`**, `warp_pointer` = true | output | WM.4 |
| `set-output-power` | **`state`**, `output` = "*" | output | WM.14 |
| `configure-output` | `output`, `mode`, `scale`, `transform`, `position`, `enabled`, `vrr`, `hdr`, `sdr_white`, `reset` | output | IPC.7 |
| `toggle-hdr` | **`output`**: an `OutputRef`, where `"*"` means the output under the pointer here (not all outputs), as today; `{ toggle-hdr = "DP-1" }` is the primary-field form | output | existing |
| `inhibit-idle` | **`state`** = toggle, `reason` | output | WM.15 (A20) |
| `switch-keyboard-layout` | **`layout`** | window | IPC.6 |
| `toggle-shortcuts-inhibit` | – | window | WM.16 |
| `pointer-move`, `pointer-move-relative`, `pointer-button`, `pointer-scroll`, `key`, `release-input` | 02 §9.3 | input | IPC.9 — IPC only |
| `send-keys`, `type` | 02 §9.3 | input | IPC.11 — IPC only |
| `screenshot` | **`target`** = "interactive", `edit`, `cursor`, `freeze`, `save`, `clipboard`, `notify` (A17) | capture | SHOT.4 |
| `stop-sharing` | – | capture | existing |
| `stop-capture` | **`session`** | capture | IPC.6 |
| `move-window-interactive`, `resize-window-interactive` | – | window | WM.19 — pointer binds only (A34) |

* **Bind values** (A2): an action plus any of `repeat`, `when-locked`, `when-inhibited`; or
  `"none"`, which removes a default bind (A33).
* **Default binds:** A33; `[binds]` is merged over them chord by chord.
* **References:** workspaces by `WorkspaceRef` (A3: `3`, `"name:web"`, `"special"`,
  `"special:magic"`, `"+1"`/`"-1"`, `"e+1"`, `"r+1"`, `"previous"`, `"empty"`); outputs by
  `OutputRef` (`"DP-1"`, `"focused"`, `"*"` where stated, `"left"`/`"right"`/`"up"`/`"down"`,
  `"next"`, `"previous"`; 01's `"prev"` is `"previous"`).
* **`skarn msg`** accepts every action name as a command (`skarn msg focus-workspace 3`), with the
  same parser (02 §17.4).
* **The key filter** is A28.

### 1.5 Naming

* **"Workspace"** means only the numbered and special virtual desktops. The composite of every
  output that capture code called a workspace is **"all outputs"**: `CaptureSource::AllOutputs`,
  `"all-outputs"` on the IPC, "All monitors" in the picker (unchanged). The restore-data kind
  `"workspace"`, the PipeWire `mapping_id` `"skarn-workspace"` and the CLI alias `--workspace` stay
  (01 §2.4). No S1 code or document calls the composite a workspace.
* **Wire:** method, action, event, topic, error-code and enum-value names are kebab-case; object
  fields and action fields are snake_case; bind flags are kebab-case (they sit next to the action
  name). Config keys are snake_case (existing convention).
* **Ids:** a window is its ext-foreign-toplevel identifier; a workspace is its reference string; an
  output is its connector name; layers, capture sessions, screenshots and connections are
  session-unique integers.
* **Packages** are `S1.<AREA>.<n>` with AREA ∈ WM, IPC, SHOT, TEST, QS, DOC; branches
  `pkg/S1.<AREA>.<n>`. In this contract the `S1.` prefix is often left out.
* **Language:** British spelling in documents, comments, log messages and UI strings (`centre`,
  `colour`, `behaviour`); protocol and API names keep their spelling (`center-window` is an alias
  only; Smithay's `color`).

### 1.6 Shared interfaces

Names and owners are binding; bodies follow the design doc.

**Hooks (`src/hooks.rs`, append-only bodies, A11).**

| Hook | Created by | Called from | Bodies added by |
|------|-----------|-------------|-----------------|
| `on_window_closed` (exists) | portal M1.7 | unchanged | IPC.4 (`ipc_window_closed`), WM.4 (model removal) |
| `on_output_added`, `on_output_removed` (exist) | portal M1.7 | unchanged | WM.4 (model), WM.6/WM.7 (dirty), IPC.5 (`touch(Outputs)`), SHOT.4 (`screenshot_outputs_changed`) |
| `on_capture_sessions_changed` (exists) | portal M1.9 | unchanged | IPC.5 (`touch(Capture)`) |
| `on_window_opened`, `on_window_changed(window, WindowChange)` | WM.2 | WM.2 (01 §16.3 call-site table) | WM.7 (wlr-ftm dirty), WM.6 (urgency), IPC.4/IPC.5 (`touch_window`) |
| `on_focus_changed(focus)` | WM.2 | WM.2 (`SeatHandler::focus_changed`, `src/state.rs:1200`) | WM.4 (last focus, focused output), WM.12 (urgency), WM.16 (inhibitors), WM.7, IPC.4 (active window) |
| `on_output_bound(output, wl_output)` | WM.2 | WM.2 (`OutputHandler::output_bound`) | WM.6, WM.7 |
| `on_workspaces_changed`, `on_focused_output_changed(output)` | WM.2 | WM.4 | WM.6, WM.7, IPC.5 |
| `on_output_power_changed(output, on)` | WM.2 | WM.14 | WM.13 (`lock_check`), IPC.5 |
| `on_lock_changed(locked)` | WM.2 | WM.13 | IPC.5 (`touch(Session)`), IPC.9 (`synthetic_refresh`), SHOT.4 (`screenshot_session_locked`) |
| `on_idle_inhibit_changed(inhibited)` | WM.2 | WM.15 | IPC.5 |
| `on_user_activity(kind)` | TEST.2 | TEST.2 (physical input), IPC.10 (virtual devices, not the typist's keyboard) | WM.14 (wake), WM.15 (idle, `last_activity_ms`) |
| `on_ipc_connection_closed(conn)` | IPC.3 | IPC.3 | WM.15, SHOT.4, IPC.9 |
| `on_config_reloaded(result)` | IPC.5 | IPC.5 (`reload_config`, `src/config/mod.rs:1165`) | IPC.5 |
| `on_modal_changed(modal)` | IPC.9 | IPC.9 (`src/ui/mod.rs`) | IPC.9, IPC.5 |
| `on_screenshot_taken(&ScreenshotTaken)` | SHOT.4 | SHOT.4 | IPC.15 (`screenshot-taken {screenshot: taken.info()}`) |

**Functions other areas call.**

| Provider | Items | Consumers |
|----------|-------|-----------|
| WM.2 | `window::{set_urgent, is_urgent, focus_stamp, last_focused, set_inhibits_idle, inhibits_idle}`, `ToplevelInfo::listing_serial`, `WindowChange`, `Skarn::{warp_pointer, refresh_pointer_focus}` | IPC.4, IPC.6, WM.7, WM.12, WM.15 |
| WM.2 (A31, placeholders) | `lock::{LockView, lock_view}`, `Skarn::is_locked`; `power::{OutputPower, PowerCause}`, `Skarn::output_power`; `idle::{IdleInhibitOwner, IdleInhibitorInfo}`, `Skarn::{idle_inhibited, idle_inhibitors, last_activity_ms}` | IPC.4 (`SessionState`, `Output.power`, `Focus.keyboard`), IPC.5, IPC.9, SHOT.4 (the `locked` error); WM.13, WM.14, WM.15 replace the bodies |
| WM.3 (A14) | `WorkspaceState`, `Skarn::{managed_windows, window_workspace, workspace_output, focused_output, shown_workspaces, window_placement, workspace_infos}`, `WorkspaceInfo`, `WindowPlacement`, `WorkspaceError` | IPC.4, SHOT.4, WM.4–WM.7 |
| WM.4 | `Skarn::{run_workspace_action, activate_window(w, ActivationSource), activate_window_no_raise, move_window_to_workspace, assign_workspace, apply_workspace_changes}` | IPC.6, WM.7, WM.12, WM.19 |
| WM.11 | `Skarn::{set_compositor_clipboard(CompositorSelection), set_owned_selection, clear_owned_selection}` | SHOT.10 |
| WM.13 | the bodies of `Skarn::is_locked()` and `lock::lock_view(output)`; `LockState` | WM.15, WM.16, WM.19; SHOT.4 and the IPC through WM.2's placeholders and the hook |
| WM.14 | `Skarn::{set_output_power, set_all_outputs_power}` and the body of `output_power`; both arms of `OutputSink::set_power`, `HeadlessSink::powered` | WM.13, TEST.5, the harness (IPC-5); IPC.4 through WM.2's placeholder, IPC.5 through the hook `on_output_power_changed` (`Output.power` is `on` until WM.14) |
| WM.15 | `Skarn::set_ipc_idle_inhibit(owner, reason)` and the bodies of `idle_inhibited`, `idle_inhibitors`, `last_activity_ms` | the IPC through `inhibit-idle`, the hooks and WM.2's placeholders |
| WM.18 | `default_binds()`, the merge in `compile_binds`, `[general] default_binds` | WM.19, QS.5 |
| WM.19 | `pointer_binds::{PointerBind, parse_pointer_chord}`, `[input] focus_follows_mouse` | — |
| IPC.1 | the whole `skarn-ipc` crate: wire, `Action` (with `bindable()`, `pointer_only()`), `BindValue` (with `Unbind`), `WorkspaceRef`, `OutputRef`, model, events, `ErrorCode`, `Class`, `discover`, `Replica` | every area, the harness |
| IPC.2 | `Skarn::run_action(&Action, &ActionContext) -> ActionStart`, `Keybind { locked, inhibited, repeat }` | WM, SHOT (arms), the key filter, WM.18 |
| IPC.3 | `IpcState` (with `new_job`, `complete`), `ConnId`, `JobId`, `Skarn::child_env` with `SKARN_SOCKET`, `SKARN_EXE` and `[general] env` | IPC.*, SHOT.4 (the action's reply), WM.15, the port |
| IPC.9 | `SyntheticInput` core, `Skarn::{synthetic_register, synthetic_gate, synthetic_refresh, …}` | IPC.10, IPC.11 |
| SHOT.1 | `HdrToSdr`, `color::math::Rolloff`, `source_peak`, `Conversion.tone` | SHOT.4 |
| SHOT.4 | `Skarn::{screenshot, screenshot_action, screenshot_cancel, screenshot_connection_closed, screenshot_interactive}`, `ScreenshotRequest { frame, hide_pid }`, `ScreenshotTarget`, `Deliveries { memory }`, `ScreenshotDone { pixels, requester, target, time_ms }`, `ScreenshotTaken`, `info()`, `PhysicalTexture`, `SkarnRenderElement::Physical` | IPC.15, SHOT.7, SHOT.8 |
| SHOT.5 | `OutputColor::{hold, display_peak}`, `Skarn::set_color_hold` | SHOT.4 (peak), SHOT.7 |
| SHOT.8 | `Skarn::notify(Notification) -> Result<u32, NotifyUnavailable>` | SHOT.9, any later area |
| TEST.1 | `OutputSink`, `KmsDevice`, `Backend::{is_active, change_vt, is_headless}` | WM.14, TEST.3, every backend package |
| TEST.2 | `InputSource`, `Skarn::{keyboard_key, pointer_motion_relative, pointer_motion_absolute, pointer_motion_to, pointer_button, pointer_axis}`, `synthetic::keymap::{KeyStroke, resolve_chord, keycode_for}` | IPC.9, TEST.4, WM.19 |
| TEST.3/TEST.4 | `skarn --headless`, `--ready-fd`, `--test-socket` | the harness, WM.14 |
| TEST.6 | the `e2e` harness API (04 §4.5), `gate()` (A32) | every package that owns scenarios (A32) |

### 1.7 Testing conventions

* **Layers** (04 §4.1): unit tests beside the code; in-process protocol harnesses (a `TestState`
  and wayland-client clients over socket pairs, inserted with the `ClientState` a real client would
  have: `src/capture/tests.rs`, `src/foreign/tests.rs`); `skarn --test-renderer` and
  `skarn --ui-preview` with pixel checks; the headless end-to-end harness (`make e2e`); the user's
  TTY checklist (§3.2) for what needs KMS or real devices only.
* **GPU tests** are `#[ignore = "needs a Vulkan device: cargo test -- --ignored"]` on
  `VulkanRenderer::new_for_any_device()`; `/dev/dri/renderD128` is mode 0666, so no seat is needed.
* **Real Vulkan validation.** The validation layer is not installed system-wide; a usable copy is
  at `/mnt/HDD/Projects/Bounce/.cache/validation`. Every package that touches `src/render/`,
  `shaders/`, `src/backend/` or a draw path runs
  `VK_ADD_LAYER_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/share/vulkan/explicit_layer.d
  LD_LIBRARY_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/lib SKARN_VK_VALIDATION=1
  VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true VK_KHRONOS_VALIDATION_ENABLE_MESSAGE_LIMIT=false`
  with `cargo run -- --test-renderer` and `--ui-preview <dir>`, checks that the log says
  "enabling VK_LAYER_KHRONOS_validation", and requires no `VUID-` and no hazard line. `cargo test`
  installs no tracing subscriber, so GPU unit tests alone prove nothing about validation. The
  harness gains `SKARN_E2E_VALIDATION=1` (TEST.6): headless Skarn runs with the same variables and
  a scenario fails on any `VUID-` or hazard line in Skarn's log.
* **Headless end-to-end** (04 §4.5–4.7): one Skarn per test in private XDG directories and a
  private D-Bus; tests wait on state, never on sleeps; pixels are probed with tolerances, never
  compared with golden images of Qt text; missing tools skip (`SKIP: <tool>`),
  `SKARN_E2E_STRICT=1` makes skips fail; the stale-binary guard refuses an old `skarn`. Each area
  appends its scenarios to its own `e2e/tests/<area>.rs`. The suite runs only with `SKARN_E2E=1`
  (`make e2e` sets it after building); otherwise every scenario returns at once (A32).
* **No test touches the user's session**: never `WAYLAND_DISPLAY`/`DISPLAY` of the running session,
  never the session bus, never `~/.config/skarn`, never `~/.config/quickshell/hyprland`.
* **Acceptance names the lowest layer that proves it**, plus an end-to-end scenario when behaviour
  crosses processes, plus a TTY item when only KMS can show it.

### 1.8 Formatting, build lanes, branches, commits

* **Never run `cargo fmt` or `cargo fmt --all` over the tree.** There is no `rustfmt.toml`, and the
  code is formatted with `max_width = 120`; a default run rewrites some 150 files. Format only the
  lines you touch, by hand, in the style around them. A **new** file may be formatted with
  `rustfmt --edition 2021 --config max_width=120 <file>` in the root crate (`src/`, `examples/`) and
  `rustfmt --edition 2024 --config max_width=120 <file>` in every other crate. The new crates
  `ipc/` (`skarn-ipc`) and `e2e/` (`skarn-e2e`) declare `edition = "2024"` (overriding 02 §6.1's
  2021) and `rust-version = "1.85"`; the workspace toolchain is ≥ 1.88 already (portal D52).
  "Every other crate" means `portal/` (edition 2024) and the new crates. Two existing members still
  declare 2021 (`protocols/Cargo.toml:4`, `file-chooser/Cargo.toml:4`); a new file there (WM.1,
  WM.9 and SHOT.8 touch `protocols/`) is formatted with `--edition 2021`, the edition its crate
  compiles with, and no S1 package changes a crate's edition.
* **Lanes.** A lane is a sequence of packages run by one agent at a time, in its own git worktree,
  with its own `CARGO_TARGET_DIR=/mnt/HDD/Projects/Skarn/target/lanes/<lane>` (inside the
  repository's ignored `target/`, never outside it). The lanes are named in §2.0; a lane's target
  directory is deleted when its last package is merged.
* **Branches.** One branch per package, `pkg/S1.<AREA>.<n>`, from the integration branch (`portal`
  at the time of writing, unless the lead names another); the lead merges with `git merge --no-ff`
  and re-runs the done checks on the result. Lockfile conflicts: `git checkout --ours Cargo.lock`,
  then `cargo metadata` (adds entries without bumping versions). An interrupted package is committed
  as "WIP" on its branch; the next agent resets it softly and finishes. The QS packages' branches in
  the port repository follow A30 with the same rules.
* **Commits:** a short imperative subject, a prose body explaining the behaviour, and the
  `Co-Authored-By` trailer the session's system reminder gives.
* **Done** (every package): its acceptance passes; `cargo test --workspace` and
  `cargo clippy --workspace --all-targets --all-features` are clean (the end-to-end suite is gated
  and does not run there, A32); render, backend and UI packages keep `skarn --test-renderer` and
  `skarn --ui-preview` green under validation (§1.7); every config key it adds is in
  `config.example.toml` and `skarn --check-config config.example.toml` passes; a package that owns
  scenarios (A32) runs `make e2e` (which builds first, so the stale-binary guard only fails on a
  build that did not happen) and its scenarios pass, and the scenarios already on the integration
  branch still pass; `docs` it names are updated. Skarn links against libseat (package `seatd`): a
  missing `-lseat` is an environment problem, not the package's.

---

## 2. Work packages

### 2.0 Rules, lanes and hot files

* Ids are `S1.<AREA>.<n>` (the `S1.` prefix is left out below). 01's `S1.WM.n` keep their numbers;
  02's `S1.ipc.n` and 03's `S1.shot.n` become `IPC.n` and `SHOT.n`; 04's `S1.TEST.n` and `S1.QS.n`
  keep theirs. Scopes changed by §0 are marked "(changed)"; §2.7 lists every change.
* **Dependencies form a DAG** (the "Depends on" column). A dependency marked "(files)" is only an
  order imposed by shared files.
* **Parallel rule.** Two packages may run at the same time only if they edit no common file, except
  a file marked (A) for at least one of them. An (A) edit adds independent lines (a field and its
  constructor call, a `mod` line, a `--check-config` line, a hook body line, a `run_action` arm, a
  `config.example.toml` section, a visibility predicate, a dependency line) away from anything
  another package restructures, so the later merge is a trivial rebase. Two packages that both
  restructure a file (marked "serialize") never run together, and they merge in the order the
  hot-file table lists them; where a serializing package and an (A) package share a wave, the
  serializing one merges first and the (A) one rebases onto it. `[H]` marks hot files in the tables.
* **Lanes** (each a `CARGO_TARGET_DIR` under `target/lanes/`, packages in order):

| Lane | Packages |
|------|----------|
| `capture` | WM.1 → WM.8 → WM.9 → WM.5 |
| `shell` | WM.2 → WM.10 → WM.4 → WM.12 → WM.13 |
| `ws` | WM.3 → WM.6 |
| `wlr` | WM.7 |
| `clip` | WM.11 |
| `power` | WM.14 → WM.15 |
| `inhibit` | WM.16 |
| `binds` | WM.18 → WM.19 |
| `ipc-crate` | IPC.1 → IPC.8 |
| `ipc-server` | IPC.2 → IPC.3 → IPC.4 → IPC.5 → IPC.15 → IPC.16 |
| `ipc-actions` | IPC.6 → IPC.7 |
| `input` | IPC.9 → IPC.10 → IPC.11 → IPC.14 |
| `icons` | IPC.12 → IPC.13 |
| `colour` | SHOT.1 → SHOT.5 |
| `shot-cpu` | SHOT.2 → SHOT.3 |
| `shot-ui` | SHOT.6 |
| `shot` | SHOT.4 → SHOT.7 → SHOT.10 → SHOT.11 |
| `notify` | SHOT.8 → SHOT.9 |
| `test` | TEST.1 → TEST.2 → TEST.3 → TEST.4 → TEST.5 |
| `harness` | TEST.6 → TEST.7 → QS.6 |
| `scenarios` | TEST.8 |
| `qs` | QS.1 → QS.5 → QS.3 → QS.2 → QS.4 → QS.7 (QML in the port repository, A30; builds Skarn only for checks) |
| `qs-launcher` | QS.8 (port repository, A30) |
| `docs` | WM.17 → DOC.1 |

* **Hot files** (packages in merge order; (A) = append-only for that package):

| File | Packages | Kind |
|------|----------|------|
| `Cargo.toml`, `Cargo.lock` | IPC.1, WM.1, IPC.2, IPC.3, SHOT.2, IPC.13, TEST.4, WM.7, IPC.11, TEST.6, WM.9 | (A) |
| `config.example.toml` | WM.3, IPC.3, SHOT.2, WM.18 (its own `[binds]` section), IPC.10, WM.14, WM.9, WM.13, WM.19, WM.16 (all A); DOC.1 (review) | (A) |
| `src/main.rs` | IPC.8 (`msg` dispatch), TEST.3 (`--headless`) serialize; WM.2, WM.3, IPC.2, IPC.12, WM.11, IPC.3, SHOT.2, TEST.2, WM.18, WM.7, WM.12, WM.14, WM.13, WM.19, WM.15, WM.16 (A: `mod` and `--check-config` lines) | mixed |
| `src/state.rs` | WM.2, WM.10, WM.11, WM.4, WM.12, WM.13 serialize; WM.3, IPC.3, SHOT.2, IPC.9, WM.7, WM.14, WM.19, WM.15, WM.16 (A: field + constructor) | mixed |
| `src/config/mod.rs` | IPC.2, IPC.3, WM.18, WM.12, IPC.7 serialize; WM.3, SHOT.2, IPC.10, WM.14, IPC.5, IPC.6, WM.13, WM.19, WM.16, IPC.14 (A) | mixed |
| `src/input.rs` | IPC.2, TEST.1, TEST.2, IPC.9, WM.4, SHOT.4, WM.13, WM.16, IPC.14 serialize; WM.19 (A: one call line in `pointer_button`, one in the motion functions) | mixed |
| `src/shell.rs` | WM.2, WM.10, WM.4, IPC.6, WM.13 serialize; WM.19 (A: the bind-started move and resize beside `begin_move`/`begin_resize`) | mixed |
| `src/lock.rs`, `src/power.rs`, `src/idle.rs` | WM.2 (placeholders, A31), then WM.13, WM.14, WM.15 respectively serialize; IPC.7 (A: `Serialize` derives on `[lock]`, `[idle]`) | mixed |
| `src/xwayland.rs` | WM.2, IPC.12, WM.11, WM.4, WM.12 | serialize |
| `src/window.rs` | WM.2, WM.12, WM.15 | serialize |
| `src/layer.rs` | WM.10, WM.4, IPC.5, WM.13 | serialize |
| `src/hooks.rs` | WM.2 (creates A11's hooks), TEST.2, IPC.3, IPC.4, IPC.9, WM.4, WM.6, WM.7, WM.14, IPC.5, SHOT.4, WM.13, WM.15, IPC.15 | (A) |
| `src/ipc/actions.rs` | IPC.2 (creates); IPC.9, WM.4, WM.14, IPC.6, IPC.11, SHOT.4, WM.15, WM.16, IPC.7 | (A) per arm |
| `src/capture/mod.rs` | WM.1, WM.8, IPC.4, WM.4, SHOT.4, WM.9, WM.5 | serialize |
| `src/capture/{render,views,scene,session,tests}.rs` | WM.1, WM.8, TEST.1, IPC.4, SHOT.4, WM.9, WM.5 | serialize |
| `src/capture/policy.rs` | WM.9, IPC.7 serialize; WM.11, WM.6, WM.7, WM.14, IPC.11, WM.13 (A: predicates) | mixed |
| `src/backend/{mod,apply,device,surface,hdr,sink,vrr,headless}.rs` | SHOT.1, SHOT.5, TEST.1, IPC.3, SHOT.2, TEST.3, TEST.4, WM.4, WM.14, IPC.5, WM.13, TEST.5, IPC.7 (per file: `mod` TEST.1, IPC.3, TEST.3, WM.4, IPC.5, IPC.7, with WM.14 (A: one call line after `activate()`); `headless` TEST.3, TEST.4, WM.14, TEST.5) | serialize per file |
| `src/backend/render_elements.rs` | SHOT.4, WM.13 | serialize |
| `src/backend/overlay.rs` | WM.13 | (A) |
| `src/ui/mod.rs` | WM.1, IPC.9, SHOT.6, IPC.5, WM.13, SHOT.7, IPC.15 | serialize |
| `src/ui/picker.rs` | WM.1, WM.4, WM.5 | serialize |
| `src/ui/strings.rs` | WM.1, SHOT.7 | serialize |
| `src/ui/preview.rs` | SHOT.7, IPC.15 | serialize |
| `src/decor/mod.rs` | IPC.13, WM.13, IPC.7 | serialize |
| `src/workspace/mod.rs` | WM.3, WM.4, WM.6, WM.5 | serialize |
| `src/screenshot/mod.rs` | SHOT.2, SHOT.4, SHOT.8, SHOT.7, SHOT.10 | serialize |
| `src/synthetic/mod.rs` | TEST.2, IPC.9, IPC.10 | serialize |
| `src/ipc/{mod,server,model,host}.rs` | IPC.2, IPC.3, IPC.4, IPC.13, IPC.5, IPC.14 | serialize |
| `protocols/protocols/skarn-portal-v1.xml`, `protocols/{tests/roundtrip.rs, examples/portal-probe.rs}`, `src/portal/{mod,protocol,tests}.rs` | WM.1, SHOT.8 | serialize |
| `protocols/{Cargo.toml, src/lib.rs}` | WM.1, WM.9 | serialize |
| `src/client.rs` | IPC.3, IPC.11 | serialize |
| `src/color/mod.rs` | SHOT.1, IPC.7 | serialize |
| `docs/HDR.md` | SHOT.1, SHOT.11 | serialize |
| `portal/src/**` | WM.1, SHOT.9 | serialize |
| `e2e/tests/<area>.rs` | TEST.6 (creates all), TEST.8, every area's scenarios | (A) per file |
| `README.md`, `docs/ARCHITECTURE.md` | DOC.1 only | — |
| port: `shell.qml` | QS.1 (creates), QS.2, QS.4 serialize (lane `qs`); QS.7, QS.8 (A: one component and one `IpcHandler` each, `debug` fields) | mixed |
| port: `bar/Bar.qml`, `services/Settings.qml`, `settings.json` | QS.1 (creates all three); QS.7 (A: the control-centre button in Bar) | (A) |

### 2.1 WM — workspaces and window-management protocols (01)

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| WM.1 | Rename the capture "workspace" to "all outputs" (01 §2); portal contract amendment A16 (A26) | `src/capture/{source,geometry,scene,render,views,mod,tests}.rs` [H], `src/ui/{mod,picker,strings}.rs` [H], `src/portal/{protocol,mod,tests}.rs` [H], `examples/capture-probe.rs`, `protocols/protocols/skarn-portal-v1.xml` [H], `protocols/{tests/roundtrip.rs, tests/fixtures/skarn-portal-v1-pre-s1.xml (new), examples/portal-probe.rs, Cargo.toml}`, `portal/src/**` (01 §2.2), `docs/design/portal/00-contract.md`, `docs/PORTAL.md`, `Cargo.lock` (A) | — | 01 §17.2 WM.1 (the wire test against the pre-S1 XML; `grep` finds only the kept names; old and new restore tokens decode); `cargo test --workspace --all-features` |
| WM.2 (changed) | Hooks of A11 (all created, WM's call sites), window facts of A12, `listing_serial` in the toplevel tracker, `warp_pointer`/`refresh_pointer_focus`, the placeholders of A31 | `src/hooks.rs` (A), `src/window.rs` [H], `src/shell.rs` [H], `src/state.rs` [H], `src/xwayland.rs` [H], `src/capture/toplevels.rs`, `src/{lock,power,idle}.rs` (new, placeholders), `src/main.rs` (A: three `mod` lines) | — | 01 §17.2 WM.2; `listing_serial` strictly increases in creation order and never repeats (tracker unit test); `focus_stamp` strictly increases; every hook of A11 exists with a doc comment naming its callers; the placeholders answer unlocked, `On`, not inhibited, no activity |
| WM.3 (changed) | Workspace model, reference resolution (`WorkspaceRef` from `skarn-ipc`, A3), `[workspaces]` (`src/workspace/config.rs`), `WorkspaceState` field and read accessors (A14), `--check-config` line | `src/workspace/{mod,model,reference,config}.rs` (new), `src/state.rs` (A), `src/config/mod.rs` (A), `config.example.toml` (A), `src/main.rs` (A) | IPC.1 | 01 §17.2 WM.3's model tests (every §3.8/§3.9 row, invariants, the 10 000-operation random run); `WorkspaceTarget` resolution; accessors on an empty model: `focused_output()` is the output under the pointer, `managed_windows()` the space plus the minimized windows; config tests for `[workspaces]` only (A23) |
| WM.4 | Workspaces in the compositor (01 §3.5–3.17); `run_action` arms for `focus-workspace`, `move-window-to-workspace` (`follow` default true), `move-window-to-output`, `toggle-special-workspace`, `rename-workspace`, `move-workspace-to-output`, `focus-output` (A22); call sites of `on_workspaces_changed`/`on_focused_output_changed`; `activate_window_no_raise` | `src/workspace/mod.rs` [H], `src/state.rs` [H], `src/shell.rs` [H], `src/input.rs` [H], `src/xwayland.rs` [H], `src/layer.rs` [H], `src/backend/{mod,apply,device}.rs` [H], `src/portal/{parent,dialog}.rs`, `src/ui/picker.rs` [H], `src/capture/mod.rs` [H], `src/hooks.rs` (A), `src/ipc/actions.rs` (A) | WM.2, WM.3, IPC.2 | 01 §17.2 WM.4 (unit tests, manual items → TTY T7, T26); its scenarios WS-1, WS-2 are TEST.8's (A32) |
| WM.5 | Capture of windows on hidden workspaces, `suspended` policy, picker ranking (01 §3.14) | `src/capture/{mod,render,views,cursor}.rs` [H], `src/workspace/mod.rs` [H], `src/ui/picker.rs` [H] | WM.4, WM.1 | 01 §17.2 WM.5; scenario PO-2 when the portal suite runs |
| WM.6 | ext-workspace-v1 (01 §5) | `src/workspace/{protocol,tests}.rs` (new), `src/workspace/mod.rs` [H], `src/capture/policy.rs` (A), `src/hooks.rs` (A) | WM.4 | 01 §17.2 WM.6 harness; its scenario WS-3 is TEST.8's |
| WM.7 | wlr-foreign-toplevel-management v3 (01 §6) | `src/toplevel_management.rs` + `tests.rs` (new), `src/state.rs` (A), `src/capture/policy.rs` (A), `src/hooks.rs` (A), `src/main.rs` (A), `Cargo.toml` (A, dev-dep `wayland-protocols-wlr` client) | WM.4 | 01 §17.2 WM.7; handles in `listing_serial` order = IPC `created_seq` order; its scenario PR-7 is TEST.8's |
| WM.8 | Capture engine: export session kind (01 §7.2) | `src/capture/{session,protocol,render,mod,tests}.rs` [H] | WM.1 | 01 §17.2 WM.8 |
| WM.9 | hyprland-toplevel-export v2 (01 §7.1, §7.3, §7.4); `[capture] indicator_previews` (A23) | `protocols/{protocols/hyprland-toplevel-export-v1.xml (new), Cargo.toml, src/lib.rs, README (new)}` [H], `src/capture/{export (new),mod,tests}.rs` [H], `src/capture/policy.rs` [H], `config.example.toml` (A), `Cargo.lock` (A) | WM.7, WM.8, TEST.6 | 01 §17.2 WM.9; scenario PR-8 |
| WM.10 | Layer fixes L1–L5, layer popup grabs, work-area popup constraint (01 §8) | `src/layer.rs` [H], `src/shell.rs` [H], `src/state.rs` [H] | WM.2 (files) | 01 §17.2 WM.10 unit tests; TTY T3, T4. Its scenarios: PR-2 is TEST.8's, PR-1 and PR-3 (they need the port) QS.6's. The ARCHITECTURE correction (01 §8.2) is DOC.1's |
| WM.11 | Selections (01 §13) | `src/selection.rs` + `tests.rs` (new), `src/state.rs` [H], `src/xwayland.rs` [H], `src/capture/policy.rs` (A), `src/main.rs` (A) | — | 01 §17.2 WM.11; TTY T10; its scenario PR-6 is TEST.8's |
| WM.12 | xdg-activation, urgency sources (X11 `WM_HINTS`), spawn tokens (01 §12) | `src/activation.rs` (new), `src/window.rs` [H], `src/state.rs` [H], `src/config/mod.rs` [H] (`Skarn::spawn`), `src/xwayland.rs` [H], `src/main.rs` (A) | WM.2, WM.4 | 01 §17.2 WM.12; its scenario PR-9 is TEST.8's |
| WM.13 | ext-session-lock (01 §9) in WM.2's `src/lock.rs` (A31); `[lock]`; `when-locked` in the key filter and the filter order of A28; `on_lock_changed` call sites | `src/lock.rs` [H] + `src/lock/tests.rs` (new), `src/state.rs` [H], `src/input.rs` [H], `src/decor/mod.rs` [H], `src/layer.rs` [H], `src/shell.rs` [H], `src/backend/{render_elements,surface,apply}.rs` [H], `src/backend/overlay.rs` (A), `src/ui/mod.rs` [H], `src/config/mod.rs` (A), `config.example.toml` (A), `src/main.rs` (A), `src/hooks.rs` (A), `src/capture/policy.rs` (A) | WM.10, WM.4, WM.14, IPC.2, TEST.6 | 01 §17.2 WM.13 (state machine, harness incl. the denied-unlock case, GPU test, key filter); scenario PR-4; TTY T11, T12 |
| WM.14 (changed) | DPMS in WM.2's `src/power.rs` (A31), wlr-output-power, `set-output-power` arm, `[idle] wake_on_key`/`wake_on_pointer`, the wake body of `on_user_activity`, both arms of `OutputSink::set_power` and `HeadlessSink::powered` (A7); off kept across a VT return and the output manager's fallback commits (01 §11.1) | `src/power.rs` [H] + `src/power/tests.rs` (new), `src/backend/{surface,hdr,device,sink,headless}.rs` [H], `src/backend/mod.rs` (A: one call line), `src/hooks.rs` (A), `src/config/mod.rs` (A), `config.example.toml` (A), `src/main.rs` (A), `src/ipc/actions.rs` (A), `src/state.rs` (A), `src/capture/policy.rs` (A) | WM.2, TEST.1, TEST.2, TEST.3, TEST.4 | 01 §17.2 WM.14; a headless unit test through the test-socket code: a powered-off output reads back black and a test-socket key turns it on; TTY T25, T25b on NVIDIA. Its scenario IPC-5 is TEST.8's |
| WM.15 | Idle notify and inhibit (01 §10) in WM.2's `src/idle.rs` (A31); `inhibit-idle` (A20); the idle body of `on_user_activity` with `last_activity_ms` (A36); release on `on_ipc_connection_closed`; `window::set_inhibits_idle`; `on_idle_inhibit_changed` call site | `src/idle.rs` [H], `src/window.rs` [H], `src/state.rs` (A), `src/hooks.rs` (A), `src/ipc/actions.rs` (A), `src/main.rs` (A) | WM.13, WM.14, IPC.3, IPC.4 (PR-5 reads `session`), TEST.6 | 01 §17.2 WM.15; a connection's inhibitor goes with the connection; a bind's `inhibit-idle` toggles owner 0; `last_activity_ms` moves on a test-socket key and not on an IPC `key`; scenario PR-5 |
| WM.16 | keyboard-shortcuts-inhibit, `[input] shortcuts_inhibit`, bind flags `when-inhibited` and `repeat` in the key filter (A2), `toggle-shortcuts-inhibit` arm, single-pixel-buffer (01 §14) | `src/shortcuts_inhibit.rs` (new), `src/input.rs` [H], `src/state.rs` (A), `src/config/mod.rs` (A), `config.example.toml` (A), `src/ipc/actions.rs` (A), `src/main.rs` (A) | IPC.2, WM.13 | 01 §17.2 WM.16; `repeat`: with a fake clock a held volume bind runs at `repeat_delay` then every `1000/repeat_rate` ms and stops on release, on another key, on lock and on a dialog; TTY T13 |
| WM.17 (changed) | `docs/WORKSPACES.md` (new): workspaces, the default binds and how `[binds]` merges over them, pointer binds and focus follows mouse, their config, the shell protocols, lock, idle, DPMS, selections; the paragraphs DOC.1 moves into ARCHITECTURE | `docs/WORKSPACES.md` | WM.1–WM.16, WM.18, WM.19 | review; every `[workspaces]`, `[lock]`, `[idle]` key, `[general] default_binds`, `[input] focus_follows_mouse`, every default bind and every WM action appears |
| WM.18 (new) | Skarn's default binds (A33): `default_binds()` with the universal set, `[binds]` merged over it chord by chord, `"none"` unbinds, `[general] default_binds`, the `exit` safety net, `config.example.toml`'s `[binds]` section rewritten to the defaults (its prose included), `(default)`/`(config)` in `--check-config` | `src/config/mod.rs` [H], `config.example.toml` (A: its `[binds]` section), `src/main.rs` (A) | IPC.2 | unit tests: `default_binds()` equals the example's `[binds]`; an entry replaces the default of the same canonical chord (`super+shift+e` replaces `Super+Shift+E`); `"none"` removes one; `default_binds = false` leaves only the table; removing every `exit` puts `Super+Shift+E` back with an error; `Super+Shift+2` matches on `se` (Shift+2 types `"`); no default spawns anything but `$TERMINAL`/kitty |
| WM.19 (new) | Pointer binds and focus follows mouse (A34): `src/pointer_binds.rs` (chords, `PointerBind`, the press path, the quarter → edges rule, focus follows mouse), the two pointer defaults, `[input] focus_follows_mouse` | `src/pointer_binds.rs` + `tests.rs` (new), `src/input.rs` (A), `src/shell.rs` (A), `src/config/mod.rs` (A), `src/state.rs` (A), `config.example.toml` (A), `src/main.rs` (A) | WM.18, WM.4, WM.13 (the lock it must respect), IPC.5 (WS-7 watches `focus-changed`), TEST.2, TEST.6 | unit tests: chord parsing (`Super+MouseLeft`, a bare `MouseLeft` and a key action on a pointer chord are errors with line and column), quarter → edges; seat-harness tests (`src/ui/seat_tests.rs` pattern): Super+press on a window starts the move grab and the client sees neither the press nor the release, nothing happens while locked, during a dialog or for an IPC `pointer-button`; focus follows mouse moves the keyboard focus without raising and never to a layer surface; scenarios WS-6, WS-7, WS-8; TTY T31 |

### 2.2 IPC (02)

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| IPC.1 (changed) | `skarn-ipc` (02 §6): wire, requests, replies, `Action` with every variant of §1.4 (A1), `BindValue` with the three flags (A2), `WorkspaceRef`/`OutputRef` (A3), model without `pinned` (A10) and with A12/A13/A15/A17/A20 fields, events, `ErrorCode` (A21), classes, `discover`, `Replica`; edition 2024 | `ipc/{Cargo.toml, src/{lib,wire,request,action,bind,model,event,error,class,socket,replica}.rs, tests/**}` (new), `Cargo.toml` (A), `Cargo.lock` (A) | — | 02 §21.2 S1.ipc.1; plus: every §1.4 action round-trips in its three forms, TOML and JSON, `{ toggle-hdr = "*" }` and `{ toggle-hdr = "DP-1" }` included; `BindValue` strips `repeat`/`when-locked`/`when-inhibited` and refuses them on the IPC, and parses `"none"` as `Unbind`; `Action::bindable()` is false exactly for the IPC-only actions and `Action::pointer_only()` true exactly for the two interactive ones; `move-to-workspace`, `toggle-special`, `output-power`, `pin-window`, `focus-workspace-previous` are unknown actions; `ScreenshotParams` has `decorations` and `hide_caller`, `SessionState` has `last_activity_ms` (A36) |
| IPC.2 (changed) | Actions shared with `[binds]`: `crate::config::Action` re-exports `skarn_ipc`'s; `Config::binds` holds `BindValue`s; `Keybind { locked, inhibited, repeat }` compiled; IPC-only actions refused with line and column; `run_action` moves to `src/ipc/actions.rs` with every non-existing variant answering `unsupported` (A22), and the two pointer-only actions `invalid-params` | `src/config/mod.rs` [H], `src/input.rs` [H], `src/ipc/{mod,actions}.rs` (new), `src/main.rs` (A), `Cargo.toml` (A) | IPC.1 | 02 §21.2 S1.ipc.2; flags compile into `Keybind`; `{ key = "a" }` in `[binds]` is an error at its line |
| IPC.3 (changed) | Server core (02 §3, §4, §12, §18.1); `SKARN_SOCKET`, `SKARN_EXE` and `[general] env` (A16); `IpcState::{new_job, complete}`; hook `on_ipc_connection_closed`; `ClientState.pid/pidfd` | `src/ipc/{mod,socket,admission,conn,server,config,tests}.rs`, `src/state.rs` (A), `src/backend/mod.rs` [H], `src/config/mod.rs` [H] (`child_env`, `export_cursor`'s neighbour), `config.example.toml` (A), `src/client.rs`, `src/main.rs` (A), `src/hooks.rs` (A), `Cargo.toml` (A) | IPC.2 | 02 §21.2 S1.ipc.3; `child_env` holds `SKARN_EXE` equal to the running binary, with `" (deleted)"` stripped (unit test with an injected `/proc/self/exe` reading); `[general] env` reaches `child_env` and the exported environment, a reserved or malformed name is an error with line and column; its scenario IPC-7 is TEST.8's |
| IPC.4 (changed) | Model and queries (02 §7, §8.2 except `config-get`); `IpcWindowData` without the counters (A12); capture accessors (02 §19.5); marks through the hooks (A11); `SessionState` and `Output.power` from WM.2's placeholders (A31) | `src/ipc/{model,host,window_data}.rs`, `src/ipc/mod.rs` [H], `src/hooks.rs` (A), `src/capture/{mod,session}.rs` [H] | IPC.3, WM.2, WM.3 | 02 §21.2 S1.ipc.4 minus urgency and config-get; titles clipped as A13; `created_seq`/`focus_seq` from WM.2; its scenarios IPC-1, IPC-3 are TEST.8's |
| IPC.5 | Event stream (02 §10); `on_config_reloaded` hook; bodies of `on_output_power_changed`, `on_lock_changed`, `on_idle_inhibit_changed`; `last_activity_ms` at most once a second (A36) | `src/ipc/{publisher,mod,server}.rs` [H], `src/hooks.rs` (A), `src/layer.rs` [H], `src/backend/{mod,apply}.rs` [H], `src/config/mod.rs` (A), `src/ui/mod.rs` [H] | IPC.4 | 02 §21.2 S1.ipc.5 (the replica property test, FIFO, stall, benchmark); its scenarios IPC-2, IPC-8 are TEST.8's |
| IPC.6 (changed) | Window, output-focus, keyboard-layout, session and capture actions of §1.4 whose owner is IPC.6; `spawn` `cwd`/`env` through a new `spawn_command_in` beside `spawn_command` | `src/ipc/actions.rs` (A), `src/shell.rs` [H], `src/config/mod.rs` (A) | IPC.4, WM.4 (`activate_window`, `activate_window_no_raise`), IPC.12 (X11 `kill-window`) | 02 §21.2 S1.ipc.6 without workspace and pin actions |
| IPC.7 (changed) | Config over the IPC (A27): `config-get` with `Serialize` on every config type, `configure-output` runtime overrides (02 §19.7) | `src/backend/{apply,mod,vrr}.rs` [H], `src/config/mod.rs` [H], `src/decor/mod.rs` [H], `src/color/mod.rs`, `src/capture/policy.rs` [H], `src/{workspace/config,screenshot/config,ipc/config,lock,power}.rs` (A: derives), `src/ipc/actions.rs` (A) | IPC.4, WM.13 (files), WM.14 (files), SHOT.2 (files) | `parse(example) == from_json(to_json(parse(example)))`; override merge and reset on reload; TTY T21 (`configure-output` scale, reload restores) |
| IPC.8 | `skarn msg` (02 §17), the blocking client with fd passing, `watch`; `request` prints the reply's `ok` object (RQ-IPC-3); no default timeout for replies that wait for the user (A35) | `ipc/src/{client.rs, cli/**}`, `ipc/tests/cli.rs`, `src/main.rs` [H], `tools/cargo-runner.sh` | IPC.1 | 02 §21.2 S1.ipc.8; `request` with a `screenshot` action has no default timeout (CLI unit test); its scenario IPC-6 is TEST.8's |
| IPC.9 (changed) | The synthetic core (02 §13.1–13.3, §13.5) on TEST.2's pipeline; IPC `pointer-*`, `key`, `release-input`; hook `on_modal_changed`; gate state from `on_lock_changed` | `src/synthetic/{mod,tests}.rs` [H], `src/input.rs` [H], `src/state.rs` (A), `src/ipc/actions.rs` (A), `src/ui/mod.rs` [H], `src/hooks.rs` (A) | IPC.3, TEST.2, WM.2 | 02 §21.2 S1.ipc.9 minus the refactor (TEST.2's); seat-harness tests (`TestState`): after `on_lock_changed(true)`, and while an existing dialog (the colour picker) is up, IPC `key` and `pointer-button` answer `input-blocked` and a closing gate releases held keys. The end-to-end IPC-9 is IPC.14's |
| IPC.10 | `zwp_virtual_keyboard_v1` behind the gate, `zwlr_virtual_pointer_v1` v2, `[input] virtual_devices`; virtual devices call `on_user_activity` (A8) | `src/synthetic/{virtual_keyboard,virtual_pointer,mod}.rs` [H], `src/config/mod.rs` (A), `config.example.toml` (A) | IPC.9 | 02 §21.2 S1.ipc.10; TTY T20 |
| IPC.11 | The typist; `type`, `send-keys`; its keyboard registered as `SourceKind::Typist`, for which the virtual keyboard's `Dispatch` skips `on_user_activity` (02 §13.7) | `src/synthetic/{typist,virtual_keyboard}.rs`, `src/client.rs` (`ClientRole::Typist`), `src/capture/policy.rs` (A), `src/ipc/actions.rs` (A), `Cargo.toml` (A) | IPC.10 | 02 §21.2 S1.ipc.11; a `type` job calls no `on_user_activity` and does not wake an output that is off (unit test) |
| IPC.12 | X11 helper thread (02 §14.5) | `src/x11_helper.rs` (new), `src/xwayland.rs` [H], `src/main.rs` (A) | — | 02 §21.2 S1.ipc.12 |
| IPC.13 (changed) | Icons (02 §14) with the pushed `path` for pixel sources (A15); titlebars on the same chain | `src/ipc/{icons,model,host}.rs` [H], `src/decor/{icons,mod}.rs` [H], `Cargo.toml` (A, `sha2`) | IPC.4, IPC.12 | 02 §21.2 S1.ipc.13; `path` exists before the event naming it, survives while referenced and 60 s after; scenario IPC-4; TTY T24 |
| IPC.14 | Runtime binds (02 §16) at step 6 of A28 | `src/ipc/{binds,server}.rs` [H], `src/input.rs` [H], `src/config/mod.rs` (A) | IPC.5, IPC.9, IPC.11, WM.13, SHOT.7, TEST.6 | 02 §21.2 S1.ipc.14; scenario IPC-9 (the gate end to end: IPC `key`/`type` refused under the screenshot editor and under `e2e-probe lock`, test-socket keys reaching both); TTY T23 |
| IPC.15 (changed) | `screenshot` (with `decorations`, `hide_caller`, A36), `pick-color`, `pick-window` over SHOT's API (A17); the `screenshot-taken` event from `on_screenshot_taken` | `src/ipc/shot.rs`, `src/ui/{pick_window (new),mod,color_picker,preview}.rs` [H], `src/hooks.rs` (A) | IPC.5, SHOT.4, TEST.6 | 02 §21.2 S1.ipc.15 against the real `Skarn::screenshot`; the reply `{screenshot: ScreenshotInfo}` and the event built with `info()` (A17); scenario SH-7 |
| IPC.16 (changed) | `docs/IPC.md` (02 §21.2 S1.ipc.16) | `docs/IPC.md` (new) | IPC.1–IPC.15 | a test finds every method, action and event name of `skarn-ipc` in `docs/IPC.md` (the name test is a plain unit test, not an e2e scenario) |

### 2.3 SHOT — the native screenshot (03)

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| SHOT.1 (changed) | The roll-off (A18): `HdrToSdr`, `Rolloff`, `source_peak`, `Conversion.tone`, GLSL, push-constant packing, selftest parity, `docs/HDR.md` section | `src/color/{mod,math}.rs`, `shaders/{color,push_constants}.glsl`, `shaders/prebuilt/{texture,solid}.frag.spv`, `src/render/{pipeline,selftest}.rs`, `src/backend/hdr.rs` [H] (the `sdr_state` literal, `:590-596`), `docs/HDR.md` | — | 03 §16.1 `color::math` rows as rewritten in 03 §16.1; `conversion()` with `Rolloff` equals `Clip` for every non-HDR source; `skarn --test-renderer` parity ≤ 1 LSB under validation |
| SHOT.2 (changed) | `[screenshot]` (A19, A18 keys), `PathTemplate`, `ScreenshotState` skeleton and field, `--check-config` line; the action types are IPC.1's | `src/screenshot/{mod,config,request}.rs` (new), `src/config/mod.rs` (A), `src/main.rs` (A), `src/state.rs` (A), `src/backend/apply.rs` [H] (one line), `config.example.toml` (A), `Cargo.toml` (A, `chrono`, `dirs`) | IPC.2 | 03 §16.1 config rows with the A18/A19 keys; the user's path renders to `/mnt/HDD/Pictures/Screenshots/…` |
| SHOT.3 | CPU pipeline: PNG, saving, OCR, worker, annotations, `render_block` | `src/screenshot/{png,save,ocr,worker,annotate}.rs` (new), `src/screenshot/testdata/*`, `src/decor/text.rs` | SHOT.2 | 03 §16.1 rows of these modules |
| SHOT.4 (changed) | Stills, window target (with `frame`, A36), `hide_pid` (A36), export grid, compose, readback, `PhysicalTexture`, non-interactive screenshots, `screenshot_action` with its reply and the `screenshot` arm (A17), `memory` delivery, `ScreenshotDone`/`ScreenshotTaken` and `info()`, `on_screenshot_taken`, bodies of `on_lock_changed`/`on_ipc_connection_closed`/`on_output_added`/`on_output_removed`, `passes_modal`; the `locked` error through WM.2's `is_locked` (A31) | `src/screenshot/{mod,request,freeze,compose,tests}.rs` [H], `src/capture/{scene,render,mod}.rs` [H], `src/backend/render_elements.rs` [H], `src/hooks.rs` (A), `src/input.rs` [H], `src/ipc/actions.rs` (A) | SHOT.1, SHOT.2, SHOT.3, SHOT.5 (`display_peak`), WM.1, WM.2, WM.3, IPC.3 (`IpcState::new_job`/`complete`) | 03 §16.2 GPU tests; an sRGB scene's still equals an ext-image-copy-capture of it byte for byte; `memory` returns the pixels of a ≤ 64×64 region; a `frame` still of a window with a Skarn titlebar is the frame's size; a `hide_pid` still leaves out a test client's window; the arm answers `Pending` for an IPC origin and completes it with `{screenshot}`; `done.info()` and `done.taken().info()` are complete and differ only in `text` (unit tests). Its scenarios SH-5, SH-6 are SHOT.7's |
| SHOT.5 | `hdr = "auto"` hold, `display_peak` (03 §5.3) | `src/backend/hdr.rs` [H] | SHOT.1 (files) | 03 §17.1 S1.shot.5 |
| SHOT.6 | UI kit additions (03 §8) | `src/ui/mod.rs` [H], `src/ui/kit/{text_edit (new),widgets}.rs`, `src/decor/buttons.rs` | SHOT.2, SHOT.3 | 03 §17.1 S1.shot.6 |
| SHOT.7 (changed) | The editor (03 §7) with A19's keys: Enter saves and copies, Ctrl+C copies and saves (`copy_saves`), Ctrl+T copies text and saves the image (`ocr_save`) | `src/ui/screenshot/**` (new), `src/ui/mod.rs` [H], `src/ui/{strings,preview}.rs` [H], `src/screenshot/mod.rs` [H] | SHOT.4, SHOT.5, SHOT.6, TEST.5, TEST.6 | 03 §17.1 S1.shot.7; scenarios SH-2, SH-3, SH-5 (headless HDR output, `Session::still` through a bind, A32), SH-6, SH-8 |
| SHOT.8 | `skarn_notifier_v1` (03 §13.2–13.3) | `protocols/protocols/skarn-portal-v1.xml` [H], `protocols/{tests/roundtrip.rs, examples/portal-probe.rs}` [H], `src/portal/{notify (new),mod,protocol,tests}.rs` [H], `src/screenshot/{notify (new),mod}.rs` [H] | SHOT.4 | 03 §17.1 S1.shot.8 |
| SHOT.9 | Portal notifications (03 §13.4) | `portal/src/{notify (new),media/{api,skarn_portal},dbus/mod}.rs` [H], `portal/tests/{notify (new),common/skarn}.rs` | SHOT.8 | 03 §16.5; TTY T8 |
| SHOT.10 | Clipboard (03 §11) | `src/screenshot/mod.rs` [H], `src/ui/screenshot/toolbar.rs` | SHOT.7, WM.11 | 03 §17.1 S1.shot.10; scenarios SH-1 and SH-4 (both read the clipboard); TTY T10 |
| SHOT.11 (changed) | `docs/SCREENSHOT.md` (new), the roll-off in `docs/HDR.md` | `docs/SCREENSHOT.md`, `docs/HDR.md` | SHOT.9, SHOT.10 | review; every `[screenshot]` key documented |

### 2.4 TEST — headless backend and harness (04 §4)

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| TEST.1 | Backend split, no behaviour change on KMS (04 §5.1) | `src/backend/{mod,device,surface,apply,hdr,vrr}.rs` [H], `src/backend/sink.rs` (new), `src/capture/{render,views}.rs` [H], `src/input.rs` [H] | WM.1 (files) | 04 §5.1; TTY T1 |
| TEST.2 (changed) | The seat pipeline (A9): source-aware input functions, `pointer_motion_to`, `on_user_activity` hook, `src/synthetic/{mod,keymap}.rs` | `src/input.rs` [H], `src/synthetic/{mod,keymap}.rs` (new), `src/hooks.rs` (A), `src/main.rs` (A) | TEST.1, IPC.2 (files) | the existing input and seat tests pass unchanged; 04 §5.1 TEST.2's seat-harness cases through the new functions; `resolve_chord` on us, se, de keymaps (02 §21.2 S1.ipc.9's keymap cases) |
| TEST.3 (changed) | Headless backend (04 §4.2) without output power (A7: both arms and `HeadlessSink::powered` are WM.14's) | `src/backend/headless.rs` (new), `src/backend/{sink,surface,device,mod}.rs` [H], `src/main.rs` [H] | TEST.1, TEST.2 | 04 §5.1 TEST.3 |
| TEST.4 (changed) | Test control socket (04 §4.3); input verbs call TEST.2's functions with `InputSource::Physical` (A9) | `src/backend/testctl.rs` (new), `src/backend/{headless,sink}.rs` [H], `Cargo.toml` (A) | TEST.3 | 04 §5.1 TEST.4 |
| TEST.5 | Headless HDR outputs (04 §4.2 "HDR") | `src/backend/{sink,hdr,headless}.rs` [H], `e2e/tests/headless.rs` (A) | TEST.3, WM.14 (files), TEST.6 | scenario HL-7 |
| TEST.6 (changed) | The `e2e/` harness (04 §4.5) with `skarn-ipc` (A25), `SKARN_E2E_VALIDATION` (§1.7), the `SKARN_E2E` gate (A32), `SessionBuilder::{bind, quickshell}`, `Session::still` through a bind (A32), `e2e/src/quickshell.rs` (copying the port from `SKARN_E2E_QS_CONFIG`, A30); HL-1…HL-6, HL-8 | `e2e/**` (new), `Cargo.toml` (A) | TEST.4, IPC.8 | 04 §5.1 TEST.6; with `SKARN_E2E=1 SKARN_E2E_VALIDATION=1` HL-1…HL-6 and HL-8 pass without a `VUID-` line; without `SKARN_E2E` `cargo test -p skarn-e2e` runs no session; `SessionBuilder::quickshell()` starts `qs` on a copy of a fixture config (the port's own tests are QS.6's) |
| TEST.7 | `make e2e` (A30's port copy, A32's gate), `docs/S1-TTY-CHECKLIST.md` (= §3.2 of this contract), `e2e/README.md` | `Makefile`, `docs/S1-TTY-CHECKLIST.md` (new), `e2e/README.md` | TEST.6 | `make e2e` from a clean tree builds and runs |
| TEST.8 (new) | Owed scenarios (A32): the scenarios of packages that cannot own them: IPC-1, IPC-2, IPC-3, IPC-4, IPC-5, IPC-6, IPC-7, IPC-8, WS-1, WS-2, WS-3, PR-2, PR-6, PR-7, PR-9; a failure is reported to the lead, who opens a fix package in the owning area | `e2e/tests/{workspaces,protocols,ipc}.rs` (A) | TEST.6, IPC.3, IPC.4, IPC.5, IPC.6, IPC.8, IPC.13, WM.4, WM.6, WM.7, WM.10, WM.11, WM.12, WM.14 | the owed scenarios pass, or each failure has a fix package |

### 2.5 QS — the Quickshell port (04 §2)

All files are under `~/.config/quickshell/skarn/` (A30) unless stated.

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| QS.1 (changed) | `git init` (A30); copy and mechanical port (04 §2.1–2.6, §2.11 Toasts layout, §2.15); `services/Settings.qml` and `settings.json` (A37); `shell.qml` without the `screenshot` and `media` handlers, and a `debug` handler with only what QS.1's files provide | the tree | — | the copy is complete (48 files less the six deleted, byte-identical where 04 §2.1 says Keep); Theme, Bar, BarPopup, the Toasts layout, Background and Utils as 04 §2.4–2.6, §2.11, §2.15; `Quickshell.Hyprland` and `hyprctl` remain only in the files QS.2–QS.4 rewrite (`bar/{TaskButton,Workspaces}.qml`, `services/Windows.qml`, `common/Overlay.qml`, `modules/{Clipboard,Polkit,Toasts,Lock}.qml`; `shell.qml` and `common/BarPopup.qml` are free of them); `qmllint` clean on QS.1's own files apart from `qs.*` imports |
| QS.2 (changed) | `services/Skarn.qml` on the IPC's wire (A24), `services/Windows.qml`, `bar/TaskButton.qml` (04 §2.7–2.9 as amended); `shell.qml`'s `screenshot` handler and its `debug` fields | 4 files | QS.1, IPC.5, IPC.8, IPC.13, WM.7, WM.9 | `qmllint` clean on its files apart from `qs.*` imports; `qs -c skarn` on a port worktree under `skarn --headless --test-socket` (by hand) logs no QML error; scenarios QS-1, QS-4, QS-5, QS-6, QS-14 pass when QS.6 lands |
| QS.3 | `bar/Workspaces.qml` on ext-workspace (04 §2.10) | 1 file | QS.1, WM.6 | `qmllint` and the manual run as QS.2; scenarios QS-12, WS-4 pass when QS.6 lands |
| QS.4 | Overlays, polkit, toasts, clipboard, lock/DPMS, media (04 §2.11–2.14); `shell.qml`'s `media` handler and `debug` fields | `common/Overlay.qml`, `modules/{Polkit,Toasts,Clipboard,Lock}.qml`, `services/Media.qml`, `shell.qml` | QS.2, WM.11, WM.13, WM.14, WM.15 | `grep -rnE --exclude-dir=.git 'Quickshell\.Hyprland\|hyprctl\|Hyprland[A-Z.]'` over the port prints nothing and `qmllint` reports nothing but unresolved `qs.*` imports (QS.4 is the last package to edit those files); the manual run as QS.2; scenarios QS-7…QS-11, QS-13, QS-15 pass when QS.6 lands |
| QS.5 (changed) | `README.md` with the user's config (04 §2.20): the user's own binds over Skarn's defaults (A33), `[general] env`, in the final spellings | `README.md` | QS.1, IPC.2, IPC.3, WM.3, SHOT.2, WM.18 | `skarn --check-config` on a scratch copy of `~/.config/skarn/config.toml` with the snippet merged lists every bind with its flags and its `(default)`/`(config)` mark, including the user's `Super+Left/Right/Up/Down` = `focus-window-direction` |
| QS.6 | Port scenarios QS-1…QS-15, QS-19, WS-4, WS-5, PR-1, PR-3; test PAM | `e2e/tests/port.rs` (A), `e2e/tests/{workspaces,protocols}.rs` (A) | TEST.6, QS.2, QS.3, QS.4, QS.5 | all green with `make e2e` on this machine (the port copied from `main`, A30) |
| QS.7 (new) | The control centre (U8, A37; 04 §2.21): a bar button and popup with the clock card, the weather card, the MPRIS card and the system monitor; the power menu | `controlcentre/**` (new), `services/{SystemStats,Weather}.qml` (new), `bar/Bar.qml` (A), `shell.qml` (A); `e2e/tests/port.rs` (A, repository) | QS.4, TEST.6 | `qmllint` on its files; scenarios QS-16, QS-17; TTY T32 |
| QS.8 (new) | The launcher (U8, A37; 04 §2.22): favourites, categories, grid, search with web search, arithmetic and conversions to the clipboard | `modules/Launcher.qml` (rewrite), `launcher/**` (new), `services/{Apps,Calc}.qml` (new), `shell.qml` (A); `e2e/tests/port.rs` (A, repository) | QS.4, TEST.6 | `qmllint` on its files; scenario QS-18; TTY T33 |

### 2.6 DOC

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| DOC.1 (new) | `README.md` and `docs/ARCHITECTURE.md` for all of S1: the glossary (workspace, all outputs), the corrected layer paragraph (01 §8.2), the IPC, screenshot, headless and port sections, the protocol list; `config.example.toml` completeness | `README.md`, `docs/ARCHITECTURE.md`, `config.example.toml` | WM.17, IPC.16, SHOT.11, TEST.7, TEST.8, QS.6, QS.7, QS.8 | review; `skarn --check-config config.example.toml`; every S1 config key appears in `config.example.toml` |

### 2.7 From the drafts' ids to the contract's

| Draft id | Contract id | Change |
|----------|-------------|--------|
| S1.WM.1–17 | WM.1–17 | WM.2 gains `listing_serial`, `last_focused`, `inhibits_idle`, all of A11's hooks and A31's placeholders; WM.3 loses the `Action` variants and `BindValue` (IPC.1/IPC.2) and every table but `[workspaces]`, gains the read accessors (A14); WM.4 adds the `run_action` arms; WM.9 adds `[capture] indicator_previews`; WM.10 loses its ARCHITECTURE edit (DOC.1); WM.13 adds `[lock]`; WM.14 adds `[idle]`, both sink arms, `HeadlessSink::powered` and the `set-output-power` arm; WM.15 adds `inhibit-idle` and `last_activity_ms`; WM.16 adds `[input] shortcuts_inhibit`, `repeat`, `when-inhibited`; WM.17 writes `docs/WORKSPACES.md` only |
| — | WM.18, WM.19 | new: default binds (A33); pointer binds and focus follows mouse (A34) |
| S1.ipc.1–16 | IPC.1–16 | IPC.1 gains `bind.rs`, edition 2024; IPC.2 compiles bind flags; IPC.3 adds `SKARN_EXE`; IPC.4 loses urgency and `config-get`; IPC.6 loses workspace and pin actions; IPC.7 is `config-get` + `configure-output` (DPMS is WM.14); IPC.9 loses the `src/input.rs` refactor (TEST.2); IPC.13 adds the pushed `path`; IPC.15 uses SHOT's API; IPC.16 writes `docs/IPC.md` only |
| S1.shot.1–11 | SHOT.1–11 | SHOT.1 is the roll-off; SHOT.2 loses the action types; SHOT.4 adds `memory`; SHOT.7 follows A19; SHOT.11 writes `docs/SCREENSHOT.md` and the HDR section only |
| S1.TEST.1–7 | TEST.1–7 | TEST.2 is the seat pipeline (A9); TEST.3 has no power; TEST.4's input is physical; TEST.5 owns HL-7; TEST.6 uses `skarn-ipc` and validation, is gated (A32) and owns `quickshell.rs` |
| — | TEST.8 | new: owed scenarios |
| S1.QS.1–6 | QS.1–6 | QS.1 `git init`, `Settings`, acceptance limited to its own files; QS.2 on the IPC's wire; QS.4 takes the port-wide grep and `qmllint`; QS.5 the user's config over the defaults; QS.6 also writes WS-4, WS-5, PR-1, PR-3, QS-19 |
| — | QS.7, QS.8 | new: the control centre and the launcher (U8, A37) |
| — | DOC.1 | new: README and ARCHITECTURE for S1 |

### 2.8 Implementation waves

The packages of one wave have all their dependencies merged in earlier waves, and no two of them
restructure the same file (§2.0's parallel rule: a shared file is (A) for at least one of them), so
they can run side by side; inside a wave, a package that serializes on a file merges before the
packages that only append to it. The plan was checked mechanically against the "Depends on" columns
and the hot-file table. A package may start before its wave when its
dependencies are merged and no running package shares a file with it; the waves are the plan, the
parallel rule is the law.

| Wave | Packages | Count |
|------|----------|------:|
| 1 | WM.1, WM.2, IPC.1, SHOT.1, QS.1 | 5 |
| 2 | WM.3, WM.8, WM.10, IPC.2, IPC.8, IPC.12, SHOT.5 | 7 |
| 3 | WM.11, TEST.1 | 2 |
| 4 | IPC.3, SHOT.2, TEST.2 | 3 |
| 5 | WM.18, IPC.4, IPC.9, SHOT.3, TEST.3 | 5 |
| 6 | WM.4, IPC.10, IPC.13, SHOT.6, TEST.4, QS.5 | 6 |
| 7 | WM.6, WM.7, WM.12, WM.14, IPC.5, IPC.6, IPC.11, SHOT.4, TEST.6 | 9 |
| 8 | WM.9, WM.13, SHOT.8, TEST.5, TEST.7, TEST.8, QS.3 | 7 |
| 9 | WM.5, WM.15, WM.16, WM.19, IPC.7, SHOT.7, SHOT.9, QS.2 | 8 |
| 10 | WM.17, IPC.14, IPC.15, SHOT.10, QS.4 | 5 |
| 11 | IPC.16, SHOT.11, QS.6, QS.7, QS.8 | 5 |
| 12 | DOC.1 | 1 |
| | **Total** | **63** |

The plan was re-checked mechanically after the 2026-09-26 revision (a script over the "Depends on"
columns, the hot-file table and the lanes): every dependency exists, there is no cycle, every
package's dependencies are in earlier waves, no two packages of a wave serialize on one file, every
file's serializing packages merge in the table's order, every lane's packages are in increasing
waves, and every consumer in §1.6 depends, directly or transitively, on its provider or on WM.2's
placeholders (A31). Inside a wave the serializing package merges first and the appending ones
rebase onto it: wave 2 IPC.8 before WM.3, IPC.2 and IPC.12 (`src/main.rs`), WM.10 and IPC.2 before
WM.3 (`src/state.rs`, `src/config/mod.rs`); wave 4 IPC.3 before SHOT.2; wave 5 TEST.3 before WM.18
(`src/main.rs`); wave 7 WM.12 before WM.7, WM.14, IPC.5 and IPC.6, and IPC.5 before WM.14
(`src/backend/mod.rs`); wave 8 WM.9 before WM.13 (`src/capture/policy.rs`); wave 9 IPC.7 before
WM.16 and WM.19 (`src/config/mod.rs`), and WM.16 before WM.19 (`src/input.rs`).

The longest dependency chain is eleven packages: WM.1 → TEST.1 → TEST.2 → TEST.3 → TEST.4 → WM.14 →
WM.13 → WM.15 → QS.4 → QS.6 → DOC.1 (the backend split and the seat pipeline come before DPMS, the
test socket before DPMS's headless check, DPMS before the lock, the lock before idle, and idle
before the port's lock module); it fills the twelve waves but one, the extra wave coming from the
hot files `src/input.rs`, `src/config/mod.rs`, `src/state.rs` and `src/backend/*.rs`. The harness
(TEST.6) lands in wave 7; the scenarios of packages that cannot own them are TEST.8's (A32).

---

## 3. S1 exit criteria

S1 is done when all of the following hold on the integration branch.

### 3.1 Automated

1. All 63 packages of §2 are merged, each with its acceptance.
2. `cargo test --workspace` and `cargo clippy --workspace --all-targets --all-features` are clean;
   `cargo test --workspace -- --ignored` (the GPU tests) passes on this machine. (The end-to-end
   suite is item 5; it is gated out of these runs, A32.)
3. `skarn --test-renderer` and `skarn --ui-preview <dir>` pass under the validation layer (§1.7)
   with no `VUID-` and no hazard line, the roll-off parity and the screenshot previews included.
4. `skarn --check-config config.example.toml` passes and lists every S1 key and bind.
5. `make e2e` (which sets `SKARN_E2E=1` and tests the port's `main`, A30, A32) passes with
   `SKARN_E2E_VALIDATION=1`: every scenario of 04 §4.7 (HL, IPC, WS, PR, SH, QS; PO when the portal
   suite runs), IPC-9 included. Skips are allowed only for tools that are not installed on this
   machine (`grim`, `slurp`, `wtype`, `playerctl`, `lswt`), and no scenario depends on one of them
   for an exit criterion.
6. `grep -rnE --exclude-dir=.git 'Quickshell\.Hyprland|hyprctl|Hyprland[A-Z.]'
   ~/.config/quickshell/skarn` prints nothing (commit messages may name Hyprland), and `qmllint`
   reports no error but unresolved `qs.*` imports.
7. The documents of §2 exist and agree with the code: `docs/WORKSPACES.md`, `docs/IPC.md` (its
   name test passes), `docs/SCREENSHOT.md`, `docs/HDR.md`, `docs/S1-TTY-CHECKLIST.md`,
   `e2e/README.md`, `README.md`, `docs/ARCHITECTURE.md`, the port's `README.md`.

### 3.2 The TTY checklist (the user, on the real machine)

Run from a TTY with the port (`[general] startup = ["qs -c skarn"]`) and 04 §2.20's config merged.
DP-1 is the user's 3840×2160 monitor at scale 1.5 with `hdr = "on"`. Everything here is what the
headless harness cannot show. TEST.7 copies this list into `docs/S1-TTY-CHECKLIST.md`.

| # | Check | How | Expected |
|---|-------|-----|----------|
| T1 | KMS unchanged after the backend split | normal session; a fullscreen game or mpv; `RUST_LOG=skarn=debug` | zero-copy for the fullscreen window (`element presentation changed … zero_copy`); VT switch and back; unplug and replug a monitor; HDR on/off and VRR as before |
| T2 | Bar | start Skarn | one bar along the bottom of DP-1, full width, crisp at 1.5, no gaps; maximized windows end at its top edge |
| T3 | Popups | calendar, notifications, mixer, a tray menu, a task's right-click menu | open upward, centred on their button, kept on screen; a click outside closes; the button again closes; Esc closes; opening from a keybind works |
| T4 | Menus near the bottom | right-click in Dolphin near the bottom edge | the menu is not under the bar |
| T5 | Task previews | hover each task, a minimized window and one on another workspace included | live previews, right colours with `hdr = "on"`; no "Sharing your screen" pill; per-app volume sliders for Firefox/Helium; MPRIS controls for a player (only in the preview) |
| T6 | Icons in the bar | a Proton/Wine game (XWayland), Helium, an app without a desktop file | the game's own icon; the others as on Hyprland |
| T7 | Workspaces | `Super+1…0`, `Super+Shift+1…0`, `Super+S`, `Super+Shift+S`, the wheel on the pills; an app asking for attention | pills follow; windows keep their positions per workspace; `Super+Shift+<digit>` moves the window and follows it; the urgent app's pill and task turn red |
| T8 | Screenshot | Print, select, annotate (pen colours, arrow, rectangle, ellipse, text "åäö test"), Enter; Print, Ctrl+C; Print, select text, Ctrl+T; Print twice | Enter and Ctrl+C both save to `/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png` and copy (pasting into a chat app works); Ctrl+T copies the text and saves the image; a notification each time, "Show in Folder" opens Dolphin; Print Print saves nothing; the frozen frame lines up; no flicker |
| T9 | Screenshot on HDR | an HDR video or game on DP-1 in HDR mode | highlights roll off to white instead of blowing out; paper white stays white (T27 checks the numbers) |
| T10 | Clipboard | copy in Helium, Dolphin, kitty, an X11 app, and a screenshot; `Super+C`; close the source app and paste | history complete, images included; the picker opens at the pointer; content survives the source closing; `wl-paste --list-types` after a screenshot shows `image/png`; `xclip -selection clipboard -t image/png -o` in an X11 terminal gets it |
| T11 | Lock | `Super+L`; wrong then right password; 5 min idle; 10 min idle; a key; a fullscreen video for 5 min | lock screen on DP-1; unlock works; auto-lock at 5 min; screen off at 10 min and back on at the key; no lock while the video plays |
| T12 | Lock safety | while locked: `Ctrl+Alt+F2` and back; `pkill -9 qs` | still locked; after the kill the screen stays locked on `[lock] color`; `qs -c skarn` started from another TTY locks again and unlocks |
| T13 | Media keys | volume up/down held, mute, play/pause/next/previous, also while locked | volume repeats while held; all work while locked |
| T14 | Notifications and state | `notify-send hi`; right-click the bell (DND); restart Skarn | toast bottom-right above the bar, not over a fullscreen game; DND and wallpaper kept from the Hyprland config |
| T15 | Polkit | `pkexec true` | the dialog on the focused monitor; authentication works |
| T16 | Performance | the bar idle at 240 Hz; hover previews while a game runs | Skarn idle when nothing changes; no frame drops from previews |
| T17 | Portal | share a window of another workspace in Helium | the picker lists it; the stream works |
| T18 | Multi-monitor (if available) | a second monitor | a bar per monitor; overlays on the focused monitor; `Super+<digit>` for a workspace shown on the other monitor swaps the two monitors' workspaces (`on_other_output = "swap"`); focusing a window of a hidden workspace shows that workspace on the focused monitor |
| T19 | IPC CLI | `skarn msg --json event-stream \| head`; `skarn msg windows`; `skarn msg focus-workspace 3` | the snapshot, then events as windows change; window ids are the identifiers `grim -T` accepts (if grim is installed) |
| T20 | Synthetic input | `skarn msg type 'naïve 😀'`, `skarn msg key ctrl+shift+t` into kitty; `wtype 'héllo €'` and `wlrctl pointer click` if installed; the same while the screencast picker and while the lock screen is up; kill `wtype` in the middle of a key | typed exactly into kitty; nothing reaches the picker or the lock screen; no key stays stuck |
| T21 | Runtime output changes | `skarn msg configure-output output=DP-1 scale=1.25`; then save `config.toml` | the scale changes; the reload restores 1.5 |
| T22 | IPC security | a Flatpak shell with `--filesystem=xdg-run/skarn` connecting to the socket | refused, one log line with its app id; `[ipc] allow = ["read"]` makes `skarn msg close-window` answer `permission-denied` |
| T23 | Runtime binds | `skarn msg bind Alt+Tab` in a terminal, press Alt+Tab | one line per press; the focused client does not see the chord |
| T24 | Icons everywhere | Firefox (Flatpak), a Chromium PWA, a Proton game | right icons in the bar and in Skarn's titlebars |
| T25 | DPMS on NVIDIA | `skarn msg set-output-power off`; a key; `wlopm --off DP-1` if installed | DP-1 turns off; the key turns it on with HDR restored; a client waiting for frame callbacks keeps ticking about once a second while off |
| T25b | DPMS across a VT switch | `skarn msg set-output-power off` with `[idle] wake_on_key = false` in a scratch config (so the keys below do not wake it); `Ctrl+Alt+F2`, then back to Skarn's VT; `skarn msg set-output-power on` from an SSH session or a timer | DP-1 stays dark after returning to Skarn's VT (no console picture left on it) until it is turned on, then comes back with HDR restored |
| T26 | Workspaces in detail | a maximized window on workspace 2, switch away and back; a fullscreen mpv on workspace 3, go to 1; `Super+Shift+S` then `Super+S` over a fullscreen window | the window keeps its size; the bar shows on workspace 1; the scratchpad appears over the fullscreen window and hides again |
| T27 | White stays white | an HDR video beside an SDR window (kitty with a white background) on DP-1; the default `Shift+Print` (`{ screenshot = "focused-output" }`, A33); the same with `tone_mapping = "clip"` | the SDR window's pixels are identical in both PNGs and 255 where the terminal is white; HDR paper white is about 249; highlights 252–255 with the roll-off, 255 with clip |
| T28 | Screenshot, scanout, `hdr = "auto"` | a fullscreen mpv, Print, Esc; `hdr = "auto"` with an HDR video, Print, close the player, wait 5 s, Esc | zero-copy right after the editor closes; the output stays HDR while frozen and switches after `auto_hdr_timeout` once it closes |
| T29 | Screenshot over the IPC | `skarn msg screenshot focused-window -o - \| file -`; `[capture] clients = "portal"` and again; `skarn msg screenshot interactive` | a PNG; `capture-denied`; the editor captioned "Screenshot for skarn" |
| T30 | Two scales (if a second monitor is available) | a region across a 1.5 and a 1.0 monitor | saved at 1.5; DP-1's part matches a still of DP-1 |
| T31 | Pointer binds and focus follows mouse | `Super` + left drag on Dolphin's content, on kitty, on a Proton game (XWayland); `Super` + right drag near each corner; the same on a maximized window; then `[input] focus_follows_mouse = true`, move the pointer across two overlapping windows and over the bar | the window follows the pointer and the app sees no click; the nearest corner resizes; a maximized window is restored under the pointer when moved and not resized; with focus follows mouse the window under the pointer gets the keyboard (typing goes there) without coming to the front, the bar never takes it |
| T32 | Control centre | open it from the bar and with `qs -c skarn ipc call controlcentre toggle`; play in Spotify and Firefox; run a GPU load; the power button | clock ring fills with the seconds, `HH:MM` and `dd/MM/yyyy` in the hole and "26th September 2026"-style date beside it; weather for the configured place with its SVG background, high, low, humidity and hourly temperatures; the playing player's tab first, its cover blurred behind, shuffle, loop, seek work; CPU, RAM, GPU and VRAM dials move under load; the power grid fills DP-1, Esc closes, Lock locks, Log out ends Skarn after the second press, Suspend suspends |
| T33 | Launcher | `Super+Space`: the Favourites tab; add Dolphin to the favourites and restart `qs`; the categories; type "dol", Enter; type `1 + 5`, Enter, paste; `10 eur to sek`, Enter, paste; `wayland protocols`, Enter on the web row | Favourites first and kept after the restart; every XDG category with apps listed; Dolphin starts; `6` and the SEK amount are pasted; the browser opens a search |
| T34 | The other overlays and the mixer | `Super+W`, choose an image with the keyboard; restart Skarn; the mixer's Devices tab, switch a card profile; play audio in Firefox and Helium | the picker opens on the focused monitor and the wallpaper cross-fades, and is kept after the restart; the profile switches; each app has its own stream slider that moves its volume |

---

## 4. Conflict log

Every disagreement between the four drafts, or between a draft and the user's decisions or the
code, with its resolution.

| # | Topic | What the drafts said | Resolution |
|---|-------|----------------------|------------|
| 1 | Moving a window to a workspace | 01 `move-to-workspace` (follow true), 02 `move-window-to-workspace` (follow false), 04 `move-to-workspace` | `move-window-to-workspace`, follow true (A1) |
| 2 | Special workspaces | 01/04 `toggle-special`, 02 `toggle-special-workspace` | `toggle-special-workspace` (A1) |
| 3 | Output power action | 01 `output-power` (`"off"` or `{output, mode}`), 02 `set-output-power {state, output}`, 04 `output-power {output, on}` | `set-output-power {state, output = "*"}` (A1) |
| 4 | Previous workspace | 01 `{ focus-workspace = "previous" }`, 02 a separate `focus-workspace-previous` | the reference only (A1) |
| 5 | The window field of window actions | 01 `window`, 02 `id` | `id` (A1) |
| 6 | Bind flags | 01 wrapper `{ action, locked, inhibited }`, 04 inline `repeat`, `when-locked`; 02's action parser allows one key only | inline `repeat`, `when-locked`, `when-inhibited`, stripped by `BindValue` (A2) |
| 7 | Key repeat for binds | 01: not its area; 04: the `Action` owner's; 02: absent | parsed by IPC.2, implemented by WM.16 (A2) |
| 8 | `WorkspaceRef` home and `"id:K"` | 01 in `src/workspace/reference.rs` with `"id:K"`; 02 in `skarn-ipc` without | `skarn-ipc`, no `"id:K"` in the grammar (A3) |
| 9 | Workspace ids on the IPC | 01 W3 "the IPC gets the internal id", 02 the reference string | the reference string (A4) |
| 10 | Focusing a workspace shown elsewhere | 01 swap by default, 02 "pulled" | swap by default (U4, A5) |
| 11 | Showing a hidden workspace on activation | 01 the focused output, 04 RQ-WS-2 its own output | the focused output (U4, A6) |
| 12 | DPMS owner | 01 WM.14 (`src/power.rs`), 02 I30 (`src/backend/power.rs`) | WM.14 (A7) |
| 13 | Wake and activity for synthetic input | 04 RQ-DPMS-1, RQ-PROTO-5: synthetic input wakes and counts; 02 §13.4: IPC input does neither; 01 left it to the IPC | 02's rule; the test socket is physical (A8, A9) |
| 14 | Synthetic input modules | 02 `src/synthetic/` directory and an `src/input.rs` refactor; 04 `src/synthetic.rs` as an `InputBackend` | one refactor (TEST.2), one core (IPC.9), no `InputBackend` (A9) |
| 15 | Rails in headless mode | 04 TD7 lifts them for synthetic input | not needed: the test socket's input is physical; the IPC's rails stay (A9) |
| 16 | Pinned windows | 02 `pin-window`, `Window.pinned`; 01 none in S1 | removed (U7, A10) |
| 17 | Hooks and marks | 01 §16.3 hooks; 02 marks at call sites and `on_session_lock_changed`; 03 `session_locked()`, `on_session_locked()`; 04 `note_input_activity` | 01's hooks plus five more; `is_locked()`, `on_lock_changed` (A11) |
| 18 | Urgency and focus history | 01 WM.2 and WM.12, 02 IPC.4 both add `set_urgent` and a focus counter | WM.2 owns them, IPC reads (A12) |
| 19 | Window listing order | 01 `listing_serial` (WM.7), 02 `created_seq` (its own counter), 04 `seq` | one counter, `listing_serial` in WM.2; `created_seq` on the wire (A12) |
| 20 | Title length on the IPC | 02 up to 16 KiB, 04 RQ-IPC-10 identical to the lists' 1024 bytes | clipped like the lists (A13) |
| 21 | Workspace API before WM.4 | 02 §25.1 its own `WorkspaceView`/`focus_workspace`/`focus_window_anywhere`; 01 §3.17 | 01's API, read part landed by WM.3 (A14); `focus_window_anywhere` = `activate_window` |
| 22 | Icon paths in events | 04 RQ-IPC-11 a PNG path in every icon; 02 PNGs only on request | a pushed 64 px path for pixel sources (A15) |
| 23 | Finding the `skarn` binary | 04 RQ-IPC-1 `SKARN_EXE`; 02 none | `SKARN_EXE` (A16) |
| 24 | Screenshot interface | 02 §15.4 `screenshot_start`/`ShotRequest`/`ShotResult`; 03 §3 `screenshot`/`ScreenshotRequest`/`ScreenshotDone` | 03's API (A17) |
| 25 | Screenshot wire | 02 `save: "none"\|"config"\|{file}`, `decorations`, `hide_caller`, `ScreenshotInfo`; 03 `save: false\|"default"\|{path}`, `{"interactive": start}`, flat event, `hdr_content` | 02's envelope and `save`, `edit` for preselection, no `decorations`/`hide_caller`, a merged `ScreenshotInfo` (A17) |
| 26 | Screenshot bind targets | 03 `"region"`, `"output"`, `"window"`, `"all"`; 02 and 04 `"interactive"`, `"focused-output"`, … | 02's spellings (A1, A17) |
| 27 | Pixels for `pick-color` | 02 asks for `memory: true`; 03 has none | `Deliveries::memory` (A17) |
| 28 | Tone mapping | 03 BT.2390 to reference white (paper white 0.78 linear) | the roll-off of A18 (U3) |
| 29 | Ctrl+C and OCR | 03 copy only, OCR without saving | copy and save, OCR saves (U3, A19) |
| 30 | Idle state on the IPC | 02 `SessionState.idle`; Smithay keeps it private | removed (A20) |
| 31 | IPC-held idle inhibitors | 01 W39 expects them from the IPC; 02 has no action | `inhibit-idle` (A20) |
| 32 | Error codes | 01 and 03 add codes 02 lacks; 03 `invalid-request` for bad params | one enum, `invalid-params` (A21) |
| 33 | Where `run_action` lives | 01 and 03 in `src/input.rs`; 02 moves it to `src/ipc/actions.rs` | `src/ipc/actions.rs`, arms by owner (A22) |
| 34 | Config keys | 01 WM.3 parses every WM key early; others per package | per package, tables in subsystem modules (A23) |
| 35 | The port's wire | 04 §2.7 and §3.1 its own events, fields and `raw`; 02 its wire | 02's wire; `request` (A24, §0.3) |
| 36 | The harness's IPC client | 04 `serde_json::Value` until the types exist | `skarn-ipc` (A25) |
| 37 | Portal contract amendment number | 01 §2.5 "A7" | A16 (A7 exists) (A26) |
| 38 | `config-get` | 02 IPC.4 with `Serialize` everywhere | IPC.7 (A27) |
| 39 | Key filter order | 01 §14.1 and 02 §16 each an order | one order (A28) |
| 40 | Screenshot notifications | 03 through the portal; 04 QD25 the shell sends none | the portal's (A29) |
| 41 | Commits of port packages | 04: files outside the repository | a git repository in the port directory (A30) |
| 42 | Crate editions | 02 `skarn-ipc` edition 2021; the house rule 2024 for crates other than the root | 2024 (§1.8) |
| 43 | Documentation packages | 01 WM.17, 02 S1.ipc.16, 03 S1.shot.11 and 04 all edit README and ARCHITECTURE | one package, DOC.1; area packages write their own files (§2.6) |
| 44 | Scenarios before the harness exists | 01 and 02 name e2e acceptance for packages that land earlier | TEST.8 (§2.4) |
| 45 | The screenshot action's argument | 03 §3.1 `screenshot_action(&ScreenshotSpec, …)`; 03 §14.2 builds no `ScreenshotSpec` | `skarn_ipc::action::ScreenshotAction`, the variant's fields (A17) |
| 46 | What `skarn msg request` prints | 02 §17.3 the reply line verbatim; 02 §17.8 and RQ-IPC-3 the `ok` object | the `ok` object; errors on stderr, exit 1 (§0.3) |
| 47 | `skarn msg screenshot` targets | 02 §17.6 `output [NAME]`, `all`, `window [ID]`; the action `focused-output`, `all-outputs`, … | the action's spellings plus `output NAME`, `window ID`, `region X,Y WxH` (A1, A17) |
| 48 | The parallel rule and the waves | the draft plan put serializing and appending packages on one file in the same wave | §2.0's rule allows it, the serializing package merging first; the plan was checked mechanically (§2.8) |
| 49 | Where the port's changed requirements are recorded | 04 §3 kept the draft's names | 04 §3 marks every changed row and points to §0.3 |

Rows 50–80 come from the three reviews of 2026-09-26 (C = consistency, F = feasibility,
R = requirements, with the finding's number in its review) and from the mechanical re-check.

| # | Topic | What the contract said | Resolution |
|---|-------|------------------------|------------|
| 50 | Calls into packages of later waves (C1, F1) | SHOT.4 (wave 7) used WM.13's `is_locked` (wave 8); IPC.4 (wave 5) WM.14's `output_power` and WM.15's `idle_inhibited` (waves 7, 9); nobody owned stubs | WM.2 lands placeholders the owners fill (A31); §1.6 names them |
| 51 | IPC.6 and WM.4 (C1, F1) | IPC.6 called `activate_window` but depended on IPC.4 only | IPC.6 depends on WM.4 |
| 52 | IPC.7's derives (F1) | IPC.7 derives `Serialize` in `src/lock.rs`, `src/power.rs`, `src/screenshot/config.rs` without depending on their owners | WM.13, WM.14, SHOT.2 are its "(files)" dependencies |
| 53 | The screenshot action's reply (C2) | `screenshot_action(&ScreenshotAction, Requester)` returned nothing; 03 forbade `run_action` for it while A22 gave SHOT.4 the arm; 02 promised `{screenshot}` | the arm calls `screenshot_action(…, Option<ScreenshotReply>)`; IPC origins get `Pending(job)` completed with `{screenshot}` (A17) |
| 54 | The hook's payload (C3) | `ScreenshotTaken` lacked `scale`, `region`, `bytes`, `hdr_content`, `time_ms` and the full requester | `ScreenshotDone` carries them all, `ScreenshotTaken` is it without `text`/`pixels`, both have `info()` (A17, 03 §3.2) |
| 55 | Scenarios before their prerequisites (C4, F3) | IPC-9 in IPC.9 and TEST.8; SH-5 in SHOT.4; PR-1/PR-3 in TEST.8; QS-n in QS.2–QS.4; `quickshell.rs` in QS.6 | ownership rule and gate (A32): IPC-9 → IPC.14, SH-5/SH-6 → SHOT.7, PR-1/PR-3 → QS.6, `quickshell.rs` → TEST.6, QS.2–QS.4 checked by `qmllint` and a manual run |
| 56 | The tone curve's unit test (C5) | paper white 0.950 ± 1e-3 at a 300 cd/m² peak (the curve gives 0.9515); 03 §6.1 "about 300 to 10 000" | peaks 400, 1015, 4000, 10 000 within 1e-3 and the closed form within 1e-5 for every peak; "400 to 10 000 (S from 10.7 to 484)" (03 §6.1, §16.1) |
| 57 | The port's screenshot forwarder (C6) | `request` timed out after 5 s and the closed connection cancelled the editor | no default timeout for replies that wait for the user (A35) |
| 58 | `toggle-hdr`'s field (C7) | the contract said `toggle-hdr` with `"*"` = under the pointer, 02 said `output` | `output`, an `OutputRef` whose `"*"` means the output under the pointer here (§1.4, 02 §9.2) |
| 59 | The headless power arm (C8, F6) | A7 and the ledger gave it to TEST.3, the tables to WM.14 | WM.14 owns both arms and `HeadlessSink::powered` (A7) |
| 60 | Screenshot reply shape and error enum (C9) | 02 §8.3 a bare `ScreenshotInfo`, 03 `{"screenshot": …}`; 03 kept its own `ErrorCode` with `InvalidRequest` | `{screenshot: ScreenshotInfo}` everywhere; `ScreenshotError.code` is `skarn_ipc::ErrorCode` (A17) |
| 61 | Branches of the port repository (C10) | none; the harness copied the live directory | `pkg/S1.QS.<n>` worktrees, `--no-ff` into `main`, the harness tests `main` (A30) |
| 62 | The e2e suite in every Done check (F2) | a workspace member, so `cargo test --workspace` ran it | gated behind `SKARN_E2E=1`; `make e2e` for packages owning scenarios (A32, §1.8) |
| 63 | DPMS off after a VT switch (F4) | `activate()` and the output manager's fallback commits relight a cleared CRTC | clear again after them, keep `held_color` (01 §11.1); TTY T25b |
| 64 | The typist and activity (F5) | the gated virtual-keyboard `Dispatch` counted every key as activity | not for `SourceKind::Typist` (A8, 02 §13.7); IPC.11's unit test |
| 65 | The exit criterion's grep (F7) | scanned `.git/` of the port repository | `--exclude-dir=.git` (§3.1 item 6, QS.4) |
| 66 | Control centre and launcher extensions (R1) | not designed, not deferred | in S1 (U8): QS.7, QS.8, 04 §2.21–2.22 (A37) |
| 67 | QS.1's acceptance (R2) | the port-wide grep and `qmllint` before QS.2–QS.4 rewrote those files | QS.1 checks its own files; QS.4 runs the port-wide checks |
| 68 | Hyprland habits dropped without agreement (R3) | pointer drags, focus follows mouse, `Super` + wheel, swipe, always-on-top out of S1 | the user decided (U9, U10): pointer binds and focus follows mouse in S1 (A34, WM.19); the rest agreed follow-ups |
| 69 | Directional focus (R4) | "Lost" although `focus-window-direction` is in S1 | the user's config binds `Super+arrows` to it (04 §2.19, §2.20; QS.5) |
| 70 | IPC features dropped without agreement (R5) | `SessionState.idle`, the screenshot's `decorations` and `hide_caller` | kept: `last_activity_ms`, `decorations`, `hide_caller` (A36) |
| 71 | Port features without checks (R6) | no wallpaper, launcher or mixer check | QS-19 (wallpaper), T33, T34 |
| 72 | The session environment (R7) | "export them in whatever starts Skarn" | `[general] env` (A16) |
| 73 | Default binds (U11) | a lone `Super+Shift+E`; 01 §4.6 and 04 §2.20 copied the user's Hyprland binds | a universal floating set (A33, WM.18); the Hyprland-derived list is the user's config |
| 74 | What a `[binds]` table does to the defaults | replaced them all | merged chord by chord, `"none"` unbinds, `[general] default_binds = false` opts out; `exit` stays reachable (A33) |
| 75 | SHOT.4's peak (mechanical check) | SHOT.4 used SHOT.5's `display_peak` without depending on it | SHOT.4 depends on SHOT.5 |
| 76 | WM.2's items (mechanical check) | WM.14 filled WM.2's placeholder and IPC.9 the hook `on_lock_changed` without depending on WM.2 | both depend on WM.2 |
| 77 | HL-7 (mechanical check) | TEST.6's acceptance ran HL-7, which needs TEST.5's HDR outputs | HL-7 is TEST.5's, which depends on TEST.6 |
| 78 | SH-1 and SH-4 | SHOT.7's, though both read the clipboard SHOT.10 fills | SHOT.10's |
| 79 | WS-2's `focus-window` | TEST.8 did not depend on IPC.6 | it does |
| 80 | `Session::still` | an IPC screenshot, so SH-5 needed IPC.15 | a bind pressed on the test socket (A32) |
