# 02 — The Skarn IPC (S1 area `ipc`)

> **Status.** Design for milestone S1, area IPC. **`00-contract.md` is authoritative**: where it and
> this document disagree the contract wins, and the sections it changes start with a **Contract**
> note. Amendments that touch this document (00 §0.2): A1 the action vocabulary (§9), A2 bind flags
> (§9.1), A3/A4 workspace references and ids (§9.2), A5/A6 workspace semantics (§9.3), A7 DPMS is
> WM's (§19.6), A8 activity (§13.4), A9 the input refactor is TEST.2's (§13.4), A10 no pinned
> windows (§7.1), A11 hooks (§19.3, §25.3), A12 window facts from WM.2 (§7.1, §19.2, §19.4), A13
> clipped titles (§7.1), A15 icon paths (§14.2), A16 `SKARN_EXE` (§3.3), A17 the screenshot
> interface (§15), A20 idle (§7.9, §9.3), A21 error codes (§4.5), A22 `run_action` arms (§9.5),
> A25 the harness, A27 `config-get` in IPC.7 (§18.3). The package table is 00 §2.2.

This is the design contract for Skarn's IPC: the socket, the wire format, the `skarn-ipc` types crate, the complete
catalogue of queries, actions and events, the security model, the synthetic-input core shared with the virtual
keyboard and pointer protocols, window icons, the screenshot surface, runtime binds and `skarn msg`. It follows the
house style of `docs/design/portal/00-contract.md`: numbered decisions, exact interfaces, work packages with file lists,
dependencies, lanes and acceptance tests. Everything an implementer needs is here; where this document names another
S1 area's interface, §25 lists what that area must provide.

**Sources.** `file:line` references are to the Skarn tree on branch `portal` at `7dc4f35` (the files cited did not
change since `35b43af`, which the research reports use, except `src/main.rs` (+2 lines) and `src/config/mod.rs` after
line 966 (+35 lines); the citations below are for `7dc4f35`). `smithay:` is
`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`. The research reports are cited by key:

| Key | Report (in `research/`) |
|-----|-------------------------------------------|
| [COMP] | `ipc-compositors.md`: Hyprland, niri, sway/i3, KWin, river, Wayfire inventory and the merged capability matrix (§7) |
| [CONS] | `ipc-consumers.md`: what consumers use (§2, combined requirements §2.8, lessons L1–L12), security R1–R6 (§3.5), icons (§4) |
| [SKG] | `s1-skarn.md`: Skarn and Smithay today, gaps, headless feasibility |
| [PRIOR] | `s1-prior-art.md`: HDR screenshots, IPC prior art (§2), workspaces (§3) |
| [QS] | `s1-quickshell.md`: what Quickshell 0.3.1 needs |
| [PORT] | `s1-port.md`: inventory of the user's Hyprland Quickshell config |

**Other S1 areas** are referred to by these slugs: **WS** workspaces and **PROTO** shell Wayland protocols (session
lock, idle notify/inhibit, xdg-activation, wlr-foreign-toplevel-management, hyprland-toplevel-export, ext-workspace,
data-control, output power) are both `01-wm-protocols-workspaces.md` (packages WM.n); **SHOT** the native screenshot
tool is `03-screenshot.md` (SHOT.n); **PORT** the Quickshell port and **HL** the headless backend are
`04-quickshell-port-and-testing.md` (QS.n, TEST.n).

**Contents.** §0 summary · §1 decisions · §2 overview · §3 transport · §4 wire format · §5 versioning · §6 the
`skarn-ipc` crate · §7 objects · §8 requests · §9 actions · §10 event stream · §11 ids, races, batching · §12 security
· §13 synthetic input · §14 window icons · §15 screenshots · §16 runtime binds · §17 `skarn msg` (with a QML recipe and a sample session) · §18 configuration ·
§19 inside Skarn (modules, hooks, threads) · §20 coverage check · §21 work packages · §22 testing without a session ·
§23 risks · §24 decisions to revisit · §25 interfaces with other areas.

---

## 0. Summary

* **Transport.** One Unix stream socket per compositor instance at `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`
  (directory 0700, socket 0600), exported as `SKARN_SOCKET` to every child and to the session environment. An unsafe or
  missing runtime directory disables the IPC; there is no `/tmp` fallback.
* **Wire.** UTF-8 JSON Lines. Requests `{"id":…,"method":"…","params":{…}}`, replies `{"id":…,"ok":{…}}` or
  `{"id":…,"error":{"code":"…","message":"…"}}`, events `{"event":"…",…}`. One connection may carry requests and an event
  subscription at the same time.
* **One action vocabulary.** The actions of the IPC are exactly the actions of `[binds]`: one serde type in the new
  `skarn-ipc` crate, so `{ focus-workspace = 3 }` in the config and `{"focus-workspace":3}` on the socket are the same
  value. Existing bind spellings keep working. The canonical names are 00 §1.4's (Contract A1).
* **Complete catalogue.** Queries for windows, workspaces, outputs, focus, layers, keyboard, input devices, cursor,
  binds, config, capture sessions and session state; ~50 actions (window, workspace, output, keyboard, synthetic input,
  capture, session); an event stream with 13 topics. §20 checks every row of [COMP] §7 and [CONS] §2.8 and lists what
  is left out and why.
* **Events.** Snapshot first (one consistent cut of the state), then deltas carrying whole objects, a `done` marker per
  batch. Per-connection coalescing replaces pending state for the same object, so a slow reader costs memory
  proportional to the state, never an unbounded queue, and never a wrong state; only notifications (not state) can be
  dropped, and then with an explicit `events-lost`.
* **Nothing blocks the compositor.** Socket I/O is non-blocking on calloop; peer checks that touch another process's
  root, icon files, X11 round trips, typing, screenshot encoding and file writes run on worker threads.
* **Ids.** A window's id is its ext-foreign-toplevel identifier; workspaces are `"3"` / `"special:magic"`; outputs are
  connector names. Actions take explicit ids; replies name what was acted on. `batch` runs actions back to back.
* **Security.** `SO_PEERCRED` uid, `SO_PEERPIDFD`, mount-namespace fast path, Flatpak/Snap detection on a worker with a
  deadline; sandboxed peers are refused. Nine capability classes, each switchable in `[ipc] allow`. IPC screenshots obey
  `[capture] clients`. Audit log under `skarn::ipc::audit`.
* **Synthetic input.** One core gate for IPC input actions, `zwp_virtual_keyboard_v1` and `zwlr_virtual_pointer_v1`
  (EIS later): nothing reaches Skarn's own dialogs or a locked session, held keys and buttons are released when the gate
  closes or the source goes away, token-bucket rate limits. Text is typed by an in-process virtual-keyboard client with
  its own keymap, paced by the compositor.
* **Icons.** Skarn resolves every window's icon (xdg-toplevel-icon name or pixels, `.desktop` entry with the sandbox's
  app id first, and new: X11 `_NET_WM_ICON` read through a second X connection) and exposes a descriptor in every window
  object plus PNGs on request in a content-addressed cache under `$XDG_RUNTIME_DIR/skarn/icons/`.
* **CLI.** `skarn msg` is a subcommand of the `skarn` binary implemented in `skarn-ipc` (feature `cli`), with human and
  `--json` output, `event-stream`, `watch`, `batch`, `screenshot -o -`; `tools/cargo-runner.sh` does not build the portal
  for it.

---

## 1. Decisions

Kind: **U** = user decision (binding), **N** = new rule of this design, **R** = recommendation from the research taken
over, **Q** = a parameter with a recommended default the user may want to revisit (§24).

### 1.1 Transport and wire

| # | Decision | Kind |
|---|----------|------|
| I1 | **One socket per instance** at `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`. Skarn creates `skarn/` with mode 0700 and chmods the socket to 0600. Exported as `SKARN_SOCKET` through `Skarn::child_env` (so every spawned program, `[general] startup` and the portal get it) and through the portal's session-environment export. | R ([CONS] R1, [PRIOR] §2.7) |
| I2 | **Refuse unsafe runtime directories.** `XDG_RUNTIME_DIR` unset, relative, not a directory, not owned by the effective uid, or group/other-accessible → the IPC is off (`error!` with the reason), Skarn itself runs on. `skarn/` existing as a symlink, non-directory or foreign-owned → off. No `/tmp` fallback (unlike sway `sway/ipc-server.c:125-145` and niri `src/ipc/server.rs:79-86`, [CONS] §3.1). | R |
| I3 | **JSON Lines.** One UTF-8 JSON object per `\n`-terminated line in both directions. Request `{id?, method, params?}`, reply `{id, ok}` / `{id, error}`, event `{event, …}`. Method, action, event and enum-value names are kebab-case; object field names are snake_case. | N |
| I4 | **Requests and events may share a connection.** After `subscribe` the connection keeps accepting requests; replies and events are interleaved lines told apart by their keys. (niri stops reading after `EventStream`, [COMP] §2.1; sway allows both, [COMP] §3.1.) The CLI and the Rust client still use one connection per purpose. | N + Q |
| I5 | **Pipelining and async replies.** A client may send many requests without waiting; replies to synchronous requests come in request order; asynchronous ones (screenshot, pick, type, icon) reply when done and are matched by `id`. | N |
| I6 | **Versioning:** protocol version `1.0`; within major 1 only additive changes; clients must ignore unknown fields, events and enum values; Skarn rejects unknown request fields. §5. | R ([COMP] §2.1, [CONS] L4) |

### 1.2 Model and events

| # | Decision | Kind |
|---|----------|------|
| I7 | **One action vocabulary** in `skarn_ipc::Action`, used by `[binds]`, the IPC methods `action` and `batch`, and S2. `crate::config::Action` becomes a re-export. Every existing bind spelling (`"exit"`, `{ spawn = … }`, `{ vt = 2 }`, `{ toggle-hdr = … }`, the nine named actions) parses as before. **Contract A1:** IPC.1 defines every variant of 00 §1.4, the other areas' included; their packages implement the semantics (A22). | R ([PRIOR] §2.7) |
| I8 | **Snapshot, then deltas carrying whole objects** (niri model, [CONS] L1). The snapshot of all requested topics is taken from one published model, so it is internally consistent. Every batch of deltas ends with `done`. | R |
| I9 | **Events are computed once per main-loop turn** by `Skarn::ipc_refresh` (after `capture_refresh`, `src/backend/mod.rs:283`) diffing the live state against the last published model. Consequence: the reply to an action precedes the events that describe its effect; `sync` replies after the current turn's events. | N |
| I10 | **Back-pressure by coalescing, not by disconnecting.** Above a per-connection soft limit, state deltas go into a pending set keyed by object that keeps only the newest state (opened+closed cancels out). Notifications that are not state (`bind-triggered`, `screenshot-taken`, `custom`) go into a bounded FIFO; overflow drops the oldest and sends `events-lost`. A connection is closed only for a 30 s stall with data pending or 16 MiB of unread replies. (Hyprland and niri drop at 64 events, [CONS] L9.) | N |
| I11 | **Window id = ext-foreign-toplevel identifier** (`src/capture/toplevels.rs:39-44`; 32 random alphanumerics, `smithay:wayland/foreign_toplevel_list/mod.rs:331`). The IPC window set is exactly the toplevel list's set, in the same listing order (`created_seq` = the tracker's `listing_serial`, Contract A12). | U + R ([CONS] L3) |
| I12 | **Other ids:** workspace `"<n>"` or `"special:<name>"` (strings, stable across restarts); output = connector name (`src/backend/apply.rs:220-222`); layer surface, capture session = session-unique `u64`; bind = `"config:<chord>"`, `"client:<n>"`, `"portal:<app_id>:<id>"`. | N |
| I13 | **Actions take explicit ids**; an omitted id means the focused/current object, resolved when the action runs; every reply names the object acted on. **`batch`** runs a list of actions back to back in one dispatch (no input event or other client interleaves); asynchronous requests are not batchable. | R ([COMP] §8.7, [CONS] L8) |
| I14 | **Active-window semantics:** `focus.window` is the window with the keyboard focus, or the last one that had it while a layer surface or one of Skarn's dialogs holds the keyboard (Hyprland `activewindow` behaviour). `focus.keyboard` says who holds the keyboard. | N |
| I15 | **Naming:** "workspace" on the IPC means only the new numbered/special workspaces. What capture code calls a workspace (all outputs composed, `src/capture/source.rs`, `CaptureSource::Workspace`) is `"all-outputs"` on the IPC. | U |

### 1.3 Security

| # | Decision | Kind |
|---|----------|------|
| I16 | **Admission:** `SO_PEERCRED` uid must equal Skarn's euid; `SO_PEERPIDFD` (raw `getsockopt(fd, SOL_SOCKET, 77)`, Linux ≥ 6.5, else the pid) pins the process; a peer in Skarn's own mount namespace is a host process at once; any other peer is checked on a worker thread (`/proc/<pid>/root/.flatpak-info`, `/proc/<pid>/cgroup` for `/snap.`) with a 1 s deadline, failing closed. | R ([CONS] R1) |
| I17 | **Sandboxed peers are refused**, read-only queries included (consistent with `may_list_toplevels`, `src/capture/policy.rs:105-107`). `[ipc] sandboxed_read = ["<flatpak app id>"]` may grant the `read` class only. | R |
| I18 | **Nine capability classes** `read`, `cursor`, `window`, `output`, `input`, `capture`, `binds`, `exec`, `session`; `[ipc] allow` lists the enabled ones, default all nine for host peers. Every method and action has exactly one class (a test enforces it). | R ([CONS] R2) + Q (the default) |
| I19 | **IPC screenshots follow `[capture] clients`**: under `"portal"` non-interactive screenshots and `pick-color` fail with `capture-denied`; interactive ones are allowed (the user's confirmation in Skarn's UI is the consent). | R ([CONS] §3.3 item 4) |
| I20 | **Audit log**: tracing target `skarn::ipc::audit`, at `info` when `[ipc] audit = true` (default), else `debug`: every connection (pid, program, class), every refusal, the first use of each class per connection, every `exec`/`session`/`capture`/`output` action, the first event of each synthetic-input burst. | R |

### 1.4 Input, icons, screenshots, binds, CLI

| # | Decision | Kind |
|---|----------|------|
| I21 | **One synthetic-input core** (`src/synthetic/`) for IPC input actions, `zwp_virtual_keyboard_v1`, `zwlr_virtual_pointer_v1` and (later) EIS: a single gate (closed while the session is locked or one of Skarn's dialogs is up), per-source token buckets, per-source held keys and buttons released when the gate closes or the source goes away. Synthetic key presses never switch VTs. | R ([CONS] R3) |
| I22 | **IPC key presses do not trigger Skarn's `[binds]` or applications' global shortcuts** unless the request says `binds: true`; a bind triggered that way runs with the connection's classes. | N + Q |
| I23 | **`zwp_virtual_keyboard_v1` is Smithay's implementation behind a gated `Dispatch`** (Skarn implements `Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Skarn>>` itself and forwards to `VirtualKeyboardManagerState`'s impl). Held keys of a destroyed virtual keyboard are released by a keyboard-focus bounce (leave + enter). | N |
| I24 | **`zwlr_virtual_pointer_v1` (version 2) is implemented in tree**, clean-room from the XML (niri's is GPL-3.0, [CONS] §3.4), on top of the core. | R |
| I25 | **Typing and `send-keys` use an in-process virtual-keyboard client** (the *typist*, thread `skarn-typist`, inserted over a socket pair with the new role `ClientRole::Typist`) that uploads its own keymap and paces events (default 2 ms apart); text ≤ 4096 bytes, one job per connection. | R (wtype approach, [CONS] R3) + Q (the pace) |
| I26 | **EIS/libei is a later phase** (not S1): EIS devices become one more source of the core; sockets go only to the portal (RemoteDesktop), `LIBEI_SOCKET` for Xwayland XTEST behind a default-off switch. | R ([CONS] R6) |
| I27 | **Icons:** resolution chain Wayland = xdg-toplevel-icon name → its buffers → `.desktop` (sandbox app id first) → none; X11 = `.desktop` → `_NET_WM_ICON` → none. A descriptor in every window; PNGs on request, content-addressed in `$XDG_RUNTIME_DIR/skarn/icons/`; rendered on thread `skarn-icons`, which also builds the desktop index for the titlebars. **Contract A15:** pixel sources also carry a pushed 64 px `path`. | U + R ([CONS] §4.3) + Q (the X11 order) |
| I28 | **`_NET_WM_ICON` is read through a second X11 connection** on thread `skarn-x11` (Smithay's `X11Wm` exposes neither its connection nor unknown properties, `smithay:xwayland/xwm/surface.rs:640-685`); the same thread answers XRes pid queries and `XKillClient`. | N |
| I29 | **Runtime binds** are owned by a connection (removed with it), limited to safe chords (`Chord::is_safe`, `src/config/mod.rs:489`, or a bare modifier key), matched after `[binds]` and before portal global shortcuts, and reported only to their owner as `bind-triggered`. | R ([CONS] L12, Wayfire [COMP] §6.2) |
| I30 | **Output power (DPMS)**: **Contract A7** — implemented by WM.14 (`01` §11, `Skarn::set_output_power`), called by this area's `set-output-power` arm; physical input (and virtual devices) wakes outputs that are off, per `[idle] wake_on_key`/`wake_on_pointer` (A8). | U + Q (the wake rule) |
| I31 | **`configure-output`** applies a runtime override on top of `[outputs]`, forgotten on the next config reload (niri semantics, [COMP] §2.4). No other runtime config writes. | N |
| I32 | **`skarn msg`** is a subcommand of the `skarn` binary; its code lives in `skarn-ipc` (feature `cli`); it never initialises Skarn's logging; `tools/cargo-runner.sh` skips the helper build for it. Human output is not stable; `--json` is. | U + N |
| I33 | **No emulation of Hyprland's or sway's IPC** ([PRIOR] §2.7 "Rejected"). | R |

---

## 2. Overview

```
 IPC clients                                     Skarn (main thread: the calloop loop)
 ───────────                                     ─────────────────────────────────────────────────────────
 qs -c skarn  ─┐                                 IpcState
 skarn msg    ─┼── $XDG_RUNTIME_DIR/skarn/ ────▶   ├─ listener (non-blocking)  ── admission: fast path on main,
 S2 helper    ─┘   wayland-1.sock  (JSON lines)    │                                slow path on "skarn-ipc-admit"
                                                   ├─ connections: read → parse → permission → dispatch → reply queue
                                                   ├─ publisher: ipc_refresh() once per loop turn → diff → subscribers
                                                   └─ async jobs: screenshot (SHOT), pick-*, type, window-icon

 Wayland clients                                 synthetic core (src/synthetic/): gate · buckets · held keys/buttons
 wtype, fcitx5 ─ zwp_virtual_keyboard_v1 ──▶ gated Dispatch → Smithay VK → focused surface
 wlrctl, wayvnc,─ zwlr_virtual_pointer_v1 ─▶ in-tree VP ──────────────┐
 lan-mouse                                                            ├─▶ seat pipeline (src/input.rs, refactored)
 IPC pointer-*/key ───────────────────────────────────────────────────┘
 IPC type/send-keys ─▶ typist thread ─(socket pair, ClientRole::Typist)─▶ zwp_virtual_keyboard_v1

 worker threads: skarn-ipc-admit (Flatpak/Snap checks) · skarn-icons (desktop index, PNG cache) ·
                 skarn-x11 (_NET_WM_ICON, XRes pid, XKillClient) · skarn-typist · SHOT's encoders and writers
```

The IPC reads compositor state but owns almost none of it: windows come from the toplevel list and the space,
workspaces from WS, outputs from the backend, focus from the seat. What it adds to Skarn is the per-window bookkeeping
nobody had (creation order, focus history, initial title and app id, tags, urgency), the synthetic-input core (DPMS is WM's, Contract A7),
runtime binds, the icon resolver and the X11 helper.

---

## 3. Transport

### 3.1 Socket placement (`src/ipc/socket.rs`)

`IpcSocket::bind(runtime_dir: &Path, display: &str) -> Result<IpcSocket, SocketError>` does, in order:

1. `display` is the Wayland socket name (`Skarn::socket_name`, from `ListeningSocketSource::new_auto`,
   `src/state.rs:413-414`, always `wayland-<n>`). A name containing `/` is refused (`SocketError::BadDisplayName`).
2. `runtime_dir` = `$XDG_RUNTIME_DIR`; unset or empty → `SocketError::NoRuntimeDir`; not absolute →
   `SocketError::RelativeRuntimeDir`.
3. `open(runtime_dir, O_PATH | O_DIRECTORY | O_CLOEXEC)` then `fstat`: owner ≠ `geteuid()` →
   `SocketError::RuntimeDirOwner { uid }`; `mode & 0o077 != 0` → `SocketError::RuntimeDirMode { mode }`. (The XDG Base
   Directory spec: "MUST be owned by the user … access mode MUST be 0700"; a stricter mode is accepted.)
4. `mkdirat(dirfd, "skarn", 0o700)`; `EEXIST` is fine. Then `openat(dirfd, "skarn", O_PATH | O_DIRECTORY | O_NOFOLLOW |
   O_CLOEXEC)` and `fstat`: not a directory or a symlink (`ELOOP`/`ENOTDIR`) → `SocketError::NotADirectory`; owner ≠ euid
   → `SocketError::DirOwner`; `mode & 0o077 != 0` → `fchmod` to 0700 with a `warn!` (it is ours and inside a 0700
   directory).
5. Path `P = runtime_dir/skarn/<display>.sock`. `P` longer than 107 bytes → `SocketError::PathTooLong` (sun_path).
6. `bind(P)`. On `EADDRINUSE`: `connect(P)`; `ECONNREFUSED` or `ENOENT` → stale, `unlink(P)` and bind again (once);
   a successful connect → `SocketError::InUse` (impossible while the Wayland display name is unique, so this is logged as
   an error and the IPC stays off).
7. `chmod(P, 0o600)`; `listen(backlog = 32)`; `O_NONBLOCK | O_CLOEXEC` on the listener.
8. The listener goes into calloop as `Generic::new(listener, Interest::READ, Mode::Level)`, wrapped like the display
   socket in `RetryingListener` (`src/client.rs:290-400`) so an `accept` error (`EMFILE`) rests the socket rather than
   ending the loop.

`Drop for IpcSocket` unlinks `P` if it is still the inode it bound (compare `st_ino`/`st_dev` recorded after bind), so a
second instance's socket is never removed.

### 3.2 Lifecycle

* **Start.** `Skarn::start_ipc()` is called in `backend::run` after `start_xwayland()` and **before** `start_portal()`
  and `arm_startup_gate()` (`src/backend/mod.rs:255-266`): the portal's first environment batch and every startup
  command must already see `SKARN_SOCKET`. Before it (and whenever the IPC is off) `IpcState.socket` is `None`.
* **`[ipc] enable` on reload.** `true → false`: every connection gets `{"event":"shutdown","reason":"disabled"}` (queued,
  flushed best-effort for 100 ms, then closed), the socket is closed and unlinked, `SKARN_SOCKET` is set to `""` in the
  exported environment (`Supervisor::set_env`, `src/portal/supervisor.rs:679`) and dropped from `child_env`.
  `false → true`: start as above and `set_env("SKARN_SOCKET", P)`.
* **`[ipc] allow` on reload** takes effect for the next request of every connection; subscriptions to topics a
  connection may no longer read are dropped with `{"event":"unsubscribed","topics":[…],"reason":"permission"}`.
* **Exit.** At the end of `backend::run` (before `stop_portal`) every subscriber gets `{"event":"shutdown",
  "reason":"exit"}`, flushed best-effort for at most 100 ms, then the socket is unlinked. The typist and the helper
  threads are told to stop and are **not** joined.

### 3.3 Environment

* `config::child_env` (`src/config/mod.rs:946`) gains a parameter `ipc_socket: Option<&Path>` and appends
  `("SKARN_SOCKET", path)` when it is `Some`. `Skarn::child_env` (`src/config/mod.rs:1070`) passes `self.ipc.path()`.
  Because the exported session map is built from `child_env` (`session_env`, `src/portal/supervisor.rs:504-515`), the
  variable reaches D-Bus activation and the systemd user manager, and is put back at exit like every exported variable
  (`restore_session_env`, `src/portal/supervisor.rs:1082`).
* Skarn never reads `SKARN_SOCKET` for itself (an inherited value is overridden for children).
* **Contract A16:** `child_env` also carries `SKARN_EXE`, the absolute path of Skarn's executable, read once at start
  from `/proc/self/exe` with a trailing `" (deleted)"` removed when the stripped path exists, so that programs Skarn
  starts can run `skarn msg` when Skarn is not on `PATH` (the port does, 04 QD5).

### 3.4 Discovery (client side, `skarn_ipc::socket::discover`)

```rust
pub fn discover(env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, DiscoverError>;
```

1. `SKARN_SOCKET` if set and non-empty (used as is; a relative path is refused).
2. Else `$XDG_RUNTIME_DIR/skarn/$WAYLAND_DISPLAY.sock` when both are set and `WAYLAND_DISPLAY` has no `/`.
3. Else, when `$XDG_RUNTIME_DIR/skarn/` holds exactly one `*.sock`, that one.
4. Else `DiscoverError::NotFound` (none) or `DiscoverError::Ambiguous(Vec<PathBuf>)` (several; the CLI prints them and
   suggests `--socket` or `SKARN_SOCKET`).

### 3.5 Limits (constants in `src/ipc/mod.rs`, all tested)

| Constant | Value | On exceeding |
|----------|-------|--------------|
| `MAX_CONNECTIONS` | 128 | accept, write `{"id":null,"error":{"code":"too-many-connections",…}}`, close |
| `MAX_LINE` (request) | 64 KiB | `request-too-large` reply, then the connection is closed (framing is lost) |
| `MAX_PIPELINED` | 64 requests read but not yet answered | reading from that connection pauses until replies drain |
| `READS_PER_WAKE` | 32 requests parsed per readiness event | the rest is parsed on the next loop turn (level-triggered) |
| `MAX_ASYNC` | 8 async requests in flight per connection (`window-icon` 16) | `busy` |
| `EVENT_SOFT_LIMIT` / `EVENT_LOW_WATER` | 256 KiB / 64 KiB of serialised, unwritten output | switch to / back from the pending set (§10.5) |
| `REPLY_HARD_LIMIT` | 16 MiB of unwritten output | connection closed (`warn!`) |
| `STALL_TIMEOUT` | 30 s with output pending and no byte written | connection closed (`info!`) |
| `TRANSIENT_FIFO` | 256 notifications per connection | oldest dropped, `events-lost` |
| `MAX_FDS_PENDING` | 4 received, unclaimed file descriptors | further ones are closed on receipt |
| request rate | 500 requests/s sustained, burst 1000, per connection | `rate-limited` |
| `MAX_BATCH` | 64 actions | `batch-too-large` |

---

## 4. Wire format

### 4.1 Framing

* Each message is one JSON object serialised compactly on one line and terminated by `\n` (0x0A). JSON strings escape
  control characters, so a raw newline never occurs inside a message. `\r\n` from a client is accepted (the `\r` is
  stripped). Empty lines are ignored.
* UTF-8 only; invalid UTF-8 → `parse-error` reply (the line is skipped, the connection stays open).
* A line that is not a JSON object → `parse-error`. A line longer than `MAX_LINE` → `request-too-large`, then close.
* The server never sends anything before the client's first request, except `shutdown`/admission errors.

### 4.2 Requests

```json
{"id": 7, "method": "window", "params": {"id": "Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv"}}
```

| Key | Type | Meaning |
|-----|------|---------|
| `id` | u64, string, or absent/`null` | echoed verbatim in the reply; `null` when absent. Uniqueness is the client's business. |
| `method` | string | one of §8 (unknown → `unknown-method`) |
| `params` | object (or, for `action`, a string or object) | absent means `{}`. Unknown keys → `invalid-params` naming the key. |

Any other top-level key → `invalid-request`.

### 4.3 Replies

```json
{"id": 7, "ok": {"window": {"id": "Qb3k…", "title": "…", …}}}
{"id": 8, "error": {"code": "no-such-window", "message": "no window with id \"Zz9…\""}}
```

`ok` is always an object (so fields can be added). `error` is `ErrorBody { code, message, data? }`; `data` is an
optional object with machine-readable details (for example `{"class":"input"}` for `permission-denied`,
`{"field":"params.id"}` for `invalid-params`, `{"reason":"locked"}` for `input-blocked`).

### 4.4 Events

```json
{"event": "window-changed", "window": {…}, "changed": ["title"]}
{"event": "done", "seq": 1042, "snapshot": false, "time_ms": 81234567}
```

An event line has an `event` key and never an `id`/`ok`/`error` key; a reply line never has an `event` key.

### 4.5 Error codes

| Code | When |
|------|------|
| `parse-error` | the line is not UTF-8 or not a JSON object |
| `invalid-request` | unexpected top-level key, `method` missing or not a string |
| `request-too-large` | line over `MAX_LINE` (connection closed afterwards) |
| `unknown-method` | method not in §8 |
| `invalid-params` | params do not deserialise (serde message in `message`, path in `data.field`) |
| `unsupported-version` | `hello` with another `ipc_major` (connection closed after the reply) |
| `permission-denied` | the peer's classes do not include the method's or action's class (`data.class`) |
| `sandboxed` | admission refused a sandboxed or unidentifiable peer (sent once, then close) |
| `too-many-connections` | `MAX_CONNECTIONS` reached |
| `rate-limited` | request or synthetic-input bucket empty (`data.retry_ms`) |
| `busy` | the connection already runs the async job this needs (one `type`, one screenshot, …) or `MAX_ASYNC` |
| `not-batchable` / `batch-too-large` | an async request in `batch` / more than `MAX_BATCH` actions |
| `no-such-window` / `no-such-workspace` / `no-such-output` / `no-such-layer` / `no-such-bind` / `no-such-session` | a given id does not exist (any more) |
| `no-focused-window` / `no-focused-output` | the id was omitted and nothing is focused |
| `unsupported` | the feature is not available (for example workspace actions before WS lands, X11 icons without XWayland; `data.feature`) |
| `input-blocked` | the synthetic-input gate is closed (`data.reason`: `locked` \| `dialog`) |
| `pointer-locked` | `pointer-move` while a client holds a pointer lock |
| `unmapped-key` | a key (seat delivery) is not in the current keymap |
| `invalid-chord` / `unsafe-chord` / `bind-conflict` | runtime bind rules (§16) |
| `capture-denied` | `[capture] clients = "portal"` refuses a non-interactive capture |
| `cancelled` | the user cancelled an interactive request, or the job was cancelled |
| `timeout` | an async job hit its deadline |
| `io-error` | a file or fd could not be written (`message` has the OS error) |
| `too-large` | image or text over its cap |
| `no-pid` | `kill-window` on a window without a known process |
| `config-error` | `reload-config` failed; the previous config stays (`message` has the parse error with line/column) |
| `shutting-down` | Skarn is exiting |
| `internal-error` | a bug; logged at `error!` |

**Contract A21.** The enum also carries the workspace codes of 01 §4.2 (`no-outputs`, `invalid-name`, `name-taken`,
`wrong-workspace-kind`, `invalid-reference`) and the screenshot codes of 03 §3.5 (`locked`, `session-inactive`,
`invalid-region`, `outputs-changed`, `render-failed`, `encode-failed`, `write-failed`, `file-exists`,
`fd-write-failed`, `ocr-unavailable`, `ocr-failed`); 03's `invalid-request` is `invalid-params` here.

### 4.6 File descriptors

A client may attach file descriptors to a request with `SCM_RIGHTS` on the `sendmsg` that carries the **first byte** of
the request's line. The server reads with `recvmsg` and a control buffer for up to 4 fds per call; received fds are
queued per connection in arrival order. A request whose params say `"fd": true` takes the oldest queued fd whose
arrival is at or before the end of that request's line; a request that needs one and finds none → `invalid-params`
(`data.field = "params.fd"`). Fds not claimed by the request line they arrived with are closed after that line is
processed. Only `screenshot` uses this in version 1.0 (§15). All fds are received `MSG_CMSG_CLOEXEC`.

### 4.7 Ordering guarantees

1. Replies to synchronous requests are written in the order the requests were read.
2. An asynchronous request's reply is written when it completes, possibly after later requests' replies.
3. Events produced by a loop turn are written after every reply written during that turn: **the reply to an action
   always precedes the events describing its effect**.
4. `sync` replies after the events of the turn in which it was read: a client that has the `sync` reply has seen every
   event for every change that happened before its request was read.
5. On one connection the snapshot of a `subscribe` comes after the `subscribe` reply and before any delta of those
   topics.

### 4.8 `hello` (optional)

`{"method":"hello","params":{"client":"quickshell-skarn","ipc_major":1}}` → `ok` = `Version` plus `permissions`. With
`ipc_major` ≠ 1 the reply is `unsupported-version` and the connection is closed. `client` (≤ 64 bytes) is used in the
log. `hello` is never required; the CLI sends it.

### 4.9 Example

```text
→ {"id":1,"method":"hello","params":{"client":"skarn-msg","ipc_major":1}}
← {"id":1,"ok":{"compositor":"0.1.0","commit":null,"ipc":{"major":1,"minor":0},"features":["icons","dpms",…],"permissions":{"peer":{"pid":4711,"program":"skarn"},"sandboxed":false,"allowed":["read","cursor","window","output","input","capture","binds","exec","session"]}}}
→ {"id":2,"method":"action","params":{"focus-workspace":3}}
← {"id":2,"ok":{"workspace":"3","output":"DP-1"}}
→ {"id":3,"method":"action","params":{"move-window-to-workspace":{"id":"Qb3k…","workspace":"special:magic"}}}
← {"id":3,"ok":{"window":"Qb3k…","workspace":"special:magic"}}
```

---

## 5. Versioning and compatibility

* **Protocol version** `skarn_ipc::PROTOCOL = { major: 1, minor: 0 }`, reported by `version`/`hello`. The minor is
  incremented for every release of Skarn that adds anything to the wire; the list of additions per minor lives in
  `docs/IPC.md` ("Changes").
* **Within major 1 Skarn only adds:** methods, actions, events, topics, optional request fields (with defaults that keep
  the old behaviour), reply/object fields, enum values in replies and events, error codes, features.
* **Never within a major:** renaming or removing a method, action, event, field or enum value; changing a field's
  type, unit or meaning; making an optional request field required; changing a default. A deprecated item stays until
  the next major and is marked in `docs/IPC.md`.
* **Clients must** ignore unknown object fields, unknown events, unknown enum values (the Rust types model them with
  `#[serde(other)] Unknown` variants) and unknown error codes (treat as a generic failure).
* **Skarn is strict about requests:** unknown params keys are rejected (`invalid-params`), as the config rejects
  unknown keys (`#[serde(deny_unknown_fields)]`, `src/config/mod.rs:47`). A client that wants to use a newer optional
  field checks `version.ipc.minor` or `version.features` first.
* **Major bump** only for a breaking change; the socket path does not change; `hello` lets a client find out.
* **`features`** in `version` names optional capabilities present in this build and session:
  `workspaces`, `screenshot`, `pick-color`, `pick-window`, `dpms`, `virtual-keyboard`, `virtual-pointer`, `typing`,
  `icons`, `x11-icons`, `runtime-binds`, `configure-output`. A client uses these instead of guessing from the version.
* **Rust API of `skarn-ipc`:** the crate's version follows Skarn's (`0.x` → Rust-API breaking changes are allowed in a
  minor bump); model and reply types are `#[non_exhaustive]`; params structs are not (clients build them) and get new
  fields only as `Option`/`#[serde(default)]` with a `Default` impl. Clients that must work across Skarn versions
  should depend on the wire promise above, not on an exact crate version (niri instead asks for an exact pin,
  [COMP] §2.1).
* **Human output** of `skarn msg` (without `--json`) is not covered by any promise.
* **Schema.** `skarn-ipc` has an optional feature `schema` that derives `schemars::JsonSchema` for every wire type;
  `skarn msg schema` prints the JSON Schema of requests, replies and events (the schema is generated from the same
  types the server and the CLI use, as niri does, [COMP] §8.10).

---

## 6. The `skarn-ipc` crate

### 6.1 Place in the workspace

| Item | Value |
|------|-------|
| Path | `ipc/` (new workspace member; root `Cargo.toml` `members = ["protocols", "portal", "file-chooser", "ipc"]`) |
| Package | `skarn-ipc`, lib `skarn_ipc`, edition 2024, rust-version 1.85 (Contract §1.8; the workspace toolchain is ≥ 1.88), licence GPL-3.0-or-later |
| Users | Skarn (server types, `features = ["cli"]` for `skarn msg`), the S2 helper (`client`), third-party Rust clients, tests |
| Rule | depends on nothing of Skarn; no Smithay, no calloop; the `client` module is blocking `std` only |

```toml
# ipc/Cargo.toml
[package]
name = "skarn-ipc"
version = "0.1.0"
edition = "2024"
rust-version = "1.85"
license = "GPL-3.0-or-later"
description = "Types, client and CLI of Skarn's IPC (JSON lines over a Unix socket)"

[features]
default = []
client = ["dep:rustix"]          # blocking client, fd passing
cli = ["client"]                 # `skarn msg`
schema = ["dep:schemars"]        # JSON Schema of every wire type (new dependency, off by default)

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"                 # 1.0.151 is already in Cargo.lock (skarn-file-chooser)
rustix = { version = "1", optional = true, features = ["net", "fs", "termios", "process"] }
schemars = { version = "1", optional = true }

[dev-dependencies]
toml = "1"                       # the bind-syntax tests parse TOML as the config does
```

Root `Cargo.toml` (`[dependencies]`) gains `skarn-ipc = { path = "ipc", features = ["cli"] }` and `serde_json = "1"`.

### 6.2 Modules

| Module | Contents |
|--------|----------|
| `lib.rs` | `PROTOCOL`, id aliases, re-exports |
| `wire.rs` | `RequestId`, `ClientMessage` (hand-written `Serialize`/`Deserialize` of `{id, method, params}`), `ServerMessage`, `Reply`, `LineBuffer` (incremental line splitter with a length cap, shared by the server, the client and async users) |
| `request.rs` | `Request` (every method, §8), one params struct and one reply struct per method, the `Method` trait for typed clients, `Request::class()` |
| `action.rs` | `Action` (§9) with its custom `Deserialize`, `Command`, `WorkspaceRef`, `OutputRef`, `Dimension`, `Toggle`, `Direction`, input enums, `ShotTarget`, `Action::class()`, `Action::primary_field()`, `Action::bindable()` (Contract A1), `ActionReply` |
| `bind.rs` | `BindValue`: an action and the bind flags `repeat`, `when-locked`, `when-inhibited` (Contract A2) |
| `model.rs` | every object of §7 |
| `event.rs` | `Event` (§10), `Topic`, `TopicSet` |
| `error.rs` | `ErrorCode` (§4.5), `ErrorBody` |
| `class.rs` | `Class`, `ClassSet` |
| `socket.rs` | `discover` (§3.4) |
| `replica.rs` | `Replica`: a client-side copy of the state kept by applying events; used by `skarn msg watch`, S2 and the tests |
| `client.rs` (feature `client`) | `Client` (§6.5) |
| `cli/` (feature `cli`) | `skarn msg` (§17): `mod.rs` (`pub fn main(args: &[OsString]) -> ExitCode`), `parse.rs`, `human.rs` |

### 6.3 Core wire types

```rust
// ipc/src/lib.rs
pub const PROTOCOL: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };
/// The ext_foreign_toplevel_handle_v1 identifier of the window (32 alphanumerics).
pub type WindowId = String;
/// "3" for numbered workspaces, "special:<name>" for special ones.
pub type WorkspaceId = String;
/// The connector name: "DP-1", "HDMI-A-1".
pub type OutputName = String;
pub type LayerId = u64;
pub type CaptureSessionId = u64;
/// "config:<canonical chord>", "client:<n>", "portal:<app id>:<shortcut id>".
pub type BindId = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion { pub major: u32, pub minor: u32 }

// ipc/src/wire.rs
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId { Number(u64), String(String) }

/// What a client sends. Wire form `{"id":…,"method":"…","params":…}`; hand-written serde
/// (deserialise into `RawClientMessage { id, method: String, params: Option<serde_json::Value> }`
/// with `deny_unknown_fields`, look `method` up in `Request::METHODS` (else `unknown-method`),
/// then deserialise `params` (default `{}`) into that method's params type (else `invalid-params`)).
pub struct ClientMessage { pub id: Option<RequestId>, pub request: Request }

/// What the server sends.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage { Reply(Reply), Event(Event) }

#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub id: Option<RequestId>,
    #[serde(flatten)]
    pub result: ReplyResult,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyResult {
    /// The method's reply struct, serialised as an object.
    Ok(serde_json::Value),
    Error(ErrorBody),
}

// ipc/src/error.rs
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ErrorCode {
    ParseError, InvalidRequest, RequestTooLarge, UnknownMethod, InvalidParams, UnsupportedVersion,
    PermissionDenied, Sandboxed, TooManyConnections, RateLimited, Busy, NotBatchable, BatchTooLarge,
    NoSuchWindow, NoSuchWorkspace, NoSuchOutput, NoSuchLayer, NoSuchBind, NoSuchSession,
    NoFocusedWindow, NoFocusedOutput, Unsupported, InputBlocked, PointerLocked, UnmappedKey,
    InvalidChord, UnsafeChord, BindConflict, CaptureDenied, Cancelled, Timeout, IoError, TooLarge,
    NoPid, ConfigError, ShuttingDown, InternalError,
    // Contract A21: 01 §4.2 and 03 §3.5.
    NoOutputs, InvalidName, NameTaken, WrongWorkspaceKind, InvalidReference,
    Locked, SessionInactive, InvalidRegion, OutputsChanged, RenderFailed, EncodeFailed, WriteFailed, FileExists,
    FdWriteFailed, OcrUnavailable, OcrFailed,
    #[serde(other)]
    Unknown,
}

// ipc/src/class.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class { Read, Cursor, Window, Output, Input, Capture, Binds, Exec, Session }
/// A set of classes (bit set); `ClassSet::ALL`, `ClassSet::NONE`, `contains`, `iter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ClassSet(u16);
```

### 6.4 The typed-method trait

Every method has a params struct and a reply struct; the trait ties them together for Rust clients:

```rust
pub trait Method: Serialize {
    /// The wire name ("windows", "action", …).
    const NAME: &'static str;
    type Reply: DeserializeOwned;
}
// Example: pub struct Windows {}  impl Method for Windows { const NAME = "windows"; type Reply = WindowsReply; }
//          pub struct WindowsReply { pub windows: Vec<Window> }
```

`Request` (the server's view) is an enum with one variant per method holding its params struct; `Request::METHODS:
&[&str]` lists the names and `Request::class(&self) -> Option<Class>` gives the class (`None` for `hello`,
`permissions`, `unsubscribe`, `sync`, which every admitted peer may use; `action` and `batch` take the class of their
actions). A unit test checks that `METHODS` and the variants agree and that every variant has a class decision.

### 6.5 Client (feature `client`)

```rust
pub struct Client { /* UnixStream, LineBuffer, next id, pending events */ }
impl Client {
    pub fn connect() -> Result<Client, ClientError>;                       // discover() + connect + hello
    pub fn connect_to(path: &Path) -> Result<Client, ClientError>;
    pub fn set_timeout(&mut self, timeout: Option<Duration>);
    pub fn call<M: Method>(&mut self, params: &M) -> Result<M::Reply, ClientError>;
    pub fn call_with_fd<M: Method>(&mut self, params: &M, fd: BorrowedFd<'_>) -> Result<M::Reply, ClientError>;
    pub fn action(&mut self, action: &Action) -> Result<ActionReply, ClientError>;
    pub fn subscribe(self, topics: Option<TopicSet>, snapshot: bool) -> Result<EventStream, ClientError>;
}
pub struct EventStream { /* owns the Client */ }
impl Iterator for EventStream { type Item = Result<Event, ClientError>; }
pub enum ClientError { Discover(DiscoverError), Io(io::Error), Protocol(String), Server(ErrorBody), Timeout, Closed }
```

Events that arrive while a `call` waits for its reply are buffered and handed out by the stream later; `call` on an
`EventStream` is available through `EventStream::client_mut()` (I4).

### 6.6 The replica

```rust
#[derive(Default)]
pub struct Replica {
    pub windows: BTreeMap<WindowId, Window>,
    pub workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub outputs: BTreeMap<OutputName, Output>,
    pub layers: BTreeMap<LayerId, Layer>,
    pub binds: BTreeMap<BindId, Bind>,
    pub focus: Option<Focus>, pub keyboard: Option<Keyboard>, pub cursor: Option<Cursor>,
    pub config: Option<ConfigInfo>, pub capture: Vec<CaptureSession>, pub session: Option<SessionState>,
    pub input_devices: Vec<InputDevice>,
    /// True once the snapshot's `done` arrived.
    pub synced: bool,
    pub last_seq: u64,
}
impl Replica {
    /// Applies one event; returns which topics changed. Unknown events are ignored.
    pub fn apply(&mut self, event: &Event) -> TopicSet;
}
```

The central property test of the event stream (§21, S1.IPC.5) is `Replica(snapshot + all deltas) == fresh snapshot`,
for random state histories and random reader stalls.

---

## 7. Object model

All objects are plain data (`#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]`, `#[non_exhaustive]`).
Coordinates are **global logical** pixels (the space's coordinate system), as `i32` unless noted; sizes of
`0` in `min_size`/`max_size` mean "no limit". Times are CLOCK_MONOTONIC milliseconds (`*_ms: u64`), comparable to the
`time_ms` of `done` events. A field documented as `Option` is serialised as `null` when absent (never omitted), so
QML can test it.

```rust
#[derive(Clone, Copy, …)] pub struct Rect { pub x: i32, pub y: i32, pub width: i32, pub height: i32 }
#[derive(Clone, Copy, …)] pub struct Size { pub width: i32, pub height: i32 }
/// Who is behind a connection or a client.
pub struct Peer { pub pid: Option<u32>, pub program: Option<String> }
```

### 7.1 Window

```rust
pub struct Window {
    /// ext_foreign_toplevel_handle_v1 identifier; unique for the session, never reused (I11, §11).
    pub id: WindowId,
    /// Position in the order windows were listed (1, 2, …; never reused): the toplevel tracker's
    /// `listing_serial` (Contract A12). WLR foreign-toplevel handles are created in the same order (WM.7),
    /// for clients that must pair the two.
    pub created_seq: u64,
    /// Current title and application id: xdg-toplevel values, for X11 `_NET_WM_NAME`/`WM_NAME` and the
    /// `WM_CLASS` class, else its instance (`window::title`/`window::app_id`, src/window.rs:125-161).
    /// Clipped exactly as the toplevel lists clip them (`capture::toplevels::clip`, 1024 bytes at a
    /// character boundary, Contract A13), so they equal the wlr and ext strings byte for byte.
    pub title: String,
    pub app_id: String,
    /// The title and app id the window had when it was listed (Hyprland `initialTitle`/`initialClass`).
    pub initial_title: String,
    pub initial_app_id: String,
    /// The process: Wayland = the client's SO_PEERCRED pid at connect; X11 = XRes client pid (skarn-x11
    /// thread), else `_NET_WM_PID`. `None` until known.
    pub pid: Option<u32>,
    /// "credentials" | "x11-res" | "x11-property" (the last is claimed by the client, not verified).
    pub pid_source: Option<PidSource>,
    /// `/proc/<pid>/comm` of the Wayland client (ClientState.program); X11: of the XRes pid.
    pub program: Option<String>,
    pub xwayland: bool,
    pub x11: Option<X11Info>,
    /// The client connected through wp_security_context_v1 (Flatpak): its names.
    pub sandbox: Option<SandboxInfo>,
    /// The workspace the window belongs to; `None` before WS lands and while its workspace has no output.
    pub workspace: Option<WorkspaceId>,
    /// The output of its workspace; without workspaces the output holding the centre of its geometry, else
    /// the one it overlaps most; `None` when it is on no output.
    pub output: Option<OutputName>,
    /// Client area (window geometry: no Skarn frame, no CSD shadow). For a minimized window or one on a
    /// hidden workspace: where it returns to (its workspace output's origin plus its parked offset).
    pub geometry: Rect,
    /// The outer rectangle of Skarn's frame (titlebar and border); equal to `geometry` when the window has
    /// no server-side frame or is fullscreen.
    pub frame: Rect,
    pub min_size: Size,
    pub max_size: Size,
    /// Index in the space's stacking order among mapped windows, 0 = bottom; `None` when not mapped
    /// (minimized, on a hidden workspace).
    pub stack: Option<u32>,
    /// `id == focus.window` (I14).
    pub focused: bool,
    /// Global focus counter value when the window last became the active window; 0 = never. Larger = more
    /// recent (Hyprland `focusHistoryID` inverted, niri `focus_timestamp`). `window::focus_stamp` (WM.2, A12).
    pub focus_seq: u64,
    pub last_focused_ms: Option<u64>,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// Wants attention: X11 WM_HINTS urgency, xdg-activation without a valid token (PROTO), or
    /// `set-window-urgent`; cleared when the window becomes active.
    pub urgent: bool,
    // `pinned` is not in S1 (Contract A10, U7).
    /// Mapped in the space: on an active workspace and not minimized.
    pub visible: bool,
    /// Always true (Skarn is a floating compositor); kept for clients written for tiling compositors.
    pub floating: bool,
    /// Who draws the titlebar: "server" | "client".
    pub decorations: DecorationMode,
    /// The window this one is a transient (dialog) of, and whether it is modal (window::transient,
    /// src/window.rs:441-470).
    pub transient_for: Option<WindowId>,
    pub modal: bool,
    /// A zwp_idle_inhibitor_v1 on one of its surfaces is active (PROTO; false until provided).
    pub idle_inhibiting: bool,
    /// At least one capture session (screencast, window capture) has this window as its source.
    pub captured: bool,
    /// Tags set with `tag-window` (sorted, unique; each ≤ 64 bytes, ≤ 32 per window).
    pub tags: Vec<String>,
    pub icon: WindowIcon,
}

pub struct X11Info {
    pub window_id: u32,          // X11 window XID
    pub class: String,           // WM_CLASS class
    pub instance: String,        // WM_CLASS instance
    pub window_type: Option<String>, // "normal" | "dialog" | "utility" | … from _NET_WM_WINDOW_TYPE
    pub startup_id: Option<String>,
}
pub struct SandboxInfo { pub engine: Option<String>, pub app_id: Option<String>, pub instance_id: Option<String> }

#[serde(rename_all = "kebab-case")] pub enum PidSource { Credentials, X11Res, X11Property, #[serde(other)] Unknown }
#[serde(rename_all = "kebab-case")] pub enum DecorationMode { Server, Client, #[serde(other)] Unknown }
```

`WindowIcon` is defined in §14.2.

### 7.2 Workspace

The workspace model is WS's; this is its IPC face. WS provides the data through the interface in §25.1.

```rust
pub struct Workspace {
    /// "3" (numbered) or "special:magic"; stable across restarts.
    pub id: WorkspaceId,
    /// 1, 2, … for numbered workspaces; None for special ones.
    pub number: Option<u32>,
    /// The user's name for a numbered workspace (rename-workspace, config), or a special workspace's name.
    pub name: Option<String>,
    /// What a bar shows: `name`, else the number.
    pub label: String,
    pub special: bool,
    /// The output it lives on now; None while no output exists.
    pub output: Option<OutputName>,
    /// Its configured home output (it returns there when that output comes back).
    pub home_output: Option<OutputName>,
    /// Shown on its output (for a special workspace: shown over the output's active one).
    pub active: bool,
    /// Active on the focused output.
    pub focused: bool,
    /// One of its windows is urgent.
    pub urgent: bool,
    /// Kept while empty and inactive (config).
    pub persistent: bool,
    pub windows: u32,
    pub has_fullscreen: bool,
    /// Its most recently active window.
    pub last_window: Option<WindowId>,
}
```

### 7.3 Output

```rust
pub struct Output {
    /// Connector name ("DP-1"): the wl_output name, what Quickshell's ShellScreen.name is ([QS] §2.13).
    pub name: OutputName,
    /// "<make> <model> (<name>)", as wl_output.description.
    pub description: String,
    /// The vendor name wl_output announces, the EDID model name, and the EDID serial (OutputIdentity,
    /// src/backend/scanner.rs:423-430) plus the raw PNP id.
    pub make: String,
    pub model: String,
    pub serial: String,
    pub pnp_id: String,
    pub physical_size_mm: Option<Size>,
    /// Position and logical size in the space.
    pub logical: Rect,
    pub scale: f64,
    /// "normal" | "90" | "180" | "270" | "flipped" | "flipped-90" | "flipped-180" | "flipped-270"
    /// (the spellings of [outputs] transform, src/backend/apply.rs:203-217).
    pub transform: String,
    pub mode: Option<Mode>,
    pub modes: Vec<Mode>,
    /// The output under the keyboard focus / the "current output" (WS; §25.1).
    pub focused: bool,
    /// "on" | "off" (set-output-power; `off` also while WS or PROTO turned it off).
    pub power: Power,
    pub vrr: VrrInfo,
    pub hdr: HdrInfo,
    /// Logical output minus the exclusive zones of layer surfaces (Skarn::work_area, src/layer.rs:68).
    pub work_area: Rect,
    pub active_workspace: Option<WorkspaceId>,
    pub special_workspace: Option<WorkspaceId>,
    /// The workspaces on this output, numbered first in order, then special ones by name.
    pub workspaces: Vec<WorkspaceId>,
    /// A configure-output override is in effect (I31).
    pub overridden: bool,
}
pub struct Mode { pub width: i32, pub height: i32, pub refresh_mhz: u32, pub preferred: bool }
pub struct VrrInfo { pub supported: bool, pub mode: String /* "off"|"on"|"auto" */, pub active: bool }
pub struct HdrInfo {
    pub capable: bool,
    pub mode: String,          // "off" | "on" | "auto" (config or toggle-hdr override)
    pub active: bool,          // the output is in HDR (PQ) mode now
    pub sdr_white: f32,        // cd/m²
    pub sdr_transfer: String,  // "gamma22" | "srgb"
}
#[serde(rename_all = "kebab-case")] pub enum Power { On, Off, #[serde(other)] Unknown }
```

### 7.4 Focus

```rust
pub struct Focus {
    /// The active window (I14).
    pub window: Option<WindowId>,
    /// The focused output (WS's current output; before WS: the output of the active window, else the
    /// output under the pointer).
    pub output: Option<OutputName>,
    /// The focused output's active workspace.
    pub workspace: Option<WorkspaceId>,
    /// Who holds the keyboard now: "window" | "layer" | "dialog" (one of Skarn's dialogs) | "lock"
    /// (the lock screen) | "none".
    pub keyboard: KeyboardHolder,
    /// The layer surface holding the keyboard (launcher, on-demand panel).
    pub layer: Option<LayerId>,
}
```

### 7.5 Keyboard

```rust
pub struct Keyboard {
    /// The layouts of the keymap in group order: xkb full name ("Swedish"), the short name from the
    /// configured or detected layout list ("se"), and the variant ("nodeadkeys" or "").
    pub layouts: Vec<KeyboardLayout>,
    /// Index of the active layout (xkb group).
    pub current: u32,
    /// The keymap settings (config::keyboard::XkbSettings): rules, model, options (split at ',').
    pub rules: String,
    pub model: String,
    pub options: Vec<String>,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub repeat_delay: i32,   // ms
    pub repeat_rate: i32,    // Hz
}
pub struct KeyboardLayout { pub name: String, pub short: String, pub variant: String }
```

### 7.6 Cursor

```rust
pub struct Cursor {
    /// Global logical position (f64, as the seat keeps it).
    pub x: f64,
    pub y: f64,
    pub output: Option<OutputName>,
    /// Position relative to that output's top-left corner.
    pub output_x: f64,
    pub output_y: f64,
    /// What is under it: "window" | "decoration" | "layer" | "dialog" | "none".
    pub over: CursorTarget,
    pub window: Option<WindowId>,
    pub layer: Option<LayerId>,
    /// The client asked for no cursor (a hidden cursor in a game).
    pub hidden: bool,
}
```

### 7.7 Layer surface

```rust
pub struct Layer {
    pub id: LayerId,
    pub namespace: String,
    pub output: Option<OutputName>,
    /// "background" | "bottom" | "top" | "overlay"
    pub layer: String,
    pub geometry: Rect,
    pub anchor: Anchor,           // { top, bottom, left, right: bool }
    pub exclusive_zone: i32,
    /// "none" | "exclusive" | "on-demand"
    pub keyboard_interactivity: String,
    pub focused: bool,
    pub pid: Option<u32>,
    pub program: Option<String>,
}
```

### 7.8 Bind

```rust
pub struct Bind {
    pub id: BindId,
    /// Canonical chord (Chord::canonical, "Super+Shift+E").
    pub chord: String,
    /// For people (Chord::describe) or the description the client gave.
    pub description: String,
    /// "config" | "client" | "portal"
    pub source: BindSource,
    /// The action of a config bind.
    pub action: Option<Action>,
    /// The connection owning a client bind.
    pub owner: Option<Peer>,
    /// The application of a portal global shortcut.
    pub app_id: Option<String>,
    /// For client binds: fire on "press" | "release" | "both".
    pub on: Option<BindOn>,
}
```

### 7.9 Config, capture, session, input devices

```rust
pub struct ConfigInfo {
    pub path: String,
    /// The last load or reload succeeded.
    pub ok: bool,
    /// Its error (with line and column) when it failed; the previous config stays in effect.
    pub error: Option<String>,
    /// Number of reload attempts since start (so every attempt is a change).
    pub reloads: u64,
    pub time_ms: u64,
}

pub struct CaptureSession {
    pub id: CaptureSessionId,
    /// "image" (ext-image-copy-capture session) | "cursor" (cursor session)
    pub kind: String,
    pub target: CaptureTarget,
    pub client: Peer,
    /// Created by xdg-desktop-portal-skarn (a screencast the user picked).
    pub portal: bool,
    pub since_ms: u64,
}
/// What is captured: {"output": "DP-1"} | {"window": "<id>"} | "all-outputs" (I15).
pub enum CaptureTarget { Output(OutputName), Window(WindowId), AllOutputs, Region(Rect) /* screenshots */ }

pub struct SessionState {
    /// ext-session-lock is locked (from the hook `on_lock_changed`, WM.13; false until provided).
    pub locked: bool,
    // No boolean `idle` (Contract A20): Smithay 0.7 keeps a notification's idle state private
    // (smithay:src/wayland/idle_notify/mod.rs:72-97), and idleness depends on a timeout the client chooses.
    /// Idle is inhibited: a visible zwp_idle_inhibitor_v1 or an `inhibit-idle` holder (from the hook
    /// `on_idle_inhibit_changed`, WM.15).
    pub idle_inhibited: bool,
    /// Time (the IPC's `time_ms` clock) of the last physical or virtual-device input, null before the first
    /// (Contract A36: WM.15's `last_activity_ms`, WM.2's placeholder answers null until then). IPC input and the
    /// typist never move it. `session-changed` for this field alone is sent at most once a second.
    pub last_activity_ms: Option<u64>,
}

pub struct InputDevice {
    pub name: String,
    pub sysname: String,              // "event7"
    pub vendor: u32,
    pub product: u32,
    /// Any of "keyboard" | "pointer" | "touch" | "tablet" | "tablet-pad" | "gesture" | "switch"
    pub capabilities: Vec<String>,
    /// Synthetic devices are not listed; libinput devices only.
}
```

### 7.10 Version and permissions

```rust
pub struct Version {
    pub compositor: String,           // CARGO_PKG_VERSION of skarn
    pub commit: Option<String>,       // option_env!("SKARN_GIT_COMMIT") at build time
    pub ipc: ProtocolVersion,
    pub features: Vec<String>,        // §5
}
pub struct Permissions {
    pub peer: Peer,
    pub sandboxed: bool,
    pub allowed: Vec<Class>,
}
```

---

## 8. Requests

`params` fields in *italics* are optional (defaults given). "Class" is the capability class the peer must hold.

### 8.1 Session and control

| Method | Params | Reply (`ok`) | Class |
|--------|--------|--------------|-------|
| `hello` | *`client`: string*, *`ipc_major`: u32* | `Version` + `permissions: Permissions` | – |
| `version` | – | `Version` | read |
| `permissions` | – | `Permissions` | – |
| `sync` | – | `{seq, time_ms}` after the current turn's events (§4.7) | – |
| `subscribe` | *`topics`: [Topic] (default: all but `cursor`, `custom`)*, *`snapshot`: bool = true* | `{topics: [Topic], seq}`; then the snapshot and deltas (§10) | read (+ cursor for `cursor`) |
| `unsubscribe` | *`topics`* (default all) | `{topics}` still subscribed | – |
| `action` | an `Action` (§9), bind syntax | `ActionReply` (§9.8) | the action's |
| `batch` | `actions`: [Action], *`stop_on_error`: bool = true* | `{results: [{"ok":ActionReply} \| {"error":ErrorBody}]}` | each action's (all checked before any runs) |

### 8.2 Queries

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `windows` | – | `{windows: [Window]}` in `created_seq` order | read |
| `window` | `id` | `{window}` | read |
| `focused-window` | – | `{window: Window \| null}` | read |
| `window-at` | `x`, `y` (f64, global logical) | `{window: Window \| null, layer: Layer \| null, over: CursorTarget}`: hit test with Skarn's own pointer targeting (`Skarn::pointer_target`, src/decor/mod.rs:1030), decorations count as their window | read |
| `window-icon` | `id`, *`size`: u32 = 48* (8…1024), *`scale`: f64 = 1.0* (1…4) | `{path, width, height, serial, source}` (§14.4; async) | read |
| `workspaces` | *`output`* (only those on it) | `{workspaces: [Workspace]}` numbered by number, then special by name | read |
| `workspace` | `id` | `{workspace}` | read |
| `focused-workspace` | *`output`* (default: focused output) | `{workspace: Workspace \| null}` | read |
| `outputs` | – | `{outputs: [Output]}` by position (x, then y) | read |
| `output` | `name` | `{output}` | read |
| `focused-output` | – | `{output: Output \| null}` | read |
| `focus` | – | `{focus: Focus}` | read |
| `layers` | *`output`* | `{layers: [Layer]}` bottom to top per output | read |
| `keyboard` | – | `{keyboard: Keyboard}` | read |
| `input-devices` | – | `{devices: [InputDevice]}` | read |
| `cursor` | – | `{cursor: Cursor}` | **cursor** |
| `binds` | *`source`* | `{binds: [Bind]}` config binds in match order, then client binds, then portal shortcuts | read |
| `config` | – | `{config: ConfigInfo}` | read |
| `config-get` | *`key`: string* (dotted path, e.g. `"general.repeat_rate"`, `"outputs.DP-1.scale"`) | `{value: any}` the effective config (after defaults) as JSON, whole when `key` is absent | read |
| `capture-sessions` | – | `{sessions: [CaptureSession]}` | read |
| `session` | – | `{session: SessionState}` | read |

### 8.3 Interactive and capture

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `screenshot` | §15.1 | `{screenshot: ScreenshotInfo}` (async, after the image exists; the same object as `ActionReply.screenshot`, Contract A17) | capture |
| `pick-color` | – | `{color: {r, g, b: f64 (0–1, sRGB), hex: "#rrggbb"} \| null, output, x, y}` (async; `null` when cancelled with Esc) | capture |
| `pick-window` | – | `{window: Window \| null}` (async; crosshair, click picks, Esc → null) | read |

### 8.4 Runtime binds

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `register-bind` | `chord`, *`description`*, *`on`: "press" \| "release" \| "both" = "press"* | `{bind: Bind}` | binds |
| `unregister-bind` | `id` | `{}` | binds |

---

## 9. Actions

### 9.1 One syntax for binds and the IPC (I7)

An action is written the same way in `[binds]` (TOML) and on the socket (JSON):

| Form | Meaning | TOML | JSON |
|------|---------|------|------|
| a string | the action with every field at its default | `"Super+Q" = "close-window"` | `"close-window"` |
| a one-key table whose value is a table | the action with those fields | `{ focus-window = { app_id = "firefox" } }` | `{"focus-window":{"app_id":"firefox"}}` |
| a one-key table whose value is not a table | the value of the action's **primary field**, the rest at defaults | `{ focus-workspace = 3 }` | `{"focus-workspace":3}` |

A table with more than one key, an unknown action name, an unknown field, a scalar for an action without a primary field,
or a missing required field is an error (in the config: with line and column, as today; on the socket:
`invalid-params`). `{ spawn = "kitty", bogus = 1 }` stays an error, as the config test expects.

Implementation (`ipc/src/action.rs`): `Action` is a derived, externally tagged enum of struct variants with
`#[serde(rename_all = "kebab-case", deny_unknown_fields)]` used for serialisation (always the canonical
`{"name":{fields}}` form, `None` fields omitted). Its `Deserialize` is hand-written: it deserialises the input from any
format into a `serde_json::Value`, normalises the three forms above to `{"name": {…}}` using
`Action::primary_field(name) -> Option<&'static str>`, and then deserialises that value with the derived impl of a private
`ActionRepr` twin. Serde's own errors are kept as the message. Because the normalisation goes through
`serde_json::Value`, the TOML config gets exactly the same rules; toml's `Deserializer` still reports the span of the
whole action value.

**Contract A2.** A `[binds]` value may add the bind flags `repeat`, `when-locked` and `when-inhibited` as extra keys of
the same table (`{ spawn = "…", when-locked = true }`); `skarn_ipc::bind::BindValue` strips them before the rest is
parsed as an `Action` by the rules above, and the IPC never accepts them. **Contract A1.** The synthetic-input actions
(`pointer-*`, `key`, `send-keys`, `type`, `release-input`) are IPC only: `Action::bindable()` is false for them and a
bind using one is a config error with its line and column.

`crate::config::Action` becomes `pub use skarn_ipc::action::Action;` and `crate::config::{NamedAction, SpawnAction,
VtAction, ToggleHdrAction}` disappear; `Command` moves to `skarn_ipc::action::Command` unchanged (untagged
`Shell(String) | Argv(Vec<String>)`). `Action::EXIT` stays as `Action::Exit {}`. The existing tests of
`src/config/mod.rs` must pass with only type-path changes.

### 9.2 Argument types

```rust
/// "on" | "off" | "toggle" (also true/false).
pub enum Toggle { On, Off, Toggle }
pub enum Direction { Left, Right, Up, Down }
/// "DP-1" | "focused" | "*" (all; only where stated) | "left" | "right" | "up" | "down" | "next" | "previous".
/// Contract (00 §1.4): in `toggle-hdr`, "*" keeps today's meaning, the output under the pointer, not all outputs.
pub enum OutputRef { Name(String), Focused, All, Direction(Direction), Next, Previous }
/// A workspace, in the selector grammar of Hyprland ([PRIOR] §3.1) the user knows. WS resolves it (01 §3.4).
/// Contract A3: this is the one grammar; there is no "id:K" (the IPC's workspace ids are these references, A4).
///   3, "3"          numbered workspace 3 (created when focused or moved to)
///   "name:web"      the numbered workspace named "web"
///   "special"       the special workspace called "special"
///   "special:magic" the special workspace "magic"
///   "+1", "-2"      next/previous existing numbered workspace on the output (wrapping)
///   "r+1", "r-1"    next/previous number on the output, existing or not
///   "e+1", "e-1"    next/previous existing numbered workspace on any output
///   "previous"      the output's previously active workspace
///   "empty"         the lowest-numbered empty numbered workspace
pub enum WorkspaceRef { Number(u32), Name(String), Special(String), Relative { delta: i32, scope: RelScope },
                        Previous, Empty }
/// A length: 800 (logical px), "+50" / "-50" (relative), "50%" (of the output's work area).
pub enum Dimension { Absolute(i32), Relative(i32), Percent(f64) }
/// "kill" | "term" | "int" | "hup" | "quit" | "stop" | "cont" | "usr1" | "usr2"
pub enum Signal { … }
/// "press" | "release" | "tap" (press then release)
pub enum KeyState { Press, Release, Tap }
/// "press" | "release" | "click"
pub enum ButtonState { Press, Release, Click }
/// "left" (BTN_LEFT 0x110) | "right" | "middle" | "back" (0x113) | "forward" (0x114) | an evdev code number
pub enum Button { Left, Right, Middle, Back, Forward, Code(u32) }
/// "wheel" | "finger" | "continuous"
pub enum ScrollSource { Wheel, Finger, Continuous }
/// "next" | "prev" | an index | a layout name (short "se" or full "Swedish")
pub enum LayoutRef { Next, Prev, Index(u32), Name(String) }
/// One chord ("ctrl+shift+t") or several in order.
pub enum KeySeq { One(String), Many(Vec<String>) }
```

String forms are parsed by each type's `FromStr`, which the CLI reuses; every parser has unit tests with the table
above as data.

### 9.3 Catalogue

> **Contract (A1, A5, A6, A10, A17, A20).** The canonical catalogue is 00 §1.4. Changes against the tables below:
> `pin-window` and `focus-workspace-previous` are removed (`{ focus-workspace = "previous" }` does the latter);
> `move-window-to-workspace` and `move-window-to-output` default to `follow = true`; `focus-workspace` follows
> `[workspaces] on_other_output` (default swap); a window on a hidden workspace is shown on the focused output
> (WM's `activate_window`); renaming a special workspace is `wrong-workspace-kind`; `set-output-power` is WM.14's
> (01 §11); the synthetic-input actions are IPC only; `screenshot` takes A17's fields; new: `inhibit-idle` and
> `toggle-shortcuts-inhibit`.

"Id" means `id: WindowId` (optional; omitted = the window holding the keyboard focus, or the parent of a focused popup;
when a layer surface, a dialog or nothing holds the keyboard → `no-focused-window`). Primary fields are **bold**.
Replies are `ActionReply` fields (§9.8). All actions also exist as bind actions unless marked "IPC only".

**Session and processes**

| Action | Fields | Class | Effect and errors | Reply |
|--------|--------|-------|-------------------|-------|
| `exit` | – | session | ends Skarn (as the bind does today, `src/input.rs:291-296`); the reply is flushed in the shutdown flush | `{}` |
| `vt` | **`vt`**: i32 | session | switches the virtual terminal (`src/input.rs:360-365`) | `{}` |
| `reload-config` | – | exec | `Skarn::reload_config` (`src/config/mod.rs:1165`), which returns its result; parse error → `config-error` (old config stays) | `{config}` |
| `spawn` | **`command`**: string \| [string], *`cwd`*: absolute path, *`env`*: {name: value} | exec | `spawn_command` with `child_env` plus `env` (names non-empty, no `=`/NUL); missing program → `io-error` | `{pid}` |
| `emit-event` | **`name`**: 1–64 bytes `[a-z0-9._-]`, *`data`*: any JSON ≤ 16 KiB | window | a `custom` event to subscribers of topic `custom` (§10) | `{}` |

**Windows**

| Action | Fields | Class | Effect and errors | Reply |
|--------|--------|-------|-------------------|-------|
| `focus-window` | **`id`**, *`app_id`* (exact), *`title`* (case-insensitive substring), *`raise`* = true, *`warp_pointer`* = false | window | at least one selector (`invalid-params` otherwise); several matches → highest `focus_seq`, then highest `created_seq`. Minimized → restored; on a hidden workspace → shown on the focused output (WM's `activate_window`, 01 §3.12; Contract A6); then `focus_window` (`src/state.rs:661`, raises the family) or, with `raise = false`, keyboard focus and activation only (`activate_window_no_raise`). `warp_pointer` moves the pointer to the centre of `geometry`. | `{window}` |
| `focus-window-direction` | **`direction`** | window | among the visible windows of the focused output's active workspace other than the active one: from the centre `c` of the active window (the pointer when there is none), keep windows whose centre `d` has `(d−c)·u > 0` for the direction's unit vector `u`, score `|(d−c)·u| + 2·|(d−c)×u|`, lowest wins, ties → higher `stack`. None → `no-such-window` | `{window}` |
| `focus-window-previous` | – | window | the alive window with the highest `focus_seq` other than the active one (Alt-Tab toggle) | `{window}` |
| `cycle-window` | – | window | unchanged (`src/shell.rs:1003`) | `{window}` |
| `close-window` | **`id`** | window | `window::send_close` (`src/window.rs:228`) | `{window}` |
| `kill-window` | **`id`**, *`signal`* = "kill" | window | Wayland: `pidfd_send_signal` on the pidfd kept in `ClientState` (§12.6) → `no-pid` without one; X11: the XRes pid through skarn-x11, else `XKillClient` for `kill`, else `no-pid` (async for X11) | `{window, pid}` |
| `move-window` | **`id`**, `x`, `y`: i32, *`relative`* = false | window | moves the client area's top-left to (x, y) (or by it); a maximized window is unmaximized first; fullscreen → `unsupported`; minimized/hidden → the location it returns to. A window left on no output is recentred by the next `fixup_window_positions` (`src/shell.rs:1112`). | `{window}` |
| `resize-window` | **`id`**, `width`, `height`: Dimension | window | new client size clamped to the size limits (`window::size_limits`, `src/window.rs:240`), top-left kept, unmaximizes; fullscreen → `unsupported` | `{window}` |
| `set-window-geometry` | **`id`**, `x`, `y`, `width`, `height`: i32 | window | move and resize in one configure | `{window}` |
| `centre-window` (alias `center-window`) | **`id`** | window | centred in its output's work area (`Skarn::centre_window`, `src/shell.rs:624-636`, which places new windows) | `{window}` |
| `maximize-window` | **`state`** = toggle, *`id`* | window | `maximize_window` / `unmaximize_window` (`src/shell.rs:852`, `:866`) | `{window}` |
| `toggle-maximize` | – | window | unchanged | `{window}` |
| `fullscreen-window` | **`state`** = toggle, *`id`*, *`output`* | window | `fullscreen_window_request` (`src/shell.rs:881`) on `output` (default: its own) | `{window, output}` |
| `toggle-fullscreen` | – | window | unchanged | `{window}` |
| `minimize-window` | **`state`** = on, *`id`* | window | on: `minimize_window` (`src/shell.rs:931`); off: `restore_window` (`:969`) | `{window}` |
| `restore-window` | **`id`** | window | with `id`: restore it; without: the most recently minimized (unchanged, `src/shell.rs:995`) | `{window}` |
| `raise-window` | **`id`** | window | top of the stack without focusing (`Space::raise_element(w, false)`, X11 restack) | `{window}` |
| `lower-window` | **`id`** | window | bottom of the stack: every other window of its outputs is raised in its current order (Smithay's `Space` has no lower), then X11 restack | `{window}` |
| `set-window-urgent` | **`state`** = on, *`id`* | window | `window::set_urgent` (WM.2, Contract A12) | `{window}` |
| `tag-window` | **`tag`**, *`state`* = toggle, *`id`* | window | adds/removes a tag (≤ 64 bytes, ≤ 32 per window) | `{window}` |
| `move-window-to-workspace` | **`workspace`**, *`id`*, *`follow`* = true | window | WS `move_window_to_workspace` (the arm is WM.4's); `follow` also focuses the workspace and the window | `{window, workspace}` |
| `move-window-to-output` | **`output`**, *`id`*, *`follow`* = true | window | to that output's active workspace (WS, WM.4's arm) | `{window, output}` |

**Workspaces** (all through WS, §25.1; `unsupported` with `data.feature = "workspaces"` until WS lands)

| Action | Fields | Class | Effect | Reply |
|--------|--------|-------|--------|-------|
| `focus-workspace` | **`workspace`**, *`output`* | window | shows it on `output` (default: the focused output). A workspace shown on another output is handled per `[workspaces] on_other_output`: by default the two outputs swap their workspaces (01 §3.8, Contract A5). `"previous"` is the output's previously active workspace. | `{workspace, output}` |
| `toggle-special-workspace` | **`name`** = "special", *`output`* | window | shows/hides a special workspace over the output | `{workspace, output}` |
| `move-workspace-to-output` | **`output`**, *`workspace`* (default: focused) | window | | `{workspace, output}` |
| `rename-workspace` | **`name`**: string \| null, *`workspace`* | window | null or `""` clears; special workspaces → `wrong-workspace-kind` | `{workspace}` |

**Outputs and keyboard**

| Action | Fields | Class | Effect and errors | Reply |
|--------|--------|-------|-------------------|-------|
| `focus-output` | **`output`**, *`warp_pointer`* = true | output | makes it the focused output (WS current output), focuses its active workspace's active window (or none), moves the pointer to its centre | `{output}` |
| `set-output-power` | **`state`**, *`output`* = "*" | output | DPMS (01 §11, WM.14's arm; Contract A7); `"*"` = every output; `"toggle"` = all on if any is off, else all off | `{outputs}` |
| `inhibit-idle` | **`state`** = toggle, *`reason`* | output | holds or releases this connection's idle inhibitor (01 §10, WM.15's arm; Contract A20); released when the connection closes; binds share one | `{}` |
| `configure-output` | `output`, *`mode`*, *`scale`*, *`transform`*, *`position`*, *`enabled`*, *`vrr`*, *`hdr`*, *`sdr_white`*, *`reset`* = false | output | a runtime override over `[outputs]` using the config's own spellings and validation (I31), applied through `apply_output_config`; `reset` drops it; bad value → `invalid-params`; KMS failure → `io-error` | `{output}` |
| `toggle-hdr` | **`output`**: OutputRef; `"*"` = the output under the pointer (Contract, 00 §1.4) | output | unchanged (`src/backend/apply.rs:263`) | `{output}` |
| `switch-keyboard-layout` | **`layout`** | window | sets the xkb group (`KeyboardHandle::with_xkb_state` → `set_layout`); unknown name/index → `invalid-params` | `{layout}` |
| `toggle-shortcuts-inhibit` | – | window | toggles the focused surface's keyboard-shortcuts inhibitor (01 §14, WM.16's arm) | `{}` |

**Synthetic input** (§13; the gate may answer `input-blocked`, buckets `rate-limited`; **IPC only**, Contract A1)

| Action | Fields | Class | Effect | Reply |
|--------|--------|-------|--------|-------|
| `pointer-move` | `x`, `y`: f64 | input | absolute warp (global logical, clamped to the outputs); a pointer lock → `pointer-locked` | `{}` |
| `pointer-move-relative` | `dx`, `dy`: f64 | input | relative motion (relative-pointer events included) | `{}` |
| `pointer-button` | **`button`** = left, *`state`* = click | input | through the seat like a physical button (focus-on-click included) | `{}` |
| `pointer-scroll` | *`dx`*, *`dy`* = 0, *`discrete`* = true, *`source`* = wheel | input | discrete: `dy` notches (1.0 = one notch down = 15 logical px and v120 120, as `src/input.rs:698-705` maps libinput); otherwise logical px | `{}` |
| `key` | **`key`** (chord or keysym name) or `code` (evdev), *`state`* = tap, *`binds`* = false | input | through the seat with the current keymap (§13.4); `binds: true` lets the key filter match `[binds]` and shortcuts (I22); not in the keymap → `unmapped-key` | `{}` |
| `send-keys` | **`keys`**: KeySeq, *`window`*, *`delay_ms`* | input | typist, own keymap, to the focused surface or to `window` (§13.6); async | `{}` |
| `type` | **`text`** ≤ 4096 bytes, *`window`*, *`delay_ms`* | input | typist (§13.6); async | `{}` |
| `release-input` | – | input | releases everything this connection holds | `{}` |

**Capture**

| Action | Fields | Class | Effect | Reply |
|--------|--------|-------|--------|-------|
| `screenshot` | **`target`** = "interactive", *`edit`*, *`cursor`*, *`freeze`*, *`save`*, *`clipboard`*, *`notify`* (booleans overriding `[screenshot]`; §15, Contract A17) | capture | SHOT's tool (SHOT.4's arm, which calls `screenshot_action` with the peer as requester and a reply, Contract A17), behaving as a bind for its deliveries; the method `screenshot` has explicit delivery | `{screenshot}`, when delivered (the arm answers `Pending`); a bind gets none |
| `stop-sharing` | – | capture | unchanged (`CaptureState::stop_all`) | `{stopped}` |
| `stop-capture` | **`session`**: u64 | capture | stops one session (`CaptureState::stop_session`, new, §19.5) | `{stopped}` |

### 9.4 Class per action

`Action::class(&self) -> Class` is an exhaustive `match` in `ipc/src/action.rs` giving the "Class" column above; a
test asserts it for every variant. A bind runs with `ClassSet::ALL` (binds are the user's own config).

### 9.5 Execution in Skarn

```rust
// src/ipc/actions.rs (the old Skarn::run_action of src/input.rs:289-334 moves here)
pub struct ActionContext {
    pub origin: ActionOrigin,
    /// What the action may use; ALL for binds.
    pub allowed: ClassSet,
}
pub enum ActionOrigin {
    /// A [binds] entry (its chord), pressed on a physical keyboard.
    Bind(Chord),
    /// An IPC request.
    Ipc { conn: ConnId, peer: Peer },
    /// A [binds] entry triggered by an IPC `key` with `binds: true` (runs with that connection's classes).
    SyntheticBind { conn: ConnId, chord: Chord },
}
pub enum ActionStart {
    Done(Result<ActionReply, IpcError>),
    /// Completes later through `IpcState::complete(job, result)`; binds ignore it. The job comes from
    /// `IpcState::new_job(conn) -> JobId` (IPC.3); an async arm (the typist, X11 `kill-window`, SHOT.4's
    /// `screenshot`, Contract A17) allocates it and completes it from its callback.
    Pending(JobId),
}
impl Skarn {
    pub fn run_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart;
}
pub struct IpcError { pub code: ErrorCode, pub message: String, pub data: Option<serde_json::Value> }
```

**Contract A22.** The `match` is exhaustive over `Action`; a variant whose package has not landed answers `unsupported`
with `data.feature`, and the package owning its semantics (00 §1.4: WM.4, WM.14, WM.15, WM.16, SHOT.4, or this area's)
replaces that one arm.

`KeyAction::Bind(action)` in `on_keyboard_key` calls `run_action(&action, &ActionContext { origin: Bind(chord),
allowed: ClassSet::ALL })` and logs an `Err` at `debug!` (a bind on nothing focused is normal). The class check happens
in `run_action`, so every path (IPC, batch, synthetic binds) is covered by one check.

### 9.6 Which actions pass while a dialog is up

Unchanged for key binds (`passes_modal`, `src/input.rs:143-151`: `exit`, `vt`, `stop-sharing`). IPC actions are not key
presses: while one of Skarn's dialogs is up, `window`-class actions that would change the keyboard focus
(`focus-*`, `move-window-to-workspace` with `follow`, workspace actions) are queued by the modal manager's existing
deferred-focus rule (`src/ui/grab.rs:1-13`: "a focus change asked for while they hold the keyboard … is applied when the
last dialog closes") and reply at once; synthetic input is refused (`input-blocked`, §13.2). Nothing an IPC client
sends can click, type into or dismiss Skarn's dialogs.

### 9.7 Batches

`batch` checks every action's class first (one `permission-denied` fails the whole batch before anything runs), then
runs them in order in the same dispatch; `stop_on_error = true` stops at the first error (later entries get no result;
`results` is shorter). Async actions (`kill-window` on X11, `send-keys`, `type`, `screenshot`) → `not-batchable` for the
whole batch. Events of the batch's effects follow its reply (§4.7).

### 9.8 `ActionReply`

```rust
/// `None` fields are omitted on the wire.
#[derive(Default, …)]
pub struct ActionReply {
    pub window: Option<WindowId>,
    pub workspace: Option<WorkspaceId>,
    pub output: Option<OutputName>,
    pub outputs: Option<Vec<OutputName>>,
    pub pid: Option<u32>,
    pub layout: Option<u32>,
    pub config: Option<ConfigInfo>,
    pub stopped: Option<u32>,
    pub screenshot: Option<ScreenshotInfo>,
}
```

---

## 10. The event stream

### 10.1 Topics

| Topic | Snapshot sends | Deltas | Class | In the default set |
|-------|----------------|--------|-------|--------------------|
| `windows` | `windows-snapshot {windows}` (created order) | `window-opened {window}`, `window-changed {window, changed}`, `window-closed {id}`, `window-icon-changed {id, icon}` | read | yes |
| `workspaces` | `workspaces-snapshot {workspaces}` | `workspace-created {workspace}`, `workspace-changed {workspace, changed}`, `workspace-removed {id}` | read | yes |
| `outputs` | `outputs-snapshot {outputs}` | `output-added {output}`, `output-changed {output, changed}`, `output-removed {name}` | read | yes |
| `focus` | `focus-changed {focus}` | `focus-changed {focus}` | read | yes |
| `keyboard` | `keyboard-changed {keyboard}` | `keyboard-changed {keyboard}` | read | yes |
| `layers` | `layers-snapshot {layers}` | `layer-added {layer}`, `layer-changed {layer, changed}`, `layer-removed {id}` | read | yes |
| `binds` | `binds-snapshot {binds}` | `bind-added {bind}`, `bind-removed {id}`, `bind-triggered {id, state}` (notification: config binds and portal shortcuts pressed on a physical keyboard or by an IPC `key` with `binds: true`) | read | yes |
| `config` | `config-changed {config}` | `config-changed {config}` | read | yes |
| `capture` | `capture-changed {sessions}` | `capture-changed {sessions}` (the whole, small list), `screenshot-taken {screenshot}` (notification) | read | yes |
| `session` | `session-changed {session}` | `session-changed {session}` | read | yes |
| `input` | `input-devices-changed {devices}` | `input-devices-changed {devices}` | read | yes |
| `cursor` | `cursor-changed {cursor}` | `cursor-changed {cursor}`, at most one per 16 ms | **cursor** | no (opt-in) |
| `custom` | – | `custom {name, data, from}` (notification) | read | no (opt-in) |

Always sent on a subscribed connection, whatever its topics: `done`, `events-lost`, `unsubscribed`, `shutdown`.
Always sent to the owner of a runtime bind, subscribed or not: `bind-triggered` and `bind-revoked` for its own binds
(§16).

```rust
// ipc/src/event.rs
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Event {
    WindowsSnapshot { windows: Vec<Window> },
    WindowOpened { window: Window },
    WindowChanged { window: Window, changed: Vec<String> },
    WindowClosed { id: WindowId },
    WindowIconChanged { id: WindowId, icon: WindowIcon },
    WorkspacesSnapshot { workspaces: Vec<Workspace> },
    WorkspaceCreated { workspace: Workspace },
    WorkspaceChanged { workspace: Workspace, changed: Vec<String> },
    WorkspaceRemoved { id: WorkspaceId },
    OutputsSnapshot { outputs: Vec<Output> },
    OutputAdded { output: Output },
    OutputChanged { output: Output, changed: Vec<String> },
    OutputRemoved { name: OutputName },
    FocusChanged { focus: Focus },
    KeyboardChanged { keyboard: Keyboard },
    CursorChanged { cursor: Cursor },
    LayersSnapshot { layers: Vec<Layer> },
    LayerAdded { layer: Layer },
    LayerChanged { layer: Layer, changed: Vec<String> },
    LayerRemoved { id: LayerId },
    BindsSnapshot { binds: Vec<Bind> },
    BindAdded { bind: Bind },
    BindRemoved { id: BindId },
    BindTriggered { id: BindId, state: KeyState /* press | release */ },
    BindRevoked { id: BindId, reason: String },
    ConfigChanged { config: ConfigInfo },
    CaptureChanged { sessions: Vec<CaptureSession> },
    ScreenshotTaken { screenshot: ScreenshotInfo },
    SessionChanged { session: SessionState },
    InputDevicesChanged { devices: Vec<InputDevice> },
    Custom { name: String, data: serde_json::Value, from: Option<Peer> },
    /// Ends a snapshot (snapshot: true) or a batch of deltas.
    Done { seq: u64, snapshot: bool, time_ms: u64 },
    /// Notifications (not state) were dropped for this connection.
    EventsLost { count: u64 },
    Unsubscribed { topics: Vec<Topic>, reason: String },
    Shutdown { reason: String /* "exit" | "disabled" */ },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Topic { Windows, Workspaces, Outputs, Focus, Keyboard, Layers, Binds, Config, Capture, Session, Input,
                 Cursor, Custom }
```

### 10.2 Subscribing and the snapshot

`subscribe {topics?, snapshot = true}` adds topics to the connection (subscribing twice to a topic is a no-op for that
topic: no second snapshot). Its reply is `{"topics":[…all subscribed…],"seq":N}`. With `snapshot`, the reply is followed
by the snapshot events of the **newly added** topics in the order of §10.3 and one `done {seq: N, snapshot: true}`.

**Atomicity.** The snapshot is serialised from the publisher's model as of the end of the previous loop turn (seq
`N`), in one go, before anything else is written to that connection. Every reference in it resolves inside it
(`window.workspace` names a workspace in `workspaces-snapshot`, and so on, for the topics subscribed). Changes made in
the current turn arrive afterwards as deltas with `seq > N`. A client that (re)connects always ends up in sync: it
replaces its whole state with the snapshot and applies deltas ([QS] §2.12; the Quickshell `Socket` does not reconnect by
itself, so the port restarts a `skarn msg event-stream` process instead, §17.7).

`unsubscribe {topics?}` removes topics; pending entries of those topics are dropped.

### 10.3 Batches and their order

At the end of every loop turn in which something changed, the publisher produces one batch with sequence number
`seq + 1`. Within a batch, events are written in this order, so that at `done` every reference resolves:

1. `output-added`, `output-changed`
2. `workspace-created`, `workspace-changed`
3. `window-opened`, `window-changed`, `window-icon-changed`
4. `layer-added`, `layer-changed`, `bind-added`
5. `focus-changed`, `keyboard-changed`, `cursor-changed`, `config-changed`, `capture-changed`, `session-changed`,
   `input-devices-changed`
6. `window-closed`, `layer-removed`, `bind-removed`, `workspace-removed`, `output-removed`
7. notifications (`bind-triggered`, `screenshot-taken`, `custom`) in the order they happened
8. `done {seq, snapshot: false, time_ms}`

A connection subscribed to some topics gets the events of those topics only, then `done` (only if it got at least one
event of the batch).

`changed` lists the names of the top-level fields whose value differs from the version this connection received last
(for example `["title"]`, `["geometry","frame"]`, `["focused","focus_seq","last_focused_ms"]`, `["icon"]`). An icon
change produces `window-changed` with `"icon"` in `changed` **and** `window-icon-changed` (the dedicated event for icon
caches, which then fetch a new PNG with `window-icon`).

### 10.4 How deltas are computed

* `IpcState::publisher` keeps the last published `Model` (maps by id of every object type plus the singletons).
* Event sites do not build objects; they mark what may have changed (§19.3): `ipc.touch_window(&window)`,
  `ipc.touch_windows()`, `ipc.touch(Topic::…)`. Marks are cheap (a flag or a set insert) and are recorded even without
  subscribers only where bookkeeping needs them (focus history, creation order).
* `Skarn::ipc_refresh()` (once per loop turn, after `capture_refresh`, `src/backend/mod.rs:283`) returns at once when no
  connection is subscribed. Otherwise it rebuilds only the marked objects (and every window when `touch_windows` was
  called), compares each with the published version (`PartialEq`), computes `changed` with a per-type
  `fn changed_fields(old, new) -> Vec<&'static str>` (a test checks that it names every field, by comparing with a
  `serde_json::Value` diff of random objects), updates the model and fans the batch out.
* **Geometry throttle.** A change of only `geometry`, `frame` and `stack` of a window is published at most every 50 ms
  per window while an interactive move or resize runs; the last one is published when the grab ends. A deferred change
  arms a calloop timer so it is not lost when nothing else happens.
* **Cursor topic.** Only built when a connection subscribes to `cursor`; at most one `cursor-changed` per 16 ms (a 1000 Hz
  mouse would otherwise produce 1000 events a second).
* **Budget.** With 100 windows and nothing changed, `ipc_refresh` takes ≤ 20 µs and allocates nothing; a title change
  costs one window build and one serialisation per subscriber (benchmark test, `#[ignore]`d, in S1.IPC.5).

### 10.5 Back-pressure and coalescing (I10)

Every connection has an output queue of serialised lines and a byte count of what is not yet written.

* **Normal mode** (unwritten < `EVENT_SOFT_LIMIT` 256 KiB): each batch is serialised into the queue at once.
* **Pending mode** (unwritten ≥ 256 KiB): state deltas are merged into `pending: BTreeMap<(Topic, Key), Pending>` instead
  of being serialised:

  | Pending entry | New delta | Result |
  |---------------|-----------|--------|
  | none | opened/added/created | `Upsert { new: true, changed: all }` |
  | none | changed(fields) | `Upsert { new: false, changed: fields }` |
  | none | closed/removed | `Remove` |
  | `Upsert { new, changed }` | changed(fields) | `Upsert { new, changed ∪ fields }` |
  | `Upsert { new: true, .. }` | closed/removed | entry deleted (the client never saw the object) |
  | `Upsert { new: false, .. }` | closed/removed | `Remove` |
  | `Remove` | opened/added/created (an output or workspace that came back) | `Upsert { new: true, changed: all }` |

  Singleton topics keep one "dirty" flag. Notifications go into a FIFO of `TRANSIENT_FIFO` (256) entries; overflow drops
  the oldest and counts them. Object values are **not** stored in `pending`: when the queue drains below
  `EVENT_LOW_WATER` (64 KiB), the pending entries are serialised from the publisher's current model in the order of
  §10.3, then the FIFO, then `events-lost {count}` if anything was dropped, then `done {seq: current}`, and the
  connection is back in normal mode.
* **Replies meanwhile.** Replies are never coalesced; they keep going into the queue in pending mode. A `sync` reply
  on a connection in pending mode is held until the pending set has been flushed (§4.7 item 4). A `subscribe` on a
  connection in pending mode first flushes the pending set into the queue (ignoring the soft limit once), then writes
  the new snapshot, so references between old and new topics resolve at the snapshot's `done`.
* **Correctness.** The client may miss intermediate states of an object but never the final state of any object,
  never a removal of an object it has seen, and never gets a removal of one it has not seen. Memory per connection is
  bounded by the size of the model plus the removals since the last flush (window ids are never reused).
* **Disconnection** only for: `STALL_TIMEOUT` (30 s with anything pending or queued and no byte written) and
  `REPLY_HARD_LIMIT` (16 MiB queued, which only replies can reach, since events stop being serialised at 256 KiB).
  The connection is closed without a message (it is not reading); `info!` names the peer.

### 10.6 Example

```text
→ {"id":1,"method":"subscribe","params":{"topics":["windows","workspaces","outputs","focus"]}}
← {"id":1,"ok":{"topics":["windows","workspaces","outputs","focus"],"seq":41}}
← {"event":"outputs-snapshot","outputs":[{"name":"DP-1",…,"active_workspace":"2"}]}
← {"event":"workspaces-snapshot","workspaces":[{"id":"1",…},{"id":"2",…,"focused":true}]}
← {"event":"windows-snapshot","windows":[{"id":"Qb3k…","title":"kitty",…,"workspace":"2"}]}
← {"event":"focus-changed","focus":{"window":"Qb3k…","output":"DP-1","workspace":"2","keyboard":"window","layer":null}}
← {"event":"done","seq":41,"snapshot":true,"time_ms":81234001}
← {"event":"window-changed","window":{…,"title":"vim"},"changed":["title"]}
← {"event":"done","seq":42,"snapshot":false,"time_ms":81234950}
```

---

## 11. Ids, races and batching

| Object | Id | Stability |
|--------|----|-----------|
| Window | ext-foreign-toplevel identifier (string) | From the moment it is listed (an xdg toplevel's first buffer; an X11 window's map request, `src/capture/toplevels.rs:5-16`) until it closes. Kept through minimize, workspace moves, output moves and title changes. An xdg toplevel that unmaps with a null buffer and maps again gets a **new** id (it left the toplevel list, `src/capture/toplevels.rs:8-10`). Different on every run, never reused within a run. Equal to what `grim -T`, `lswt` and the portal see. |
| Workspace | `"3"`, `"special:magic"` | Derived from its number or name; the same after a restart; a workspace that was destroyed and is created again has the same id. |
| Output | connector name | Stable while connected; the same name comes back when the connector is replugged. `make`/`model`/`serial` identify a monitor across connectors. |
| Layer surface | `u64` | Unique for the session. |
| Capture session | `u64` | Unique for the session. |
| Bind | `config:<chord>` / `client:<n>` / `portal:<app_id>:<id>` | A config bind keeps its id across reloads as long as its chord exists. |

**Races.** Every action that acts on an object takes its id, and an id that no longer exists is an error (`no-such-*`),
never "the next best object" (niri's lesson: focus-then-close may close the wrong window, [COMP] §8.7). An omitted id is
resolved when the action runs, and the reply says what it resolved to. A sequence that must not interleave with the
user or other clients goes into one `batch` (§9.7). `sync` is the barrier for "everything up to here has been reported".

---

## 12. Security

### 12.1 Model

* **Trusted:** unsandboxed processes of the same user. They can already edit `config.toml` (binds that spawn anything),
  capture the screen under `[capture] clients = "unsandboxed"`, bind virtual devices on every other compositor, and
  ptrace their siblings ([CONS] §3.3 item 1; Skarn's capture policy says the same, `src/capture/policy.rs:20-24`).
  The IPC gives them the same power, split into classes the user can switch off.
* **Untrusted:** sandboxed applications (Flatpak, Snap) — refused (I17) — and every Wayland client talking to Skarn's
  own dialogs (§9.6, §13.2).
* **Never allowed to anyone over the IPC:** driving Skarn's consent dialogs (picker, shortcuts dialog, colour picker,
  SHOT's region tool); typing into a locked session; a stream of raw key or pointer events (no keylogger: there is no
  input-event topic; `bind-triggered` covers only chords that are binds, [CONS] §3.3 item 3); screenshots bypassing
  `[capture] clients` (§12.5).

### 12.2 Admission (`src/ipc/admission.rs`)

On `accept` (main thread; all calls non-blocking):

1. `getsockopt(SO_PEERCRED)` (`rustix::net::sockopt::socket_peercred`, as `peer_pid` does, `src/client.rs:155-160`):
   uid ≠ `geteuid()` → close silently (`warn!` once per uid).
2. `getsockopt(SOL_SOCKET, SO_PEERPIDFD = 77)` through `libc::getsockopt` (rustix 1.1.4 has no wrapper,
   [CONS] §3.2); `ENOPROTOOPT` (kernel < 6.5) → no pidfd, the pid from step 1 is used (`debug!` once).
3. `readlink("/proc/<pid>/ns/mnt")` and compare with `readlink("/proc/self/ns/mnt")` read once at start. Procfs magic
   links never enter the peer's file systems, so this cannot hang. Then, with a pidfd, `pidfd_send_signal(pidfd, 0)`
   must succeed (the pid was not reused while we looked).
   * same mount namespace → **host**: read `/proc/<pid>/comm` (the program name) and admit at once;
   * different namespace (bubblewrap, a systemd unit with a private mount namespace, a toolbox container) → step 4;
   * `/proc/<pid>` gone or the pidfd dead → close.
4. **Slow path** on the admission worker thread `skarn-ipc-admit` (spawned on first use, up to 4 threads; the
   connection waits in state `Admitting`, its input buffered up to `MAX_LINE`):
   `identify_sandbox(proc_root = "/proc", pid, pidfd) -> PeerKind`:
   * `openat(/proc/<pid>, "root/.flatpak-info", O_RDONLY | O_CLOEXEC)`: success → **Flatpak**; the app id is `name=` of
     `[Application]` and the instance `instance-id=` of `[Instance]` (xdg-desktop-portal's method,
     `xdp-app-info-flatpak.c:626-681`, [CONS] §3.2). `ENOENT` → next check. `EACCES` → not Flatpak (a FUSE root), next
     check. Any other error → **Unknown**.
   * `/proc/<pid>/cgroup` contains `/snap.` → **Snap** (app name between `snap.` and the next `.`).
   * otherwise → **host** (a private mount namespace without a sandbox marker).
   * the pidfd check of step 3 again after reading.
   The main thread gives the worker 1 s (a calloop timer); on timeout the connection is refused as Unknown (fail
   closed) and the late answer is dropped. With 4 workers stuck, new slow-path connections are refused at once
   (`warn!` once).
5. **Decision.** Host → admitted with `[ipc] allow`. Flatpak/Snap whose app id is in `[ipc] sandboxed_read` → admitted
   with `{read} ∩ allow`. Any other sandboxed or Unknown peer → one line
   `{"id":null,"error":{"code":"sandboxed","message":"sandboxed applications cannot use Skarn's IPC"}}`, then close;
   `info!` with pid, program and app id.

```rust
pub enum PeerKind {
    Host,
    Flatpak { app_id: Option<String>, instance: Option<String> },
    Snap { name: Option<String> },
    /// Could not tell; treated as sandboxed.
    Unknown { reason: String },
}
pub struct PeerInfo {
    pub pid: Option<u32>,
    pub pidfd: Option<OwnedFd>,
    pub program: Option<String>,
    pub kind: PeerKind,
    pub allowed: ClassSet,
}
/// Main thread: steps 1-3.
pub fn identify_fast(stream: &UnixStream, own_mnt_ns: &str, proc_root: &Path) -> Fast;
pub enum Fast { Admit(PeerInfo), Refuse(String), SlowPath { pid: i32, pidfd: Option<OwnedFd> } }
/// Worker: step 4. `proc_root` is "/proc" except in tests (a fixture tree).
pub fn identify_sandbox(proc_root: &Path, pid: i32, pidfd: Option<BorrowedFd<'_>>) -> PeerKind;
```

Notes. `SO_PEERCRED` describes the process that called `connect`; a socket handed to another process keeps that
identity (inherent to Unix sockets). Flatpak does not expose `$XDG_RUNTIME_DIR/skarn/` to applications unless the user
grants `--filesystem=xdg-run/skarn` ([CONS] §3.2); `docs/IPC.md` tells users never to grant it. The admission check is
the second line of defence.

### 12.3 Classes

| Class | Methods and actions | Why separate |
|-------|---------------------|--------------|
| `read` | every query of §8.2 except `cursor` (so `window-icon` and `config-get` too); `subscribe` to every topic but `cursor`; `pick-window` | same exposure as ext-foreign-toplevel-list, which regular clients have |
| `cursor` | `cursor`, topic `cursor` | where the user is looking and what is under the pointer, continuously |
| `window` | window, workspace, keyboard-layout actions; `emit-event` | rearranging the desktop |
| `output` | `focus-output`, `set-output-power`, `configure-output`, `toggle-hdr` | modesets, blanking screens |
| `input` | `pointer-*`, `key`, `send-keys`, `type`, `release-input` | driving other applications' UI |
| `capture` | `screenshot`, `pick-color`, `stop-sharing`, `stop-capture` | pixels of other applications |
| `binds` | `register-bind`, `unregister-bind` | observing chords |
| `exec` | `spawn`, `reload-config` | running programs |
| `session` | `exit`, `vt` | ending or leaving the session |

Hardening profile (documented in `config.example.toml`): `allow = ["read", "window", "cursor"]`.

### 12.4 Per-connection enforcement

`Request::class()` / `Action::class()` is checked against the connection's `allowed` before anything runs
(`permission-denied`, `data.class`). Topics are checked at `subscribe`. The check is in one place,
`IpcServer::authorize` for methods and `Skarn::run_action` for actions (§9.5), so binds triggered by synthetic keys
(I22) are covered too.

### 12.5 Capture policy

`screenshot` (non-interactive targets) and `pick-color` are allowed only when `may_capture(ClientClass::Regular,
self.capture.policy())` holds (`src/capture/policy.rs:96-103`), i.e. under `[capture] clients = "unsandboxed"`; otherwise
`capture-denied`. `target: "interactive"` is allowed under both policies (the user picks in Skarn's own UI). Rate:
one screenshot in flight per connection (`busy`), at most 2 per second per connection (`rate-limited`), 2 encodes at a
time globally (SHOT). A screenshot loop over the IPC would otherwise be a screencast that never shows the sharing
indicator ([PRIOR] §2.7).

### 12.6 Client credentials kept for the IPC

`ClientState` (`src/client.rs:87-101`) gains `pid: Option<u32>` and `pidfd: Option<OwnedFd>`, filled in `accept_client`
(`src/client.rs:173`) from `SO_PEERCRED`/`SO_PEERPIDFD` of the accepted stream (for the portal and dialog clients: the
child's pid from the supervisor, no pidfd). `kill-window` signals through the pidfd (`pidfd_send_signal`, never a bare
pid, so a reused pid cannot be hit); `Window.pid` and `program` come from here. X11 windows go through skarn-x11
(§14.5).

### 12.7 Audit log

Target `skarn::ipc::audit`; level `info` with `[ipc] audit = true`, else `debug`. Fields are structured (journald keeps
them):

| Event | Fields |
|-------|--------|
| connection admitted | `conn`, `pid`, `program`, `kind` (host/flatpak/snap), `app_id`, `allowed` |
| connection refused | `pid`, `program`, `kind`, `app_id`, `reason` |
| first use of a class on a connection | `conn`, `class`, `method` |
| every `exec`, `session`, `output`, `capture` action | `conn`, `action` (canonical JSON, `spawn` command included), `result` |
| synthetic input burst (first event after ≥ 1 s without one, per source) | `source`, `conn`/`client`, `kind` (pointer/key/type) |
| runtime bind registered/removed | `conn`, `chord` |
| closed for a limit | `conn`, `limit` |

### 12.8 Denial of service

Every limit is in §3.5 and §13.3. A stalled reader costs bounded memory and is closed after 30 s (§10.5); a client that
never completes a request line is bounded by `MAX_LINE`; a flood of connections by `MAX_CONNECTIONS`; a flood of
requests by the per-connection bucket; the admission worker by its deadline. Nothing a client does can make the main
thread wait.

---

## 13. Synthetic input

### 13.1 The core (`src/synthetic/mod.rs`)

Every producer of synthetic input registers a **source**; every event goes through the core, which is the only
policy point ([CONS] R3: "route all … through one internal synthetic device path").

```rust
pub type SyntheticId = u32;

pub enum SourceKind {
    /// An IPC connection (pointer-*, key, release-input).
    Ipc(ConnId),
    /// A zwp_virtual_keyboard_v1 object (wtype, fcitx5, wayvnc, lan-mouse).
    VirtualKeyboard(ObjectId),
    /// A zwlr_virtual_pointer_v1 object (wlrctl, wayvnc, lan-mouse).
    VirtualPointer(ObjectId),
    /// Skarn's own typist client (type, send-keys).
    Typist,
    // Eis(u64) — later phase (I26)
}

pub struct SyntheticInput {
    sources: HashMap<SyntheticId, Source>,
    next_id: SyntheticId,
    gate: Gate,                 // Open | Closed(GateReason)
    bounce_pending: bool,       // a keyboard-focus bounce is due (§13.7)
}
struct Source {
    kind: SourceKind,
    keys: Vec<Keycode>,         // keys it pressed through the seat and has not released
    buttons: Vec<u32>,          // pointer buttons likewise
    vk_held: bool,              // virtual keyboard: keys or modifiers held (delivered by Smithay, not the seat)
    bucket: Option<TokenBucket>,
    flood: FloodGuard,
    last_event: Option<Instant>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateReason { Locked, Dialog }
pub enum SynthError { Blocked(GateReason), RateLimited { retry_ms: u32 }, PointerLocked, NoSuchSource }

impl Skarn {
    pub fn synthetic_register(&mut self, kind: SourceKind) -> SyntheticId;
    /// Releases what the source holds (§13.2), then forgets it.
    pub fn synthetic_unregister(&mut self, id: SyntheticId);
    /// Why the gate is closed now, if it is: the session is locked (recorded from the hook `on_lock_changed`,
    /// Contract A11; WM.13's `Skarn::is_locked()`), or
    /// one of Skarn's dialogs is up (`Ui::is_modal()`, src/ui/mod.rs:781; SHOT's region tool is such a dialog).
    pub fn synthetic_gate(&self) -> Result<(), GateReason>;
    pub fn synthetic_key(&mut self, id: SyntheticId, keycode: Keycode, pressed: bool, binds: bool) -> Result<(), SynthError>;
    pub fn synthetic_motion(&mut self, id: SyntheticId, delta: Point<f64, Logical>) -> Result<(), SynthError>;
    pub fn synthetic_motion_absolute(&mut self, id: SyntheticId, to: Point<f64, Logical>) -> Result<(), SynthError>;
    pub fn synthetic_button(&mut self, id: SyntheticId, button: u32, pressed: bool) -> Result<(), SynthError>;
    pub fn synthetic_axis(&mut self, id: SyntheticId, frame: AxisFrame) -> Result<(), SynthError>;
    pub fn synthetic_release_all(&mut self, id: SyntheticId);
    /// Once per loop turn (from ipc_refresh) and from the lock and modal hooks: when the gate goes from open to
    /// closed, every source's keys and buttons are released and running typist jobs are cancelled; performs a
    /// pending focus bounce.
    pub fn synthetic_refresh(&mut self);
}
```

### 13.2 Rules

1. **The gate.** While `synthetic_gate()` is `Err`, every synthetic press, motion, scroll and typed key is refused:
   IPC → `input-blocked` (`data.reason`); virtual devices → dropped (logged once per burst); typist job → cancelled with
   `input-blocked`. A *release* of a key or button the source holds is always delivered, because the seat's own state
   (Smithay's pressed keys, the modifier state the physical keyboard shares) needs it; a release cannot type.
2. **Gate closing releases everything.** When the session locks or a dialog opens, the core releases every held key
   and button of every source first (a Ctrl held through the IPC must not reach the lock screen's password field), and
   bounces the keyboard focus for virtual keyboards holding keys (§13.7). `synthetic_refresh()` runs from the bodies
   of the hooks `on_lock_changed` and `on_modal_changed` (Contract A11), right after the lock or a dialog takes the seat.
3. **Release on disconnect.** An IPC connection that closes, a virtual keyboard or pointer that is destroyed (or whose
   client disconnects: wayland-server calls `destroyed` for every object), a typist job that is cancelled: everything
   it holds is released.
4. **Never into Skarn's dialogs.** The gate is closed whenever a dialog is up; and Skarn's dialogs read input only through
   their seat grabs (`src/ui/grab.rs`), which the seat pipeline gives synthetic events only while no dialog is up.
5. **No VT switching** by synthetic keys: the `XF86Switch_VT_n` keysyms of a synthetic key are forwarded like any key
   (to the focused client), never acted on.
6. **Binds.** An IPC `key` with `binds: false` (default) skips `[binds]`, runtime binds and portal shortcuts in the key
   filter; with `binds: true` it goes through them, and a `[binds]` action it triggers runs with the connection's
   classes (`ActionOrigin::SyntheticBind`). Virtual keyboards and the typist never pass through the key filter
   (Smithay's virtual keyboard delivers straight to the focused surface), so they never trigger binds.

### 13.3 Rates

| Source | Limit | Over the limit |
|--------|-------|----------------|
| IPC connection | token bucket 1000 events/s, burst 200 (a click is 2 events, a chord tap 2 × keys) | `rate-limited` with `retry_ms`; nothing of the request is delivered |
| virtual keyboard / pointer | none for bursts (wtype sends a whole string at once); flood guard: more than 20 000 events within one second | the client is killed (`DisplayHandle::backend_handle().kill_client`, `warn!`) |
| typist | paced by the typist itself (`delay_ms`, default 2 ms, 0–200) | – |

### 13.4 The seat pipeline (`src/input.rs` refactor)

> **Contract (A8, A9).** The refactor below, with `InputSource`, 04's `pointer_motion_to` and the keymap lookup of
> §13.5 (`src/synthetic/keymap.rs`), is its own package, **TEST.2**, early in the DAG; IPC.9 builds the core on it.
> The test control socket calls these functions with `InputSource::Physical`. "Activity" below is the hook
> `on_user_activity(kind)`, called for physical input and virtual devices, never for IPC input or the typist; WM.14
> and WM.15 fill its body.

The generic handlers `on_keyboard_key::<B>`, `on_pointer_motion::<B>`, `on_pointer_motion_absolute::<B>`,
`on_pointer_button::<B>`, `on_pointer_axis::<B>` (`src/input.rs:234-740`) become thin adapters over backend-independent
functions that take plain values and the source:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSource { Physical, Synthetic(SyntheticId) }

impl Skarn {
    pub(crate) fn keyboard_key(&mut self, keycode: Keycode, state: KeyState, time_msec: u32,
                               time: Option<Duration>, source: InputSource, binds: bool);
    pub(crate) fn pointer_motion_relative(&mut self, delta: Point<f64, Logical>, delta_unaccel: Point<f64, Logical>,
                                          time_usec: u64, source: InputSource);
    /// Err when a pointer lock holds the pointer (the absolute path returns early today, src/input.rs:455-459).
    pub(crate) fn pointer_motion_absolute(&mut self, location: Point<f64, Logical>, time_msec: u32,
                                          source: InputSource) -> Result<(), PointerLocked>;
    pub(crate) fn pointer_button(&mut self, button: u32, state: ButtonState, time_msec: u32, source: InputSource);
    pub(crate) fn pointer_axis(&mut self, frame: AxisFrame, source: InputSource);
}
```

`KeyFilter` (`src/input.rs:165`) gains `synthetic: bool` and `binds: bool`: for a synthetic key, VT keysyms are not
matched and `[binds]`/runtime binds/portal shortcuts only when `binds`. Physical events keep today's behaviour exactly
(the existing input and seat tests must pass unchanged). Synthetic events use `SERIAL_COUNTER` serials and
`clock.now()` times like physical ones. This refactor also gives the headless area (HL) its input verbs.

**Activity.** Physical input, virtual keyboards and virtual pointers count as user activity (the hook
`on_user_activity`, whose body feeds ext-idle-notify's `notify_activity`; remote-desktop users are users) and wake
outputs that are off (I30, `[idle] wake_on_*`). IPC input and the typist do neither: a script must not keep the session
awake or light the screens by accident.

### 13.5 IPC keys through the seat (`src/synthetic/keymap.rs`)

`key {key | code, state, binds}`:

* `code` is an evdev code (xkb keycode = code + 8), no modifiers added.
* `key` is a chord in the config's syntax (`"ctrl+shift+t"`, `"Super+1"`, `"XF86AudioRaiseVolume"`, `"Return"`;
  `parse_chord`, `src/config/mod.rs:549`). Its keysym is looked up in the seat's current keymap and active layout
  (`KeyboardHandle::with_xkb_state` → `XkbContext::xkb()`; the `xkb::Keymap` through Smithay's
  `unsafe fn Xkb::keymap`, used only inside the closure as its safety note requires, `smithay:input/keyboard/mod.rs:150-156`):
  every keycode and shift level is searched; level 0 needs no modifier, the others the modifiers
  `xkb_keymap_key_get_mods_for_level` reports (Shift, ISO_Level3_Shift). Not found → `unmapped-key` (the message suggests
  `send-keys`, which has its own keymap).
* Chord modifiers are pressed as keys: the first keycode whose level-0 keysym is `Shift_L`, `Control_L`, `Alt_L`,
  `Super_L`, `ISO_Level3_Shift` respectively (`unmapped-key` if the keymap has none).
* `tap`: modifiers down (Shift, Ctrl, Alt, Super, Level3), key down, key up, modifiers up in reverse order, all in one
  dispatch. `press`: modifiers and key down, held (tracked as the source's keys). `release`: key up, then the modifiers
  this source pressed for it.

```rust
pub struct KeyStroke { pub keycode: Keycode, pub mods: Vec<Keycode> }
pub fn resolve_chord(keymap: &xkb::Keymap, layout: u32, chord: &Chord) -> Result<KeyStroke, Unmapped>;
```

### 13.6 The typist (`src/synthetic/typist.rs`)

`type` and `send-keys` need characters the user's layout may not have (`€` on a US layout, emoji) and must not depend
on Caps Lock or the active group, so they use the wtype method: a generated keymap uploaded through
`zwp_virtual_keyboard_v1` ([CONS] §2.7, R3). Smithay's virtual keyboard already does the per-key keymap switching
correctly, but only for a real client (its `send_keymap` is `pub(crate)`, `smithay:input/keyboard/mod.rs:725`). So Skarn
runs its own client:

* **Setup** (lazily, at the first `type`/`send-keys`): `UnixStream::pair()`; one end inserted with
  `ClientState::with_role(ClientRole::Typist)` (a new role, §19.4); a thread `skarn-typist` gets the other end and
  opens `wayland_client::Connection::from_socket`. New dependencies of `skarn`: `wayland-client = "0.31.15"` and
  `wayland-protocols-misc = { version = "0.3.12", features = ["client"] }` (both already in `Cargo.lock`; the in-process
  test harnesses use `wayland-client` with Smithay's server the same way, `src/capture/tests.rs`).
* **Thread.** Blocking round trips are fine here (the main loop serves them). It binds `wl_seat` and
  `zwp_virtual_keyboard_manager_v1` v1, creates one virtual keyboard, reports `Ready`, then loops on
  `mpsc::Receiver<TypistCommand>::recv_timeout(1 s)`, draining its Wayland events after every job and every timeout so
  its socket never fills.
* **Job.** `TypistJob { id: JobId, steps: Vec<TypeStep>, delay: Duration, cancel: Arc<AtomicBool> }` with
  `TypeStep::Char(char)` or `TypeStep::Chord { mods: Mods, keysym: u32 }`.
  1. Collect the job's keysyms (`xkb::utf32_to_keysym`; `\n` → `Return`, `\t` → `Tab`; other control characters are
     refused by the IPC before the job starts: `invalid-params`).
  2. Keymap: keycodes 9… (`<K1>` = 9) in first-use order, at most 248 per keymap (X11 keycodes end at 255; XWayland
     applies the keymap to X clients); a longer job is split into chunks, each with its own keymap. Text form:

     ```
     xkb_keymap {
       xkb_keycodes "skarn-typist" { minimum = 8; maximum = 255; <K1> = 9; <K2> = 10; … };
       xkb_types "skarn-typist" { include "complete" };
       xkb_compatibility "skarn-typist" { include "complete" };
       xkb_symbols "skarn-typist" {
         key <K1> { [ Shift_L ] }; key <K2> { [ Control_L ] }; key <K3> { [ Alt_L ] }; key <K4> { [ Super_L ] };
         modifier_map Shift { <K1> }; modifier_map Control { <K2> }; modifier_map Mod1 { <K3> }; modifier_map Mod4 { <K4> };
         key <K5> { [ EuroSign ] }; key <K6> { [ U1F600 ] }; …
       };
     };
     ```
     (names from `xkb::keysym_get_name`). Uploaded as a sealed memfd (`rustix::fs::memfd_create`) with
     `keymap(XkbV1, fd, size)`.
  3. Per step: `Char` → `key(press)`, sleep `delay`, `key(release)`, sleep `delay`; `Chord` → `modifiers(mask)` (Shift
     0x1, Control 0x4, Mod1 0x8, Mod4 0x40), press, release, `modifiers(0)`. `cancel` is checked between events; a
     cancelled job releases the key it holds and sends `modifiers(0)`.
  4. Reports `TypistEvent::Done { id, result }` through a `calloop::channel` to the main thread, which replies to the
     IPC request.
* **Target.** Keys go to the surface with the keyboard focus (that is how virtual keyboards work). With `window`, the
  main thread moves the keyboard focus to that window before the job (`KeyboardHandle::set_focus`, no raise, no
  activation change; Hyprland's `sendshortcut` does the same, [CONS] §2.7) and, when the job ends, puts it back if
  nothing else moved it meanwhile. The window may be minimized or on a hidden workspace.
* **Limits.** `text` ≤ 4096 bytes; `keys` ≤ 64 chords; one job per connection (`busy`); at most 16 jobs queued in the
  typist (`busy`); a closed connection cancels its job; the gate closing cancels every job.
* **Known effect.** Each switch between the typist's keymap and the physical keyboard's makes Smithay send a keymap to
  every `wl_keyboard` (`smithay:input/keyboard/mod.rs:743-759`), and XWayland remaps its X keyboard: this is what wtype
  causes on every compositor. Two virtual keyboards typing at the same moment interfere, because Smithay 0.7 keeps one
  keymap state per seat for all of them (`VirtualKeyboardHandle` in the seat's user data,
  `smithay:wayland/virtual_keyboard/mod.rs:157-166`); §23.

### 13.7 `zwp_virtual_keyboard_v1` (`src/synthetic/virtual_keyboard.rs`)

Smithay's implementation (`smithay:wayland/virtual_keyboard/`) is used for the protocol, but Skarn owns the
`Dispatch` of the keyboard objects so the core sees every request first:

```rust
use smithay::reexports::wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
};
use smithay::wayland::virtual_keyboard::{VirtualKeyboardManagerGlobalData, VirtualKeyboardManagerState,
                                         VirtualKeyboardUserData};

smithay::reexports::wayland_server::delegate_global_dispatch!(Skarn:
    [ZwpVirtualKeyboardManagerV1: VirtualKeyboardManagerGlobalData] => VirtualKeyboardManagerState);
smithay::reexports::wayland_server::delegate_dispatch!(Skarn:
    [ZwpVirtualKeyboardManagerV1: ()] => VirtualKeyboardManagerState);

impl Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Skarn>> for Skarn {
    fn request(state: &mut Skarn, client: &Client, vk: &ZwpVirtualKeyboardV1, request: zwp_virtual_keyboard_v1::Request,
               data: &VirtualKeyboardUserData<Skarn>, dh: &DisplayHandle, init: &mut DataInit<'_, Skarn>) {
        // 1. source = state.synthetic.source_for(vk.id()) (registered on first request)
        // 2. Key { key, state: 1 } / Modifiers with a non-zero mask: gate closed → drop; flood guard;
        //    track the key (release of a key not held → drop); user activity (§13.4, `on_user_activity(Key)`)
        //    unless the source is `SourceKind::Typist` (the typist's own keyboard, registered by IPC.11 for a
        //    client with `ClientRole::Typist`; Contract A8): IPC typing never counts as activity or wakes outputs
        // 3. forward what passes:
        <VirtualKeyboardManagerState as Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData<Skarn>, Skarn>>
            ::request(state, client, vk, request, data, dh, init);
    }
    fn destroyed(state: &mut Skarn, _client: ClientId, vk: &ZwpVirtualKeyboardV1, _data: &VirtualKeyboardUserData<Skarn>) {
        // keys or modifiers held → state.synthetic.bounce_pending = true; unregister the source
    }
}
```

* **Global.** `VirtualKeyboardManagerState::new::<Skarn, _>(&dh, filter)` in `SyntheticInput::new`; `filter` =
  `[input] virtual_devices` (a shared `AtomicBool`, like `PolicyCell`, `src/capture/policy.rs:109-155`) **and** role
  `Regular`, or role `Typist` (always). Sandboxed, dialog, portal and XWayland clients never see it (sway, niri and
  Hyprland hide it from sandboxed clients too, [CONS] §3.1).
* **Release by focus bounce.** Smithay delivers virtual-keyboard keys straight to the focused client's `wl_keyboard`s
  (`smithay:wayland/virtual_keyboard/virtual_keyboard_handle.rs:98-126`) and does nothing when the object goes away, so
  a client that dies with a key down leaves it down in the focused application. When a destroyed virtual keyboard (or a
  closing gate) held keys or a modifier mask, `synthetic_refresh` sends the focused surface `leave` then `enter`
  (`KeyboardHandle::set_focus(None)` then back, unless a grab holds the keyboard): a client treats keys as released on
  `leave`, and the `enter` carries only the physical keyboard's pressed keys and modifiers. Both happen in one loop turn,
  so the IPC focus model sees no change.

### 13.8 `zwlr_virtual_pointer_v1` (`src/synthetic/virtual_pointer.rs`)

In tree, clean-room from `wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml` (bindings:
`smithay::reexports::wayland_protocols_wlr::virtual_pointer::v1::server`). Global `zwlr_virtual_pointer_manager_v1`
**version 2**, same filter as the virtual keyboard.

| Request | Handling |
|---------|----------|
| `create_virtual_pointer(seat?, id)` | new source; absolute motion maps onto the bounding box of all outputs |
| `create_virtual_pointer_with_output(seat?, output?, id)` (v2) | absolute motion maps onto that output (`None` or a dead output → all outputs) |
| `motion(time, dx, dy)` | `synthetic_motion` (dx, dy logical; unaccelerated = accelerated) |
| `motion_absolute(time, x, y, x_extent, y_extent)` | `extent == 0` ignored; else `rect.loc + (x/x_extent·w, y/y_extent·h)` → `synthetic_motion_absolute` |
| `button(time, button, state)` | `synthetic_button` |
| `axis(time, axis, value)`, `axis_source`, `axis_stop`, `axis_discrete(time, axis, value, discrete)` | accumulated into the source's `AxisFrame` (discrete → v120 = discrete · 120); `axis > 1` → protocol error `invalid_axis`, `axis_source > 3` → `invalid_axis_source` |
| `frame` | the accumulated `AxisFrame` goes to `synthetic_axis`; motion and buttons are sent at once and followed by `wl_pointer.frame` as the libinput path does |
| `destroy` / client gone | releases held buttons, unregisters the source |

### 13.9 EIS / libei (later phase, not in S1)

Designed for, not built: `SourceKind::Eis(u64)`, one source per EIS device, keyboards with the seat's keymap (so they go
through `keyboard_key` like `key` with `binds: false`), pointers through the same functions. Server side with `reis`
(`calloop` feature) on Smithay 0.7, or Smithay git's `backend_libei` after an upgrade ([CONS] §3.4). EIS sockets are
handed only to xdg-desktop-portal-skarn over `skarn_portal_v1` for a RemoteDesktop implementation; an optional
`LIBEI_SOCKET` for Xwayland XTEST behind `[input] xwayland_xtest = false`. Nothing in S1 depends on it.

---

## 14. Window icons

### 14.1 Resolution chain (I27)

| Order | Wayland window | X11 window | `source` |
|-------|----------------|------------|----------|
| 1 | `xdg_toplevel_icon_v1` name (a theme name; a name containing `/` is ignored, as the titlebar does, `src/decor/mod.rs:727-733`) | `.desktop` entry matched by WM_CLASS class, then instance | `toplevel-name` / `desktop-entry` |
| 2 | `xdg_toplevel_icon_v1` buffers (copied pixels, `src/decor/toplevel_icon.rs`) | `_NET_WM_ICON` pixels (§14.5) | `toplevel-buffer` / `x11` |
| 3 | `.desktop` entry: the sandbox's app id first (exact desktop id only: Flatpak exports its desktop file under that id and a client cannot forge it, [CONS] §4.2 gap c), then `app_id` through the existing heuristics (`DesktopIndex::lookup`, `src/decor/icons.rs:430-470`) | – | `desktop-entry` |
| 4 | none | none | `none` |

For X11 the desktop entry comes first because theme icons are scalable and usually better than the small bitmaps in
`_NET_WM_ICON`; windows without an entry (Wine and Proton games) then get their own pixels, which is what the user's
`window-icon.py` did by hand ([PORT] §4). Revisitable (§24).

### 14.2 The descriptor in every window

```rust
pub struct WindowIcon {
    /// "toplevel-name" | "toplevel-buffer" | "desktop-entry" | "x11" | "none"
    pub source: IconSourceKind,
    /// An icon name to look up in the consumer's own theme (Quickshell `iconPath`, GTK `set_from_icon_name`):
    /// the toplevel icon name, or the entry's Icon= when that is a name. Never a path.
    pub name: Option<String>,
    /// The entry's Icon= when it is an absolute path.
    pub file: Option<String>,
    /// "org.mozilla.firefox.desktop" and its absolute path, whenever an entry matched (also when `source`
    /// is not "desktop-entry": they describe the application).
    pub desktop_id: Option<String>,
    pub desktop_file: Option<String>,
    /// Name= of the entry (untranslated, as Skarn's dialogs use it).
    pub app_name: Option<String>,
    /// Contract A15: for the sources "toplevel-buffer" and "x11" only, the absolute path of a 64 px PNG of the
    /// window's own pixels in the icon cache (§14.4). The event naming it is published after the file is renamed
    /// into place; a file a live window names is never collected, and it survives 60 s after the last such window
    /// closed. `null` for the other sources (use `name`, `file` or `window-icon`).
    pub path: Option<String>,
    /// Increases whenever anything above or the pixels behind `window-icon` change.
    pub serial: u64,
}
```

The descriptor is computed on the **main thread** without any I/O, from an `Arc<DesktopIndex>` (in memory) and the
window's icon inputs, whenever those inputs change (toplevel icon commit, `refresh_window_icon`,
`src/decor/mod.rs:1117`; X11 class change, `src/xwayland.rs:552`; an `_NET_WM_ICON` update; a new index). Until the first
index exists (a few hundred ms after start), `desktop_*` fields are `null` and are filled by a `window-changed` when it
arrives.

### 14.3 The desktop index

* `DesktopEntry` (`src/decor/icons.rs:309-323`) gains `path: PathBuf` (gap a of [CONS] §4.2); `DesktopIndex` gains
  `pub fn resolve(&self, candidates: &[Candidate<'_>]) -> Option<DesktopMatch<'_>>` with
  `Candidate::Exact(&str)` (sandbox id) and `Candidate::Heuristic(&str)` (the existing five-step matching per id), and
  `DesktopMatch { id: String /* with ".desktop" */, path: &Path, icon: Option<&str>, name: Option<&str> }`.
  `DesktopIndex: Send + Sync` (plain data).
* The index is built on the icon thread `skarn-icons` at IPC start (`DesktopIndex::scan(&DesktopIndex::default_dirs())`,
  `src/decor/icons.rs:366`) and handed to the main thread as `Arc<DesktopIndex>` through a `calloop::channel`. The same
  `Arc` is given to the titlebar loader (`IconLoader::set_index`), which stops scanning on the main thread
  (`IconLoader::index`, today a synchronous scan on first use).
* **Staleness** (gap d): a lookup that misses triggers a rescan on the icon thread when the index is older than 30 s
  (at most one rescan per 30 s); `reload-config` also triggers one. Windows whose lookup missed are re-resolved when the
  new index arrives.

### 14.4 PNGs on request: `window-icon`

`{"method":"window-icon","params":{"id":"Qb3k…","size":48,"scale":1.5}}` →
`{"ok":{"path":"/run/user/1000/skarn/icons/5f1c…9a.png","width":72,"height":72,"serial":7,"source":"desktop-entry"}}`.

* Pixel size `px = round(size · scale)`, 8…1024 (`invalid-params` outside).
* The main thread sends `IconJob { key, inputs: IconInputs, px, reply: JobToken }` to `skarn-icons`, where
  `IconInputs { order: Vec<IconSourceKind>, name: Option<String>, file: Option<PathBuf>, buffers: Vec<(u32, Arc<Image>)>,
  x11: Vec<Arc<X11Icon>>, theme: String }` (`Image` is the premultiplied BGRA of `src/decor/image.rs:1-4, 99-103`; the
  theme is the titlebar's: `[decorations] icon_theme` or the detected one, `IconLoader::theme`).
* The worker tries the sources in `order` until one yields pixels: a theme lookup (`freedesktop-icons`, the configured
  theme then `hicolor`, `Adwaita`, `breeze`, `src/decor/icons.rs:32`) and `load_file` (PNG decode, SVG rasterised at
  `px`); a buffer (the smallest ≥ `px`, else the largest, scaled with tiny-skia bicubic); an X11 image likewise.
  Non-square images are fitted into `px × px`, centred, transparent padding.
* Encoding: straight (un-premultiplied) RGBA8 PNG with an `sRGB` chunk, `png` 0.18 (already a dependency).
* **Content address.** File name = first 32 hex digits of SHA-256 of the PNG bytes + `.png` (`sha2 = "0.10"`, already in
  `Cargo.lock`); directory `$XDG_RUNTIME_DIR/skarn/icons/` (0700, created with the socket directory). An existing file
  with that name is reused (its mtime touched); otherwise written as `.<name>.<random>.tmp` with mode 0600 and renamed.
  The same pixels always give the same path, across windows and across Skarn instances.
* **Garbage collection** on the icon thread at start and every 10 minutes: when the directory holds more than 64 MiB
  or 4096 files, files not touched for an hour are deleted oldest first until it is below 75 % of both. A returned path
  therefore stays valid for at least an hour after it was last returned.
* The worker keeps an in-memory LRU (1024 entries) from `(inputs hash, px)` to path, so repeated requests do no work.
* Reply when the file exists; errors: `no-such-window`, `io-error` (the directory cannot be written), and
  `source: "none"` windows reply `{"path":null,…}`. At most 16 `window-icon` requests in flight per connection.

### 14.5 The X11 helper (`src/x11_helper.rs`, thread `skarn-x11`)

Smithay's XWM ignores properties it does not know (`update_property` returns `None` for them,
`smithay:xwayland/xwm/surface.rs:640-683`) and keeps its x11rb connection private, so Skarn opens a second, ordinary X
client connection to its own XWayland on a thread:

* Started in `xwayland_ready` (`src/xwayland.rs:217`) with the display number; stopped (told, not joined) when XWayland
  exits. Uses `smithay::reexports::x11rb` (re-exported with the `xwayland` feature, `smithay:reexports.rs`), no new
  dependency: `RustConnection::connect(Some(":<n>"))`. XWayland is spawned without `-auth`
  (`XWayland::spawn(…, None, …)`, `src/xwayland.rs:162-170`), so a local client connects; if it cannot, the helper logs
  one `warn!` and the feature `x11-icons` is absent.
* Commands (`std::sync::mpsc`, a pipe wakes the thread's `poll`): `Watch { xid }` when an X11 window is listed,
  `Forget { xid }` when it closes, `QueryPid { xid, token }`, `KillClient { xid, token }`, `Shutdown`.
* `Watch`: `ChangeWindowAttributes(event_mask = PROPERTY_CHANGE)` on that window from this connection (every client
  selects its own events; the WM's selection is untouched), then reads `_NET_WM_ICON`
  (`GetProperty(CARDINAL, long_length ≤ 1 Mi = 4 MiB)`). A `PropertyNotify` for `_NET_WM_ICON` re-reads it.
* Parsing (`pub fn parse_net_wm_icon(data: &[u32]) -> Vec<X11Icon>`, pure, unit-tested): repeated `[w, h, w·h ARGB]`;
  entries with `w` or `h` 0 or > 1024, or truncated, are skipped; at most 16 images. ARGB is straight alpha (EWMH).
  `X11Icon { width, height, rgba: Vec<u8> /* straight */ }`; the main thread converts to `Image` (premultiplied BGRA)
  for the titlebar.
* `QueryPid` answers with the XRes `LOCAL_CLIENT_PID` (`QueryClientIds`), the authoritative pid Skarn uses for
  `Window.pid` of X11 windows (`pid_source: "x11-res"`), `_NET_WM_PID` (`X11Surface::pid`) being the fallback.
* `KillClient` = `XKillClient(xid)` (for `kill-window` without a pid).
* Results come back through a `calloop::channel` as `X11Event::{Icon { xid, icons }, Pid { token, pid }, Killed { token,
  ok }, Failed(String)}`.

### 14.6 Titlebars

`IconSource` (`src/decor/mod.rs:474-481`) gains `x11: Vec<(u32, Arc<Image>)>` and `sandbox_app_id: Option<String>`, and
`Decorations::icon` (`src/decor/mod.rs:727-748`) follows the chain of §14.1, so titlebars and the IPC agree and X11
windows get their `_NET_WM_ICON` in the titlebar too.

### 14.7 Events

Any change of a window's descriptor or pixel inputs increments `icon.serial` and produces `window-changed` with `"icon"`
in `changed`, followed by `window-icon-changed {id, icon}` (§10.3). A consumer caching rendered icons re-requests
`window-icon` on either.

---

## 15. Screenshots over the IPC

> **Contract (A17).** The compositor API is 03 §3 (`Skarn::screenshot`, `screenshot_action`, `screenshot_cancel`,
> `screenshot_connection_closed` through the hook `on_ipc_connection_closed`); §15.4's `ShotRequest`/`screenshot_start`
> is not built. The method's params are §15.1 with `decorations` and `hide_caller` (Contract A36) and with `edit`
> (with `focused-output`, `focused-window` or `all-outputs`: open the editor with it preselected); the reply is
> §15.2's `ScreenshotInfo` merged with 03 §3.8: `{id, action, width, height, scale, target, region, path, bytes,
> clipboard: null | "image" | "text", text, hdr_content, requester: "bind" | {"ipc": Peer}, time_ms}`. `pick-color`
> uses 03's `Deliveries::memory`. A region beyond the renderer's limit is exported at a lowered scale, never
> `too-large`. The screenshot's tone mapping keeps SDR bit-exact and white white (Contract A18).

The capture itself (offscreen through Skarn's renderer from the composited scene, SDR PNG with HDR highlights rolled off,
freeze, region tool, annotations, OCR, clipboard, save, notification) is SHOT's. The IPC transports requests to it and
results back, enforces policy and limits, and emits the event.

IPC screenshots are **stills only** (user decision): there is no streaming and no live preview over the IPC. The shell's
live window previews use `hyprland_toplevel_export_v1` on wlr-foreign-toplevel handles (PROTO), backed by Skarn's
capture engine; screencasts use the portal.

### 15.1 Request

```rust
pub struct ScreenshotParams {
    pub target: ShotTarget,
    /// With `focused-output`, `focused-window` or `all-outputs`: open the editor with it preselected (Contract A17).
    pub edit: bool,
    /// Paint the pointer; None = SHOT's `[screenshot]` default.
    pub cursor: Option<bool>,
    /// Window targets only: the frame (Skarn's titlebar and border) instead of the client area (Contract A36;
    /// 03 `ScreenshotRequest::frame`). Default false; with another target `invalid-params`.
    pub decorations: bool,
    /// Leave the surfaces of the peer's own Wayland clients (same pid) out of output, region and all-outputs
    /// stills (Contract A36; 03 `ScreenshotRequest::hide_pid`). Default false.
    pub hide_caller: bool,
    /// "none" | "config" (the [screenshot] path template) | {"file": "/abs/path.png", "overwrite": false}.
    /// Default "config" without `fd`, "none" with `fd`.
    pub save: Option<SaveTo>,
    /// Write the PNG to the file descriptor sent with this request (§4.6): a pipe or a file.
    pub fd: bool,
    /// Put the image on the clipboard. Default false: never forced ([CONS] L5, unlike niri).
    pub clipboard: bool,
    /// Show SHOT's notification. Default false.
    pub notify: bool,
    /// Interactive target only: freeze the screen while selecting; None = config.
    pub freeze: Option<bool>,
}

/// Also the bind action's primary field: { screenshot = "interactive" } (Contract A17: these spellings, in binds too).
pub enum ShotTarget {
    Interactive,              // "interactive": SHOT's region tool
    FocusedOutput,            // "focused-output"
    AllOutputs,               // "all-outputs"
    FocusedWindow,            // "focused-window"
    Output(OutputName),       // {"output": "DP-1"}
    Window(WindowId),         // {"window": "<id>"}
    Region(Rect),             // {"region": {"x":…,"y":…,"width":…,"height":…}} global logical
}
```

Validation: a non-interactive request with `save: "none"`, `fd: false` and `clipboard: false` → `invalid-params`
(nowhere to deliver); a `file` path must be absolute, at most 4096 bytes, without NUL (`invalid-params`), its
directory must exist and without `overwrite` it must not exist (`create_new`, as the portal never overwrites) →
`write-failed` / `file-exists` from the worker (03 §3.5); a region is clipped to the outputs and must not be empty
(`invalid-region`); a region wider than the renderer's limit is exported at a lowered scale (03 SH-17).

### 15.2 Reply (after the image exists)

The reply is sent only when the PNG is completely written to the file (renamed into place) or to the fd (all bytes
written and the fd closed), and after the clipboard offer is in place, never before ([CONS] L5: DMS needs a second
connection for niri because niri replies first).

```rust
pub struct ScreenshotInfo {
    /// The screenshot's id (03 `ScreenshotId`) and what the user chose: "done" | "copy" | "save" | "ocr" (Contract A17).
    pub id: u64,
    pub action: FinishAction,
    pub width: u32,
    pub height: u32,
    /// Pixels per logical pixel (the largest scale of the outputs involved).
    pub scale: f64,
    /// What was captured, resolved ("all-outputs", {"output":…}, {"window":…}, {"region":…}).
    pub target: CaptureTarget,
    /// The snapped region in the global logical layout (a window: its geometry then).
    pub region: RectF,           // `Rect` with `f64` fields, global logical
    pub path: Option<String>,
    pub bytes: u64,
    /// null | "image" | "text" (Contract A17).
    pub clipboard: Option<ClipboardContent>,
    /// Some pixel came from an HDR source (rolled off, or clipped with `tone_mapping = "clip"`).
    pub hdr_content: bool,
    /// The OCR text, when the user chose OCR in the interactive tool (never in the event).
    pub text: Option<String>,
    /// "bind" | {"ipc": Peer}
    pub requester: Requester,
    pub time_ms: u64,
}
```

Errors: `cancelled` (Esc in the tool), `capture-denied` (§12.5), `busy`, `no-such-window`/`no-such-output`,
`too-large`, `io-error` (disk, EPIPE on the fd), `timeout` (an fd not drained within 60 s).

### 15.3 Delivery choices

| Client | Use | Why |
|--------|-----|-----|
| `skarn msg screenshot -o -` | `fd: true` with the CLI's own stdout (refused when stdout is a terminal) | no copy; pipes straight into `satty -f -` |
| `skarn msg screenshot -o file.png` | `save: {"file": …}` | Skarn writes it off the main thread (a spun-down HDD cannot stall the compositor) |
| QML (`Quickshell.Io.Socket` cannot pass fds, [PRIOR] §2.5) | `save: "config"` or `{"file": …}`; the reply's `path` | |
| Rust clients | either; `Client::call_with_fd` | |

### 15.4 Interface required from SHOT

> **Contract (A17).** Not built as written: the IPC calls 03 §3.1's API. `ShotRequest` is 03's `ScreenshotRequest`
> (with `Requester::Ipc(IpcPeer { connection: ConnId, … })`), `ShotResult` is `ScreenshotDone` (with
> `pixels` for `Deliveries::memory`), the hook is `on_screenshot_taken(&ScreenshotTaken)`, and cancellation on a
> closed connection is `screenshot_connection_closed(conn)` from the `on_ipc_connection_closed` body. The text below
> records the needs; 03 meets them.

```rust
pub struct ShotRequest {
    pub target: ShotTarget,
    pub cursor: Option<bool>,
    pub decorations: bool,
    pub hide_pids: Vec<u32>,
    pub save: ShotSave,                 // None | ConfigTemplate | File { path: PathBuf, overwrite: bool }
    pub fd: Option<OwnedFd>,            // written on SHOT's writer thread, non-blocking with a 60 s deadline
    pub clipboard: bool,
    pub notify: bool,
    pub freeze: Option<bool>,
    pub origin: ShotOrigin,             // Binding | Tool | Ipc { conn: ConnId, peer: Peer } | Portal
    /// Also return the RGBA8 pixels in the result (only for regions ≤ 64 × 64: pick-color).
    pub memory: bool,
}
pub struct ShotResult {
    pub width: u32, pub height: u32, pub scale: f64, pub target: CaptureTarget,
    pub path: Option<PathBuf>, pub bytes: u64, pub clipboard: bool, pub tone_mapped: bool,
    pub text: Option<String>, pub pixels: Option<Vec<u8>>,
}
pub enum ShotError { Cancelled, NoSuchTarget(String), Busy, TooLarge, Io(String), Unsupported(String) }
pub struct ShotTicket(pub u64);

impl Skarn {
    /// Starts a screenshot; `done` runs on the main thread once the image exists (or it failed).
    pub fn screenshot_start(&mut self, request: ShotRequest,
                            done: Box<dyn FnOnce(&mut Skarn, Result<ShotResult, ShotError>)>) -> ShotTicket;
    /// The requester went away: cancel if not finished (`done` is then not called).
    pub fn screenshot_cancel(&mut self, ticket: ShotTicket);
    /// Hook SHOT calls for every finished screenshot, whatever started it (src/hooks.rs).
    pub fn on_screenshot_taken(&mut self, result: &ShotResult, origin: &ShotOrigin);
}
```

The bind action `{ screenshot = <target> }` is SHOT's variant of `skarn_ipc::Action` (§9.3); when run through the IPC
`action` method it behaves as the bind (config deliveries) and replies `{screenshot}` when finished.

### 15.5 Event

`on_screenshot_taken` → `screenshot-taken {screenshot: ScreenshotInfo}` to subscribers of `capture` (privacy
indicators, [CONS] §2.8 "Capture state"). The `path` is included; the `text` is not (OCR text stays with the requester).

### 15.6 `pick-color` and `pick-window`

* `pick-color`: opens the existing colour picker (`src/ui/color_picker.rs`) with a new owner
  `ModalOwner::Ipc { conn, job }` (`src/ui/mod.rs:151-158` gains the variant; `Ui::remove_owner` closes it when the
  connection closes). Its answer is an output and a pixel spot; the IPC then asks SHOT for that pixel
  (`ScreenshotRequest { target: Region(1×1), deliveries: Some(Deliveries { memory: true, .. }), … }`, 03 §3.2 as
  amended by Contract A17) and replies `{color: {r, g, b, hex}, output, x, y}` (sRGB, the SDR value SHOT's capture
  produces). Esc → `{color: null}`. Capture policy §12.5 applies.
* `pick-window`: a new dialog `src/ui/pick_window.rs` built like the colour picker: no scrim, crosshair cursor, a small
  card "Click a window · Esc cancels" on the pointer's output, the window under the pointer outlined with a 2 px accent
  ring of `Fill` prims around its frame, the 500 ms guard (`color_picker::GUARD`). A click on a window or its decoration
  picks it; clicks on layers or the desktop do nothing; Esc → `{window: null}`.

---

## 16. Runtime binds

Connection-owned key binds with a notification instead of an action (Wayfire's `command/register-binding`,
[COMP] §6.2), for OSDs, switchers and shells ([CONS] L12). Worth it: hyprshell, caelestia and sway scripts use the
equivalent, and without it a shell must edit `config.toml`.

* `register-bind {chord, description?, on = "press"}` → `{bind}`; `unregister-bind {id}`. Class `binds`.
* **Validation** (each an error, nothing registered): `parse_chord` (`src/config/mod.rs:549`) fails → `invalid-chord`;
  the chord is not safe — `Chord::is_safe` (`src/config/mod.rs:489`: Super, Ctrl or Alt held, or F1–F24, `XF86*`, bare
  Print/Pause/Scroll_Lock) and its key is not a modifier key (`Shift_L/R`, `Control_L/R`, `Alt_L/R`, `Super_L/R`,
  `ISO_Level3_Shift`, `Caps_Lock`, `Num_Lock`) → `unsafe-chord` (no bind may observe plain typing); a VT-switch chord →
  `unsafe-chord`; equal to a `[binds]` chord, a portal shortcut (`ShortcutGrabs::conflict`) or another runtime bind →
  `bind-conflict` (`data.with` names it); more than 64 per connection or 512 in total → `busy`.
* **Matching.** In `KeyFilter::press` after `[binds]` and before portal shortcuts (the order in `src/input.rs:1-16`
  becomes: VT, dialogs, `[binds]`, runtime binds, portal shortcuts, client). A matched press is swallowed like a config
  bind (its release too) — except binds on a **modifier key**, which never swallow (the key still reaches the client;
  Hyprland's non-consuming binds): they only notify. Runtime binds do not fire while a dialog is up or the session is
  locked.
* **Notification.** `bind-triggered {id, state: "press"|"release"}` goes to the owning connection only (not to other
  `binds` subscribers), subscribed or not, through its notification FIFO.
* **Lifetime.** Removed when the connection closes (`bind-removed` to `binds` subscribers). A config reload whose
  `[binds]` now uses a runtime bind's chord revokes it: `bind-revoked {id, reason: "config"}` to the owner (as D33 does
  for portal shortcuts).
* **Visibility.** Runtime binds appear in `binds` and the `binds` topic with `source: "client"` and `owner`.

```rust
// src/ipc/binds.rs
pub struct ClientBinds { binds: Vec<ClientBind>, next: u64 }
pub struct ClientBind { pub id: BindId, pub conn: ConnId, pub chord: Chord, pub modifier_key: bool,
                        pub on: BindOn, pub description: String }
impl ClientBinds {
    pub fn register(&mut self, conn: ConnId, chord: Chord, on: BindOn, description: String,
                    config: &[Keybind], grabs: &ShortcutGrabs) -> Result<&ClientBind, BindError>;
    pub fn remove_conn(&mut self, conn: ConnId) -> Vec<BindId>;
    pub fn revalidate(&mut self, config: &[Keybind]) -> Vec<(BindId, ConnId)>;       // revoked
    pub fn match_press(&self, mods: &ModifiersState, raw: Option<Keysym>, modified: Keysym) -> Option<&ClientBind>;
}
```

---

## 17. `skarn msg`

### 17.1 Entry point

* `src/main.rs`: before `init_logging` (`src/main.rs:244-252`), `if args.first() == Some("msg") { return
  skarn_ipc::cli::main(&args[1..]); }`. No tracing subscriber, no stderr capture, no panic hook: a CLI prints its own
  errors. `--help` of `skarn` gains the line `skarn msg [options] <command> [args]    talk to a running Skarn (see skarn
  msg --help)`.
* `tools/cargo-runner.sh` line 13 becomes
  `--test-renderer | --check-config | --ui-preview | --help | -h | msg) ;;` so `cargo run -- msg windows` does not build
  xdg-desktop-portal-skarn and skarn-file-chooser first (their comment gains "and `msg`, which only talks to a running
  Skarn").
* Exit codes: 0 success; 1 the compositor answered with an error (code and message on stderr); 2 usage error; 3 cannot
  connect (no socket, refused, admission refused); 4 protocol error (malformed reply, `unsupported-version`); 130 on
  SIGINT during `event-stream`/`watch`.

### 17.2 Options

```
skarn msg [--socket PATH] [--json | -j] [--pretty] [--timeout MS] <command> [args…]
  --socket PATH  the socket (default: SKARN_SOCKET, else $XDG_RUNTIME_DIR/skarn/$WAYLAND_DISPLAY.sock)
  --json, -j     print the reply's `ok` object as JSON (one line; --pretty indents); streams print JSON lines
  --timeout MS   give up after MS milliseconds (default 5000; none for event-stream and watch, and none for a
                 reply that waits for a person or a job: the methods screenshot, pick-color, pick-window, and
                 action or batch carrying screenshot, send-keys, type or kill-window, whether sent by a named
                 command or by `request`; Contract A35)
```

### 17.3 Commands

| Command | Request | Hyprland / niri equivalent |
|---------|---------|----------------------------|
| `version` | `version` | `hyprctl version` / `niri msg version` |
| `permissions` | `permissions` | – |
| `windows` / `clients` | `windows` | `hyprctl clients` / `niri msg windows` |
| `window [ID]` | `window` (default: `focused-window`) | `hyprctl activewindow` / `niri msg focused-window` |
| `window-at X Y` | `window-at` | – |
| `icon ID [--size N] [--scale S]` | `window-icon`, prints the path | – |
| `workspaces [--output NAME]` | `workspaces` | `hyprctl workspaces` / `niri msg workspaces` |
| `workspace [ID]` | `workspace` / `focused-workspace` | `hyprctl activeworkspace` |
| `outputs` / `monitors` | `outputs` | `hyprctl monitors` / `niri msg outputs` |
| `output [NAME]` | `output` / `focused-output` | `niri msg focused-output` |
| `focus` | `focus` | – |
| `layers` | `layers` | `hyprctl layers` / `niri msg layers` |
| `keyboard` | `keyboard` | `niri msg keyboard-layouts` |
| `devices` | `input-devices` | `hyprctl devices` |
| `cursor` | `cursor` | `hyprctl cursorpos` |
| `binds` | `binds` | `hyprctl binds` |
| `config [KEY]` | `config` + `config-get` | `hyprctl getoption` |
| `captures` | `capture-sessions` | `niri msg casts` |
| `session` | `session` | `hyprctl locked` |
| `action ACTION [ARG] [field=value…]` or `action 'JSON'` | `action` | `hyprctl dispatch` / `niri msg action` |
| `ACTION [ARG] [field=value…]` | the same (every action name is also a command) | |
| `batch 'ACTION; ACTION; …'` or `batch -` (one action per line on stdin) | `batch` | `hyprctl --batch` |
| `screenshot [TARGET] [--edit] [--cursor] [-o FILE\|-] [--save] [--clipboard] [--notify]` | `screenshot` | `niri msg action screenshot-*` |
| `pick-window`, `pick-color` | `pick-window`, `pick-color` | `niri msg pick-window` / `pick-color` |
| `type TEXT`, `key CHORD [--press\|--release] [--binds]`, `click [BUTTON]`, `move X Y`, `move-by DX DY`, `scroll DY [DX]` | the input actions | wtype, ydotool |
| `bind CHORD [--release\|--both]` | `register-bind`, then prints one line per trigger until interrupted | – |
| `event-stream [TOPIC…] [--no-snapshot]` | `subscribe` | `niri msg event-stream`, `socat` on Hyprland's socket2 |
| `watch QUERY [ARGS]` | `subscribe` + a `Replica`; prints the query's JSON again after every batch that changed it | eww `deflisten` helpers ([CONS] L10) |
| `sync` | `sync` | `swaymsg -t send_tick` |
| `request JSON` | the raw request (`{"method": …, "params": …}`; an `id` is added when missing); prints the reply's `ok` object as one JSON line (Contract RQ-IPC-3, 00 §0.3); exit 0 for `ok`, 1 for `error` (code and message on stderr), 3 when it cannot connect (the port's requests, 04 §2.7) | `hyprctl` raw |
| `schema` (feature `schema` only) | – | niri's json-schema feature |

`watch` supports `windows`, `window`, `workspaces`, `workspace`, `outputs`, `output`, `focus`, `keyboard`, `layers`,
`binds`, `session`, `cursor`; it prints nothing when the projection did not change (a title change does not reprint
`workspaces`).

### 17.4 Action arguments

`skarn msg ACTION [ARG] [field=value …]`, parsed by `ipc/src/cli/parse.rs` into the same JSON the socket takes, then
deserialised with `Action`'s own `Deserialize` (so the CLI cannot drift from the server):

* `ARG` (at most one positional) fills the action's primary field (§9.3).
* `field=value` fills a field; `-` in field names is accepted for `_` (`app-id=firefox`).
* A value that parses as JSON (`3`, `true`, `null`, `"quoted"`, `[…]`, `{…}`) is used as that JSON; anything else is a
  string (`title=Mozilla Firefox` needs shell quoting only for the shell).
* `skarn msg action '{"focus-window":{"app_id":"firefox"}}'` takes JSON directly.

Examples:

```sh
skarn msg focus-workspace 3                        # {"focus-workspace":3}
skarn msg focus-workspace special:magic output=DP-2
skarn msg move-window-to-workspace 4 follow=true
skarn msg focus-window app_id=firefox              # run-or-raise from a bind script
skarn msg close-window id=Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv
skarn msg set-output-power off                     # all outputs
skarn msg configure-output output=DP-1 scale=1.25
skarn msg batch 'focus-window id=Qb3k…; move-window-to-workspace 2'
skarn msg -j windows | jq -r '.windows[] | select(.focused) | .geometry'
skarn msg screenshot output DP-1 -o - | satty -f -
skarn msg screenshot interactive --save --clipboard
skarn msg type 'Hello, wörld €'
skarn msg key ctrl+shift+t
skarn msg --json event-stream windows focus
eww: (deflisten ws "skarn msg watch workspaces")
```

### 17.5 Human output

Stable only in spirit. Examples:

```
$ skarn msg windows
Window Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv (focused)
  Title: "~/src/skarn — kitty"
  App: kitty (kitty.desktop, icon "kitty")
  PID: 4213 (kitty)
  Workspace 2 on DP-1, at 40,60 size 1600x900 (frame 1596x934 at 38,28)
  State: floating

Window 9sPLx0… 
  Title: "Steam"
  App: steam (XWayland, class "steam", instance "steamwebhelper")
  …
$ skarn msg cursor
2034.5,1011.0 on DP-1 (2034.5,1011.0), over window Qb3k… ("~/src/skarn — kitty")
$ skarn msg focus-workspace 9
Focused workspace 9 on DP-1
```

`event-stream` without `--json` prints one line per event (`Window opened: Qb3k… "kitty" on workspace 2`,
`Focus: Qb3k…`, …) and nothing for `done`.

### 17.6 `screenshot`

> **Contract (A1, A17).** The CLI's targets are the action's spellings, so one vocabulary serves binds, the IPC
> and `skarn msg`.

`TARGET` is `interactive` (default), `focused-output`, `focused-window`, `all-outputs`, `output NAME`, `window ID` or
`region X,Y WxH` (grim's `-g` syntax, sent as `{"region": …}`); `--edit` opens the editor preselected (with the three
`focused-*`/`all-outputs` targets only). `-o -` sends the CLI's stdout as the fd (refused with exit 2 when
stdout is a terminal), `-o FILE` sends `save: {"file": <absolute path of FILE>}`, `--save` sends `save: "config"`; with
neither, the default is `--save`. `--decorations` and `--hide-caller` set those parameters (Contract A36). Prints the
path (or nothing for `-o -`); `--json` prints the reply's `ok` object, `{"screenshot": ScreenshotInfo}`.

### 17.7 Consuming the IPC from Quickshell (for PORT)

```qml
pragma Singleton
import QtQuick
import Quickshell
import Quickshell.Io

Singleton {
    id: skarn
    property var windows: ({})        // id -> Window
    property var workspaces: ({})     // id -> Workspace
    property var outputs: ({})        // name -> Output
    property var focus: null

    // Events: a process, restarted when it ends; its snapshot resyncs everything.
    Process {
        id: events
        running: true
        command: ["skarn", "msg", "--json", "event-stream", "windows", "workspaces", "outputs", "focus"]
        stdout: SplitParser { onRead: line => skarn.apply(JSON.parse(line)) }
        onExited: restart.start()
    }
    Timer { id: restart; interval: 500; onTriggered: events.running = true }

    // Actions: one socket, fire and forget (replies ignored).
    Socket {
        id: ctl
        path: Quickshell.env("SKARN_SOCKET")
        connected: true
        parser: SplitParser { onRead: _ => {} }
    }
    function action(a) { ctl.write(JSON.stringify({ method: "action", params: a }) + "\n"); ctl.flush() }
    function focusWindow(id) { action({ "focus-window": { id: id } }) }
    function focusWorkspace(ws) { action({ "focus-workspace": ws }) }

    function apply(ev) {
        switch (ev.event) {
        case "windows-snapshot": windows = Object.fromEntries(ev.windows.map(w => [w.id, w])); break
        case "window-opened": case "window-changed": windows[ev.window.id] = ev.window; windowsChanged(); break
        case "window-closed": delete windows[ev.id]; windowsChanged(); break
        case "workspaces-snapshot": workspaces = Object.fromEntries(ev.workspaces.map(w => [w.id, w])); break
        case "workspace-created": case "workspace-changed": workspaces[ev.workspace.id] = ev.workspace; workspacesChanged(); break
        case "workspace-removed": delete workspaces[ev.id]; workspacesChanged(); break
        case "outputs-snapshot": outputs = Object.fromEntries(ev.outputs.map(o => [o.name, o])); break
        case "output-added": case "output-changed": outputs[ev.output.name] = ev.output; outputsChanged(); break
        case "output-removed": delete outputs[ev.name]; outputsChanged(); break
        case "focus-changed": focus = ev.focus; break
        }
    }
}
```

A window's icon in QML: `Quickshell.iconPath(w.icon.name)` when `name` is set; otherwise `skarn msg icon <id>` (or a
`window-icon` request) gives a `file://` path; re-fetch when `window-icon-changed` arrives.

Pairing an IPC window with Quickshell's `ToplevelManager` `Toplevel` (which has no id, [QS] §1 item 2), needed only
for the hover previews' `ScreencopyView`: PROTO creates wlr-foreign-toplevel handles in `created_seq` order, and
Quickshell lists toplevels in the order they become ready, so the n-th toplevel by `created_seq` among listed windows is
the n-th `Toplevel`; the port confirms each pair by `app_id` and `title` (the DMS heuristic, [QS] §4) and falls back to
that heuristic alone if they disagree. Activation and closing go through the IPC by id, never through the pairing.

### 17.8 A short session

```text
$ skarn msg -j request '{"method":"window-at","params":{"x":900,"y":500}}'
{"window":{"id":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv","created_seq":12,"title":"~/src — kitty","app_id":"kitty",…},"layer":null,"over":"window"}
$ skarn msg batch 'focus-window id=Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv; move-window-to-workspace 4 follow=true'
Focused window Qb3k… · Moved window Qb3k… to workspace 4
$ skarn msg -j icon Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv --size 32 --scale 1.5
{"path":"/run/user/1000/skarn/icons/0f3a9c1e5b7d2a4c6e8f0a1b3c5d7e9f.png","width":48,"height":48,"serial":3,"source":"desktop-entry"}
$ skarn msg key ctrl+alt+t
Error: permission-denied: this connection may not use the input class ([ipc] allow)
$ echo $?
1
```

---

## 18. Configuration

### 18.1 `[ipc]` (new table; `Config` gains `pub ipc: IpcConfig`)

```rust
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IpcConfig {
    /// Serve the socket.
    pub enable: bool,                 // true
    /// Classes host peers may use.
    pub allow: Vec<skarn_ipc::Class>, // all nine
    /// Flatpak/Snap app ids that may use the `read` class.
    pub sandboxed_read: Vec<String>,  // []
    /// Audit log at info (false: debug).
    pub audit: bool,                  // true
}
```

`config.example.toml` gains:

```toml
# ---------------------------------------------------------------------------
# [ipc]: the socket programs use to query and control Skarn (skarn msg, shells,
# scripts). $XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock, exported as SKARN_SOCKET
# to everything Skarn starts. See docs/IPC.md.
# ---------------------------------------------------------------------------
[ipc]

# Serve the socket. false closes it (on reload too).
enable = true

# What programs of your user may do through it. Classes:
#   read     windows, workspaces, outputs, layers, keyboard, binds, config, events
#   cursor   the pointer position and what is under it
#   window   focus, move, resize, close windows; switch workspaces and layouts
#   output   turn outputs off and on, change modes and scales at runtime
#   input    move and click the pointer, press keys, type text
#   capture  screenshots and the colour picker (also subject to [capture] clients)
#   binds    key bindings a program registers for itself
#   exec     start programs, reload this file
#   session  exit Skarn, switch virtual terminals
# A program running as your user can edit this file and start programs anyway;
# a stricter set limits what a misbehaving script can do by accident:
#   allow = ["read", "window", "cursor"]
allow = ["read", "cursor", "window", "output", "input", "capture", "binds", "exec", "session"]

# Flatpak and Snap applications are refused (never grant them xdg-run/skarn).
# Application ids listed here may use the read class only.
sandboxed_read = []

# Log connections and privileged requests at info level (false: debug).
audit = true
```

### 18.2 `[input]` additions (`InputConfig`, `src/config/mod.rs:86`)

```rust
/// zwp_virtual_keyboard_v1 and zwlr_virtual_pointer_v1 for unsandboxed clients.
pub virtual_devices: bool,   // true
```

```toml
# Let unsandboxed programs create virtual keyboards and pointers (wtype, wlrctl,
# wayvnc, lan-mouse, fcitx5). Never offered to Flatpak apps. Their input never
# reaches Skarn's own dialogs or the lock screen.
virtual_devices = true
```

### 18.3 `--check-config`

`src/main.rs` prints `  ipc: enable=… allow=[…] sandboxed_read=[…] audit=…` and adds `virtual_devices=…` to the
`input:` line. `config-get` (IPC.7, Contract A27) needs the effective config as JSON: every config struct and type gains `Serialize`
mirroring its `Deserialize` (`Rgba` as `"#rrggbbaa"`, `ColorMode`, `SdrTransfer`, `VrrMode`, `CapturePolicy`,
`PointerAccel` as their config spellings); a test checks `parse(example) == from_json(to_json(parse(example)))`.

---

## 19. Inside Skarn

### 19.1 Modules and files

> **Contract.** Package ids follow 00 §2.2. `src/backend/power.rs` is not built (A7, WM.14's `src/power.rs`);
> `src/synthetic/{mod,keymap}.rs` are created by TEST.2 (A9); `config-get` is IPC.7's (A27).

| Path | Contents | WP |
|------|----------|----|
| `src/ipc/mod.rs` | `IpcState`, `Skarn::{start_ipc, stop_ipc, ipc_refresh, ipc_apply_config}`, limits, `ConnId`, `JobId` | S1.IPC.3 |
| `src/ipc/socket.rs` | runtime-dir checks, `IpcSocket` (§3.1) | S1.IPC.3 |
| `src/ipc/admission.rs` | §12.2 | S1.IPC.3 |
| `src/ipc/conn.rs` | `Connection`: non-blocking read/write, `LineBuffer`, `recvmsg` fds, output queue and byte counts, rate bucket, state (`Admitting`/`Open`/`Closing`) | S1.IPC.3 |
| `src/ipc/server.rs` | `IpcServer`: request parsing, `authorize`, the dispatch loop, replies, async job table, `sync`, `batch`; generic over `trait Dispatcher` so tests use a fake | S1.IPC.3 |
| `src/ipc/publisher.rs` | `Model`, `Publisher`, marks, diff, per-connection pending sets and FIFOs (§10) | S1.IPC.5 |
| `src/ipc/model.rs` | building `skarn_ipc::model` objects from Skarn's state (`WindowFacts` → `Window` pure part, unit-tested) | S1.IPC.4 |
| `src/ipc/host.rs` | `impl Dispatcher for Skarn`: queries | S1.IPC.4 |
| `src/ipc/window_data.rs` | `IpcWindowData` in each window's user data | S1.IPC.4 |
| `src/ipc/actions.rs` | `Skarn::run_action`, `ActionContext` (§9.5) | S1.IPC.2 (moves today's), S1.IPC.6 (the rest) |
| `src/ipc/binds.rs` | runtime binds (§16) | S1.IPC.14 |
| `src/ipc/icons.rs` | icon descriptor, `IconService`, thread `skarn-icons`, cache (§14) | S1.IPC.13 |
| `src/ipc/shot.rs` | `screenshot`, `pick-color`, `pick-window` glue (§15) | S1.IPC.15 |
| `src/ipc/tests.rs` | harness (§22) | all |
| `src/synthetic/{mod,keymap,virtual_keyboard,virtual_pointer,typist,tests}.rs` | §13 | S1.IPC.9–11 |
| `src/x11_helper.rs` | thread `skarn-x11` (§14.5) | S1.IPC.12 |
| `src/ui/pick_window.rs` | the pick-window dialog | S1.IPC.15 |

### 19.2 `IpcState`

```rust
pub struct IpcState {
    config: IpcConfig,
    /// None while off (disabled, or the runtime directory was refused).
    socket: Option<IpcSocket>,
    pub(crate) server: IpcServer,          // connections, jobs, subscriptions
    pub(crate) publisher: Publisher,
    pub(crate) client_binds: ClientBinds,
    pub(crate) icons: IconService,
    admission: AdmissionPool,
    own_mnt_ns: String,
    // Window.created_seq and focus_seq come from WM.2's `listing_serial` and `window::focus_stamp` (Contract A12).
    /// The active window (I14).
    active_window: Option<Window>,
}
impl IpcState {
    pub fn path(&self) -> Option<&Path>;
    pub fn touch_window(&mut self, window: &Window);
    pub fn touch_windows(&mut self);
    pub fn touch(&mut self, topic: Topic);
    pub fn notify(&mut self, event: Event);           // notifications: custom, screenshot-taken, bind-triggered
}
```

`Skarn` gains `pub ipc: IpcState` and `pub synthetic: SyntheticInput` (constructed in `Skarn::new`,
`src/state.rs:402-535`; `SyntheticInput::new(&dh, &config.input)` creates the two globals inside itself, per the
subsystem ownership rule D7 of the portal contract).

### 19.3 Marks at event sites (append-only lines)

> **Contract (A11).** Where 01 §16.3's hooks cover a site (window opened or changed, focus changes, workspaces,
> output power, lock, idle inhibition) the mark is a line in the hook's body, not at the site: `src/shell.rs` is
> not edited for marks. `on_config_reloaded` (IPC.5), `on_ipc_connection_closed` (IPC.3) and `on_modal_changed`
> (IPC.9) are new hooks. The remaining rows (layers, keyboard, cursor, input devices, icons) stay as written.

| Site | Call |
|------|------|
| `SeatHandler::focus_changed` (`src/state.rs:1200`) | `self.ipc_focus_changed(focused)`: active window, `focus_seq`, `last_focused_ms`, urgency cleared, `touch(Focus)` |
| `hooks::on_window_closed` (`src/hooks.rs:22`) | `self.ipc_window_closed(window)` (jobs targeting it fail, X11 `Forget`, active window cleared) |
| toplevel root commit (`shell::handle_commit`, `src/shell.rs:1562`) and X11 `configure_notify`/`property_notify` | `self.ipc.touch_window(&window)` |
| `map_window`, `minimize_window`, `restore_window`, `maximize_window`, `unmaximize_window`, `fullscreen_window_request`, `unfullscreen_window`, `focus_window`, `activate_only` (`src/shell.rs`, `src/state.rs:661`) | `touch_window` |
| move/resize grab motion and end (`src/shell.rs:406-580`) | `touch_window` (geometry throttle, §10.4) |
| `apply_config`, `layout_outputs`, `fixup_window_positions` (`src/backend/apply.rs:238-262`), `hooks::on_output_added/removed` | `touch(Outputs)`, `touch_windows()` |
| `layer.rs`: new layer surface, `layer_destroyed`, `handle_commit` (`src/layer.rs:250`) | `touch(Layers)` |
| `pointer_motion_*` | `touch(Cursor)` (only counted when a `cursor` subscriber exists) |
| after `keyboard.input` in `keyboard_key`, `apply_keyboard_layout`, `switch-keyboard-layout` | compare layout index and LEDs with the last → `touch(Keyboard)` |
| `apply_input_config` (`src/config/mod.rs`) | `touch(Binds)`; `client_binds.revalidate` |
| `reload_config` (`src/config/mod.rs:1165`) | new hook `on_config_reloaded(&Result<(), String>)` → `touch(Config)` |
| `hooks::on_capture_sessions_changed` (`src/hooks.rs:56`) | `touch(Capture)` |
| libinput `DeviceAdded`/`DeviceRemoved` (`src/backend/mod.rs:345-365`) | `touch(Input)` |
| `refresh_window_icon` (`src/decor/mod.rs:1117`), X11 icon events, a new desktop index | `self.ipc_icon_inputs_changed(window)` |
| WS `on_workspaces_changed` (§25.1) | `touch(Workspaces)`, `touch_windows()`, `touch(Focus)` |
| PROTO `on_session_lock_changed`, idle changes (§25.3) | `touch(Session)`, `synthetic_refresh()` |
| `ui_open`/last dialog closed (`src/ui/mod.rs:1495`) | `synthetic_refresh()`, `touch(Focus)` |

Outputs are rebuilt on every turn that has a subscriber of `outputs` or `focus` (HDR auto mode, VRR and power change
inside the backend without a hook; with ≤ 4 outputs this costs microseconds).

### 19.4 New shared state

* **`ClientRole::Typist`** (`src/client.rs:60-70`); `ClientClass::of` maps it to `Denied` (`src/capture/policy.rs:78-86`:
  no capture globals, no toplevel list); `Display` prints `typist`.
* **`ClientState`** gains `pid: Option<u32>` and `pidfd: Option<OwnedFd>` (§12.6).
* **Urgency** (`src/window.rs`, **WM.2's**, Contract A12): `pub fn is_urgent(window: &Window) -> bool`, `pub fn
  set_urgent(window: &Window, urgent: bool) -> bool` (changed?) in a `Cell<bool>` of the window's user data. Writers: X11 `WM_HINTS` urgency
  (`property_notify` for `WmWindowProperty::Hints`, `src/xwayland.rs:546`, `X11Surface::hints().urgent`), PROTO's
  xdg-activation, `set-window-urgent`; cleared when the window becomes active. Each write that changes it calls
  `ipc.touch_window`; WS derives workspace urgency from it.
* **`IpcWindowData`** (user data of each window, `src/ipc/window_data.rs`): `initial_title`, `initial_app_id` (set
  when the window is first seen listed), `tags: BTreeSet<String>`, `icon: IconState { serial, descriptor, x11:
  Vec<Arc<X11Icon>> }`, `x11_pid: Option<u32>`. (`created_seq`, `focus_seq` and `last_focused_ms` come from WM.2's
  `listing_serial`, `window::focus_stamp` and `window::last_focused`, Contract A12.)

### 19.5 Capture accessors (`src/capture/mod.rs`)

```rust
pub struct CaptureSessionSummary {
    pub id: u64,                    // assigned at session creation (a counter in CaptureState)
    pub cursor: bool,               // a cursor session
    pub source: CaptureSource,      // Output / Toplevel / Workspace (= "all-outputs" on the IPC)
    pub client: Client,
    pub started: Duration,          // clock time
}
impl CaptureState {
    pub fn session_summaries(&self) -> Vec<CaptureSessionSummary>;
    pub fn stop_session(&mut self, id: u64) -> bool;
    pub fn is_captured(&self, identifier: &str) -> bool;
}
```

`portal` in `CaptureSession` = the client's role is `Portal`.

### 19.6 Output power (`src/backend/power.rs`)

> **Contract (A7).** Not built here: WM owns DPMS (01 §11, `src/power.rs`, WM.14, with `PowerCause` in place of
> `PowerOwner`), the wake rule is the `on_user_activity` body (A8), and this area only adds the
> `Output.power` field, updated from the hook `on_output_power_changed`. The text is kept as the record of the
> requirements it states.

* `Surface` (`src/backend/surface.rs`) gains `power: Power` (`On`, `Off { by: PowerOwner }`, `PowerOwner = Ipc |
  Protocol`).
* `pub fn set_output_power(&mut self, output: &Output, on: bool, by: PowerOwner) -> Result<(), PowerError>`:
  * **off:** `DrmOutput::with_compositor(|c| c.clear())` ("DPMS state to off, disabling all planes", [SKG] §2 on
    `smithay:backend/drm/compositor/mod.rs:4062-4077`); the surface stops scheduling renders
    (`schedule_repaint_output` is a no-op while off); frame callbacks of surfaces on that output are sent from a
    `DPMS_FRAME_INTERVAL` = 1 s timer so clients blocked on them keep running slowly; capture sessions of the output get
    no frames.
  * **on:** `power = On`, `reset_buffers`, `schedule_repaint_output`: the next `render_frame` + `queue_frame` commits a
    full frame, which re-enables the CRTC.
  * `PowerError::{NoSuchOutput, Drm(String)}` → `no-such-output` / `io-error`.
* **Wake:** `keyboard_key`/`pointer_*` with `InputSource::Physical` (and virtual devices, §13.4) call
  `wake_outputs()` when any output is off: every output turned off is turned on.
* `Output.power` reflects it; PROTO's wlr-output-power-management (if built) calls the same function with
  `PowerOwner::Protocol`.

### 19.7 Runtime output overrides

`Skarn` gains `output_overrides: HashMap<String, OutputConfigPatch>` (every `OutputConfig` field as `Option`);
`Skarn::output_config(name)` (`src/backend/apply.rs:227-234`) merges it over the configured entry. `configure-output`
stores the patch and runs the steps of `apply_config` that concern outputs (`apply_output_config` of the output's device,
`layout_outputs`, `fixup_window_positions`, `update_xwayland_scale`); `reload_config` clears every override first.

### 19.8 Threads

| Thread | Started | May block on | To the main thread |
|--------|---------|--------------|--------------------|
| main (calloop) | – | nothing a client controls: bounded CPU; the existing synchronous paths (config file read, modesets) stay as they are | – |
| `skarn-ipc-admit` (≤ 4) | first slow-path admission | `/proc/<pid>/root` of a peer in another mount namespace (a FUSE root can hang) | `calloop::channel`, 1 s deadline timer |
| `skarn-icons` | `start_ipc` | `.desktop` scans, theme lookups, image decoding, PNG encoding and writing | `calloop::channel` |
| `skarn-x11` | `xwayland_ready` | X11 round trips (a server grab by an X client stalls it) | `calloop::channel`; commands by `mpsc` + a wake pipe |
| `skarn-typist` | first `type`/`send-keys` | Wayland round trips to Skarn; sleeping between keys | `calloop::channel` |
| SHOT's workers | SHOT | encoding, file and fd writes | SHOT's |

No thread ever waits for the main thread while the main thread waits for it: the main thread only sends (non-blocking
`mpsc`) and receives through calloop channels. The typist's round trips are served by the main loop like any client's.

### 19.9 Startup and shutdown

`backend::run` (`src/backend/mod.rs:252-296`): `apply_config` → `apply_input_config` → `start_xwayland` →
**`start_ipc`** (socket, icon thread and index scan, `SKARN_SOCKET` in `child_env`) → `start_portal` → config watch →
`arm_startup_gate`. Main loop: … `refresh_focus` → `capture_refresh` → **`ipc_refresh`** (which also runs
`synthetic_refresh`) → `color_management.flush_information` → `reap_children` → `flush_clients`. Shutdown: **`stop_ipc`**
(shutdown events, 100 ms best-effort flush, unlink) → `stop_portal` → `restore_session_env` → backend shutdown.

---

## 20. Coverage check

### 20.1 Against the merged capability matrix ([COMP] §7)

✓ = provided (where), ~ = partly, ✗ = left out (why).

**7.1 Windows: query and properties**

| Row | Skarn |
|-----|-------|
| List windows | ✓ `windows`, topic `windows` |
| Focused window | ✓ `focused-window`, `focus`, `Window.focused` |
| Get window by id | ✓ `window` |
| Interactive pick | ✓ `pick-window` |
| Stable id | ✓ ext-foreign-toplevel identifier (I11) |
| Title / app id | ✓ plus `initial_*` |
| PID | ✓ with `pid_source` |
| Icon | ✓ §14 (beyond every compositor surveyed, [COMP] §8.1) |
| Geometry | ✓ `geometry` and `frame` |
| Workspace / output of window | ✓ |
| Floating / fullscreen / maximized | ✓ (`floating` always true) |
| Minimized | ✓ |
| Urgent | ✓ |
| Pinned / sticky | ✗ not in S1 (Contract A10, U7) |
| XWayland / shell | ✓ `xwayland`, `x11` |
| Focus recency | ✓ `focus_seq`, `last_focused_ms` |
| Tags / marks | ✓ `tags` (IPC-set) |
| Idle inhibiting | ✓ `idle_inhibiting` (PROTO) |
| Extra | ✓ `sandbox`, `stack`, `captured`, `transient_for`, `modal`, size limits, `decorations`; ✗ content type (Skarn has no wp-content-type), ✗ tearing hint (no tearing support) |

**7.2 Windows: actions**

| Row | Skarn |
|-----|-------|
| Focus | ✓ `focus-window` (id, app_id, title; raise; warp) |
| Directional focus / cycle | ✓ `focus-window-direction`, `cycle-window`, `focus-window-previous` |
| Close | ✓ `close-window` |
| Kill | ✓ `kill-window` (signals through pidfds); ✗ click-to-kill mode (xkill-style; `pick-window` + `kill-window` does it) |
| Move | ✓ `move-window`, `centre-window`, `set-window-geometry` |
| Resize | ✓ `resize-window` (px, relative, %) |
| Float toggle | ✗ not applicable: every window floats |
| Fullscreen | ✓ `fullscreen-window`, `toggle-fullscreen` |
| Maximize | ✓ `maximize-window`, `toggle-maximize` |
| Minimize | ✓ `minimize-window`, `restore-window` |
| Pin / sticky | ✗ not in S1 (Contract A10, U7) |
| Opacity | ✗ the renderer has no per-window opacity; with a future window-rules feature |
| Z-order | ✓ `raise-window`, `lower-window`; ✗ always-on-top (Skarn has no window layers) |
| Move to workspace | ✓ |
| Move to output | ✓ |
| Swap | ✗ tiling concept |
| Set window property | ~ `tag-window` only; ✗ arbitrary properties (nothing in Skarn reads them) |
| Urgent set | ✓ `set-window-urgent` |
| Groups / tabs | ✗ not in Skarn |

**7.3 Workspaces**: list ✓, active ✓, switch ✓ (`focus-workspace` with Hyprland selectors, pull semantics), create ✓
(implicit), rename ✓, remove ✓ (automatic, WS), reorder ✗ (numbered: the number is the order), move to output ✓,
special / scratchpad ✓.

**7.4 Outputs**: list and info ✓; focus output ✓; mode ✓ (`configure-output mode`), ✗ custom modes and modelines (the
config has none); scale / transform / position ✓; VRR ✓; DPMS ✓ (`set-output-power`, `power`); enable / disable ✓
(`configure-output enabled`); mirror ✗ (Skarn does not mirror); virtual / headless outputs ✗ (a backend feature, HL);
HDR ✓ (`toggle-hdr`, `configure-output hdr/sdr_white`, `Output.hdr`), tearing ✗ (not supported).

**7.5 Input**: device list ✓ (`input-devices`, read-only); runtime device configuration ✗ (the config file is the
interface; `reload-config` applies it); layouts query ✓; switch ✓; cursor position ✓; warp ✓; synthetic keys ✓ (`key`,
`send-keys`); clicks / scroll ✓; type ✓; list keybinds ✓; runtime binds ✓ (client-owned); invoke a named action ✓
(`action`); submaps / modes ✗ (Skarn has no bind modes; if they come, a `bind-mode-changed` event); shortcut-inhibit
toggle ✗ (the protocol's inhibitors are per application, PROTO).

**7.6 Config**: reload ✓; get option ✓ (`config-get`); set option at runtime ✗ except outputs (I31: the file is the
source of truth; a second writer invites drift); schema ✗ for options (`docs` + `--check-config`; the IPC's own schema
✓); errors ✓ (`config`, `config-changed`, `config-error`); eval / scripting ✗ (no scripting language in Skarn); plugins ✗
(none).

**7.7 Session, layers, capture, misc**: exit ✓; lock state ✓ (`session`, PROTO); idle inhibit ✓ (state, and control
through `inhibit-idle`, Contract A20), force idle ✗; layer surfaces ✓; screenshot ✓; screenshot
event ✓; screencast state ✓ (`capture-sessions`, `stop-capture`, `stop-sharing`); colour picker ✓; version ✓; OSD /
notifications ✗ (`notify-send`; the shell has a notification server); custom events / barrier ✓ (`emit-event`,
`custom`, `sync`); overview ✗ (Skarn has none); spawn ✓; show desktop ✗ (a batch of `minimize-window` does it).

**7.8 Events**: window opened / closed / focus / title / moved / geometry / states ✓; workspace created / destroyed /
activated / renamed / moved / urgent / special ✓ (as `workspace-*` with `changed`); output added / removed / changed ✓
(niri has none); keyboard layout ✓; input device hotplug ✓; submap ✗ (no modes); binding fired ✓ (`bind-triggered`);
config reloaded ✓; layers ✓; screencast / screenshot ✓; lock ✓ (`session-changed`), shutdown ✓; custom ✓.

**7.9 Transport**: every property is at least as good as the best column: JSON lines (niri), pipelining and shared
connections (sway), full snapshot (niri), coalescing instead of disconnection (none), additive compatibility promise
(niri), schema (niri), peer admission and classes (none of the three).

### 20.2 Against the consumers' needs ([CONS] §2.8)

Window fields: all Must/Should/Nice rows present (`id`, identifier = `id`, `app_id`, `initial_*`, `title`, `pid`,
`xwayland`, `geometry` + `frame`, `workspace`, `output`, `floating`, `fullscreen`/`maximized`/`minimized`,
`focused`/`urgent`, `focus_seq`, `stack`, `visible`, `tags`, `icon`, `sandbox`; `pinned` is a follow-up, A10). Workspace fields: all
(`id`, number/index, `name`, `output`, `active`, `focused`, `urgent`, `last_window`, `windows`, `has_fullscreen`,
`persistent`). Output fields: all (name, description, make/model/serial, logical rect, mode, scale, transform,
`focused`, `active_workspace`, `power`, `vrr`, modes, reserved areas = `work_area`; HDR). Other state: cursor with
window-at ✓, keyboard with caps/num lock ✓, binds list ✓ and runtime binds ✓ (modes ✗), layers ✓, capture state ✓,
config ✓. Actions: every row ✓ except screen transition (DMS `DoScreenTransition`, ✗: Skarn has no transition renderer).
Batch ✓.

Lessons: L1 snapshot + whole objects ✓; L2 opaque never-reused ids ✓; L3 identifier = id ✓; L4 typed, versioned,
stable request syntax ✓; L5 reply after completion, optional clipboard ✓; L6 focus raises unless told not to ✓; L7
stacking and window-at ✓; L8 batching and request ids ✓; L9 asynchronous server, bounded per subscriber ✓ (better: no
event loss for state); L10 `watch` ✓; L11 global logical geometry plus scale and transform ✓; L12 runtime binds and bind
listing ✓.

### 20.3 What the Quickshell port needs ([PORT] §3b), all covered

`windows`/events (C1, H12–H15), `focus-window`/`close-window` (C2, C3), `cursor` (C4), `set-output-power` (C5),
`focused-output` + `focus` (H1–H4, H6), `workspace.has_fullscreen` (H5), workspaces with pull semantics (H7–H10, or
ext-workspace through PROTO), `Window.pid` and `xwayland` and `icon` (replacing `window-icon.py`), `focus_seq` (the
`focusHistoryID` sort), urgency.

---

## 21. Work packages

> **Contract (00 §2).** 00 §2.2 is the binding package table (with lanes, hot files and waves); this section keeps the
> detail. Changes: IPC.1 adds `bind.rs` (with `Unbind`), `pointer_only()` and edition 2024; IPC.2 compiles the bind
> flags; IPC.3 adds `SKARN_EXE`, `[general] env`, `IpcState::{new_job, complete}` and `on_ipc_connection_closed`;
> IPC.4 has no urgency store and no `config-get`, and reads WM.2's placeholders for the lock, power and idle state
> (A31); IPC.6 has no workspace or pin actions and depends on WM.4; IPC.7 is `config-get` plus `configure-output`
> (DPMS is WM.14's); IPC.8 applies no default timeout to replies that wait for the user (A35); IPC.9 builds on
> TEST.2's refactor and tests the gate in the seat harness; IPC.11 keeps the typist out of user activity; IPC.13
> adds the pushed icon `path`; IPC.14 owns the end-to-end IPC-9; IPC.15 uses SHOT's API with `decorations` and
> `hide_caller` (A36); IPC.16 writes `docs/IPC.md` only (README and ARCHITECTURE are DOC.1's). Scenarios of
> packages that cannot own them are TEST.8's (00 A32).

### 21.1 Rules, lanes and hot files

* Ids are `S1.IPC.<n>`. A package is done when its acceptance passes, `cargo test --workspace` and `cargo clippy
  --workspace --all-targets --all-features` are clean, `skarn --test-renderer` stays green where it touches the backend,
  and every config key it adds is in `config.example.toml`. Only touched lines are formatted (no `cargo fmt` over the
  tree).
* **Lanes** (packages within a lane are sequential):
  * **A** crate and CLI: `S1.IPC.1 → S1.IPC.8`
  * **B** server: `S1.IPC.2 → S1.IPC.3 → S1.IPC.4 → S1.IPC.5 → {S1.IPC.14, S1.IPC.15}`
  * **C** actions and backend: `S1.IPC.6 → S1.IPC.7` (after S1.IPC.4)
  * **D** input: `S1.IPC.9 → S1.IPC.10 → S1.IPC.11` (after S1.IPC.3)
  * **E** X11 and icons: `S1.IPC.12` (any time) `→ S1.IPC.13` (after S1.IPC.4)
  * `S1.IPC.16` last.
* **Hot files** of this area (serialise, or append-only (A)):

| File | Packages | Kind |
|------|----------|------|
| `Cargo.toml`, `Cargo.lock` | .1, .2, .3, .11, .13 | (A) |
| `src/config/mod.rs`, `config.example.toml` | .2, .3, .4, .5, .6, .10, .14 | serialise |
| `src/input.rs` | .2, .7, .9, .14 | serialise |
| `src/state.rs` | .3, .4, .6, .9 | serialise |
| `src/main.rs` | .2, .3, .8, .9, .12 | (A) for `mod` lines; .8's dispatch serialise |
| `src/shell.rs` | .5, .6 | serialise |
| `src/xwayland.rs` | .4, .5, .12 | serialise |
| `src/backend/{mod,apply,surface}.rs` | .3, .5, .7 | serialise |
| `src/hooks.rs` | .4, .5, .15 | (A) |
| `src/ui/mod.rs` | .5, .9, .15 | serialise |
| `src/decor/{mod,icons}.rs` | .13 | – |
| `ipc/src/action.rs` | .1 (creates), WS and SHOT (their variants' semantics) | (A) new variants only |

Other areas' packages that edit the same files (WS: `src/shell.rs`, `src/state.rs`; PROTO: `src/state.rs`,
`src/input.rs`) are ordered by the S1 contract.

### 21.2 Packages

| Id | Package | Files | Depends on | Acceptance (all runnable without a live session unless marked "manual") |
|----|---------|-------|------------|------------------------------------------------------------------------------------------|
| S1.IPC.1 | `skarn-ipc` crate: wire, requests and replies, `Action` with its three forms and every variant of §9 (WS's and SHOT's included, as shapes), argument types with `FromStr`, model, events, errors, classes, `discover`, `Replica` | `ipc/{Cargo.toml, src/{lib,wire,request,action,model,event,error,class,socket,replica}.rs, tests/{golden,action_syntax,replica,discover}.rs, tests/golden/*.jsonl}`, root `Cargo.toml` (member) | – | `cargo test -p skarn-ipc`: every method, action, event and object round-trips against golden JSON lines; all three action forms in JSON and in TOML (toml dev-dep); every bind in `config.example.toml` and every bind spelling in `src/config/mod.rs` tests parses to the expected variant; unknown request fields rejected, unknown reply fields/events/enum values accepted (`Unknown`); `Action::class`/`Request::class` exhaustive; `Replica` applies a snapshot then deltas; `discover` with a fake environment (all four rules) |
| S1.IPC.2 | Actions shared with `[binds]`; `run_action` moves to `src/ipc/actions.rs` with `ActionContext`/`ActionStart` (the existing actions only; the others answer `unsupported` until S1.IPC.6) | `src/config/mod.rs`, `src/input.rs`, `src/ipc/{mod,actions}.rs` (new, minimal), `src/main.rs`, `Cargo.toml` | .1 | existing `src/config` and `src/input` tests pass with type-path changes only; `{ spawn = "kitty", bogus = 1 }` still fails with line and column; `skarn --check-config config.example.toml` passes and prints the same binds; manual: a session's binds behave as before |
| S1.IPC.3 | Server core: runtime-dir checks, socket, admission (fast and slow path, worker, deadline), connections, framing, limits, fds, classes and `authorize`, `[ipc]` config and reload, `hello`/`version`/`permissions`/`sync`/`batch`/`action` plumbing behind a `Dispatcher` trait, audit log, `SKARN_SOCKET`, start/stop order; `ClientState.pid/pidfd` | `src/ipc/{mod,socket,admission,conn,server,tests}.rs`, `src/state.rs`, `src/backend/mod.rs`, `src/config/mod.rs`, `config.example.toml`, `src/client.rs`, `src/main.rs`, `Cargo.toml` (`serde_json`) | .1, .2 | harness of §22 with a fake dispatcher and a temporary 0700 `XDG_RUNTIME_DIR`: refused runtime dirs (0755, symlinked `skarn/`, foreign owner through an injectable `fstat`), stale socket replaced, a live one refused, unlink only of our inode; fast-path admission of a socket pair (host); slow path on fixture proc trees (Flatpak with app id, Snap cgroup, `EACCES`, `ENOENT`, a worker that never answers → refused after 1 s with a fake clock); `sandboxed_read` grants read only; framing (CRLF, 64 KiB cap closes, invalid UTF-8, empty lines), pipelined replies in order, `MAX_PIPELINED` pauses reading, `permission-denied` per class, `hello` major mismatch closes, batch permission all-or-nothing and `stop_on_error`, `sync` after the turn's events, request bucket, an fd sent with a request is claimed, unclaimed fds closed; audit lines captured by a test subscriber; `child_env` contains `SKARN_SOCKET` |
| S1.IPC.4 | Model and queries: `IpcWindowData`, active window (I14), focus history, urgency store (+ X11 WM_HINTS), every object of §7 and every query of §8.2 (`window-at`, `config-get` with `Serialize` on the config types), capture accessors | `src/ipc/{model,host,window_data}.rs`, `src/window.rs`, `src/xwayland.rs`, `src/state.rs`, `src/hooks.rs` (A), `src/capture/{mod,session}.rs`, `src/layer.rs`, `src/config/mod.rs` + `src/decor/`, `src/color/`, `src/backend/vrr.rs` (`Serialize` derives) | .3 | unit tests of the pure builders (`WindowFacts → Window`): `frame` vs `geometry` for server-decorated, client-decorated and fullscreen windows; the output of a window across two outputs; a layer holding the keyboard keeps the active window; a focus bounce within one turn changes nothing; `focus_seq` order; urgency cleared on activation; config → JSON → config round trip of `config.example.toml`; capture session ids; manual: `skarn msg windows` ids equal `lswt`'s |
| S1.IPC.5 | Event stream: publisher, marks at the sites of §19.3, diff and `changed`, batch order, geometry throttle, cursor rate, pending sets, notification FIFO, `events-lost`, stall close, `subscribe`/`unsubscribe`, snapshot atomicity | `src/ipc/{publisher,mod,server}.rs`, mark lines in `src/shell.rs`, `src/layer.rs`, `src/xwayland.rs`, `src/backend/{mod,apply}.rs`, `src/config/mod.rs`, `src/hooks.rs` (A), `src/ui/mod.rs` | .4 | property test with a fake model: random histories (opens, changes, moves between workspaces and outputs, closes, output and workspace removal and return) × random reader stalls → after every `done` the `Replica` equals the model, no reference dangles, no removal of an unseen object, order of §10.3 holds; FIFO overflow gives the exact `events-lost` count; `changed_fields` names every field (checked against a `serde_json::Value` diff); stall timeout with a fake clock; `#[ignore]` benchmark: 100 unchanged windows ≤ 20 µs |
| S1.IPC.6 | Window, workspace (WS delegation, `unsupported` until WS), output focus, keyboard-layout and session actions; `kill-window` by pidfd (X11 after .12); `spawn` with `cwd`/`env`; `emit-event` and the `custom` topic | `src/ipc/actions.rs`, `src/shell.rs`, `src/state.rs`, `src/config/mod.rs` | .2, .4 (.12 for X11 kill) | unit tests: direction scoring on fixture rectangles (ties, none), `Dimension` resolution with limits, selector precedence, move/resize arithmetic; the action → class table; manual: `docs/IPC.md` action checklist run on a TTY session |
| S1.IPC.7 | Output power (DPMS, wake, frame-callback timer) and `configure-output` overrides | `src/backend/{power (new),surface,apply,mod}.rs`, `src/input.rs`, `src/ipc/actions.rs` | .6 (.9 for source-aware wake; before it, the adapters call `wake_outputs`) | unit tests: override merge and reset on reload, wake policy per `InputSource`; manual on the NVIDIA machine: `skarn msg set-output-power off` blanks every output, a key wakes them, a screencast gets no frames while off and resumes; `configure-output output=DP-1 scale=1.25`, then a reload restores the configured scale |
| S1.IPC.8 | `skarn msg`, the blocking client with fd passing, `watch`, `main.rs` dispatch, cargo runner | `ipc/src/{client.rs, cli/{mod,parse,human}.rs}`, `ipc/tests/cli.rs`, `src/main.rs`, `tools/cargo-runner.sh` | .1 (live use: .3) | `cargo test -p skarn-ipc --features cli` against an in-crate fake server (a thread with a `UnixListener` in a temp dir): every command sends the expected request; positional, `field=value` and JSON arguments; exit codes 0–4; `-o -` refused when stdout is a terminal (injectable check), and sends the fd otherwise (the fake server writes through it); `watch` prints only when the projection changes; `sh tools/cargo-runner.sh /bin/echo msg x` with `CARGO=false` execs without calling cargo |
| S1.IPC.9 | Synthetic core, `src/input.rs` refactor into source-aware functions, IPC `pointer-*`/`key`/`release-input`, gate and release rules, rates, activity rules | `src/synthetic/{mod,keymap,tests}.rs`, `src/input.rs`, `src/state.rs`, `src/ipc/actions.rs`, `src/ui/mod.rs`, `src/main.rs` | .2, .3 | fake-clock tests of the buckets and the flood guard; closing the gate releases every source's keys and buttons; `resolve_chord` on keymaps compiled in the test (us, se, de with AltGr: `@`, `€`); TestState seat harness: a synthetic key with `binds: false` reaches the client and fires no bind, with `binds: true` fires it with the connection's classes (a `spawn` bind refused without `exec`), a VT keysym is forwarded not acted on, a closed connection releases held keys and buttons (the client sees the releases); the existing `seat_tests` and input tests pass unchanged |
| S1.IPC.10 | Gated Smithay virtual keyboard, in-tree `zwlr_virtual_pointer_v1` v2, `[input] virtual_devices` | `src/synthetic/{virtual_keyboard,virtual_pointer,mod}.rs`, `src/config/mod.rs`, `config.example.toml` | .9 | TestState protocol harness (wayland-client): globals visible to a regular client, not to sandboxed, dialog or role-less (XWayland stand-in) clients, gone after `virtual_devices = false`; pointer motion, absolute motion with and without an output, buttons and axis frames reach the test surface; `invalid_axis` and `invalid_axis_source`; destroy releases buttons; keyboard keys reach the focused surface and are dropped while the gate is closed; destroying a keyboard with a key held bounces the focus (the client sees leave then enter); 20 001 keys in a second kill the client |
| S1.IPC.11 | The typist; `type` and `send-keys` | `src/synthetic/typist.rs`, `src/client.rs` (`ClientRole::Typist`), `src/capture/policy.rs`, `src/ipc/actions.rs`, `Cargo.toml` (`wayland-client`, `wayland-protocols-misc` client) | .10 | harness: the focused test client decodes the typist's keymaps and keys with xkbcommon into exactly `"Hé€ 😀\nx\ty"`; a text with 300 distinct characters uses two keymaps; `send-keys ctrl+shift+t` is modifiers 0x5, `t`, modifiers 0; closing the connection mid-job releases the held key; `window` moves the focus to it and back; pacing within ±50 % of `delay_ms` (loose) |
| S1.IPC.12 | X11 helper thread: `_NET_WM_ICON`, XRes pid, `XKillClient` | `src/x11_helper.rs` (new), `src/xwayland.rs`, `src/main.rs` | – | `parse_net_wm_icon` unit tests (several sizes, truncated data, zero and > 1024 sizes, the 16-image cap); `#[ignore]` test with `SKARN_TEST_X11_DISPLAY` set to any X server: a test window's `_NET_WM_ICON` arrives, a change arrives again, the XRes pid of the test's own window is the test's pid |
| S1.IPC.13 | Icons: descriptor, shared desktop index on `skarn-icons`, sandbox-id-first matching, X11 order, `window-icon` PNGs, content-addressed cache and GC, events; titlebars on the same chain | `src/ipc/icons.rs`, `src/decor/{icons,mod}.rs`, `src/ipc/{model,host}.rs`, `Cargo.toml` (`sha2`) | .4 (.12 for X11 pixels; without it `x11-icons` is absent) | fixture data and theme directories: the sandbox id beats a heuristic match; X11 prefers an entry, falls back to pixels; `name` vs `file`; `desktop_id` and `desktop_file`; PNGs from a buffer, a PNG theme icon, an SVG theme icon and an X11 image; equal inputs → equal path, different → different; no temp file left; GC with a fake clock; `serial` increments on every input change; a miss rescans at most every 30 s; the existing `decor` tests pass |
| S1.IPC.14 | Runtime binds | `src/ipc/binds.rs`, `src/input.rs`, `src/config/mod.rs`, `src/ipc/server.rs` | .5, .9 | `KeyFilter` unit tests in the style of `src/input.rs`'s: order `[binds]` > runtime > portal; plain letters and Shift+letter refused; modifier-key binds do not swallow the key; conflicts both ways with config binds and portal grabs; a reload revokes; disconnect removes; `bind-triggered` only to the owner; nothing while a dialog is up |
| S1.IPC.15 | `screenshot`, `pick-color`, `pick-window` | `src/ipc/shot.rs`, `src/ui/{pick_window (new),mod,color_picker,preview}.rs`, `src/hooks.rs` (A) | .3, .5; SHOT's `screenshot_start` (§15.4) | with a fake SHOT behind a trait: the reply comes only after the fake completes; `fd: true` without an fd → `invalid-params`; `capture-denied` under `clients = "portal"` for non-interactive targets, allowed for `interactive`; `busy` and the rate limit; a closed connection cancels; `screenshot-taken` reaches `capture` subscribers without `text`; `--ui-preview` renders the pick-window dialog with pixel checks |
| S1.IPC.16 | Documentation: `docs/IPC.md` (socket, wire, versions and changes, every method, action, event and object, security, examples, the QML recipe of §17.7), `config.example.toml`, README, ARCHITECTURE, `skarn msg --help` | docs | all | review; `skarn --check-config config.example.toml`; a test finds every method, action and event name of `skarn-ipc` in `docs/IPC.md` |

### 21.3 Milestone test (human, TTY session)

> **Contract.** The user's checklist is 00 §3.2 (T19–T24 carry these items).

`qs -c skarn` starts from `[general] startup` and finds `SKARN_SOCKET`; its task bar, workspaces and focused-output logic
run on the event stream (restarting `qs` resyncs); `skarn msg windows` ids equal `lswt`'s and `grim -T` accepts them;
`skarn msg -j event-stream` shows opens, title changes, focus, workspace switches and a monitor unplug; `skarn msg
focus-workspace 3` from another output pulls the workspace; `wtype 'héllo €'`, `wlrctl pointer click` and `skarn msg type
'naïve 😀'` type into a terminal, and do nothing while the screencast picker or the lock screen is up; killing wtype
mid-key leaves no stuck key; `skarn msg set-output-power off` then a key press; `skarn msg screenshot focused-output -o - | satty
-f -`; a Flatpak shell with `--filesystem=xdg-run/skarn` is refused (log line with its app id); an Alt-Tab switcher built on
`register-bind`; window icons of Firefox (Flatpak), Chromium PWAs (toplevel buffers) and a Proton game (`_NET_WM_ICON`)
are right in the bar and in the titlebars.

---

## 22. Testing without a live session

| Layer | What runs | How |
|-------|-----------|-----|
| Types | `skarn-ipc` alone | pure `cargo test -p skarn-ipc`; golden JSON lines under `ipc/tests/golden/` are the wire contract (a change there is a wire change and must follow §5) |
| Server engine | connections, framing, admission, classes, batches, publisher | `IpcServer` and `Publisher` are generic over a `Dispatcher` / model source; tests drive a real calloop `EventLoop<TestState>` with real Unix sockets in a temporary 0700 `XDG_RUNTIME_DIR` and a fake dispatcher; `/proc` checks take a `proc_root` so fixture trees stand in for Flatpak/Snap peers; clocks are injected |
| Wayland | virtual keyboard, virtual pointer, typist, key filter | `TestState` compositors with Smithay's seat and wayland-client clients over socket pairs, the pattern of `src/ui/seat_tests.rs:1-20` and `src/capture/tests.rs:1-20`; the typist runs its real thread against the test compositor |
| Files | icon cache, desktop index, themes | fixture directories; `DesktopIndex::scan` already takes its directories |
| Other areas | WS, SHOT, PROTO | the IPC reaches them through narrow functions (§25); tests use fakes; until an area lands, its IPC paths answer `unsupported` and are tested for that |
| X11 | `_NET_WM_ICON` parsing | pure tests; the live test is `#[ignore]` behind `SKARN_TEST_X11_DISPLAY` (no Xvfb on the machine; `Xwayland` needs a compositor) |
| End to end | everything through the real `Skarn` | with HL's headless backend when the S1 contract schedules it (the input refactor of S1.IPC.9 gives it its input verbs); otherwise the manual milestone test |

---

## 23. Risks

| # | Risk | Mitigation |
|---|------|------------|
| K1 | Smithay 0.7's virtual keyboard keeps one keymap state per seat for all virtual keyboards (`smithay:wayland/virtual_keyboard/mod.rs:157-166`) and does nothing on destroy: two concurrent virtual keyboards (fcitx5 + wtype) interfere, and release relies on the leave/enter bounce | documented; the bounce follows the protocol (keys are released on `leave`); an in-tree implementation becomes possible when Smithay exposes `send_keymap` or with a Smithay upgrade |
| K2 | Keymap churn: every switch between a virtual keyboard's keymap and the seat's sends a keymap to every `wl_keyboard`, and XWayland remaps X | inherent to the wtype method on every compositor; the typist batches keys per keymap |
| K3 | The in-process typist (a Wayland client thread inside the compositor) is new territory | the main thread never waits for it; jobs are cancellable; a dead typist thread is restarted on the next job; the harness tests it |
| K4 | DPMS through `DrmCompositor::clear()` and back is unverified on NVIDIA ([SKG] §12) | WM.14's manual test (Contract A7; 00 §3.2 T25); fallback: keep the CRTC and render black with the backlight untouched |
| K5 | XWayland may refuse the helper's second X connection | the feature `x11-icons` is then absent and icons fall back to `.desktop`; one `warn!` |
| K6 | Diff cost with commit-heavy clients (240 Hz games) and many windows | per-window marks, no rebuild without subscribers, geometry throttle, the 20 µs budget test |
| K7 | Large snapshots are serialised on the main thread | ~1 ms per 200 windows; can move to a worker later without changing the wire |
| K8 | Admission: services with private mount namespaces take the slow path; toolbox/distrobox containers count as host | acceptable: the slow path is bounded, and containers of the user have the user's home anyway |
| K9 | Interfaces with WS, SHOT and PROTO may drift | §25 is the list the contract reconciles; actions of areas not yet landed answer `unsupported` (Contract A22), and the queries read WM.3's accessors (A14) and WM.2's lock, power and idle placeholders (A31), which the owners fill, so no IPC package writes a stub of its own |
| K10 | `skarn_ipc::Action` is edited by several areas | append-only variants, one owner per variant, the exhaustive `class()` test catches omissions |
| K11 | Quickshell's `Socket` does not reconnect ([QS] §2.12) | §17.7 uses a restarted `skarn msg event-stream` process for events |
| K12 | Strict request parsing makes a newer client fail on an older Skarn | `features` and `ipc.minor` let clients adapt; documented in `docs/IPC.md` |
| K13 | Default classes give every unsandboxed process input injection and screenshots | same as every compositor surveyed ([CONS] §3.1); audit log; the hardening profile is one line |
| K14 | An xdg toplevel that remaps with a null buffer gets a new id | documented (§11); rare in practice (a client hiding and showing its window) |
| K15 | The focus bounce also re-sends data-device and primary-selection focus | harmless (same client); tested in S1.IPC.10 |

---

## 24. Decisions the user may want to revisit

> **Contract (U6, 00 §0.4).** All accepted; `hide_caller` is in S1 with the default false (item 12, Contract A36).

1. **All nine classes are on by default** for unsandboxed programs (Hyprland/niri/sway parity). A stricter default would
   be `["read", "window", "cursor"]`.
2. **Sandboxed applications are refused completely**; `sandboxed_read` is an opt-in list for read access.
3. **IPC key presses do not trigger Skarn's binds** unless the request says `binds: true`.
4. **X11 icon order:** `.desktop` icon before `_NET_WM_ICON` (better quality for known apps; Wine games still get their
   own).
5. **Typing pace** 2 ms between key events (about 250 characters a second).
6. **One connection may carry requests and events** (niri forbids it, sway allows it).
7. **Window ids are the 32-character ext-foreign-toplevel identifiers** (strings), not numbers.
8. **Workspace ids and selectors** follow Hyprland (`"3"`, `"special:magic"`, `"+1"`, `"e+1"`, `"previous"`); WS may
   reconcile.
9. **Wake and activity:** any physical input wakes outputs turned off; IPC input and typing never wake them and do not
   count as user activity; virtual devices (remote desktop) do.
10. **Frame callbacks while an output is off** at 1 Hz.
11. **Runtime binds** only on safe chords; binds on a bare modifier key never swallow the key.
12. **IPC screenshots follow `[capture] clients`**; the clipboard and notifications are off unless asked for;
    `hide_caller` defaults to false (KWin: true).
13. **No runtime config writes** except `configure-output`.
14. **Active window under a launcher:** `focus.window` keeps the last window while a layer surface or a dialog has the
    keyboard (Hyprland behaviour).
15. **`close-window` without an id** acts on the window holding the keyboard, so nothing happens while a launcher has it.
16. **No Hyprland IPC emulation**; the port is rewritten against Skarn's IPC.

---

## 25. Interfaces with other areas

> **Contract (00 §1.6).** 00 §1.6 is the binding list. §25.1 is met by 01 §3.17's API (`workspace_infos`,
> `window_workspace`, `managed_windows` for `all_windows`, `focused_output`, `run_workspace_action`,
> `move_window_to_workspace`, `activate_window` and `activate_window_no_raise` for `focus_window_anywhere`, the hook
> `on_workspaces_changed`); `window_pinned` and `set_window_pinned` are not in S1 (A10). §25.2 is met by 03 §3 (A17).
> §25.3: `is_locked()` and the hook `on_lock_changed` (A11); idle through `on_idle_inhibit_changed` and
> `window::inhibits_idle` (A12); activity through `on_user_activity` (A8); DPMS is WM.14's `set_output_power` with
> `PowerCause` (A7).

### 25.1 Required from WS (workspaces)

```rust
pub struct WorkspaceView {
    pub id: String,                  // "3" | "special:magic"
    pub number: Option<u32>,
    pub name: Option<String>,
    pub special: bool,
    pub output: Option<Output>,
    pub home_output: Option<String>,
    pub active: bool,
    pub persistent: bool,
    pub last_window: Option<Window>,
}
pub enum WsError { NoSuchWorkspace(String), NoSuchOutput(String), Invalid(String) }
impl Skarn {
    pub fn workspace_views(&self) -> Vec<WorkspaceView>;
    pub fn window_workspace(&self, window: &Window) -> Option<String>;
    pub fn window_pinned(&self, window: &Window) -> bool;
    /// Every managed window: the space, the minimized ones and those on hidden workspaces. capture_refresh's
    /// toplevel sync must use it too, so hidden windows keep their identifier (I11).
    pub fn all_windows(&self) -> impl Iterator<Item = &Window> + '_;
    /// The "current output" that focus-workspace pulls to.
    pub fn focused_output(&self) -> Option<Output>;
    pub fn set_focused_output(&mut self, output: &Output);
    pub fn focus_workspace(&mut self, target: &WorkspaceRef, output: Option<&Output>) -> Result<(String, Output), WsError>;
    pub fn focus_workspace_previous(&mut self, output: Option<&Output>) -> Result<(String, Output), WsError>;
    pub fn toggle_special_workspace(&mut self, name: &str, output: Option<&Output>) -> Result<(String, Output), WsError>;
    pub fn move_window_to_workspace(&mut self, window: &Window, target: &WorkspaceRef, follow: bool) -> Result<String, WsError>;
    pub fn move_window_to_output(&mut self, window: &Window, output: &Output, follow: bool) -> Result<(), WsError>;
    pub fn move_workspace_to_output(&mut self, workspace: Option<&WorkspaceRef>, output: &Output) -> Result<String, WsError>;
    pub fn rename_workspace(&mut self, workspace: Option<&WorkspaceRef>, name: Option<&str>) -> Result<String, WsError>;
    pub fn set_window_pinned(&mut self, window: &Window, pinned: Toggle) -> Result<(), WsError>;
    /// Makes `window` visible (activating/pulling its workspace, restoring it) and focuses it; used by
    /// focus-window, wlr-foreign-toplevel activate and xdg-activation.
    pub fn focus_window_anywhere(&mut self, window: &Window, raise: bool);
    /// Hook: any workspace was created, destroyed, renamed, moved, activated or changed its window set.
    pub fn on_workspaces_changed(&mut self);   // body: self.ipc.touch(Workspaces); touch_windows; touch(Focus)
}
```

Also from WS: the `WorkspaceRef` grammar of §9.2 (WS resolves it and may extend it); the capture code's
`CaptureSource::Workspace` shown as `all-outputs` (a rename inside the capture code is WS's call, I15).

### 25.2 Required from SHOT (screenshot)

The functions, types and hook of §15.4; the bind action `{ screenshot = <ShotTarget> }` in `skarn_ipc::Action`; its
region tool opened through the modal manager (so `Ui::is_modal()` is true while it is up and it calls
`synthetic_refresh()` when it takes the seat); `memory: true` for `pick-color`.

### 25.3 Required from PROTO (shell protocols)

> **Contract (A11, A31).** The names below are the drafts'; the contract's are `Skarn::is_locked()`, the hook
> `on_lock_changed`, `Skarn::{idle_inhibited, idle_inhibitors, last_activity_ms}` and `window::inhibits_idle`, all
> present from WM.2 (placeholders until WM.13 and WM.15).

| Item | Use |
|------|-----|
| `Skarn::session_locked() -> bool`; hook `on_session_lock_changed()`; call `synthetic_refresh()` right after the lock takes the seat | gate (§13.2), `SessionState.locked`, `Focus.keyboard = "lock"` |
| `Skarn::idle_state() -> (bool /*idle*/, bool /*inhibited*/)`; `Skarn::window_inhibits_idle(&Window) -> bool`; hook on changes | `SessionState`, `Window.idle_inhibiting` |
| `Skarn::user_activity()` (ext-idle-notify `notify_activity`) | called by the input functions per §13.4 |
| xdg-activation: `window::set_urgent(w, true)` when activation is denied; `focus_window_anywhere` when granted | urgency (§19.4) |
| wlr-foreign-toplevel-management: handles created in `created_seq` order in the same sync as the ext list; `activate` → `focus_window_anywhere`; close/maximize/minimize/fullscreen through the same shell functions as the IPC actions | Quickshell pairing ([QS] §4 option b), consistent behaviour |
| wlr-output-power-management (if built): `Skarn::set_output_power(…, PowerOwner::Protocol)` | one DPMS path |

The virtual keyboard and virtual pointer are **this** area's (S1.IPC.10), not PROTO's.

### 25.4 Portal, S2, PORT, HL

* **Portal:** `Supervisor::set_env("SKARN_SOCKET", …)` (existing API). Later: EIS sockets for RemoteDesktop (I26).
* **S2 helper:** uses `skarn-ipc` with the `client` feature (or `wire::LineBuffer` with its own runtime); may be inserted
  by Skarn as a supervised internal connection: `IpcState::insert_internal(stream: UnixStream, name: &str, allowed:
  ClassSet)` (admission skipped; defined here, used by S2).
* **PORT:** consumes the event stream and actions (§17.7); replaces `hyprctl` and `window-icon.py`.
* **HL:** runs the IPC end to end; uses the source-aware input functions of §13.4.

### 25.5 Provided by this area to others

`skarn_ipc` (types, `Action` vocabulary, client, CLI), `Skarn::run_action`, the synthetic-input core,
`Skarn::set_output_power`, `window::{is_urgent, set_urgent}`, `IpcWindowData::focus_seq` (MRU order for `cycle-window`
or a future switcher), the icon descriptor and shared desktop index (titlebars), the X11 helper, `IpcState::notify`
(notifications of other areas), and the marks of §19.3 (`touch_window`, `touch`).
