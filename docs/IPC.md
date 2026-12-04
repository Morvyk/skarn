# The IPC

Skarn has a socket through which programs of the user's session ask it what is on the screens and
tell it what to do: a bar lists windows and workspaces from it, a launcher focuses a window by id,
a script moves the focused window to workspace 4, a clipboard tool takes a screenshot of a region.
It is JSON Lines over a Unix stream socket: one JSON object per line, a request answered by one
reply, and, after `subscribe`, a stream of events on the same connection.

Three things talk to it:

* **`skarn msg`**, Skarn's own command-line client (`skarn msg windows`, `skarn msg
  focus-workspace 3`, `skarn msg -j event-stream`);
* **shells and scripts**, directly on the socket or through `skarn msg --json` (the Quickshell
  port in `~/.config/quickshell/skarn` does the latter, see [Quickshell](#using-it-from-quickshell));
* **Rust programs**, through the `skarn-ipc` crate (`ipc/`), which holds every type of the wire and
  the blocking client `skarn msg` is built on.

The actions the IPC runs are the actions `[binds]` runs, with the same names, fields and spellings,
so this document is also the reference for bindings. How workspaces, bindings, the key filter and
the shell protocols behave is `docs/WORKSPACES.md`; the screenshot tool itself is
`docs/SCREENSHOT.md`; the screen sharing portal is `docs/PORTAL.md`. The design and the decisions
behind the IPC are in `docs/design/shell/` (`00-contract.md` is authoritative, `02-ipc.md` has the
detail). This document describes the IPC as it is built, which differs from the design in a few
places; each is said where it applies.

```text
$ skarn msg windows
$ skarn msg -j focused-window | jq -r .window.title
$ skarn msg focus-workspace 3
$ skarn msg move-window-to-workspace special:magic follow=false
$ skarn msg screenshot region 100,100 640x480 -o shot.png
$ skarn msg --json event-stream windows focus
```

**Contents.** [The socket](#the-socket) · [The wire](#the-wire) ·
[Versions and changes](#versions-and-changes) · [Methods](#methods) · [Objects](#objects) ·
[Actions](#actions) · [The event stream](#the-event-stream) · [Error codes](#error-codes) ·
[Security](#security) · [Synthetic input](#synthetic-input) · [Window icons](#window-icons) ·
[Screenshots and pickers](#screenshots-and-pickers) · [Runtime binds](#runtime-binds) ·
[`skarn msg`](#skarn-msg) · [Using it from Quickshell](#using-it-from-quickshell) ·
[Using it from Rust](#using-it-from-rust) · [Configuration](#configuration) · [Limits](#limits)

---

## The socket

### Where it is

The socket is `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`, for example
`/run/user/1000/skarn/wayland-1.sock`: one per Skarn instance, named after its Wayland socket.
Every program Skarn starts (`[general] startup`, a `spawn` binding or IPC action, the portal) gets
two environment variables:

| Variable | Holds |
|----------|-------|
| `SKARN_SOCKET` | the socket's absolute path; `""` while the IPC is off |
| `SKARN_EXE` | the absolute path of the running Skarn executable (a trailing `" (deleted)"` removed when Skarn was rebuilt in place), so a program can run `"$SKARN_EXE" msg …` when `skarn` is not on `PATH` |

Both are also exported to the session (D-Bus activation and the systemd user manager) with
`[general] export_environment = true`, and put back at exit like every exported variable. Skarn
never reads `SKARN_SOCKET` itself: an inherited value is overridden for its children.

A client finds the socket in this order (`skarn_ipc::discover`, which `skarn msg` uses):

1. `SKARN_SOCKET`, when set and not empty (a relative path is refused);
2. else `$XDG_RUNTIME_DIR/skarn/$WAYLAND_DISPLAY.sock`, when both are set, the runtime directory is
   absolute and `WAYLAND_DISPLAY` has no `/` (whether it exists is left to the connect);
3. else the only `*.sock` in `$XDG_RUNTIME_DIR/skarn/`;
4. else nothing (no socket) or an ambiguity (several: `skarn msg` lists them and asks for
   `--socket` or `SKARN_SOCKET`).

### When it is there

Skarn opens the socket after XWayland is started and before the portal and the startup commands,
so all of them see `SKARN_SOCKET`. Before it is open, and whenever the IPC is off,
`SKARN_SOCKET` is empty.

* **Checks.** The runtime directory must be absolute, owned by Skarn's user and closed to every
  other user (the XDG Base Directory specification's 0700; stricter is fine). `skarn/` inside it is
  created with mode 0700, repaired to 0700 if it is looser, and refused if it is a symbolic link,
  not a directory or someone else's. The socket is mode 0600. A check that fails leaves the IPC
  off with an error in the log: a socket other users could reach would let them drive the desktop.
* **A socket left behind** by a Skarn that crashed is replaced; one that something still listens
  on is never taken over. On exit Skarn removes the socket, but only while the path is still the
  socket it bound, so one instance never removes another's.
* **`[ipc] enable = false`** on a reload: every connection gets `{"event":"shutdown","reason":"disabled"}`
  and is closed once that is written (100 ms at most), the socket is removed and `SKARN_SOCKET`
  becomes `""` in the exported environment. `true` again opens it and exports the path.
* **Exit.** Every connection gets `{"event":"shutdown","reason":"exit"}`, written for at most
  100 ms, then the socket is removed, before the portal stops.

The icon cache (`icons/`) and the screenshot tool's notification thumbnails (`screenshots/`) live
in the same `skarn/` directory.

---

## The wire

### Framing

* Each message is one JSON object on one line, UTF-8, ended by `\n`. JSON escapes control
  characters, so a newline never occurs inside a message. A `\r` before the `\n` is accepted and
  empty lines are ignored.
* A line that is not UTF-8 or not a JSON object is answered `parse-error` (with `"id": null`) and
  skipped; the connection stays open.
* A line longer than 64 KiB is answered `request-too-large`, and the connection is closed (its
  framing is lost).
* Skarn writes nothing before the client's first request, except `shutdown` and admission errors.

### Requests

```json
{"id": 7, "method": "window", "params": {"id": "Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv"}}
```

| Key | Type | Meaning |
|-----|------|---------|
| `id` | unsigned integer, string, absent or `null` | echoed verbatim in the reply (`null` when absent); uniqueness is the client's business |
| `method` | string | one of the [methods](#methods); an unknown one is `unknown-method` |
| `params` | object; for `action` also a string | absent means `{}` |

Any other top-level key, a `method` that is missing or not a string, or an `id` of another type is
`invalid-request`. **Skarn is strict about requests:** an unknown or missing params field is
`invalid-params`, with the path in `data.field` when serde names it (`"params.bogus"`), as the
config refuses unknown keys. A client that wants a field added in a later minor version checks
`version.ipc.minor` first.

### Replies

```json
{"id": 7, "ok": {"window": {"id": "Qb3k…", "title": "…"}}}
{"id": 8, "error": {"code": "no-such-window", "message": "no window `Zz9…`", "data": {"id": "Zz9…"}}}
```

`ok` is always an object, so fields can be added. `error` is `{code, message, data?}`: `code` is
one of the [error codes](#error-codes), `message` is for people (its wording is not part of the
protocol), and `data`, when present, is an object with machine-readable details, such as
`{"class":"input"}` for `permission-denied`, `{"field":"params.id"}` for `invalid-params`,
`{"reason":"locked"}` for `input-blocked`, `{"feature":"workspaces"}` for `unsupported`,
`{"retry_ms":40}` for `rate-limited`.

### Events

```json
{"event": "window-changed", "window": {…}, "changed": ["title"]}
{"event": "done", "seq": 1042, "snapshot": false, "time_ms": 81234567}
```

An event line has an `event` key and never an `id`, `ok` or `error` key; a reply never has an
`event` key. Events come only after `subscribe` (and, for a connection's own runtime binds,
`bind-triggered` and `bind-revoked`).

### File descriptors

A request may carry file descriptors (`SCM_RIGHTS`) on the `sendmsg` that sends the first byte of
its line; Skarn accepts up to 4 per `recvmsg`, all close-on-exec. A request whose params say
`"fd": true` takes the oldest descriptor that arrived no later than the end of its line; if none
did, it is `invalid-params` (`data.field = "params.fd"`). Descriptors a line does not claim are
closed once it is handled, and more than 4 unclaimed ones are closed as they arrive. Only
`screenshot` takes one in protocol 1.0: the PNG is written to it (a pipe or a file).

### Ordering

1. Replies to requests that answer at once are written in the order the requests were read.
2. A request that answers later (a screenshot, a picker, `window-icon`, `type`, `send-keys`, an
   X11 `kill-window`) is answered when it completes, possibly after later requests' replies.
3. Events of a loop turn are written after every reply written during that turn: **the reply to an
   action always comes before the events describing its effect.**
4. `sync` is answered after the events of the turn in which it was read: a client holding its
   reply has seen every event of every change made before the request was read.
5. The snapshot of a `subscribe` comes after its reply and before any delta of those topics.

While a `sync` or a `subscribe` waits for the end of the turn, Skarn reads nothing more from that
connection.

### `hello`

`hello` is optional; `skarn msg` sends it. `{"method":"hello","params":{"client":"my-bar","ipc_major":1}}`
answers the [`version`](#version-and-permissions) object with a `permissions` field added. `client`
(cut to 64 bytes) names the connection in the log. With an `ipc_major` other than Skarn's, the
reply is `unsupported-version` and the connection is closed after it.

### A short conversation

```text
→ {"id":1,"method":"hello","params":{"client":"skarn-msg","ipc_major":1}}
← {"id":1,"ok":{"compositor":"0.1.0","commit":null,"ipc":{"major":1,"minor":0},"features":["workspaces","screenshot","pick-color","pick-window","dpms","virtual-keyboard","virtual-pointer","typing","icons","runtime-binds","configure-output"],"permissions":{"peer":{"pid":4711,"program":"skarn"},"sandboxed":false,"allowed":["read","cursor","window","output","input","capture","binds","exec","session"]}}}
→ {"id":2,"method":"action","params":{"focus-workspace":3}}
← {"id":2,"ok":{"workspace":"3","output":"DP-1"}}
→ {"id":3,"method":"action","params":{"move-window-to-workspace":{"id":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv","workspace":"special:magic"}}}
← {"id":3,"ok":{"window":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv","workspace":"special:magic"}}
→ {"id":4,"method":"sync"}
← {"id":4,"ok":{"seq":57,"time_ms":81240112}}
```

---

## Versions and changes

The protocol has a major and a minor version (`skarn_ipc::PROTOCOL`), which `version` and `hello`
report. This is **protocol 1.0**.

* **Within major 1 Skarn only adds:** methods, actions, events, topics, optional request fields
  (whose default keeps the old behaviour), reply and object fields, enum values in replies and
  events, error codes and features. The minor grows with every release that adds anything.
* **Never within a major:** renaming or removing a method, action, event, field or enum value;
  changing a field's type, unit or meaning; making an optional request field required; changing a
  default. A deprecated item stays until the next major and is marked in this document.
* **Clients must** ignore object fields, events and enum values they do not know, and treat an
  unknown error code as a generic failure. (The Rust types do: their enums have an `Unknown`
  variant and their objects ignore unknown fields.)
* **A major bump** is for a breaking change only; the socket's path stays, and `hello` lets a client
  find out.
* **`skarn msg`'s human output** (without `--json`) carries no promise; scripts use `--json`.

### Features

`version.features` names optional capabilities of this build and session, so a client need not guess
from the version. Skarn reports, in this order:

| Feature | Present when |
|---------|--------------|
| `workspaces` | always: the workspace actions, `workspaces` and the `workspaces` topic |
| `screenshot` | always: the [`screenshot`](#the-screenshot-method) method and action |
| `pick-color` | always: [`pick-color`](#pick-color) |
| `pick-window` | always: [`pick-window`](#pick-window) |
| `dpms` | always: `set-output-power`, and `power` in outputs |
| `virtual-keyboard` | `[input] virtual_devices` is on (the default): `zwp_virtual_keyboard_manager_v1` is offered to applications such as wtype ([synthetic input](#synthetic-input)) |
| `virtual-pointer` | `[input] virtual_devices` is on: `zwlr_virtual_pointer_manager_v1` is offered to applications such as wlrctl |
| `typing` | always: the typist's `type` and `send-keys` |
| `icons` | the icon thread runs: window icon descriptors and `window-icon` |
| `x11-icons` | besides `icons`, the X11 helper is connected to XWayland, so X11 windows' `_NET_WM_ICON` pixels are read |
| `software-brightness` | final linear-light display dimming through `[outputs] brightness` and `configure-output brightness`; captures remain undimmed |
| `night-light` | always: the `night-light` action over `[night_light]`, a warmer display after dark; captures are never tinted, and real HDR content is left exact unless `[night_light] hdr` is true |
| `zoom` | always: the `zoom` action magnifies an output on the display, the shown part following the pointer; captures are of the output as it is, and no colour is converted |
| `runtime-binds` | always: [`register-bind`](#runtime-binds) and `unregister-bind` |
| `configure-output` | the backend applies `configure-output`, including headless connectors |
| `clipboard-history` | the panel is on and `[panel.clipboard] enable` is true: the [clipboard history](#clipboard-history) exists (`clipboard-set` works without it) |

A reload that turns `[input] virtual_devices` off or on changes the answer of the next `version`.
Whether a connection may use a feature is a separate question, which its [classes](#classes)
answer. An unavailable action or method answers `unsupported` with `data.feature` in any case.

### Changes

| Version | Skarn | Changes |
|---------|-------|---------|
| 1.0 | 0.1 (milestone S1) | The first version: everything in this document. |

Nothing is deprecated.

---

## Methods

"Class" is the capability class the peer needs ([Security](#classes)); "–" means every admitted
peer may call it. Params in *italics* are optional, with their defaults. Every method name is a
`skarn msg` command too, often under a shorter name ([`skarn msg`](#skarn-msg)).

### Session and control

| Method | Params | Reply (`ok`) | Class |
|--------|--------|--------------|-------|
| `hello` | *`client`*: string, *`ipc_major`*: integer | the `version` object plus `permissions` | – |
| `version` | – | [`Version`](#version-and-permissions) | read |
| `permissions` | – | [`Permissions`](#version-and-permissions) | – |
| `sync` | – | `{seq, time_ms}`, after the turn's events ([ordering](#ordering)) | – |
| `subscribe` | *`topics`*: [topic] (default: every topic but `cursor` and `custom`), *`snapshot`* = true | `{topics, seq}`: every topic now subscribed, and the sequence number the snapshot is of; then the snapshot ([event stream](#the-event-stream)) | read, plus cursor for `cursor` |
| `unsubscribe` | *`topics`* (default: all) | `{topics}` still subscribed | – |
| `action` | an [action](#actions), in any of its three forms | [`ActionReply`](#the-reply) | the action's |
| `batch` | `actions`: [action], *`stop_on_error`* = true | `{results: [{"ok": ActionReply} \| {"error": {…}}]}` | every action's, all checked before any runs ([batches](#batches)) |

### Queries

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `windows` | – | `{windows: [Window]}` in `created_seq` order | read |
| `window` | `id` | `{window}` | read |
| `focused-window` | – | `{window: Window \| null}` | read |
| `window-at` | `x`, `y`: numbers, global logical | `{window: Window \| null, layer: Layer \| null, over}`: a hit test with Skarn's own pointer targeting; a titlebar or border counts as its window (`over: "decoration"`); while one of Skarn's dialogs is up, `over` is `"dialog"` | read |
| `window-icon` | `id`, *`size`* = 48, *`scale`* = 1.0 | `{path, width, height, serial, source}` (answers later, [icons](#window-icons)) | read |
| `workspaces` | *`output`* (only those on it) | `{workspaces: [Workspace]}`, numbered by number, then special ones by name | read |
| `workspace` | `id` | `{workspace}` | read |
| `focused-workspace` | *`output`* (default: the focused output) | `{workspace: Workspace \| null}`: that output's active workspace | read |
| `outputs` | – | `{outputs: [Output]}` by position (x, then y) | read |
| `output-settings` | – | `{outputs: [OutputSettings], revision, config_reloads}`, including disabled connectors | read |
| `capture-chord` | – | `{chord?, clear, reason}` after one physical chord or ten seconds | binds |
| `identify-outputs` | – | `{}`, shows connector labels for three seconds | output |
| `preview-outputs` | `outputs`: complete patches, `revision`, `config_reloads`, `candidate_sha256` | `{lease, state, remaining_ms, message}`, after applying the trial | output |
| `keep-output-preview` | `lease` | preview state; enters one five-second persistence window | output |
| `revert-output-preview` | `lease` | preview state after restoring the previous overrides | output |
| `output-preview-status` | `lease` | `{lease, state, remaining_ms, message}` | output |
| `output` | `name` | `{output}` | read |
| `focused-output` | – | `{output: Output \| null}` | read |
| `focus` | – | `{focus: Focus}` | read |
| `layers` | *`output`* | `{layers: [Layer]}`, bottom to top per output | read |
| `keyboard` | – | `{keyboard: Keyboard}` | read |
| `input-devices` | – | `{devices: [InputDevice]}` | read |
| `cursor` | – | `{cursor: Cursor}`; while a dialog is up, `over` is `"dialog"` | **cursor** |
| `binds` | *`source`*: `"config"` \| `"client"` \| `"portal"` | `{binds: [Bind]}`: `[binds]` (defaults included) in match order, then runtime binds, then applications' global shortcuts | read |
| `config` | – | `{config: ConfigInfo}` | read |
| `config-get` | *`key`*: a dotted path | `{value}`: the effective config (defaults filled in) as JSON, or the value at `key` | read |
| `capture-sessions` | – | `{sessions: [CaptureSession]}` | read |
| `session` | – | `{session: SessionState}` | read |

A query for an id that does not exist answers `no-such-window`, `no-such-workspace` or
`no-such-output`.

**`config-get`** answers every table in the file's own spellings (colours as `"#rrggbbaa"`,
modes and policies as the words the file uses). `outputs` also holds the configuration each
connected output runs with, whether or not the file names it, so `"outputs.DP-1.scale"` answers for
any output; a key segment may itself contain dots (an output name). An unknown key is
`invalid-params` with `data.key`.

### Screenshots and pickers

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `screenshot` | [below](#the-screenshot-method) | `{screenshot: ScreenshotInfo}`, once the image exists | capture |
| `pick-color` | – | `{color: {r, g, b, hex} \| null, output, x, y}`; `color` is `null` when the user pressed Esc | capture |
| `pick-window` | – | `{window: Window \| null}`; `null` when the user pressed Esc | read |

All three answer later: when the image is delivered, or when the user has picked. See
[Screenshots and pickers](#screenshots-and-pickers).

### Runtime binds

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `register-bind` | `chord`, *`description`*, *`on`*: `"press"` (default) \| `"release"` \| `"both"` | `{bind: Bind}` | binds |
| `unregister-bind` | `id` | `{}` | binds |

See [Runtime binds](#runtime-binds).

### Clipboard

| Method | Params | Reply | Class |
|--------|--------|-------|-------|
| `clipboard-history` | *`limit`* = 50 (1 ... 500), *`offset`* = 0, *`kind`*, *`text`* | `{entries: [ClipboardEntry], total, offset}`, newest first | **clipboard** |
| `clipboard-entry` | `id`, *`mime`*, *`fd`* = false | `{entry, mime, mimes, bytes, text}` (answers later) | **clipboard** |
| `clipboard-copy` | `id` | `{}`, once the entry is on the clipboard (answers later) | **clipboard** |
| `clipboard-delete` | `id` | `{}` (answers later) | **clipboard** |
| `clipboard-clear` | – | `{}`, the whole history forgotten (answers later) | **clipboard** |
| `clipboard-set` | `text` (at most 48 KiB) | `{}` | **clipboard** |

See [Clipboard history](#clipboard-history).

---

## Objects

Every object is plain data. Coordinates are **global logical pixels** (the layout's coordinate
system; integers unless said otherwise). Times (`*_ms`) are milliseconds of Skarn's monotonic clock,
the same clock as the `time_ms` of `done`. A field that may be absent is `null`, never left out,
so QML can test it. Sizes of 0 in `min_size`/`max_size` mean "no limit". Objects may gain fields.

Common shapes: `Rect` = `{x, y, width, height}`; `Size` = `{width, height}`; `Peer` =
`{pid, program}` (the process behind a connection or a client; `program` is `/proc/<pid>/comm`).

### Ids

| Object | Id | Stability |
|--------|----|-----------|
| Window | its ext-foreign-toplevel identifier: 32 letters and digits | From the moment it is listed (an xdg toplevel's first buffer, an X11 window's map) until it closes; kept through minimize, workspace and output moves and title changes. A toplevel that unmaps and maps again gets a **new** id. Never reused while Skarn runs. The same string `grim -T`, `lswt` and the portal see. |
| Workspace | its reference: `"3"`, `"special:magic"` | Derived from its number or name, so the same after a restart and after it is removed and made again. |
| Output | its connector name: `"DP-1"` | Stable while connected; the same when replugged. `make`, `model` and `serial` identify a monitor across connectors. |
| Layer surface, capture session, screenshot | integers | Unique for the session. |
| Bind | `"config:<chord>"`, `"client:<n>"`, `"portal:<app id>:<shortcut id>"` | A config bind keeps its id across reloads while its chord exists. |

An action that names an object by an id that no longer exists fails (`no-such-*`); it never falls
back to "the next best" object, so focus-then-close cannot close the wrong window. An omitted id is
resolved when the action runs, and the reply says what it resolved to. A sequence that must not
interleave with the user or other clients goes in one [`batch`](#batches); `sync` is the barrier
for "everything up to here has been reported".

### Window

A window is an xdg toplevel or a managed X11 window: exactly the set the toplevel lists show.

| Field | Type | Meaning |
|-------|------|---------|
| `id` | string | the ext-foreign-toplevel identifier ([ids](#ids)) |
| `created_seq` | integer | its place in the order windows were listed (1, 2, …, never reused); wlr-foreign-toplevel handles are created in this order |
| `title`, `app_id` | string | current values (X11: `_NET_WM_NAME`/`WM_NAME`, and the `WM_CLASS` class, else its instance), clipped exactly as the toplevel protocols clip them (1024 bytes at a character boundary), so they equal the wlr and ext strings byte for byte |
| `initial_title`, `initial_app_id` | string | the values when it was listed, clipped the same way |
| `pid` | integer \| null | Wayland: the client's socket credentials; X11: the X-Resource client pid, else `_NET_WM_PID` |
| `pid_source` | `"credentials"` \| `"x11-res"` \| `"x11-property"` \| null | where `pid` came from (`x11-property` is claimed by the client, not verified) |
| `program` | string \| null | `/proc/<pid>/comm` |
| `xwayland` | bool | an X11 window |
| `x11` | object \| null | `{window_id, class, instance, window_type, startup_id}` for X11 windows (`window_type` from `_NET_WM_WINDOW_TYPE`: `"normal"`, `"dialog"`, …) |
| `sandbox` | object \| null | `{engine, app_id, instance_id}` of a client that connected through a security context (Flatpak) |
| `workspace` | string \| null | its workspace; `null` while that workspace has no output |
| `output` | string \| null | its workspace's output |
| `geometry` | Rect | the client area (no Skarn frame, no client-side shadow); for a minimized window or one on a hidden workspace, where it returns to |
| `frame` | Rect | the outer rectangle of Skarn's titlebar and border; equal to `geometry` without one (client-side decorations, fullscreen) |
| `min_size`, `max_size` | Size | the client's size limits (0: none) |
| `stack` | integer \| null | its place in the stacking order among mapped windows, 0 at the bottom; `null` when not mapped |
| `focused` | bool | it is the active window (`focus.window`) |
| `focus_seq` | integer | a global counter's value when it last became the active window; 0 = never; larger = more recent |
| `last_focused_ms` | integer \| null | when it last became the active window |
| `minimized`, `maximized`, `fullscreen` | bool | its state |
| `urgent` | bool | wants attention (X11 urgency, xdg-activation without a valid token, `set-window-urgent`); cleared when it becomes active |
| `visible` | bool | mapped: on a shown workspace and not minimized |
| `floating` | bool | always `true` (Skarn is a floating compositor), for clients written for tiling ones |
| `decorations` | `"server"` \| `"client"` | who draws the titlebar |
| `transient_for` | string \| null | the window this one is a dialog of |
| `modal` | bool | a modal dialog |
| `idle_inhibiting` | bool | an idle inhibitor on one of its surfaces is in effect |
| `captured` | bool | a capture session that counts as sharing (a screencast, a window capture) has it as its source |
| `no_screencast` | bool | screen captures show it opaque black: it was marked (`set-window-no-screencast`, the window menus), or a window it is a dialog of was |
| `always_on_top` | bool | it stays above the windows that are not kept so (`set-window-always-on-top`, the window menu, a rule's `open_on_top`) |
| `pinned` | bool | it is on every workspace of its output (`set-window-pinned`, the window menu, a rule's `open_pinned`); `workspace` is the one the output shows |
| `tags` | [string] | set with `tag-window`, sorted |
| `icon` | [WindowIcon](#window-icons) | where its icon comes from |
| `effects` | [Effects](#effects) | its opacity, blur and the window rules behind them |

#### Effects

The `effects` object of a window and of a [layer surface](#layer-surface) says how it is drawn and
why (see `docs/EFFECTS.md` for the rules). Clients that do not know it ignore it.

| Field | Type | Meaning |
|-------|------|---------|
| `opacity` | number | the alpha multiplier it is drawn with now, rounded to four decimals: for a window the value of its current state (fullscreen, inactive or plain, as the rules and `set-window-opacity` set them), 1 when nothing sets one |
| `blur` | `"off"` \| `"rule"` \| `"client"` \| `"ipc"` | where the blur behind it comes from: `"rule"` a `blur = "on"` rule, `"ipc"` `set-window-blur` (`on` or `toggle`), `"client"` the client's own request (`ext-background-effect-v1`, KDE blur) when the rules and `[blur] client_requests` let it through, `"off"` none (also when a backdrop cannot show) |
| `rules` | [integer] | the 1-based indexes, in file order, of the `[[window_rule]]`s (for a layer surface the `[[layer_rule]]`s) that match it: `skarn msg windows` shows why a window looks as it does |

```json
"effects": {"opacity": 0.92, "blur": "rule", "rules": [1, 3]}
```

A change of any of the three (a rule, a reload, the focus moving under an `opacity_inactive`
rule, `set-window-opacity`) is a `window-changed` with `"effects"` in `changed`, or a
`layer-changed` for a layer surface.

### Workspace

| Field | Type | Meaning |
|-------|------|---------|
| `id` | string | `"3"` or `"special:magic"` |
| `number` | integer \| null | 1 … 9999 for a numbered workspace; `null` for a special one |
| `name` | string \| null | a numbered workspace's name, or a special workspace's |
| `label` | string | what a bar shows: `name`, else the number |
| `special` | bool | a special workspace |
| `output` | string \| null | the output it is on; `null` while no output exists |
| `home_output` | string \| null | the output it returns to when that output comes back |
| `active` | bool | shown on its output (a special one: shown over the output's workspace) |
| `focused` | bool | active on the focused output |
| `urgent` | bool | one of its windows is urgent |
| `persistent` | bool | kept while empty and hidden |
| `windows` | integer | how many windows it holds |
| `has_fullscreen` | bool | one of them is fullscreen |
| `last_window` | string \| null | its most recently active window |

How workspaces behave is `docs/WORKSPACES.md`.

### Output

| Field | Type | Meaning |
|-------|------|---------|
| `name` | string | the connector (`"DP-1"`), the wl_output name, Quickshell's `ShellScreen.name` |
| `description` | string | `"<make> <model> (<name>)"`, as wl_output says |
| `make`, `model`, `serial`, `pnp_id` | string | from the EDID |
| `physical_size_mm` | Size \| null | |
| `logical` | Rect | position and logical size in the layout |
| `scale` | number | |
| `transform` | string | `"normal"`, `"90"`, `"180"`, `"270"`, `"flipped"`, `"flipped-90"`, `"flipped-180"`, `"flipped-270"` (the spellings of `[outputs]`) |
| `mode` | Mode \| null | the current mode: `{width, height, refresh_mhz, preferred}` |
| `modes` | [Mode] | every mode the monitor offers |
| `focused` | bool | the focused output |
| `power` | `"on"` \| `"off"` | whether it is lit (DPMS) |
| `vrr` | object | `{supported, mode: "off" \| "on" \| "auto", active}` |
| `hdr` | object | `{capable, mode: "off" \| "on" \| "auto", active, sdr_white (cd/m²), sdr_transfer: "gamma22" \| "srgb", sdr_saturation (0 to 2, 1 is exact; SDR content in HDR mode only)}`; `active` is whether it is in HDR (PQ) mode now |
| `brightness` | number | final software brightness, 0.05–1.0 (default 1.0); distinct from hardware brightness and HDR SDR white |
| `zoom` | number | how many times as large the display shows it (the `zoom` action), 1.0–32.0; 1.0 is as it is |
| `work_area` | Rect | `logical` minus the exclusive zones of layer surfaces and, with the native panel on, its bar's strip: `height` for a docked bar, `height + margin` for a floating one (the default) |
| `active_workspace` | string \| null | the numbered workspace it shows |
| `special_workspace` | string \| null | the special workspace shown over it |
| `workspaces` | [string] | the workspaces on it, numbered ones in order, then special ones by name |
| `overridden` | bool | a `configure-output` override is in effect |

### Focus

| Field | Type | Meaning |
|-------|------|---------|
| `window` | string \| null | the active window: the one with the keyboard focus, or the last one that had it while a layer surface or one of Skarn's dialogs holds the keyboard |
| `output` | string \| null | the focused output |
| `workspace` | string \| null | the focused output's numbered workspace (a special workspace shown over it is not named here) |
| `keyboard` | `"window"` \| `"layer"` \| `"dialog"` \| `"lock"` \| `"none"` | who holds the keyboard now: a window, a layer surface, one of Skarn's dialogs, the lock screen, nothing |
| `layer` | integer \| null | the layer surface holding the keyboard |

### Keyboard

| Field | Type | Meaning |
|-------|------|---------|
| `layouts` | [object] | the keymap's layouts in group order: `{name, short, variant}` (`"Swedish"`, `"se"`, `"nodeadkeys"` or `""`) |
| `current` | integer | the active layout's index |
| `rules`, `model` | string | the keymap settings |
| `options` | [string] | xkb options |
| `caps_lock`, `num_lock` | bool | |
| `repeat_delay`, `repeat_rate` | integer | milliseconds, and keys a second |

### Cursor

| Field | Type | Meaning |
|-------|------|---------|
| `x`, `y` | number | the pointer, global logical |
| `output` | string \| null | the output under it |
| `output_x`, `output_y` | number | its position relative to that output's top-left corner |
| `over` | `"window"` \| `"decoration"` \| `"layer"` \| `"dialog"` \| `"none"` | what is under it |
| `window`, `layer` | string \| null, integer \| null | the window or layer surface under it |
| `hidden` | bool | the client under it asked for no cursor |

### Layer surface

| Field | Type | Meaning |
|-------|------|---------|
| `id` | integer | |
| `namespace` | string | what the client called it (`"quickshell:bar"`) |
| `output` | string \| null | |
| `layer` | `"background"` \| `"bottom"` \| `"top"` \| `"overlay"` | |
| `geometry` | Rect | |
| `anchor` | object | `{top, bottom, left, right}`: booleans |
| `exclusive_zone` | integer | |
| `keyboard_interactivity` | `"none"` \| `"exclusive"` \| `"on-demand"` | |
| `focused` | bool | it holds the keyboard |
| `pid`, `program` | | its client's |
| `effects` | [Effects](#effects) | its opacity, blur and the layer rules behind them (`opacity` is its single value) |

### Bind

| Field | Type | Meaning |
|-------|------|---------|
| `id` | string | [ids](#ids) |
| `chord` | string | the canonical chord (`"Super+Shift+E"`) |
| `description` | string | for people, or the description a client gave |
| `source` | `"config"` \| `"client"` \| `"portal"` | `[binds]` (defaults included), a runtime bind, an application's global shortcut |
| `action` | action \| null | a config bind's action, in the canonical form |
| `owner` | Peer \| null | the connection owning a runtime bind |
| `app_id` | string \| null | the application of a global shortcut |
| `on` | `"press"` \| `"release"` \| `"both"` \| null | when a runtime bind notifies |

### Config, capture sessions, session, input devices

**ConfigInfo:** `path` (the config file), `ok` (the last load or reload succeeded), `error` (its
message, with line and column, when it failed; the previous config stays in effect), `reloads`
(reload attempts since start, so every attempt is a change) and `time_ms`.

**CaptureSession:** `id`, `kind` (`"image"`: an ext-image-copy-capture session; `"cursor"`: a
cursor session), `target`, `client` (Peer), `portal` (made by xdg-desktop-portal-skarn: a
screencast the user picked) and `since_ms`. Only sessions that count as sharing are listed: silent
previews (a bar's window thumbnails) are not.

**The capture target** is `{"output": "DP-1"}`, `{"window": "<id>"}`, `"all-outputs"` (every output
composed, "All monitors" in the picker) or, for screenshots, `{"region": Rect}`.

**SessionState:** `locked` (ext-session-lock holds the session), `idle_inhibited` (an idle inhibitor
on a shown surface of a lit output, or an `inhibit-idle` holder, keeps the session awake),
`lock_held_by` (what holds the panel's idle auto-lock, `[idle] lock_after`, off: `"fullscreen"` for a
fullscreen window covering its output, `"mpris"` for a playing media player; `[]` when nothing does
or the panel is off; the lock action is never held), `screen_off_held_by` (the same names for what
keeps the idle timer from switching the outputs off, `[idle] screen_off_after`, by the
`screen_off_inhibit_*` keys; `[]` when nothing does, while the session is locked or the panel is off)
and `last_activity_ms` (when a person last used a keyboard, pointer or virtual device; `null` before
the first). There is no `idle` boolean: idleness depends on a timeout the client chooses, so a
client derives it from `last_activity_ms` or binds ext-idle-notify. The IPC's input actions and the
typist never move `last_activity_ms`, and a change of that field alone is published at most once a
second.

**InputDevice:** `name`, `sysname` (`"event7"`), `vendor`, `product` and `capabilities` (any of
`"keyboard"`, `"pointer"`, `"touch"`, `"tablet"`, `"tablet-pad"`, `"gesture"`, `"switch"`). Only
libinput devices are listed, never virtual ones.

### ClipboardEntry

An entry of the [clipboard history](#clipboard-history); it never carries pixels.

| Field | Type | Meaning |
|-------|------|---------|
| `id` | integer | increasing: the newest entry has the largest. Copying an entry again, or putting it back, gives it a new id |
| `kind` | `"text"` \| `"image"` \| `"files"` \| `"link"` \| `"colour"` | what it holds: text that is a single web address is a `link`, text that is exactly a colour (`#rrggbb[aa]`, `rgb()`, `rgba()`) a `colour` |
| `mime` | string | its main form: `text/plain;charset=utf-8`, `image/png` (pictures are stored as PNG), `text/uri-list` |
| `bytes` | integer | the size of the content (text and pictures; 0 for files) |
| `width`, `height` | integer \| null | pictures, in pixels |
| `count` | integer \| null | files: how many files and folders |
| `app_id` | string \| null | the application that copied it, when known |
| `copied_unix_ms` | integer | when, in milliseconds of the Unix epoch. Wall-clock time, unlike the monotonic `*_ms` of the other objects |
| `preview` | string \| null | text, links and colours: at most 256 characters, newlines kept. `null` for the others and in events |
| `files` | [string] | files: the paths of the first files (at most five; `count` says how many there are). Empty in events |

### Version and permissions

**Version:** `compositor` (Skarn's version), `commit` (the git commit, when Skarn was built with
`SKARN_GIT_COMMIT` set; else `null`), `ipc` (`{major, minor}`) and `features` ([above](#features)).

**Permissions:** `peer` (Peer), `sandboxed` (admitted through `[ipc] sandboxed_read`) and `allowed`
(the classes this connection may use now, in the order `read`, `cursor`, `window`, `output`,
`input`, `capture`, `binds`, `exec`, `session`, `clipboard`).

The screenshot objects (`ScreenshotInfo`, the colour) are in
[Screenshots and pickers](#screenshots-and-pickers); `WindowIcon` is in
[Window icons](#window-icons).

---

## Actions

### One syntax for bindings, the IPC and `skarn msg`

An action is written the same way in `[binds]` (TOML) and on the socket (JSON), in three forms:

| Form | Means | TOML | JSON |
|------|-------|------|------|
| a string | the action with every field at its default | `"Super+Q" = "close-window"` | `"close-window"` |
| a table with one key whose value is a table | the action with those fields | `{ focus-window = { app_id = "firefox" } }` | `{"focus-window":{"app_id":"firefox"}}` |
| a table with one key whose value is not a table | that value is the action's **primary field**, the rest at defaults | `{ focus-workspace = 3 }` | `{"focus-workspace":3}` |

A table with more than one key, an unknown action, an unknown field, a value for an action without
a primary field, or a missing required field is an error: in the config with its line and column,
on the socket `invalid-params`. Skarn writes actions back (in `binds`, the audit log) in the
canonical form `{"name":{fields}}`, fields at their defaults left out.

Names are kebab-case, fields snake_case. `center-window` is the one alias (of `centre-window`).

In `[binds]` a value may also carry the bind flags `repeat`, `when-locked`, `when-inhibited` and `on`
as extra keys of the same table, and `"none"` removes a default binding. Flags belong to bindings,
not to actions: the IPC does not accept them. They, the default bindings and the key filter are
described in `docs/WORKSPACES.md` ("Key bindings").

Two kinds of actions are restricted:

* **IPC only:** the synthetic-input actions (`pointer-move`, `pointer-move-relative`,
  `pointer-button`, `pointer-scroll`, `key`, `send-keys`, `type`, `release-input`). In `[binds]`
  they are a config error with their line and column.
* **Pointer bindings only:** `move-window-interactive` and `resize-window-interactive` (on
  `Super+MouseLeft` and `Super+MouseRight` by default). On a key chord they are a config error; the
  IPC answers them `invalid-params`.

### Argument types

| Type | Written |
|------|---------|
| window `id` | a window's id. Left out, the action acts on the window holding the keyboard focus (a popup's window for a popup); with a layer surface, a dialog or nothing holding it, the action fails with `no-focused-window` |
| toggle | `"on"`, `"off"`, `"toggle"`; also `true` and `false` |
| workspace reference | `3`, `"3"`, `"name:web"`, `"special"`, `"special:magic"`, `"+1"`/`"-1"`, `"e+1"`, `"r+1"`, `"previous"`, `"empty"`: the grammar and what each names are in `docs/WORKSPACES.md` ("Workspace references") |
| output reference | a connector name (`"DP-1"`), `"focused"`, `"next"`, `"previous"`, a direction (`"left"`, `"right"`, `"up"`, `"down"`: the nearest output that way), and `"*"` where an action says so |
| direction | `"left"`, `"right"`, `"up"`, `"down"` |
| length | `800` (logical pixels), `"+50"`/`"-50"` (relative to the current size), `"50%"` (of the output's work area, above 0 and at most 100) |
| command | a string (run with `sh -c`) or a list (run directly) |
| signal | `"kill"`, `"term"`, `"int"`, `"hup"`, `"quit"`, `"stop"`, `"cont"`, `"usr1"`, `"usr2"` |
| layout | `"next"`, `"prev"`, an index, or a layout name (short `"se"` or full `"Swedish"`) |
| button | `"left"`, `"right"`, `"middle"`, `"back"`, `"forward"`, or an evdev code |
| key state | `"press"`, `"release"`, `"tap"` (press then release) |
| button state | `"press"`, `"release"`, `"click"` |
| scroll source | `"wheel"`, `"finger"`, `"continuous"` |
| key sequence | one chord (`"ctrl+shift+t"`) or a list of chords, pressed in order |
| volume change | `"+5"`, `"-5"` (percent points, 1–100) or `"40"` (the level, 0–100); always a string |
| audio target | `"output"` (the default sink), `"input"` (the default source) |

### The catalogue

**Bold** is the primary field; fields in *italics* are optional, with their defaults. "Reply"
lists the [`ActionReply`](#the-reply) fields the action fills; `{}` is an empty reply.

#### Session and processes

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `exit` | – | session | ends Skarn; the reply goes out in the shutdown flush | `{}` |
| `vt` | **`vt`**: integer | session | switches to that virtual terminal | `{}` |
| `reload-config` | – | exec | reloads the config file; a file that does not parse is `config-error` with the parse error (line and column) and the old config stays | `{config}` |
| `spawn` | **`command`**, *`cwd`*: an absolute directory, *`env`*: `{NAME: value}` | exec | starts a program with Skarn's child environment (with `SKARN_SOCKET`, `SKARN_EXE`, `[general] env` and a fresh activation token) plus `env`; a relative `cwd` or a bad variable name is `invalid-params`, a program that cannot start `io-error` | `{pid}` |
| `emit-event` | **`name`**: 1–64 characters of `a-z`, `0-9`, `.`, `_`, `-`; *`data`*: any JSON up to 16 KiB | window | sends `custom {name, data, from}` to the subscribers of the `custom` topic (`from` is the sending connection's peer, `null` from a binding); larger `data` is `too-large` | `{}` |

#### Windows

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `focus-window` | **`id`**, *`app_id`* (exact), *`title`* (a case-insensitive substring), *`raise`* = true, *`warp_pointer`* = false | window | focuses a window chosen by any of the three (at least one is needed: `invalid-params`); among several matches the most recently focused, then the most recently listed. A minimized window is restored and one on a hidden workspace is shown on the focused output; without `raise` it gets the keyboard without being raised; `warp_pointer` moves the pointer to its middle. No match: `no-such-window` | `{window}` |
| `focus-window-direction` | **`direction`** | window | the nearest window that way among the windows the focused output shows, from the middle of the active window (the pointer without one); none: `no-such-window` | `{window}` |
| `focus-window-previous` | – | window | the window focused most recently before the active one (an Alt-Tab toggle); none: `no-such-window` | `{window}` |
| `cycle-window` | – | window | focuses the least recently used window of the focused output's workspaces | `{}` |
| `switch-window` | **`direction`** = `"forward"` (or `"backward"`) | window | opens the window switcher ([SWITCHER.md](SWITCHER.md)) on the next (or last) window in most-recently-used order, or moves it on when it is open. Opened with a modifier held (an `Alt+Tab` bind) it confirms when the modifiers come up; opened without one (from a script) it stays until Enter, a click or Esc, and answers `{}` as soon as it is open. With fewer than two windows it does nothing; while another dialog is up it is ignored | `{}` |
| `close-window` | **`id`** | window | asks the window to close | `{window}` |
| `kill-window` | **`id`**, *`signal`* = `"kill"` | window | signals the window's process: a Wayland client through the pidfd taken when it connected, an X11 client through its X-Resource pid (waiting for the X11 helper when it has not reported it yet, and falling back to `XKillClient` for `kill`). A client without a pid, or Skarn's own, is `no-pid` | `{window, pid}` |
| `move-window` | **`id`**, `x`, `y`: integers, *`relative`* = false | window | puts the client area's top-left corner at (x, y), or moves it by that | `{window}` |
| `resize-window` | **`id`**, `width`, `height`: lengths | window | resizes the client area, clamped to its limits, keeping its top-left corner | `{window}` |
| `set-window-geometry` | **`id`**, `x`, `y`, `width`, `height`: integers | window | moves and resizes at once | `{window}` |
| `centre-window` (`center-window`) | **`id`** | window | centres the window in its output's work area | `{window}` |
| `maximize-window` | **`state`** = toggle, *`id`* | window | maximizes or restores | `{window}` |
| `toggle-maximize` | – | window | maximizes the focused window, or restores it | `{}` |
| `fullscreen-window` | **`state`** = toggle, *`id`*, *`output`* | window | makes it fullscreen on `output` (default: its own; on another output it first joins that output's active workspace) or takes it out | `{window, output}` |
| `toggle-fullscreen` | – | window | the focused window, fullscreen on its output or back | `{}` |
| `minimize-window` | **`state`** = on, *`id`* | window | `on` minimizes, `off` restores and focuses, `toggle` whichever applies | `{window}` |
| `restore-window` | **`id`** | window | restores and focuses a minimized window; without `id` the most recently minimized one | `{window}` (`{}` without `id`) |
| `raise-window`, `lower-window` | **`id`** | window | puts the window at the top or bottom of the stack, without touching the focus | `{window}` |
| `set-window-urgent` | **`state`** = on, *`id`* | window | sets or clears urgency | `{window}` |
| `tag-window` | **`tag`**: 1–64 bytes, *`state`* = toggle, *`id`* | window | adds or removes a tag (at most 32 per window) | `{window}` |
| `set-window-opacity` | **`opacity`**: 0.1 to 1.0, or `"reset"`, *`id`* | window | sets the window's opacity over its rules', all three variants (focused, inactive, fullscreen), until `"reset"` or until it closes; it survives a reload | `{window}` |
| `set-window-blur` | **`state`**: `on`, `off`, `client`, `toggle` or `reset`, *`id`* | window | sets the blur behind the window over its rules': `on` and `off` force it, `client` only where the client asks, `toggle` flips what is shown now, `reset` returns to the rules; same lifetime as `set-window-opacity` | `{window}` |
| `set-window-no-screencast` | **`state`** = toggle, *`id`*, *`app`* = false | capture | keeps the window out of screen captures (`on`) or lets it back in: while it is on, every capture (a screen cast, a recording, a capture-protocol screenshot, another panel's window preview) has opaque black where the window, its popups and its dialogs are, and where the panel shows its hover preview or its application's notifications. The display is unchanged, and so is Skarn's own screenshot tool. Until it is switched off or the window closes. With `app`, every window that has the window's application id, the ones the application opens later included, until `app` switches it off again (what the panel's menu of an opened app does); `toggle` then goes by the application | `{window}` |
| `set-window-always-on-top` | **`state`** = toggle, *`id`* | window | keeps the window above the windows that are not kept so, or lets it back among them; a fullscreen window that covers its output covers it too; until it is switched off or the window closes | `{window}` |
| `set-window-pinned` | **`state`** = toggle, *`id`* | window | puts the window on every workspace of its output, or back on one: while it is on, the window goes along when its output shows another workspace (a fullscreen window stays) | `{window}` |
| `move-window-to-workspace` | **`workspace`**, *`id`*, *`follow`* = true | window | moves the window (and its dialogs) to a workspace, made if needed; with `follow` the workspace is shown and the window focused | `{window, workspace, output}` |
| `move-window-to-output` | **`output`**, *`id`*, *`follow`* = true | window | moves the window to that output's active workspace; with `follow` it is focused there | `{window, workspace, output}` |
| `snap-window` | **`target`**: `"left"`, `"right"`, `"up"`, `"down"`, `"maximize"`, `"top-left"`, `"top-right"`, `"bottom-left"`, `"bottom-right"`, `"restore"`; *`id`* | window | snaps the window to a part of its output's work area, as dragging it to an edge does (`[snap]`, docs/WORKSPACES.md). `"left"`/`"right"`: that half; from the other half, back where it was; from its own half, to the opposite half of the output on that side (nothing without one). `"up"`: maximize, or a half's top quarter (a bottom quarter's half). `"down"`: back where it was from maximized, or a half's bottom quarter (a top quarter's half); nothing for a window that is neither. A zone by name snaps there; `"restore"` gives a snapped or maximized window back its geometry. A fullscreen window is left alone | `{window}` |

`set-window-opacity` and `set-window-blur` act on the window `id` names, else on the focused one,
like the other window actions. An opacity outside 0.1 to 1.0 is `invalid-params`. The rule's blur
strength and look (`blur_size`, …) stay; only whether the window is blurred is overridden.
`skarn msg set-window-opacity 0.8` and `skarn msg set-window-blur toggle` are the short forms;
`{ set-window-opacity = 0.8 }` and `{ set-window-blur = "toggle" }` in `[binds]`.

`move-window`, `resize-window`, `set-window-geometry` and `centre-window` refuse a fullscreen
window (`unsupported`, `data.feature = "fullscreen-geometry"`), take a maximized one out of that
state, and raise the window. On a minimized window or one on a hidden workspace they change where
it returns to instead of showing it.

#### Workspaces and the focused output

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `focus-workspace` | **`workspace`**, *`output`* | window | shows and focuses a workspace on the focused output (or on `output`, which becomes the focused output); one shown on another output is handled by `[workspaces] on_other_output` (by default the two outputs swap) | `{workspace, output}` |
| `toggle-special-workspace` | **`name`** = `"special"`, *`output`* | window | shows or hides a special workspace over the focused output (or `output`) | `{workspace, output}` |
| `rename-workspace` | **`name`**: string or `null` (`null` and `""` remove the name), *`workspace`* (default: the focused output's) | window | names a numbered workspace; a special one is `wrong-workspace-kind` | `{workspace, output}` |
| `move-workspace-to-output` | **`output`**, *`workspace`* (default: the focused output's) | window | moves a workspace to an output, which becomes its home | `{workspace, output}` |
| `focus-output` | **`output`**, *`warp_pointer`* = true | output | makes an output the focused output and gives the keyboard to what it shows; the pointer moves to its middle unless it is on it already | `{workspace, output}` |

What these do in detail, and their errors (`no-outputs`, `no-such-output`, `no-such-workspace`,
`invalid-reference`, `invalid-name`, `name-taken`, `wrong-workspace-kind`), is
`docs/WORKSPACES.md` ("Workspaces", "Window-management actions").

#### Outputs, the keyboard, idle

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `set-output-power` | **`state`**: toggle, *`output`* = `"*"` | output | switches outputs off or on (DPMS); `"*"` is every output; `"toggle"` turns every output on if any is off, else every one off | `{outputs}` |
| `configure-output` | `output`, *`mode`*, *`scale`*, *`transform`*, *`position`*: `[x, y]`, *`enabled`*, *`vrr`*, *`tearing`*, *`mirror`*, *`hdr`*, *`sdr_white`*, *`brightness`*, *`sdr_transfer`*, *`sdr_saturation`*, *`auto_hdr_timeout`*, *`max_luminance`*, *`min_luminance`*, *`max_fall`*, *`icc_profile`*, *`clear`*: nullable key names, *`reset`* = false | output | a runtime override over `[outputs]` in the file's own spellings (`mode = "3840x2160@144"`, `"3840x2160"` or `"max"`; `vrr`/`hdr` = `"off"`, `"on"`, `"auto"`), checked by the config's parsers; `reset` drops it. Only that output is re-applied. The next successful reload clears every override. A bad value or a mode the monitor lacks is `invalid-params` before anything changes; a modeset the driver refuses keeps the previous state and is `io-error`; the last lit output cannot be disabled | `{output}` |
| `toggle-hdr` | **`output`**: a connector name, or `"*"` for the output **under the pointer** | output | switches HDR on or off until the next reload. Other output references are `unsupported` (`data.feature = "output-references"`) | `{}` |
| `inhibit-idle` | **`state`** = toggle, *`reason`* | output | holds or releases an idle inhibitor: one per IPC connection, released when it closes; bindings share one (a caffeine toggle), and a binding fired by an IPC `key` holds the connection's | `{}` |
| `night-light` | **`state`** = toggle | output | turns the night light (`[night_light]`) on or off whatever its schedule says. The schedule takes over again once it says the same: a night light switched off in the evening is back the next one, one switched on in the afternoon follows the schedule from nightfall. With `enabled = false` there is no schedule and the action alone decides. Captures never show the night light | `{}` |
| `zoom` | **`change`**: `"+N"` / `"-N"` (1…100) or `"N"` (100…3200), percent; *`output`*: a connector name, default the output under the pointer | output | magnifies what the display shows of an output: `"+25"` shows everything a quarter larger than now, `"-25"` undoes exactly that, `"200"` is twice as large as it is and `"100"` as it is (at most 32 times). The shown part follows the pointer, which is on the screen where it is on the output. Nothing but the display changes: layout, focus and clients are as before, captures are of the output as it is, an output that mirrors it shows the magnified part, and a finger on a zoomed touchscreen touches what is shown under it. An unknown output is `no-such-output` | `{output}` |
| `switch-keyboard-layout` | **`layout`** | window | sets the active layout; an unknown name or index is `invalid-params` | `{layout}` |
| `toggle-shortcuts-inhibit` | – | window | takes the keyboard back from an application that inhibits shortcuts, or gives it back; nothing focused is `no-focused-window` | `{}` |

#### Synthetic input (IPC only)

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `pointer-move` | `x`, `y`: numbers | input | warps the pointer to a global logical point, clamped to the nearest output; a pointer lock is `pointer-locked` | `{}` |
| `pointer-move-relative` | `dx`, `dy`: numbers | input | moves the pointer by that (relative-pointer clients get the motion) | `{}` |
| `pointer-button` | **`button`** = left, *`state`* = click | input | a button through the seat, like a physical one (focus on click included; never a pointer binding) | `{}` |
| `pointer-scroll` | *`dx`*, *`dy`* = 0, *`discrete`* = true, *`source`* = wheel | input | with `discrete`, `dy` is in notches (1.0 = one notch down); otherwise logical pixels | `{}` |
| `key` | **`key`** (a chord such as `"ctrl+shift+t"`, or a keysym name) or `code` (an evdev code): exactly one; *`state`* = tap, *`binds`* = false | input | a key through the seat with the current keymap; a key the keymap cannot type is `unmapped-key`. With `binds` the key filter may fire `[binds]`, runtime binds and global shortcuts, and a binding it fires runs with the connection's classes | `{}` |
| `send-keys` | **`keys`**: key sequence (at most 64 chords), *`window`*, *`delay_ms`* (default 2, at most 200) | input | the typist presses the chords with a keymap of its own, into the focused window or into `window` (focused for the job, then the focus goes back); answers when done | `{}` |
| `type` | **`text`**: at most 4096 bytes, *`window`*, *`delay_ms`* | input | the typist types the text, any character whatever the layout; longer text is `too-large`; answers when done | `{}` |
| `release-input` | – | input | releases every key and button this connection holds | `{}` |

See [Synthetic input](#synthetic-input) for the gate, the rates and what the typist is.

#### Capture

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `screenshot` | **`target`** = `"interactive"`, *`edit`* = false, *`cursor`*, *`freeze`*, *`save`*, *`clipboard`*, *`notify`* | capture | the screenshot tool, as a binding runs it: `save`, `clipboard` and `notify` are booleans overriding `[screenshot]` key by key. Targets are those of [the method](#the-screenshot-method); `edit` goes with `focused-output`, `focused-window` and `all-outputs` only | `{screenshot}`, once the image is delivered |
| `stop-sharing` | – | capture | ends every screen capture | `{stopped}` |
| `stop-capture` | **`session`**: a capture session id | capture | ends one capture session; an unknown id is `no-such-session` | `{stopped}` |

An output target is written `{ screenshot = { target = { output = "DP-1" } } }` in TOML. Over the
IPC the `screenshot` action behaves as the user's binding (its deliveries come from `[screenshot]`),
with the connection as its requester; the [`screenshot` method](#the-screenshot-method) says every
delivery explicitly and is what scripts want.

#### Pointer bindings only

| Action | Class | Does |
|--------|-------|------|
| `move-window-interactive` | window | on a pointer binding: moves the window under the pointer while the button is held |
| `resize-window-interactive` | window | on a pointer binding: resizes it from the edges of the quarter the pointer is in |

Over the IPC both answer `invalid-params`.

#### The native panel

These act on Skarn's own panel (`[general] panel = true`). With the panel off they answer
`unsupported` with `data.feature = "panel"`. There is no `unlock` action: only the lock screen
unlocks.

| Action | Fields | Class | Does | Reply |
|--------|--------|-------|------|-------|
| `lock` | – | session | locks the session with the panel's lock screen; already locked (by any locker), nothing happens. Refused locking is `unsupported` with `data.feature = "auth"` | `{}` |
| `panel-toggle` | **`popup`**: `"launcher"`, `"calendar"`, `"notifications"`, `"mixer"`, `"network"`, `"bluetooth"`, `"control-centre"`, `"clipboard"`, `"wallpaper"`, `"power"`; *`output`* = `"focused"` | window | opens that popup on the output's panel (the clipboard manager at the pointer), or closes it if it is the one open there. While the session is locked it is `input-blocked` (`data.reason = "locked"`); `output` is resolved as `focus-output`'s is (`no-such-output`, `no-outputs`; `"*"` is `invalid-params`); an output without a bar (`[panel] outputs`) is `no-such-output`; a popup no component provides is `unsupported` (`data.feature = "panel-<popup>"`, none today) | `{output}` |
| `volume` | **`change`**: `"+N"`, `"-N"` (percent points, 1–100) or `"N"` (0–100), always a string; *`target`* = `"output"` | window | the default sink's (`"output"`) or source's (`"input"`) volume, clamped to 0 up to `[panel.mixer] max_volume` (100 % by default); a change unmutes. Without the panel helper or a sound server, `unsupported` (`data.feature = "audio"`) | `{}` |
| `toggle-mute` | **`target`** = `"output"` | window | mutes or unmutes the default sink or source; `unsupported` (`"audio"`) as `volume` | `{}` |
| `media` | **`command`**: `"play-pause"`, `"next"`, `"previous"`, `"stop"` | window | the first player that is playing, else the first one listed (the control centre's order); `stop` pauses it (MPRIS's `Stop` is not offered, so the panel keeps showing its track); no player: nothing happens and the reply is ok. Without the panel helper, `unsupported` (`data.feature = "media"`) | `{}` |
| `brightness` | **`change`**: `"+N"` / `"-N"` (1…100) or `"N"` (0…100), percent of the range | output | the backlight of a built-in screen (`/sys/class/backlight`: a `firmware` device before `platform` before `raw`), set by the panel helper through logind's `Session.SetBrightness`; a step stops at 1 rather than turning the light off. Without a backlight nothing changes and the reply is ok (the helper logs it). With the panel off or without its helper, `unsupported` (`data.feature = "backlight"`). External monitors (DDC/CI) are not covered | `{}` |

With the panel on and `[general] default_binds = true`, Skarn adds a second set of default
bindings for these, after its own and before `[binds]` (which overrides them chord by chord, as
it does the first set): `Super+Space` opens the launcher, `Super+C` the clipboard manager,
`Super+W` the wallpaper picker, `Super+L` locks (`Super+Space` and `Super+C` are the chords of the
launcher and the clipboard manager; there is no default for the control centre or the power grid),
and the media keys (`XF86AudioRaiseVolume` and `XF86AudioLowerVolume` by 5 points with `repeat`,
`XF86AudioMute`, `XF86AudioMicMute`, `XF86AudioPlay`, `XF86AudioPause`, `XF86AudioNext`,
`XF86AudioPrev`) work while the session is locked. `docs/PANEL.md` has the whole table. `skarn --check-config` notes every `[binds]` entry that overrides one of them.

### While one of Skarn's dialogs is up

IPC actions are not key presses, so the dialogs' key rule (only `exit`, `vt`, `stop-sharing` and
`screenshot` bindings pass) does not apply to them: a window or workspace action runs, and a focus
change it asks for is applied when the last dialog closes. Synthetic input is refused
(`input-blocked`). Nothing a client sends can click, type into or dismiss Skarn's dialogs or the
lock screen.

A locked session is not an error for window and workspace actions: they apply, and the lock keeps
the keyboard.

### Batches

`batch` runs several actions back to back in one loop turn, so nothing (the user, another client)
comes between them.

* Every action's class is checked first: one `permission-denied` fails the whole batch before
  anything runs.
* At most 64 actions (`batch-too-large`).
* `send-keys`, `type` and `screenshot` answer later and cannot go in a batch: the whole batch is
  `not-batchable`. A `kill-window` of an X11 window whose pid is not known yet is run without being
  waited for (its entry is `{"ok": {}}`).
* With `stop_on_error` (the default) the batch stops at the first error: `results` is then shorter
  than `actions`. Without it every action runs.
* The events of the batch's effects follow its reply.

```json
{"id":9,"method":"batch","params":{"actions":[{"focus-window":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv"},{"move-window-to-workspace":4}]}}
{"id":9,"ok":{"results":[{"ok":{"window":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv"}},{"ok":{"window":"Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv","workspace":"4","output":"DP-1"}}]}}
```

### The reply

Every action answers an `ActionReply`: the objects it acted on, fields left out when they do not
apply.

| Field | Type | Filled by |
|-------|------|-----------|
| `window` | string | the window actions |
| `workspace` | string | the workspace actions, `move-window-to-*` |
| `output` | string | the workspace actions, `fullscreen-window`, `configure-output` |
| `outputs` | [string] | `set-output-power` |
| `pid` | integer | `spawn`, `kill-window` |
| `layout` | integer | `switch-keyboard-layout`: the new layout's index |
| `config` | ConfigInfo | `reload-config` |
| `stopped` | integer | `stop-sharing`, `stop-capture`: how many captures ended |
| `screenshot` | ScreenshotInfo | `screenshot` |

A binding ignores the reply, and an error from a binding (nothing focused, say) is logged at debug.

---

## The event stream

A client subscribes to topics and gets one consistent snapshot of them, then, at the end of every
loop turn in which something changed, a batch of deltas carrying **whole objects**, each batch
closed by `done`. A client that keeps a copy (a replica) replaces its state with the snapshot and
applies the deltas; one that reconnects is in sync again after the next snapshot.

### Topics

| Topic | Snapshot | Deltas | Class | Default |
|-------|----------|--------|-------|---------|
| `windows` | `windows-snapshot {windows}` (in created order) | `window-opened {window}`, `window-changed {window, changed}`, `window-closed {id}`, `window-icon-changed {id, icon}` | read | yes |
| `workspaces` | `workspaces-snapshot {workspaces}` | `workspace-created {workspace}`, `workspace-changed {workspace, changed}`, `workspace-removed {id}` | read | yes |
| `outputs` | `outputs-snapshot {outputs}` | `output-added {output}`, `output-changed {output, changed}`, `output-removed {name}` | read | yes |
| `focus` | `focus-changed {focus}` | `focus-changed {focus}` | read | yes |
| `keyboard` | `keyboard-changed {keyboard}` | `keyboard-changed {keyboard}` | read | yes |
| `layers` | `layers-snapshot {layers}` | `layer-added {layer}`, `layer-changed {layer, changed}`, `layer-removed {id}` | read | yes |
| `binds` | `binds-snapshot {binds}` | `bind-added {bind}` (also for a bind that changed), `bind-removed {id}`, `bind-triggered {id, state}` | read | yes |
| `config` | `config-changed {config}` | `config-changed {config}` | read | yes |
| `capture` | `capture-changed {sessions}` | `capture-changed {sessions}` (the whole, small list), `screenshot-taken {screenshot}` | read | yes |
| `session` | `session-changed {session}` | `session-changed {session}` | read | yes |
| `input` | `input-devices-changed {devices}` | `input-devices-changed {devices}` | read | yes |
| `cursor` | `cursor-changed {cursor}` | `cursor-changed {cursor}`, at most one per 16 ms | **cursor** | no |
| `custom` | – | `custom {name, data, from}` | read | no |
| `clipboard` | `clipboard-snapshot {entries}` | `clipboard-changed {change, id, entry}` | **clipboard** | no |

Every subscribed connection also gets `done`, `events-lost`, `unsubscribed` and `shutdown`,
whatever its topics. The owner of a runtime bind gets `bind-triggered` and `bind-revoked` for its
own binds, subscribed or not.

### Every event

| Event | Fields | Sent when |
|-------|--------|-----------|
| `windows-snapshot` | `windows` | the snapshot of `windows` |
| `window-opened` | `window` | a window is listed |
| `window-changed` | `window`, `changed` | any field of a window changed (`"effects"` when its opacity, blur or matching rules did) |
| `window-closed` | `id` | a window is gone |
| `window-icon-changed` | `id`, `icon` | a window's icon changed (after `window-changed` with `"icon"`), for icon caches |
| `workspaces-snapshot` | `workspaces` | the snapshot of `workspaces` |
| `workspace-created` | `workspace` | a workspace exists |
| `workspace-changed` | `workspace`, `changed` | any field of a workspace changed (`"active"`, `"urgent"`, …) |
| `workspace-removed` | `id` | a workspace is gone |
| `outputs-snapshot` | `outputs` | the snapshot of `outputs` |
| `output-added` | `output` | an output appeared |
| `output-changed` | `output`, `changed` | any field of an output changed |
| `output-removed` | `name` | an output is gone |
| `output-settings-changed` | – | physical connector inventory changed; query `output-settings` |
| `focus-changed` | `focus` | the snapshot of `focus`, and any change of it |
| `keyboard-changed` | `keyboard` | the snapshot of `keyboard`, and any change (layout, lock keys, settings) |
| `cursor-changed` | `cursor` | the snapshot of `cursor`, and pointer motion, at most every 16 ms |
| `layers-snapshot` | `layers` | the snapshot of `layers` |
| `layer-added` | `layer` | a layer surface is mapped |
| `layer-changed` | `layer`, `changed` | any field of a layer surface changed |
| `layer-removed` | `id` | a layer surface is gone |
| `binds-snapshot` | `binds` | the snapshot of `binds` |
| `bind-added` | `bind` | a bind exists or changed (a reload, a runtime bind, a global shortcut) |
| `bind-removed` | `id` | a bind is gone |
| `bind-triggered` | `id`, `state`: `"press"` \| `"release"` | a notification: a runtime bind of this connection was pressed or released |
| `chord-capture-progress` | `modifiers`: canonical held modifier prefix | owner-only progress while `capture-chord` is pending |
| `bind-revoked` | `id`, `reason`: `"config"` | a runtime bind of this connection was taken away by a reload |
| `config-changed` | `config` | the snapshot of `config`, and every load or reload attempt |
| `capture-changed` | `sessions` | the snapshot of `capture`, and any change of the capture sessions |
| `screenshot-taken` | `screenshot` | a notification: a screenshot was delivered, whoever asked (a binding, the editor, the IPC, `pick-color`); `text` is always `null` |
| `session-changed` | `session` | the snapshot of `session`, and any change |
| `input-devices-changed` | `devices` | the snapshot of `input`, and a device plugged or unplugged |
| `custom` | `name`, `data`, `from` | a notification from `emit-event` |
| `clipboard-snapshot` | `entries` | the snapshot of `clipboard`: the history, newest first, as [ClipboardEntry](#clipboardentry) without `preview` and `files` |
| `clipboard-changed` | `change`: `"added"` \| `"removed"` \| `"cleared"`, `id`, `entry` | an entry came (`added`, with `entry`), went (`removed`, `entry` is `null`), or the whole history went (`cleared`, after the removals; `id` is 0). Metadata only: no preview and no path |
| `done` | `seq`, `snapshot`, `time_ms` | ends a snapshot (`snapshot: true`) or a batch of deltas |
| `events-lost` | `count` | notifications were dropped for this connection ([falling behind](#a-reader-that-falls-behind)) |
| `unsubscribed` | `topics`, `reason`: `"permission"` | a reload's `[ipc] allow` took away the class of these topics |
| `shutdown` | `reason`: `"exit"` \| `"disabled"` | Skarn exits, or `[ipc] enable = false`; the connection is closed next |

`bind-triggered`, `screenshot-taken` and `custom` are **notifications**, not state: a client that
missed one cannot get it back from a snapshot.

`changed` names the top-level fields whose value differs from the version this connection got last:
`["title"]`, `["geometry","frame"]`, `["focused","focus_seq","last_focused_ms"]`, `["icon"]`.

### Subscribing

`subscribe {topics, snapshot}` adds topics to the connection; subscribing twice to a topic is a
no-op for it (no second snapshot). It is answered at the end of the loop turn it was read in, after
that turn's batch: the reply `{topics, seq}` names every topic now subscribed, then (with
`snapshot`, the default) come the snapshot events of the **newly added** topics, in the order
below, and one `done {seq, snapshot: true}`. The snapshot is one consistent cut of the state that
the following batches continue, with `seq` greater than the snapshot's; every reference in it
resolves inside it (a window's `workspace` is in `workspaces-snapshot`, for the topics subscribed).

`unsubscribe {topics}` removes topics (all without `topics`) and answers what is left.

A topic's objects are only built while some connection follows it, so a client that subscribes to
what it needs costs Skarn less than one that takes the default set.

### Batches and their order

Within a batch, events are written in this order, so that at `done` every reference resolves:

1. `output-added`, `output-changed`
2. `workspace-created`, `workspace-changed`
3. `window-opened`, `window-changed`, `window-icon-changed`
4. `layer-added`, `layer-changed`, `bind-added`, `clipboard-changed` (`added`)
5. `focus-changed`, `keyboard-changed`, `cursor-changed`, `config-changed`, `capture-changed`,
   `session-changed`, `input-devices-changed`
6. `window-closed`, `layer-removed`, `bind-removed`, `workspace-removed`, `output-removed`,
   `clipboard-changed` (`removed`)
7. notifications (`bind-triggered`, `screenshot-taken`, `custom`), in the order they happened
8. `done {seq, snapshot: false, time_ms}`

A connection gets the events of its topics only, and `done` only when it got at least one event of
the batch. While the pointer moves or resizes a window, that window's geometry-only changes are
published at most every 50 ms, and the last one when the grab ends.

### A reader that falls behind

Skarn never waits for a client. A connection with 256 KiB of output unwritten stops getting
batches: their deltas are merged per object instead (an object changed twice is sent once, with
its latest state and every changed field; one opened and closed meanwhile is never sent), and
notifications go into a queue of 256 that drops its oldest. Once less than 64 KiB is unwritten,
the merged objects are written from the current state, then the queued notifications, then
`events-lost {count}` if any were dropped, then `done`. The client may miss intermediate states,
but never an object's final state and never the removal of an object it has seen, and it never
gets the removal of one it has not seen.

A connection is closed only when nothing it was sent has been read for 30 s, or when 16 MiB of
replies wait for it (events stop being queued long before). Replies are never merged or dropped.

### Example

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

## Error codes

A client treats a code it does not know as a generic failure.

| Code | When |
|------|------|
| `parse-error` | the line is not UTF-8 or not a JSON object |
| `invalid-request` | an unexpected top-level key; `method` missing or not a string; a bad `id` |
| `request-too-large` | a line over 64 KiB; the connection is closed |
| `unknown-method` | no such method (`data.method`) |
| `invalid-params` | the params do not parse or break a rule (`data.field` when known) |
| `unsupported-version` | `hello` with another `ipc_major`; the connection is closed |
| `permission-denied` | the connection's classes lack the method's or action's (`data.class`) |
| `sandboxed` | admission refused a sandboxed or unidentifiable peer; sent once, then the connection is closed |
| `too-many-connections` | 128 connections are open; sent once, then closed |
| `rate-limited` | the connection's request bucket, its synthetic-input bucket or the screenshot rate is spent (`data.retry_ms` for the first two) |
| `busy` | too many requests of this connection are in flight, or it already has the one it may have (a picker, a screenshot, a typist job, 64 runtime binds) |
| `not-batchable` | a `batch` holds an action that answers later |
| `batch-too-large` | a `batch` holds more than 64 actions |
| `no-such-window`, `no-such-workspace`, `no-such-output`, `no-such-layer`, `no-such-bind`, `no-such-session` | the id does not exist (any more), or nothing matches |
| `no-focused-window`, `no-focused-output` | the id was left out and nothing is focused |
| `unsupported` | not available in this build or session (`data.feature`) |
| `input-blocked` | the synthetic-input gate is closed (`data.reason`: `"locked"` or `"dialog"`) |
| `pointer-locked` | `pointer-move` while a client holds a pointer lock |
| `unmapped-key` | the current keymap cannot type the key |
| `invalid-chord`, `unsafe-chord`, `bind-conflict` | `register-bind` refused the chord ([runtime binds](#runtime-binds)) |
| `capture-denied` | `[capture] clients` refuses the capture |
| `cancelled` | the user cancelled, or the job was cancelled |
| `timeout` | a job ran past its deadline (a screenshot over 60 s) |
| `io-error` | a program, file, fd or modeset failed (`message` has the OS error) |
| `too-large` | text or data over its limit |
| `no-pid` | `kill-window` on a window without a process Skarn may signal |
| `config-error` | `reload-config` failed; the previous config stays |
| `shutting-down` | Skarn is exiting |
| `internal-error` | a bug in Skarn (logged) |
| `no-outputs` | there is no output to act on |
| `invalid-name` | a workspace name breaks the naming rules |
| `name-taken` | another workspace has that name |
| `wrong-workspace-kind` | the action does not apply to that kind of workspace (renaming a special one) |
| `invalid-reference` | the workspace reference does not resolve |
| `locked` | the session is locked (screenshots and pickers) |
| `session-inactive` | another virtual terminal has the screens |
| `invalid-region` | a screenshot region is empty or outside every output |
| `outputs-changed` | the outputs changed under a screenshot, or a picker could not be shown (no output) |
| `render-failed`, `encode-failed` | the screenshot could not be rendered or encoded |
| `write-failed`, `file-exists`, `fd-write-failed` | the screenshot could not be written: a file (its directory, say), a file that exists without `overwrite`, the fd |
| `no-such-clipboard-entry` | the clipboard history has no entry with that id (`data.id`), or the helper lost it meanwhile |
| `ocr-unavailable`, `ocr-failed` | OCR (the editor's Ctrl+T) has no `tesseract`, or it failed |

---

## Security

### Who may connect

The IPC trusts **programs of Skarn's own user that run outside a sandbox**: they could edit
`config.toml` (binds that run anything), capture the screen, bind virtual devices on other
compositors and ptrace their siblings anyway. The IPC gives them the same power, split into
classes the user can switch off. It never gives anyone, over the IPC:

* control of Skarn's consent dialogs (the sharing picker, the shortcuts dialog, the colour and
  window pickers, the screenshot editor) or of the lock screen;
* a stream of raw key or pointer events: there is no input-event topic, and runtime binds see only
  chords that cannot observe typing;
* screenshots around `[capture] clients`.

**Admission**, on every connection, before anything is read:

1. The peer's uid (`SO_PEERCRED`) must be Skarn's; another user's connection is closed silently.
2. Skarn takes a pidfd of the peer (`SO_PEERPIDFD`), so a pid reused while it looks is noticed.
3. A peer in Skarn's own mount namespace is a host process and is admitted at once.
4. A peer in another mount namespace (bubblewrap, a unit with a private namespace, a toolbox) is
   looked at on a worker thread: `/.flatpak-info` in its root makes it a Flatpak (its app id is
   read from it), `/snap.` in its cgroup a Snap, anything else a host process. The worker has 1 s;
   a peer it cannot tell is refused (fail closed).
5. A host process gets `[ipc] allow`. A Flatpak or Snap whose app id is in `[ipc] sandboxed_read`
   gets the `read` class (if `allow` has it). Every other sandboxed or unidentifiable peer gets
   `{"id":null,"error":{"code":"sandboxed",…}}` and is closed.

Flatpak applications cannot even reach the socket unless the user grants them the runtime
directory: **never grant an application `--filesystem=xdg-run/skarn`**; admission is the second
line of defence. A socket passed to another process keeps the identity of the process that
connected (a property of Unix sockets).

### Classes

Every method and every action needs one class (`permission-denied` with `data.class` otherwise);
`subscribe` needs `read`, plus `cursor` for the `cursor` topic and `clipboard` for the `clipboard`
topic. Bindings run with every class
(they are the user's own config), except a binding fired by an IPC `key` with `binds: true`, which
runs with that connection's classes.

| Class | Methods and actions | Why it is separate |
|-------|---------------------|--------------------|
| `read` | `version` and every query but `cursor` (`window-icon` and `config-get` included), `subscribe` to every topic but `cursor`, `pick-window` | the exposure ext-foreign-toplevel-list already gives regular clients |
| `cursor` | `cursor`, the `cursor` topic | where the user is looking, continuously |
| `window` | the window (`set-window-opacity` and `set-window-blur` included), workspace and keyboard-layout actions, `toggle-shortcuts-inhibit`, `emit-event` | rearranging the desktop |
| `output` | `focus-output`, `set-output-power`, `configure-output`, `toggle-hdr`, `inhibit-idle`, `brightness`, `night-light`, `zoom` | modesets, dark screens, keeping the session awake, the picture's brightness, warmth and magnification |
| `input` | `pointer-move`, `pointer-move-relative`, `pointer-button`, `pointer-scroll`, `key`, `send-keys`, `type`, `release-input` | driving other applications |
| `capture` | `screenshot` (method and action), `pick-color`, `stop-sharing`, `stop-capture`, `set-window-no-screencast` | other applications' pixels (lifting a window's "no screen cast" uncovers them) |
| `binds` | `register-bind`, `unregister-bind` | observing chords |
| `exec` | `spawn`, `reload-config` | running programs |
| `session` | `exit`, `vt` | ending or leaving the session |
| `clipboard` | `clipboard-history`, `clipboard-entry`, `clipboard-copy`, `clipboard-delete`, `clipboard-clear`, `clipboard-set`, `subscribe` to the `clipboard` topic | everything the user ever copied: passwords that were not marked secret, tokens, private text and pictures. Never given to a sandboxed peer, whatever `[ipc] allow` or `sandboxed_read` say; a topic of its own that no default subscription includes |

`hello`, `permissions`, `sync` and `unsubscribe` need no class. A reload that changes `allow`
applies to the next request of every connection, and a subscriber loses the topics it may no longer
read (`unsubscribed {reason: "permission"}`).

A stricter set limits what a misbehaving script can do by accident, for example
`allow = ["read", "window", "cursor"]`. An `allow` that lists the classes written out (as the
sample under [`[ipc]`](#ipc) does) has the `clipboard` class only if it names it: a list from before
the class existed leaves the history closed to scripts.

The clipboard history is the one thing in the IPC that is not the compositor's own state: it is
what the user typed, copied from a password field or a page, and kept. Reading it is reading
everything they copied since the history was last wiped, so the class is separate from `read`
(which a bar or a shell needs for windows and workspaces and a Flatpak may be given), sandboxed
peers cannot have it, and `skarn --check-config` lists it among the classes of `[ipc] allow`.
Offers a password manager marks secret and the applications of `[panel.clipboard] ignore_apps` are
never recorded, so they are not in it. The events carry no contents at all.

### Captures

A non-interactive screenshot and `pick-color` are captures: they are allowed only under
`[capture] clients = "unsandboxed"` (the default), else `capture-denied`. An interactive
screenshot (the editor) is allowed under both policies, because the user chooses in Skarn's own UI;
when a program asks for one, the editor shows who asked ("Screenshot for qs") and ignores input for
its first 500 ms, so a click meant for something else cannot confirm it. One screenshot at a time
per connection (`busy`), at most two a second (`rate-limited`). A locked session refuses
screenshots and pickers (`locked`).

### The audit log

Target `skarn::ipc::audit`, at `info` with `[ipc] audit = true` (the default), else `debug`; the
fields are structured (journald keeps them):

| Line | Fields |
|------|--------|
| a connection admitted | `conn`, `pid`, `program`, `kind` (`host`, `flatpak`, `snap`), `app_id`, `allowed` |
| a connection refused | `pid`, `program`, `kind`, `app_id`, `reason` |
| a connection's first use of a class | `conn`, `class`, `method` |
| every `exec`, `session`, `output` and `capture` action | `conn`, `action` (canonical JSON, a `spawn`'s command included), `result` |
| a burst of synthetic input (the first event after 1 s without one) | the source and its kind |
| a runtime bind registered or removed | `conn`, `chord` |
| a connection closed for a limit | `conn`, `limit` |

They are in Skarn's log (`journalctl --user -t skarn`, or `~/.local/state/skarn/skarn.log`).
Skarn's default filter (`info,skarn=debug`) shows them at either level; `RUST_LOG` can hide the
debug ones.

### Denial of service

Nothing a client does makes the compositor wait. Every limit is in [Limits](#limits): a client that
never finishes a line is bounded by the line limit, a flood of connections by the connection limit,
a flood of requests by the request bucket, a slow admission by the worker's deadline, and a client
that does not read by the stall timeout.

---

## Synthetic input

The IPC's input actions, virtual keyboards and pointers (`zwp_virtual_keyboard_v1`,
`zwlr_virtual_pointer_v1`: wtype, wlrctl, wayvnc, lan-mouse, fcitx5) and Skarn's typist all go
through one core, which is the only place their policy lives.

* **The gate.** While the session is locked or one of Skarn's dialogs is up (the screenshot editor
  included), every synthetic press, motion and scroll is refused: the IPC answers `input-blocked`
  (`data.reason`: `"locked"` or `"dialog"`), virtual devices' events are dropped, typist jobs are
  cancelled with `input-blocked`. A release of a key or button the source holds always goes
  through: a release cannot type, and the seat's state needs it.
* **The gate closing releases everything** every source holds, first: a Ctrl held through the IPC
  must not reach the lock screen's password field.
* **Release on disconnect.** A connection that closes, a virtual device destroyed, a typist job
  cancelled: what it holds is released. `release-input` does it on demand.
* **A source releases only what it pressed.** Releasing a key or button it does not hold is
  ignored, so no script can lift a key a person is holding.
* **No VT switching** by synthetic keys: `XF86Switch_VT_n` goes to the focused client like any key.
* **Bindings.** An IPC `key` skips `[binds]`, runtime binds and global shortcuts unless it has
  `binds: true` (step 1, VT switching, is always skipped). Virtual keyboards and the typist never
  go through the key filter, so they never fire bindings.
* **Not a person.** The IPC's input actions and the typist are no user activity: a script does not
  keep the session awake, wake a dark screen or move `last_activity_ms`. Virtual devices are (a
  remote desktop's user is a user).

**Rates.** Each IPC connection has a bucket of 1000 events a second with a burst of 200 (a click
is 2 events, a chord tap 2 per key); a request that does not fit is refused whole (`rate-limited`
with `retry_ms`), so a tap never loses its release. Releases are free, and a chord's modifiers
the connection already holds are not charged again. Virtual devices have no bucket (wtype sends a
whole string at once), but a client sending more than 20 000 events in a second is disconnected.
Coordinates that are not finite and chords that do not parse are `invalid-params`.

**The typist** types `type` and `send-keys`. It is a Wayland client of Skarn's own, running on a
thread, which uploads a keymap generated for the job through its own virtual keyboard (wtype's
method), so any character types whatever the user's layout and Caps Lock say. Jobs run one at a
time (at most 16 queued, one per connection: `busy` beyond); a job with `window` moves the
keyboard focus to that window while it types and puts it back after, unless something else moved it
meanwhile. The request is answered once every key has been handled. Two virtual keyboards typing at
the same moment interfere (Smithay keeps one keymap state per seat), as on every compositor.

**Virtual devices** are offered to regular clients (unsandboxed programs of the session) while
`[input] virtual_devices = true` (the default); never to Flatpak applications, XWayland or the
portal's dialogs. `false` removes the globals on reload (devices already made keep working).

---

## Window icons

Every window object carries an icon descriptor, worked out by Skarn with the chain its titlebars
use, so the IPC and the titlebars agree:

| Order | Wayland window | X11 window | `source` |
|-------|----------------|------------|----------|
| 1 | the `xdg_toplevel_icon_v1` name (a theme name; one with `/` is ignored) | the desktop entry matched by `WM_CLASS` class, then instance | `toplevel-name` / `desktop-entry` |
| 2 | the `xdg_toplevel_icon_v1` buffers | `_NET_WM_ICON` pixels | `toplevel-buffer` / `x11` |
| 3 | the desktop entry: a sandboxed client's app id first (exactly; a client cannot forge it), then `app_id` by the usual heuristics | – | `desktop-entry` |
| 4 | none | none | `none` |

**WindowIcon:**

| Field | Type | Meaning |
|-------|------|---------|
| `source` | `"toplevel-name"` \| `"toplevel-buffer"` \| `"desktop-entry"` \| `"x11"` \| `"none"` | where the icon comes from |
| `name` | string \| null | an icon name for the consumer's own theme lookup (Quickshell's `iconPath`); never a path |
| `file` | string \| null | the entry's `Icon=` when it is an absolute path |
| `desktop_id`, `desktop_file` | string \| null | the matched entry (`"org.mozilla.firefox.desktop"`) and its path, whenever one matched |
| `app_name` | string \| null | the entry's `Name=`, untranslated |
| `path` | string \| null | for `toplevel-buffer` and `x11` only: a 64 px PNG of the window's own pixels; `null` otherwise |
| `serial` | integer | grows whenever anything above, or the pixels behind `window-icon`, change |

**`window-icon {id, size, scale}`** renders the icon at `size × scale` pixels (8 … 1024, else
`invalid-params`) and answers `{path, width, height, serial, source}` once the PNG exists; a window
without an icon answers `path: null` (and a size of 0). At most 16 are in flight per connection.

**The cache** is `$XDG_RUNTIME_DIR/skarn/icons/`: files are named by the SHA-256 of their PNG
bytes, so equal pixels give the same path across windows and across Skarn instances, and are
written under a temporary name and renamed. An event naming a `path` is sent only once the file
exists; a file a live window names is never collected, nor one whose last window closed less than
60 s ago, nor one returned less than an hour ago. The cache is collected at start and every 10
minutes when it grows past 64 MiB or 4096 files.

Until Skarn's desktop index exists (a moment after start), `desktop_*` fields are `null` and come in
a `window-changed`. A lookup that misses rescans the desktop entries at most every 30 s, and a
reload rescans; an icon theme change does not bump `serial`. Any change produces `window-changed`
with `"icon"` in `changed`, then `window-icon-changed {id, icon}`: a consumer caching rendered icons
fetches again on either. X11 pixels need the X11 helper (feature `x11-icons`).

---

## Screenshots and pickers

The IPC takes no screenshot itself: it hands requests to Skarn's screenshot tool (rendered
offscreen from the composited scene, SDR PNG, HDR highlights rolled off; `docs/SCREENSHOT.md`),
the pipeline bindings use, with the connection's peer as the requester. IPC screenshots are stills
only; live previews go through hyprland-toplevel-export, screencasts through the portal.

### The `screenshot` method

| Param | Default | Meaning |
|-------|---------|---------|
| `target` | `"interactive"` | `"interactive"` (the editor), `"focused-output"`, `"focused-window"`, `"all-outputs"`, `{"output": "DP-1"}`, `{"window": "<id>"}`, `{"region": {"x", "y", "width", "height"}}` (global logical) |
| `edit` | false | with `focused-output`, `focused-window` or `all-outputs`: open the editor with that preselected; with another target `invalid-params` |
| `cursor` | `[screenshot] cursor` | paint the pointer |
| `decorations` | false | window targets only: take Skarn's titlebar and border too; with another target `invalid-params` |
| `hide_caller` | false | leave out the surfaces of the caller's own Wayland clients (same pid) from output, region and all-outputs stills; a program that runs `skarn msg` is not the caller, `skarn msg` is |
| `save` | `"config"`, or `"none"` with `fd` | `"none"`, `"config"` (the `[screenshot] path` template) or `{"file": "/abs/path.png", "overwrite": false}` (absolute, at most 4096 bytes, no NUL; its directory must exist; without `overwrite` an existing file is `file-exists`) |
| `fd` | false | write the PNG to the descriptor sent with the request (a pipe or a file) |
| `clipboard` | false | put the image on the clipboard (never forced) |
| `notify` | false | show the screenshot notification |
| `freeze` | `[screenshot] freeze` | interactive only: freeze the screens while selecting |

The method's deliveries are its own: `[screenshot]`'s `save`, `clipboard` and `notify` do not apply.
A non-interactive request with nothing to deliver (`save: "none"`, no `fd`, no `clipboard`) is
`invalid-params`. A region is clipped to the outputs and must not be empty (`invalid-region`); a
region too wide for the renderer is exported at a lowered scale, never refused.

**The reply** `{screenshot: ScreenshotInfo}` is sent only when the image exists: the file renamed
into place, the fd written and closed, the clipboard offer in place, never before. A connection that
closes cancels its screenshot.

**ScreenshotInfo** (also the `screenshot` action's reply and the `screenshot-taken` event):

| Field | Type | Meaning |
|-------|------|---------|
| `id` | integer | the screenshot's id, from 1, never reused while Skarn runs |
| `action` | `"done"` \| `"copy"` \| `"save"` \| `"ocr"` | how the user finished the editor; `"done"` for the others |
| `width`, `height` | integer | the PNG's size in pixels |
| `scale` | number | pixels per logical pixel |
| `target` | capture target | what was taken, resolved (a `focused-window` target names the window) |
| `region` | `{x, y, width, height}`, numbers | the area in the global logical layout (a window's: its geometry then) |
| `path` | string \| null | the file saved |
| `hdr_path` | string \| null | the HDR picture saved next to it, with `[screenshot] hdr` and HDR content on a screen in HDR mode: a 16-bit PNG, PQ with BT.2020 primaries (`cICP` 9/16/0/1) |
| `bytes` | integer | the PNG's size, written to the file or the fd |
| `clipboard` | `null` \| `"image"` \| `"text"` | what was put on the clipboard |
| `text` | string \| null | the OCR text, when the user chose OCR (never in the event) |
| `hdr_content` | bool | some pixel came from an HDR source |
| `requester` | `"bind"` \| `{"ipc": Peer}` | who asked |
| `time_ms` | integer | when |

Errors: `cancelled` (Esc in the editor), `capture-denied`, `busy`, `rate-limited`, `locked`,
`session-inactive`, `no-such-window`, `no-such-output`, `invalid-region`, `outputs-changed`,
`render-failed`, `encode-failed`, `write-failed`, `file-exists`, `fd-write-failed`, `timeout` (over
60 s), and for OCR `ocr-unavailable`, `ocr-failed`.

| Client | Delivery |
|--------|----------|
| `skarn msg screenshot -o -` | `fd` with the CLI's stdout: pipe it into another program (`satty -f -`) |
| `skarn msg screenshot -o shot.png` | `save: {"file": …}`: Skarn writes it off the main thread |
| QML (Quickshell's `Socket` cannot pass descriptors) | `save: "config"` or `{"file": …}`, then the reply's `path` |
| Rust | either; `Client::call_with_fd` |

### `pick-color`

Opens the colour picker the portal uses, captioned with the asking program. When the user clicks,
Skarn takes a still of the one logical pixel there, without the pointer, delivered in memory, and
answers `{color: {r, g, b, hex}, output, x, y}`: `r`, `g`, `b` are 0–1 sRGB, `hex` is `"#rrggbb"`,
the SDR value the screenshot tool would write; `x`, `y` are the middle of the picked physical pixel
in global logical coordinates, and `output` its output. Esc answers `{color: null}` (and `null`
for the rest). As any pixel is a capture, it follows `[capture] clients` like a non-interactive
screenshot, and the still is a screenshot like any other: `screenshot-taken` reports it.

### `pick-window`

Opens the window picker: a crosshair, the window under the pointer outlined, a card on the
pointer's output naming the asking program ("Click a window to show it to qs. Esc cancels."), and
the first 500 ms ignored. A click on a window or its
titlebar answers `{window: Window}`; clicks on layer surfaces or the desktop pick nothing; Esc
answers `{window: null}`, as does a window that closed after it was clicked. Its class is `read`.

Both pickers: one per connection at a time (`busy`), a connection that closes takes its picker
away, a locked session answers `locked`, and a picker that cannot be shown (no output) answers
`outputs-changed`.

---

## Clipboard history

Skarn's native panel keeps a history of what is copied ([`docs/PANEL.md`](PANEL.md), "Clipboard
manager"): text, pictures, files, links and colours, in the panel helper's store. The `clipboard`
class gives scripts and shells the same view and the same actions, without the popup. With
`[general] panel = false` (or `[panel.clipboard] enable = false`) there is no history: its methods
answer `unsupported` with `data.feature = "clipboard-history"` and `data.reason`, and the feature
is not in `version.features`. `clipboard-set` needs no history.

**`clipboard-history`** answers a page of [ClipboardEntry](#clipboardentry) objects, newest first,
and `total`, the number that matched. `kind` keeps one kind (`text`, `image`, `files`, `link`,
`colour`), and `text` the entries whose text, file names and paths or application contain it,
without regard to case; both apply before the page. `limit` is 1 ... 500 and `text` at most 256
bytes (`invalid-params`). A listing never carries a picture's pixels, only its size.

**`clipboard-entry`** fetches the content of entry `id`. An entry has one or two forms, and `mime`
(one of the reply's `mimes`) picks one: text has `text/plain;charset=utf-8` and the other text
names, a picture `image/png`, a file list `text/uri-list` (`file://` lines) and
`text/plain;charset=utf-8` (the paths, one per line). Text comes in the reply as `text` (up to
1 MiB; more is `too-large`). Anything else, and text with `fd: true`, is written to the file
descriptor sent with the request line, as a screenshot is ([file descriptors](#file-descriptors)):
a picture without `fd` is `invalid-params` (`data.field = "params.fd"`). The reply comes once
everything is written, `text` is then `null`, and `bytes` says how much. Reading changes nothing:
the entry stays where it is, under its id.

**`clipboard-copy`** puts entry `id` back on the clipboard, served by Skarn like a screenshot, and
moves it to the top of the history under a new id (its old id then answers `no-such-clipboard-entry`;
`clipboard-history` shows the new one). It answers when the clipboard has it, or `cancelled` when
something else was copied meanwhile. **`clipboard-delete`** forgets one entry and
**`clipboard-clear`** all of them, and the files they are kept in. **`clipboard-set`** makes Skarn
the owner of the clipboard with `text`, as a calculator's result is (until another application
copies), and the history records it like any copy.

**The `clipboard` topic** is opt-in (the default subscription does not include it) and needs the
`clipboard` class. Its snapshot and its events carry **metadata only**: id, kind, mime, size,
application and time, never a preview or a path, so a status bar can show a count or follow the
history without being told what was copied; it asks `clipboard-history` for more. Entries never
change under their id, so there is `added`, `removed` and `cleared`: copying an entry again is a
`removed` of its old id and an `added` of the new one, and wiping the history is one `removed` per
entry followed by one `cleared`. A reader that falls behind is served as for the other topics
([falling behind](#a-reader-that-falls-behind)).

```sh
skarn msg clipboard-history --limit 5                    # 412  text (1.2 KiB)  firefox  …
skarn msg -j clipboard-history --kind image | jq '.entries[0].id'
skarn msg clipboard-entry 412                            # the text
skarn msg clipboard-entry 409 -o - > picture.png         # a picture
skarn msg clipboard-copy 409                             # back on the clipboard
echo "from a script" | skarn msg clipboard-set -
skarn msg event-stream clipboard                         # entries as they are copied
```

---

## Runtime binds

A connection registers key chords of its own with `register-bind {chord, description, on}`. They
notify the connection (`bind-triggered {id, state}`) instead of running an action: a shell's
launcher, switcher or OSD key, without editing `config.toml`. `skarn msg bind CHORD` prints one
line per press.

* **Which chords.** Chords use the `[binds]` syntax. Only chords that cannot observe typing are
  taken: Super, Ctrl or Alt held; or a key that types nothing (F1–F24, the `XF86` keys, Print,
  Pause, Scroll Lock); or a bare modifier key (`Super_L`, for a launcher that opens on Super).
  Plain letters and Shift+letter are `unsafe-chord`, as are the virtual terminal switches. A chord
  that does not parse is `invalid-chord`.
* **Conflicts.** A chord is had once: a `[binds]` entry (Skarn's defaults included), an
  application's global shortcut, or another runtime bind already holding it answers `bind-conflict`,
  `data.with` naming it. The other way round, the portal refuses an application a runtime bind's
  chord, and a reload whose `[binds]` takes the chord revokes the runtime bind
  (`bind-revoked {id, reason: "config"}` to its owner).
* **Matching** is step 6 of the key filter (`docs/WORKSPACES.md`, "The order a key goes through"):
  after `[binds]` and before applications' global shortcuts; never while the session is locked, a
  dialog is up or shortcuts are inhibited; for an IPC `key` only with `binds: true`. A matched press
  is swallowed with its release, like a config bind's, except on a bare modifier key, which only
  notifies and still reaches the client (a modifier a client never saw going down would confuse
  it).
* **Notifications** go to the owning connection alone, whether it subscribed or not; `on` says
  whether presses, releases or both notify. Other `binds` subscribers see the bind in the list
  (`source: "client"`, with its `owner`), never its presses.
* **Lifetime.** Until `unregister-bind`, a revoking reload, or the connection closing.
* **Limits.** 64 per connection and 512 in all (`busy`); descriptions are cut to 256 bytes.

```text
→ {"id":1,"method":"register-bind","params":{"chord":"Super+D","description":"launcher"}}
← {"id":1,"ok":{"bind":{"id":"client:1","chord":"Super+D","description":"launcher","source":"client","action":null,"owner":{"pid":4711,"program":"qs"},"app_id":null,"on":"press"}}}
← {"event":"bind-triggered","id":"client:1","state":"press"}
← {"event":"done","seq":88,"snapshot":false,"time_ms":81250311}
```

---

## `skarn msg`

`skarn msg` is Skarn's client for shells and scripts: `skarn msg [options] <command> [args…]`.
It connects, sends `hello`, sends one request and prints the answer (or, for the streams, keeps
printing). `skarn msg --help` lists everything. It needs no running compositor to parse its own
arguments, and `cargo run -- msg …` does not build the portal first.

### Options

Options come before the command.

| Option | Meaning |
|--------|---------|
| `--socket PATH` | the socket (default: [discovery](#where-it-is)) |
| `--json`, `-j` | print the reply's `ok` object as one line of JSON; streams print JSON lines |
| `--pretty` | indent the JSON (implies `--json`) |
| `--timeout MS` | give up after MS milliseconds; `0` waits forever. The default is 5000, except for `event-stream`, `watch` and `bind`, and for replies that wait for a person or a job: the methods `screenshot`, `pick-color`, `pick-window`, and an `action` or `batch` carrying `screenshot`, `send-keys`, `type` or `kill-window`, whether sent by a named command or by `request` |

### Commands

| Command | Request |
|---------|---------|
| `version`, `permissions` | the methods of the same name |
| `windows` (`clients`) | `windows` |
| `window [ID]` | `window`, else `focused-window` |
| `window-at X Y` | `window-at` |
| `icon ID [--size N] [--scale S]` | `window-icon`; prints the path |
| `workspaces [--output NAME]`, `workspace [ID]` | `workspaces`; `workspace`, else `focused-workspace` |
| `outputs` (`monitors`), `output [NAME]` | `outputs`; `output`, else `focused-output` |
| `focus`, `keyboard`, `cursor`, `binds`, `session`, `sync` | the methods of the same name |
| `layers [--output NAME]` | `layers` |
| `devices` | `input-devices` |
| `config [KEY]` | `config`, or `config-get` with `KEY` |
| `captures` | `capture-sessions` |
| `ACTION [ARG] [field=value…]` | `action`: every action name is a command (`skarn msg focus-workspace 3`) |
| `action ACTION [ARG] [field=value…]`, `action 'JSON'` | `action` |
| `batch 'ACTION; ACTION; …'`, `batch -` | `batch`; with `-`, one action per line on stdin (`#` comments and blank lines skipped) |
| `type TEXT` | the `type` action |
| `key CHORD [--press \| --release] [--binds]` | the `key` action |
| `click [BUTTON]`, `move X Y`, `move-by DX DY`, `scroll DY [DX]` | `pointer-button`, `pointer-move`, `pointer-move-relative`, `pointer-scroll` |
| `screenshot [TARGET] [options]` | the `screenshot` method ([below](#screenshot)) |
| `pick-color`, `pick-window` | the methods |
| `clipboard-history` (`clips`) `[--limit N] [--offset N] [--kind KIND] [TEXT…]` | `clipboard-history`; one line per entry: id, kind and size, application, preview |
| `clipboard-entry ID [--mime TYPE] [-o -]` | `clipboard-entry`; prints a text; with `-o -` the content (any kind) goes to stdout |
| `clipboard-copy ID`, `clipboard-delete ID`, `clipboard-clear` | the methods of the same name |
| `clipboard-set TEXT` | `clipboard-set`; `-` reads the text from stdin |
| `bind CHORD [--release \| --both]` | `register-bind`, then one line per trigger until interrupted |
| `event-stream [TOPIC…] [--no-snapshot]` | `subscribe` (default topics without any), then every event |
| `watch QUERY [ARGS]` | `subscribe` and a replica: prints the query's answer at once and again after every batch that changed it (not when it did not: a title change does not reprint `workspaces`). Queries: `windows`, `window [ID]`, `workspaces [--output NAME]`, `workspace [ID]`, `outputs`, `output [NAME]`, `focus`, `keyboard`, `layers [--output NAME]`, `binds`, `session`, `cursor` |
| `request JSON` | the raw request `{"method": …, "params": …}` (an `id` is added when missing); prints the reply's `ok` object as one line of JSON |

The JSON schema command of the design (`skarn msg schema`) is not built: `schema` answers with a
usage error, as the crate's `schema` feature does not exist yet.

### Action arguments

`skarn msg ACTION [ARG] [field=value…]` builds the same JSON the socket takes and parses it with the
same code, so the CLI cannot drift from Skarn:

* `ARG` (at most one) fills the action's primary field;
* `field=value` fills a field; `-` in field names is accepted for `_` (`app-id=firefox`);
* a value that parses as JSON (`3`, `true`, `null`, `"quoted"`, `[…]`, `{…}`) is that JSON; anything
  else is a string (`title=Mozilla Firefox` needs quoting only for the shell);
* `skarn msg action '{"focus-window":{"app_id":"firefox"}}'` takes JSON directly.

### `screenshot`

`TARGET` is `interactive` (the default), `focused-output`, `focused-window`, `all-outputs`,
`output NAME`, `window ID` or `region X,Y WxH` (grim's and slurp's syntax). Options: `--edit`,
`--cursor`, `--decorations`, `--hide-caller`, `--clipboard`, `--notify`, and where the image goes:

* `-o -` sends the CLI's stdout as the descriptor (refused, exit 2, when stdout is a terminal);
  with `--json` the `ok` object goes to stderr, since stdout holds the PNG;
* `-o FILE` sends `save: {"file": <FILE made absolute>}` (an existing file is `file-exists`);
* `--save`, and the default without `-o`, sends `save: "config"`.

It prints the path (nothing with `-o -`); `--json` prints `{"screenshot": ScreenshotInfo}`.

### Output and exit status

Without `--json`, answers are printed for people (`Window Qb3k… (focused)`, `Focused workspace 9
on DP-1`), and `event-stream` prints one line per event and nothing for `done`. This output may
change; scripts use `--json`.

| Status | Meaning |
|--------|---------|
| 0 | success |
| 1 | Skarn answered an error (code and message on stderr) |
| 2 | a usage error |
| 3 | no connection: no socket, nothing listening, admission refused, or no `hello` answer in time |
| 4 | a protocol error: a malformed answer, `unsupported-version`, or the connection closed or timed out after `hello` |
| 130 | interrupted (Ctrl+C) during `event-stream`, `watch` or `bind` |

### Examples

```sh
skarn msg focus-workspace 3                          # {"focus-workspace":3}
skarn msg focus-workspace special:magic output=DP-2
skarn msg move-window-to-workspace 4 follow=false
skarn msg focus-window app_id=firefox || firefox &   # run or raise
skarn msg close-window id=Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv
skarn msg set-output-power off                       # every output
skarn msg configure-output output=DP-1 scale=1.25
skarn msg batch 'focus-window Qb3kPz0f8uA1wX9cYt6eLm2nR5sH7jDv; move-window-to-workspace 2'
skarn msg -j windows | jq -r '.windows[] | select(.focused) | .geometry'
skarn msg screenshot output DP-1 -o - | satty -f -
skarn msg screenshot region "$(slurp)" -o ~/shot.png
skarn msg screenshot interactive --clipboard
skarn msg type 'Hello, wörld €'
skarn msg key ctrl+shift+t
skarn msg -j request '{"method":"window-at","params":{"x":900,"y":500}}'
skarn msg --json event-stream windows focus
skarn msg watch workspaces                           # eww: (deflisten ws "skarn msg watch workspaces")
```

---

## Using it from Quickshell

Quickshell's `Socket` cannot pass file descriptors and does not reconnect by itself, so the simplest
robust client runs `skarn msg`: one long-running `event-stream` process whose snapshot resyncs
everything whenever it is restarted, and one short `request` process per action or query. Programs
Skarn starts find it in `SKARN_EXE`, which also works when Skarn runs from a development tree. The
port's `services/Skarn.qml` is a complete version of this.

```qml
pragma Singleton
import QtQuick
import Quickshell
import Quickshell.Io

Singleton {
    id: skarn
    readonly property string exe: Quickshell.env("SKARN_EXE") || "skarn"
    property bool ready: false        // the snapshot arrived
    property var windows: ({})        // id -> Window
    property var workspaces: ({})     // id -> Workspace
    property var outputs: ({})        // name -> Output
    property var focus: null

    // Events: restarted when it ends; its snapshot resyncs everything.
    Process {
        id: events
        running: true
        command: [skarn.exe, "msg", "--json", "event-stream", "windows", "workspaces", "outputs", "focus"]
        stdout: SplitParser { onRead: line => skarn.apply(JSON.parse(line)) }
        onExited: { skarn.ready = false; restart.start() }
    }
    Timer { id: restart; interval: 1000; onTriggered: events.running = true }

    // Requests: fire and forget. `request` prints the `ok` object and exits 0, or exits 1 on an error.
    function request(method, params) {
        Quickshell.execDetached([exe, "msg", "--json", "request",
                                 JSON.stringify({ method: method, params: params ?? {} })])
    }
    function action(a) { request("action", a) }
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
        case "done": if (ev.snapshot) ready = true; break
        }
    }
}
```

* **Actions whose reply matters** (a query, a screenshot's path) run a `Process` with a
  `StdioCollector` and parse its stdout: the `ok` object on success, nothing (exit 1) on an error.
  A screenshot sent this way is not timed out by `skarn msg`, so the editor can stay open as long
  as the user needs.
* **Icons:** `Quickshell.iconPath(w.icon.name)` when `name` is set, else `w.icon.file` or
  `w.icon.path`, else `skarn msg icon <id>`; fetch again on `window-icon-changed`.
* **Pairing with `ToplevelManager`** (whose toplevels have no id; only needed for the hover
  previews' `ScreencopyView`): Skarn creates wlr-foreign-toplevel handles in `created_seq` order,
  and Quickshell lists toplevels in the order they become ready, so the n-th listed window by
  `created_seq` is the n-th `Toplevel`; confirm each pair by `app_id` and `title`. Activation and
  closing go through the IPC by id, never through the pairing.

---

## Using it from Rust

The `skarn-ipc` crate (`ipc/`, edition 2024) holds every type of the wire; Skarn itself uses the
same types for the server and for `[binds]`, so the two sides cannot drift. It depends on nothing of
Skarn.

| Module | Holds |
|--------|-------|
| `wire` | the request envelope (`ClientMessage`), replies, `ServerMessage`, `LineBuffer` (a line splitter with a length cap) |
| `request` | `Request` (one variant per method, `Request::METHODS`), a params and a reply struct per method, the `Method` trait tying them together |
| `action` | `Action` (every action, `Action::NAMES`, `class()`, `bindable()`, `pointer_only()`), the argument types with `FromStr`, `ActionReply` |
| `bind` | `BindValue`: a `[binds]` value with its flags, or `"none"` |
| `model` | every object |
| `event` | `Event` (`Event::NAMES`), `Topic`, `TopicSet` |
| `error` | `ErrorCode` (`ErrorCode::ALL`), `ErrorBody` |
| `class` | `Class`, `ClassSet` |
| `socket` | `discover` |
| `replica` | `Replica`: a client-side copy of the state, kept by applying events |
| `client` (feature `client`) | the blocking `Client`, with descriptor passing |
| `cli` (feature `cli`) | `skarn msg` |

```rust
use skarn_ipc::{Client, action::Action, request::WindowsParams};

let mut client = Client::connect()?;                        // discover, connect, hello
let windows = client.call(&WindowsParams {})?.windows;      // a typed request
client.action(&"close-window".parse::<Action>()?)?;         // an action, in any written form
let mut stream = client.subscribe(None, true)?;             // default topics, with a snapshot
let mut replica = skarn_ipc::Replica::default();
while let Some(event) = stream.next() {
    replica.apply(&event?);                                 // the state, kept current
}
```

The model and reply structs are plain data with public fields, filled with `#[serde(default)]` and
ignoring unknown fields, so a program built against an older crate reads a newer Skarn; the crate's
version follows Skarn's, and a new field is a Rust API change. A program that must work across
Skarn versions relies on the wire promise ([versions](#versions-and-changes)), not on an exact crate
version.

---

## Configuration

### `[ipc]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | serve the socket; `false` closes it (on reload too) |
| `allow` | all ten classes | the classes unsandboxed programs of the user may use |
| `sandboxed_read` | `[]` | Flatpak and Snap application ids that may use the `read` class (if `allow` has it); every other sandboxed peer is refused |
| `audit` | `true` | audit lines at info level; `false`: debug |

Every key applies on reload: `enable` opens or closes the socket, `allow` and `sandboxed_read` take
effect for the next request of every connection, `audit` for the next line.

```toml
[ipc]
enable = true
allow = ["read", "cursor", "window", "output", "input", "capture", "binds", "exec", "session", "clipboard"]
sandboxed_read = []
audit = true
```

### Elsewhere

| Key | Default | Meaning |
|-----|---------|---------|
| `[input] virtual_devices` | `true` | offer `zwp_virtual_keyboard_manager_v1` and `zwlr_virtual_pointer_manager_v1` to regular clients ([synthetic input](#synthetic-input)); applied on reload |
| `[general] env` | `{}` | variables for every program Skarn starts, next to `SKARN_SOCKET` and `SKARN_EXE` (which, like the other names Skarn sets itself, it may not name) |
| `[capture] clients` | `"unsandboxed"` | `"portal"` refuses the IPC's non-interactive screenshots and `pick-color` (`capture-denied`) |
| `[screenshot]` | | the defaults of the `screenshot` action; the method's deliveries are its own |

`skarn --check-config` prints an `ipc:` line, and every key is in `config.example.toml`.

---

## Limits

| Limit | Value | Beyond it |
|-------|-------|-----------|
| connections | 128 | `too-many-connections`, then closed |
| a request line | 64 KiB | `request-too-large`, then closed |
| requests read and not answered | 64 | Skarn stops reading the connection until replies are written |
| requests parsed per wake-up | 32 | the rest on the next loop turn |
| requests | 500 a second, bursts of 1000 | `rate-limited` with `retry_ms` |
| requests answering later, in flight | 8 per connection (`window-icon` 16) | `busy` |
| actions in a batch | 64 | `batch-too-large` |
| unclaimed file descriptors | 4 per connection | further ones closed on receipt |
| admission of a peer in another mount namespace | 1 s, 4 workers | refused |
| unwritten events | 256 KiB (back below 64 KiB) | deltas merged, notifications queued ([falling behind](#a-reader-that-falls-behind)) |
| queued notifications | 256 | the oldest dropped, `events-lost` |
| unwritten replies | 16 MiB | closed |
| nothing read of what is pending | 30 s | closed |
| synthetic input per connection | 1000 events a second, bursts of 200 | `rate-limited` |
| virtual-device events | 20 000 a second | the client is disconnected |
| `type` text | 4096 bytes | `too-large` |
| `send-keys` chords | 64 | `invalid-params` |
| typist jobs | 16 queued, one per connection | `busy` |
| screenshots | one in flight per connection, two a second | `busy`, `rate-limited` |
| pickers | one per connection | `busy` |
| runtime binds | 64 per connection, 512 in all | `busy` |
| `emit-event` data | 16 KiB of JSON | `too-large` |
| window tags | 64 bytes each, 32 per window | `invalid-params` |
| `hello` client name | 64 bytes | cut |
| `shutdown` flush | 100 ms | closed anyway |


### Monitor settings and confirmation

`output-settings` (class `read`) returns `{outputs, revision, config_reloads}`. Each entry names a
physically connected monitor, including disabled ones, with `current` (an enabled `Output` or
null), its offered `modes` (refresh in mHz), resolved `configuration`, nullable HDR/VRR capability
flags, and EDID luminance values. Unknown capabilities are null. `mirroring` names the output an
entry shows instead of being a screen of its own (`[outputs] mirror`), and is null otherwise: a
mirror is on, but it is in no layout, so its `current` is null. The regular `outputs` query
continues to list enabled outputs that are screens only. `revision` covers geometry, modes, power and policies;
focus, workspaces and content-driven HDR/VRR activity do not invalidate an editor's draft.

`configure-output` accepts every output setting. `clear` removes a nullable value, for example
`["mode", "max_luminance"]`; setting and clearing the same field is invalid. `reset: true` starts a
new override from just this request's fields. These controls use the `output` capability class.

The `output-preview` feature offers a connection-owned confirmation transaction:

* `preview-outputs {outputs, revision, config_reloads, candidate_sha256}` validates up to 32 patches,
  each with `reset: true`, against the `output-settings` revision. It rejects disconnected layouts,
  overlap, unavailable modes and disabling the last lit monitor before applying. The reply is
  `{lease, state: "previewing", remaining_ms, message}`, after the backend has applied the trial.
* The compositor runs the 15-second timer. Owner disconnect, lock, hotplug, explicit Revert or
  expiry restores the previous runtime overrides, including HDR toggles. Concurrent output writers
  receive `busy`. Cross-GPU changes use coordinated rollback.
* `keep-output-preview {lease}` from the same connection enters a single 5-second persistence
  window. The editor atomically replaces its already validated candidate; only a successful reload
  of those exact SHA-256 bytes completes the transaction. Keep alone does not save anything.
* `revert-output-preview {lease}` cancels the owner's trial. `output-preview-status {lease}` reports
  the current state or one of the most recent 32 completed records. Completed states are `kept`,
  `reverted`, `superseded` or `failed`. Reconnection may query status, but cannot take ownership.
* A different successful config reload supersedes the trial. Rollback never rewrites the file.
  A saved candidate that fails backend verification is reported as failed, with the file retained
  for an explicit corrective edit. Timer and backend errors appear in `message`.

Headless connectors support the same scale, transform, enable, position and colour transaction,
with real target reconfiguration. Their modes and hardware capabilities are those of the fixture.

`identify-outputs {}` (class `output`, feature `identify-outputs`) shows each enabled connector's
name for three seconds. The native labels take no input or keyboard focus, work with the panel
disabled, follow geometry changes, and stay out of captures. Locking, owner disconnection or a
replacement request clears them. The method replies with `{}` immediately.

The outputs event topic also carries `output-settings-changed {}` when the physical connector
inventory changes, including disabled connectors. Settings clients refresh `output-settings` in
response; existing replicas may ignore this notification without changing their enabled outputs.

### Chord capture and bind origins

`capture-chord {}` (class `binds`, feature `capture-chord`) waits for one **physical** chord.
The connection alone receives `chord-capture-progress {modifiers}` while it waits. The reply has
`chord` in config canonical spelling, `clear = true` for Backspace/Delete, or a `reason` for
cancellation. Escape cancels. Ten seconds, connection loss, lock, a dialog, an input device
removal or a VT change also ends capture. Only one connection may capture; another gets `busy`.
The captured presses and their releases are suppressed before config, runtime and portal binds.
VT switching remains available. Mouse chords need a modifier; unmodified clicks keep waiting.
Synthetic input cannot satisfy capture. Rust clients can use `Client::call_with_events` for progress.

`binds` and its snapshot include keyboard and pointer defaults and explicit unbinds. Each config
entry exposes `origin` (`default`, `panel-default`, `config`, `switcher`), `value` (the exact bind
value including flags), `default_value` (the built-in value it replaces, if any) and `on`.
An explicit unbind has `value = "none"` and no action. Client/portal binds remain read-only and
keep their owner/application. The `bind-origins` feature advertises this addition.

In `[binds]`, `on = "release"` latches a keyboard action on the matching press and fires once when
that same key is released, even when a modifier was released first. `on = "press"` is the default
and is omitted by the editor. Release cannot combine with `repeat`; interactive pointer binds
remain press-only. Lock/dialog transitions, reload, input device removal and VT switching cancel
held release actions. Synthetic actions retain the originating connection's permissions.
The `release-binds` feature advertises support.
