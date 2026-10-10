# Workspaces, bindings and the shell protocols

Skarn is a floating compositor: windows sit where they are put, overlap, and are moved and resized
with the pointer. On top of that it has what a desktop shell (a bar, a dock, a launcher, a lock
screen, an idle daemon, a clipboard manager) needs from a compositor:

* **workspaces**: numbered virtual desktops, each on one output, and special workspaces
  (scratchpads) shown over them;
* **key and pointer bindings**: a universal default set that `[binds]` is merged over, `Super` +
  drag to move and resize windows, and focus follows mouse for those who want it;
* **the shell protocols**: ext-workspace, wlr-foreign-toplevel-management,
  hyprland-toplevel-export, layer shell, ext-session-lock, ext-idle-notify and idle-inhibit,
  wlr-output-power-management, xdg-activation, the primary selection and data-control,
  keyboard-shortcuts-inhibit and single-pixel-buffer;
* **the session**: locking, idleness, switching the screens off (DPMS), and the clipboard.

This document describes what each does, how it is configured and what the user sees. Every key it
names is also in `config.example.toml`, with the same defaults; `skarn --check-config [path]`
parses a file and prints what it would do. The IPC (`skarn msg`, and the socket shells use) runs
the same actions as the bindings and is described in `docs/IPC.md`; the screen sharing portal is
`docs/PORTAL.md`. The design and the decisions behind it are in `docs/design/shell/`
(`00-contract.md` is authoritative, `01-wm-protocols-workspaces.md` has the detail).

Two words are kept apart throughout Skarn's code, logs and documents:

| Word | Means |
|------|-------|
| **workspace** | a numbered or special virtual desktop, as below; nothing else |
| **all outputs** | the composite of every output that screen capture can share ("All monitors" in the picker, `"all-outputs"` on the IPC). It was once called the "workspace" source in capture code; the restore-token kind `"workspace"`, the PipeWire mapping id `skarn-workspace` and the portal-probe alias `--workspace` keep the old word because tokens and applications have stored them |

---

## Workspaces

### What a workspace is

* A **numbered** workspace is 1 … 9999 and may have a name (`{ focus-workspace = "name:web" }`).
  A **special** workspace is named by a string (`special:magic`; plain `"special"` is
  `special:special`) and is shown *over* an output's numbered workspace, like a scratchpad.
* Workspaces are global, and each is **on one output** at a time. Every output shows exactly one
  numbered workspace (its **active** one) and at most one special workspace over it. The windows
  of every other workspace are **hidden**: out of the scene, taking no input, kept where they were
  left.
* A workspace is made when something goes to it (a switch, a window moved there) and disappears
  when it is **empty and hidden**, unless a rule makes it `persistent`.
* Every window is a member of exactly one workspace, minimized windows included. Override-redirect
  X11 windows (menus, tooltips) belong to none.
* The **focused output** is where workspace actions act and new windows open. It is the most
  recent of: the output the pointer crossed onto (with `[workspaces] focus_follows_pointer`, the
  default), the output of whatever got the keyboard focus, an output whose empty background was
  clicked, an output an action showed a workspace on, or the one `focus-output` named.

When Skarn starts, each output shows its lowest-numbered persistent workspace, else a new one (the
first output gets workspace 1, the next workspace 2, and so on).

### Where a new window goes

1. A transient window (a dialog, or an X11 window whose `WM_TRANSIENT_FOR` names another) joins
   the workspace of the window it belongs to. The windows of such a family always share one
   workspace, and moving any of them moves them all.
2. Otherwise it joins the special workspace the focused output shows, else the focused output's
   active workspace.

A window that opens on a hidden workspace (a dialog of a window there) stays hidden with it and
marks the workspace urgent, so a bar can show that something wants attention. It is placed
relative to that workspace's output, as if the workspace were shown.

### Switching

`focus-workspace` (`Super+1` … `Super+9`) shows a workspace on the focused output and gives it the
keyboard: its last focused window if that is still there, else its topmost window. A workspace
that does not exist yet is made, on the focused output. What happens to one that another output
shows is `[workspaces] on_other_output`:

| Value | Focusing a workspace shown on another output |
|-------|------------------------------------------------|
| `"swap"` (default) | it comes to the focused output, and the other output shows what the focused one showed |
| `"pull"` | it comes to the focused output; the other output goes back to its previous workspace, else its lowest-numbered hidden one, else a new empty one |
| `"jump"` | nothing moves: the focus goes to the other output |

A hidden workspace that was on another output moves to the focused output. With
`back_and_forth = true`, focusing (by number or name) the workspace already shown goes back to the
one shown before it. With `hide_special_on_switch` (the default) switching an output's workspace
also hides the special workspace shown over it.

`focus-workspace` with an `output` makes that output the focused one first
(`{ focus-workspace = { workspace = 3, output = "DP-2" } }`).

### Workspace references

Every action that names a workspace takes a reference; `[binds]`, the IPC and `skarn msg` share
the grammar:

| Reference | Names |
|-----------|-------|
| `3` | workspace 3 (made if needed) |
| `"name:web"` | the numbered workspace named `web`; if none is, the lowest free number, made with that name |
| `"special"`, `"special:magic"` | a special workspace |
| `"+1"`, `"-1"` | the focused output's next or previous existing numbered workspace, by number, wrapping at the ends with `[workspaces] wrap` |
| `"e+1"`, `"e-1"` | the same over the existing numbered workspaces of every output |
| `"r+1"`, `"r-1"` | the active number plus or minus N, existing or not (clamped to 1 … 9999) |
| `"previous"` | the workspace the focused output showed before |
| `"empty"` | the lowest-numbered empty workspace that is hidden or shown on the focused output, else a new one |

A name may not be only digits, contain `:` or control characters, start with a sign, or be
`previous`, `empty` or `special`; it is 1 … 64 bytes. Only `focus-workspace`,
`move-window-to-workspace` and `toggle-special-workspace` make workspaces; the other actions answer
`no-such-workspace` for one that does not exist.

### Special workspaces

`{ toggle-special-workspace = "magic" }` shows `special:magic` over the focused output (making it
if needed), or hides it when it is shown there already. A special workspace shown on another
output moves over the focused one. Its windows stay above the numbered workspace's windows, also
when one of those is raised or focused. A window moved to a special workspace
(`{ move-window-to-workspace = "special:magic" }`) is a scratchpad window: it comes and goes with
the toggle. Skarn binds no special workspace by default.

### Moving windows and workspaces

* `move-window-to-workspace` moves a window (the focused one, or `id`) and its transient family to
  a workspace, on top of the windows there. With `follow = true` (the default, what
  `Super+Shift+1` … `Super+Shift+9` do) that workspace is then focused as `focus-workspace` would
  focus it; with `follow = false` the window goes and the keyboard stays on the workspace it left.
* `move-window-to-output` moves a window to the active workspace of another output (`"left"`,
  `"right"`, `"up"`, `"down"`, `"next"`, `"previous"` or a connector name). With `follow` (the
  default) the window keeps the focus and that output becomes the focused one.
* `move-workspace-to-output` moves a workspace (the focused output's, or `workspace`) to an output,
  which becomes its home. A shown workspace is shown there, and the output it left falls back as
  under `"pull"`; a hidden one stays hidden.
* `rename-workspace` names a numbered workspace; `null` or `""` removes the name. A special
  workspace cannot be renamed (`wrong-workspace-kind`); a name another workspace has is
  `name-taken`.
* `focus-output` makes an output the focused output, gives the keyboard to what it shows and, with
  `warp_pointer` (the default), moves the pointer to the middle of its work area.

A window keeps its place relative to its output: moved to a workspace on another output, or shown
with its workspace on another output, it is re-based on that output and clamped so that its
titlebar stays reachable; maximized and fullscreen windows take the new output's size.

### Outputs that come and go

* **An output unplugged**: what it showed is hidden, and its workspaces go to the focused output
  (the first remaining one if it was the focused one) as hidden workspaces. They keep their
  **home**: the output a rule names, else the output the workspace was made on, else the output
  `move-workspace-to-output` sent it to.
* **An output plugged in**: every workspace whose home it is comes back, even one another output
  shows at that moment (that output falls back as under `"pull"`), and it shows what it showed when
  it went away, else its lowest-numbered persistent workspace, else its lowest-numbered one, else a
  new one.
* **An output moved** in the layout (a new position or scale): what it shows moves with it.

### Hidden and minimized windows

A window of a hidden workspace is *parked*: it is not drawn, gets no input and keeps its position
relative to its workspace's output. A client that moves it while it is parked (an X11 program
placing itself) moves it where it is parked. With `[workspaces] suspend_hidden` (the default),
Wayland windows of hidden workspaces are told they are `suspended`, so they may stop drawing, while
nothing captures them. A window capture of a hidden window (a panel's live preview, a screencast of
that window) goes on, rendered where the window is parked, and lifts the suspension while it runs.

Minimizing (`Super+N`) keeps the window a member of its workspace, parked. `restore-window`
(`Super+Shift+N`) brings back the most recently minimized window of the workspaces the focused
output shows, else the most recently minimized one anywhere, whose workspace is then shown.
`cycle-window` (`Super+Tab`) focuses and raises the least recently used window of the workspaces
the focused output shows, a minimized one first, so pressing it again and again walks through all
of them. For the other way, most recently used first and with a card of live pictures, see the
window switcher (`Alt+Tab`, [SWITCHER.md](SWITCHER.md)).

**Activating** a window (a taskbar's click through wlr-foreign-toplevel-management, xdg-activation,
the IPC's `focus-window` and `restore-window`, the screen sharing picker) restores it if it is
minimized, shows its workspace (on the output that shows it already, else on the focused output),
and focuses and raises it with its family.

Each workspace has at most one **fullscreen** window. An output shows it fullscreen only while the
workspace is shown; a special workspace shown over it covers it (and is composited normally unless
it has a fullscreen window itself).

A fullscreen window **covers its output** (nothing else is drawn there, no bar, no wallpaper; direct
scanout and `vrr = "auto"` apply) only while it holds the focus of that output: when another window of
the same workspace takes the focus (Alt+Tab, a click, a bind, `cycle-window`, the task list, a window
that opens and is allowed to take the focus), it stays fullscreen-sized and keeps running but goes
behind that window, and the wallpaper, the bar and the windows are drawn as usual. Focusing it again
raises it and it covers again. A window of another output, a layer-shell surface (rofi) or a popup of the
panel taking the keyboard changes nothing, a dialog of the fullscreen window keeps it covering, and when
the window that took the focus closes the fullscreen one covers again. `[general] fullscreen_unfocus`
changes what happens: `"lower"` (default), `"minimize"` (it is minimized when another window takes the
focus and fullscreen again when restored) or `"keep"` (it covers whatever has the focus, as before). Its
fullscreen state (xdg, `skarn msg windows`) does not change while it is behind. The design is in
[design/fullscreen-focus.md](design/fullscreen-focus.md).

### `[workspaces]`

| Key | Default | |
|-----|---------|-|
| `on_other_output` | `"swap"` | `"swap"`, `"pull"` or `"jump"`, as above |
| `back_and_forth` | `false` | focusing the workspace already shown goes back to the previous one |
| `wrap` | `true` | `"+1"`/`"-1"` (and `"e±N"`) wrap around at the ends |
| `hide_special_on_switch` | `true` | switching an output's workspace hides the special workspace shown over it |
| `suspend_hidden` | `true` | windows of hidden workspaces are told they are suspended while nothing captures them |
| `focus_follows_pointer` | `true` | the output the pointer moves onto becomes the focused output |
| `rules` | none | per workspace, below |

Rules are keyed by workspace number or `"special:NAME"`:

```toml
[workspaces.rules]
"1" = { name = "web", output = "DP-1", persistent = true }
"2" = { name = "code" }
"special:magic" = { output = "DP-1" }
```

* `name`: the name of a numbered workspace (a special workspace's name is its key). Two rules may
  not share a name. A rule's name wins over a runtime `rename-workspace`.
* `output`: its home output: it is made there, and goes back there whenever that output is
  connected.
* `persistent`: it exists even while it is empty (and is made at start).

A reload renames workspaces, changes their homes and makes the persistent ones that are missing,
but moves nothing: workspaces go home when their output is next plugged in.

---

## Key bindings

### The default set

Skarn binds a small set: leaving, closing and fullscreening a window, the workspaces, the
screenshot, the shortcuts inhibitor's way out and the two pointer binds. Everything else (a
terminal, the other window keys, outputs, HDR) is the user's to add; `config.example.toml` lists the
common ones commented out. With the native panel on (`[general] panel = true`, the default,
[docs/PANEL.md](PANEL.md)) a second set adds the launcher, the clipboard manager, the wallpaper
picker, the media keys and the brightness keys, below.

| Chord | Action | |
|-------|--------|-|
| `Super+Shift+E` | `"exit"` | leave Skarn |
| `Alt+F4` | `"close-window"` | ask the focused window to close |
| `Super+F11` | `"toggle-fullscreen"` | fullscreen on the window's output |
| `Super+Left` / `Super+Right` | `{ snap-window = "left" }` / `"right"` | that half; from the other half, back; from its own, the next output over |
| `Super+Up` / `Super+Down` | `{ snap-window = "up" }` / `"down"` | maximize or a top quarter / restore or a bottom quarter |
| `Super+1` … `Super+9` | `{ focus-workspace = 1 }` … `9` | |
| `Super+Shift+1` … `Super+Shift+9` | `{ move-window-to-workspace = 1 }` … `9` | the window goes there and the focus follows it |
| `Print` | `"screenshot"` | the screenshot editor |
| `Super+Escape` | `"toggle-shortcuts-inhibit"` | take the keyboard back from a virtual machine or remote desktop |
| `Super+MouseLeft` | `"move-window-interactive"` | drag a window from anywhere in it |
| `Super+MouseRight` | `"resize-window-interactive"` | resize it from the nearest corner |

`Ctrl+Alt+F1` … `F12` (virtual terminal switching) is built in and not a binding.

### The panel's layer

With `[general] panel = true` and `default_binds = true`, these are added after the set above (none
is on a chord of it) and before `[binds]`; the table is `PANEL_DEFAULT_BINDS` in `src/config/mod.rs`
(`panel_default_bind_table()`), the same list `skarn --check-config` reads to note a `[binds]` entry
that overrides one. With the panel off none exists, and the actions answer `unsupported`.

| Chord | Action | Flags | |
|-------|--------|-------|-|
| `Super_L` (a tap of Super) | `{ panel-toggle = "launcher" }` | | the launcher, above its button |
| `Super+C` | `{ panel-toggle = "clipboard" }` | | the clipboard manager, at the pointer |
| `Super+L` | `"lock"` | | the panel's lock screen |
| `Super+W` | `{ panel-toggle = "wallpaper" }` | | the wallpaper picker |
| `XF86AudioRaiseVolume` / `XF86AudioLowerVolume` | `{ volume = "+5" }` / `{ volume = "-5" }` | `repeat`, `when-locked` | the default output's volume |
| `XF86AudioMute` | `{ toggle-mute = "output" }` | `when-locked` | mute the default output |
| `XF86AudioMicMute` | `{ toggle-mute = "input" }` | `when-locked` | mute the microphone |
| `XF86AudioPlay`, `XF86AudioPause` | `{ media = "play-pause" }` | `when-locked` | the first playing player, else the first |
| `XF86AudioStop` | `{ media = "stop" }` | `when-locked` | pauses |
| `XF86AudioNext` / `XF86AudioPrev` | `{ media = "next" }` / `{ media = "previous" }` | `when-locked` | |
| `XF86MonBrightnessUp` / `XF86MonBrightnessDown` | `{ brightness = "+5" }` / `{ brightness = "-5" }` | `repeat`, `when-locked` | a laptop screen's backlight, through logind |

There is no default for the control centre or the power grid (`"Super+A" = { panel-toggle =
"control-centre" }` is the user's to add). A `"Super+Space" = { spawn = "rofi -show drun" }` in
`[binds]` keeps that chord until it is deleted.

Global shortcuts that applications request through the portal come after Skarn's bindings, so a
chord the defaults use (`Super+1`, `Print`, `Alt+F4`) is not available to them; `"none"` frees it.

### How `[binds]` is merged over it

`[binds]` is merged over the default set **chord by chord**:

* an entry replaces the default of the same chord, however it is spelt (`"super+shift+e"` is
  `"Super+Shift+E"`, `Mod4` is `Super`);
* the value `"none"` removes a default (`"Print" = "none"`);
* every other entry is added.

The merge order is the universal set, then the panel's layer (chord by chord, only with the panel
on), then `[binds]`. So a config lists only what it adds or changes. `[general] default_binds = false` starts from no
defaults instead, key and pointer bindings alike: only `[binds]` binds anything.

Something must stay bound to `"exit"`: when nothing is after the merge (or the exit binding does
not parse), `"Super+Shift+E" = "exit"` is put back, replacing whatever that chord did, and an error
is logged. A chord bound twice in the table (two spellings of it) is a warning; the later key in
sorted order counts.

The defaults are tried first, then the table's other chords in the sorted order of their strings
(not file order); the first binding that matches wins. `skarn --check-config` lists every binding
in that order, with `(default)` for one of Skarn's and `(config)` for one the file set (a file that
repeats a default, as `config.example.toml` does, shows it as `(config)`). Chords are printed with
their xkb key names, so `Super+Page_Up` shows as `Super+Prior`.

### Chords and flags

A chord is modifiers joined with `+` and one key: `Super` (also `Logo`, `Mod4`, `Win`), `Shift`,
`Ctrl` (`Control`), `Alt` (`Mod1`, `Meta`), and an xkb keysym name, case-insensitive (`Return`,
`e`, `F2`, `space`, `Page_Up`, `Print`, `XF86AudioMute`). Bindings match the layout-independent
latin key as well as the typed one, so `Super+Shift+E` works with Shift producing `E`,
`Super+Shift+2` works where Shift+2 types `"`, and both work on non-latin layouts.

A binding is an action, with optional flags as extra keys of the same table:

```toml
"XF86AudioRaiseVolume" = { spawn = "wpctl set-volume -l 1 @DEFAULT_AUDIO_SINK@ 5%+", repeat = true, when-locked = true }
"Super+Shift+E" = { exit = {}, when-locked = true }   # a string action takes flags in its table form
```

| Flag | Effect |
|------|--------|
| `repeat = true` | the action runs again at the keyboard's `repeat_delay` and `repeat_rate` while the chord is held; it stops on release, on any other key, when the session locks and when one of Skarn's dialogs opens |
| `when-locked = true` | the binding also fires while the session is locked (volume and brightness keys, say) |
| `when-inhibited = true` | the binding also fires while an application inhibits shortcuts |

The actions and their arguments are listed in `config.example.toml` and, in full, in
`docs/IPC.md`; the input actions (`key`, `type`, `pointer-move`, …) are the IPC's only and are a
config error in `[binds]`.

### The order a key goes through

Every key press goes to the first of these that wants it:

1. **VT switching**: `Ctrl+Alt+F1` … `F12` always switch (physical keys only).
2. **The lock**, while the session is locked: bindings with `when-locked = true` fire, every other
   key goes to the lock screen (or nowhere, while none has the keyboard).
3. **Skarn's dialogs** (the sharing picker, the shortcuts dialog, the screenshot editor), while one
   is up: every key but the `exit`, `vt`, `stop-sharing` and `screenshot` bindings goes to the
   dialog, so a dialog can never trap the user and no client sees the keys.
4. **Shortcuts inhibit**, while the focused surface's inhibitor is active: bindings with
   `when-inhibited = true` and `toggle-shortcuts-inhibit` fire, every other key goes to the
   focused client.
5. **The bindings**: Skarn's defaults and `[binds]`, in the order above.
6. **Runtime binds**: chords a program registered over the IPC (`register-bind`, `skarn msg bind`;
   `docs/IPC.md`, "Runtime binds"). A match notifies its connection instead of running an action,
   and the press is swallowed with its release, except on a bare modifier key, which notifies and
   still reaches the client. Never while the session is locked, a dialog is up or shortcuts are
   inhibited, since the steps above take those keys first.
7. **Applications' global shortcuts** (through the portal).
8. **The focused client.**

A key whose press was taken by one of these has its release taken too, so clients never see half a
chord.

## Snapping

Drag a window (by its titlebar, its header bar, or with `Super` + drag) to an edge of an output and
a ghost, a translucent card in the accent colour, grows from the window to where it will go; let
go and it goes there. The top edge maximizes; the left and right edges give that half of the
output's work area (what the bar leaves); a corner gives that quarter. Corners reach
`[snap] corner_size` (64 px) along each edge, so the top edge near a side is that top quarter and a
side near the top or bottom is that quarter; the bottom edge snaps only at its corners. A snapped
window is told it is tiled against those edges, so applications that draw their own frames square
their corners there.

An edge another output continues across is a way to that output: there the zone only shows once
the pointer has rested within 6 px of the edge for `[snap] shared_edge_delay_ms` (400 ms), so
moving a window between monitors never flashes a ghost. An outer edge, where the pointer stops by
itself, shows its zone at once. A zone that shows stays while the pointer is within 32 px of its
edge.

Dragging a snapped window away gives it back the size it had before it was snapped, under the
pointer, as a maximized window's drag does; resizing it by hand keeps the new size and forgets the
snap. `Super+Left`, `Super+Right`, `Super+Up` and `Super+Down` do the same from the keyboard
(`snap-window`, docs/IPC.md): `Super+Left` on a right half restores the window, on a left half moves
it to the right half of the output to the left. `[snap] enabled = false` turns dragging's snapping
off; the action still works.


---

## Pointer bindings and focus follows mouse

### `Super` + drag

A `[binds]` chord whose key is `MouseLeft`, `MouseRight`, `MouseMiddle`, `MouseBack` or
`MouseForward` (any case) is a **pointer binding**. It needs at least one modifier and takes one of
two actions, without flags:

| Action | A press over a window |
|--------|-----------------------|
| `move-window-interactive` | starts the titlebar's move: the window follows the pointer once it has moved past the drag threshold (a click alone moves nothing); a maximized window is restored under the pointer |
| `resize-window-interactive` | starts a resize from the corner of the quarter of the window the pointer is in (top-left quarter: the top and left edges, …) |

The defaults are `Super+MouseLeft` (move) and `Super+MouseRight` (resize). The window is focused
and raised, and the application sees neither the press nor the release; the drag ends when that
button comes up. Anything else on a pointer chord (another action, a flag, no modifier, a key
action such as `"Super+MouseLeft" = "close-window"`) is a config error with its line and column, as
is a pointer action on a key chord.

A pointer binding does nothing (the press goes on as a normal click) over a panel, the wallpaper or
an override-redirect window; on a fullscreen window, or a maximized one for a resize; while the
session is locked, one of Skarn's dialogs is up, or a grab (a menu, a drag) holds the pointer or
keyboard; and on a window whose surface inhibits shortcuts (a virtual machine wants its `Super`).
Only physical buttons match: the IPC's `pointer-button` and virtual pointers never do, so a script
cannot drag windows around by holding a modifier. Wheel bindings (`Super+WheelDown`) are not
supported yet.

### `[input] focus_follows_mouse`

`false` by default: a click focuses and raises. With `true`, when the pointer moves onto a window
(its contents, titlebar or border) the window gets the keyboard focus without being raised. Over
the wallpaper or a panel the focus stays where it was, so the pointer can cross them on its way to
another window. Nothing changes while a button is held, a menu or drag holds the pointer, a
launcher (an `exclusive` layer surface) or one of Skarn's dialogs has the keyboard, or the session
is locked; and only motion moves the focus, so a window opening under a still pointer does not take
it. A click still raises.

It is independent of `[workspaces] focus_follows_pointer`, which only decides which output is the
focused one.

---

## Window-management actions

These run from `[binds]`, the IPC's `action` method and `skarn msg <action>` alike. **Bold** is
the field a non-table value fills (`{ focus-workspace = 3 }`); a window is the focused one unless
`id` names one.

| Action | Fields | Does |
|--------|--------|------|
| `focus-workspace` | **`workspace`**, `output` | show and focus a workspace on the focused output (or `output`) |
| `move-window-to-workspace` | **`workspace`**, `id`, `follow` = true | move a window and its family to a workspace |
| `move-window-to-output` | **`output`**, `id`, `follow` = true | move a window to that output's active workspace |
| `toggle-special-workspace` | **`name`** = `"special"`, `output` | show or hide a special workspace over the focused output |
| `rename-workspace` | **`name`**, `workspace` | name a numbered workspace, or remove its name |
| `move-workspace-to-output` | **`output`**, `workspace` | move a workspace to an output, its new home |
| `focus-output` | **`output`**, `warp_pointer` = true | make an output the focused output |
| `cycle-window` | – | focus the least recently used window of the focused output's workspaces |
| `switch-window` | **`direction`** = `"forward"` | the window switcher: open it on the next (or `"backward"`, the last) window used, or move it on ([SWITCHER.md](SWITCHER.md)) |
| `minimize-window` / `restore-window` | **`state`** / **`id`** | minimize the focused window / restore the last minimized one (or `id`) |
| `set-output-power` | **`state`** (`"on"`, `"off"`, `"toggle"`), `output` = `"*"` | switch outputs off or on (DPMS) |
| `inhibit-idle` | **`state`** = `"toggle"`, `reason` | keep the session from going idle |
| `toggle-shortcuts-inhibit` | – | take the keyboard back from an application that inhibits shortcuts, or give it back |
| `move-window-interactive`, `resize-window-interactive` | – | pointer bindings only |

Outputs are named by connector (`"DP-1"`), `"focused"`, `"next"`/`"previous"` (layout order,
wrapping) or a direction (`"left"`, `"right"`, `"up"`, `"down"`: the nearest output that way, those
facing the focused output across its edge first). `set-output-power`'s `"*"` is every output.
Failures have error codes (`no-outputs`, `no-such-output`, `no-such-workspace`,
`invalid-reference`, `invalid-name`, `name-taken`, `wrong-workspace-kind`, `no-focused-window`),
which bindings log and the IPC answers with. A locked session is not an error for these actions:
they apply, and the lock keeps the keyboard.

---

## The shell protocols

| Global | Version | Seen by | Used by |
|--------|---------|---------|---------|
| `ext_workspace_manager_v1` | 1 | regular clients | bars' workspace pills (Quickshell, Waybar) |
| `zwlr_foreign_toplevel_manager_v1` | 3 | regular clients | taskbars and docks: state, activate, close, minimize, … |
| `hyprland_toplevel_export_manager_v1` | 2 | the portal, and regular clients under `[capture] clients = "unsandboxed"` | live window previews (Quickshell's `ScreencopyView`) |
| `ext_foreign_toplevel_list_v1` | 1 | regular clients, the portal and its dialogs | the window list screen capture addresses windows by |
| `zwlr_layer_shell_v1` | 4 | every client | panels, launchers, notifications, wallpapers |
| `ext_session_lock_manager_v1` | 1 | regular clients | lock screens (Quickshell's `WlSessionLock`, swaylock) |
| `ext_idle_notifier_v1` | 2 | every client | idle daemons (swayidle, Quickshell's `IdleMonitor`) |
| `zwp_idle_inhibit_manager_v1` | 1 | every client | video players, games |
| `zwlr_output_power_manager_v1` | 1 | regular clients | idle daemons, `wlopm` |
| `xdg_activation_v1` | 1 | every client | launchers, notifications, links opened in another program |
| `zwp_primary_selection_device_manager_v1` | 1 | every client (bridged to X) | middle-click paste |
| `ext_data_control_manager_v1`, `zwlr_data_control_manager_v1` | 1, 2 | regular clients | clipboard managers (`wl-paste --watch`, cliphist, `wl-clip-persist`) |
| `zwp_keyboard_shortcuts_inhibit_manager_v1` | 1 | every client | virtual machines, remote desktops |
| `wp_single_pixel_buffer_manager_v1` | 1 | every client | solid backgrounds without a buffer |
| `zwp_virtual_keyboard_manager_v1`, `zwlr_virtual_pointer_manager_v1` | 1, 2 | regular clients with `[input] virtual_devices` | wtype, wlrctl, wayvnc (see `docs/IPC.md`) |

"Regular clients" are the unsandboxed programs of the user's session that connect to Skarn's
Wayland socket. Flatpak applications (which connect through a security context), XWayland, the
portal's dialogs and, unless the table names it, the portal do not see the globals marked so: they
act on every window, read every selection, or take the screens, which no sandboxed application
may. "Every client" rows are what any Wayland client may bind.

### ext-workspace

Every connected output is a workspace **group**, in layout order; every workspace is a workspace
object in the group of the output it is on (in none while no output is connected). A numbered
workspace has its number as `id`, its name (or its number) as `name` and `[number]` as its
coordinates, and can be activated and assigned to another output. A special workspace is
`special:NAME`, named `NAME`, without coordinates, and always carries the `hidden` state, as
Hyprland does, so that bars filtering on it never show scratchpads; it can also be deactivated.
Workspaces are `active` while shown and `urgent` while a member window is. Groups advertise no
capabilities: clients cannot create or remove workspaces.

Requests are applied at the manager's `commit`, in order: `activate` shows a workspace on its own
output (a special one over that output), `deactivate` hides a special workspace, `assign` is
`move-workspace-to-output`. Requests the compositor cannot honour are ignored (the protocol has no
error reply). Changes are sent once per main-loop turn, followed by one `done`; a manager that
binds is told the current state at once.

### wlr-foreign-toplevel-management

Taskbars get exactly the windows of ext-foreign-toplevel-list, in the order they were listed (the
IPC's `created_seq`), so a handle can be paired with the IPC's window of the same app id and title.
Each handle carries title, app id, the outputs the window is on (the output of its workspace for a
hidden or minimized window, so a per-output taskbar still shows it), `activated`, `maximized`,
`minimized`, `fullscreen` (v2) and its `parent` (v3). A window on a hidden workspace is listed and
not minimized.

`activate` activates the window (its workspace is shown on the focused output if it is hidden),
`close`, `set_maximized`/`unset_maximized` and `set_minimized`/`unset_minimized` do what they say,
and `set_fullscreen` makes the window fullscreen on its workspace's output, whatever output was
asked for: a window never changes workspace behind the user's back. `set_rectangle` is accepted and
unused.

### hyprland-toplevel-export

Frames of a window addressed by its wlr-foreign-toplevel handle, for live hover previews. They are
drawn like any window capture, so a window on a hidden workspace, or a minimized one, still gives
frames. `capture_toplevel` with a Hyprland window address always fails (Skarn has none). A frame
fails when its handle is closed, its window goes, its client may not capture (`[capture] clients`),
the user stopped its stream, its dma-buf cannot be rendered into, or a render fails; a resize
letterboxes the pending frame instead. Previews are not screen sharing: they do not light the
sharing indicator and `stop-sharing` leaves them running, unless `[capture] indicator_previews =
true`. `SKARN_EXPORT_NO_DMABUF=1` offers shm buffers only.

### Layer shell

A layer surface belongs to an output and sits on one of four layers, drawn around the windows:
`overlay` (notifications, on-screen displays) and `top` (panels, launchers) above them, `bottom`
(docks windows may cover) and `background` (wallpapers) below. A surface that does not name an
output goes on the focused output. What the exclusive zones leave is the output's **work area**,
where maximized windows go and new windows are centred. A fullscreen window covers the `top`,
`bottom` and `background` layers but not `overlay`, so notifications still show over a game.

* **Re-fitting maximized windows.** The layout is re-run whenever a layer surface is mapped,
  committed or destroyed, and after an output's mode or scale changes. The maximized windows of the
  workspaces the output shows are re-fitted whenever the area left to windows changed, so a bar
  that only changes its exclusive zone, or goes away, gives the space back.
* **Keyboard focus.** An `exclusive` surface (a launcher) takes the keyboard when it is mapped with
  a buffer, and the focus goes back to what had it (the window, not the topmost one) when it goes;
  the topmost exclusive surface above the windows wins, an `overlay` one on any output before a
  `top` one, and a `top` one under a fullscreen window does not count. An `on_demand` surface (a
  panel with a text field) gets the keyboard when clicked and keeps it until a click elsewhere;
  only a commit that changes what the surface says about focus is looked at, so a clock ticking in
  a bar does not take the keyboard from a text field. `none` surfaces never get it, except through
  a popup grab.
* **Popups.** A popup of a layer surface can grab the keyboard (a bar's menu sees Esc and closes on
  a click outside) and is kept inside its output. A window's menus are kept inside the work area,
  so a context menu near a bottom bar opens above it; on an output with a fullscreen window the
  whole output is used.

### xdg-activation and urgency

A client that wants a window brought forward asks for a token and hands it to `activate`, often
through another program (a launcher passes one in `XDG_ACTIVATION_TOKEN`). Whether a token may
activate is decided when it is made:

* every program Skarn starts (a `spawn` binding, `[general] startup`, the IPC's `spawn`) gets a
  granted token in `XDG_ACTIVATION_TOKEN` and `DESKTOP_STARTUP_ID`: the user asked for it, so its
  first window comes forward;
* a client's own token is granted only if it had the keyboard focus, the serial it names is no
  older than the focus it had, and neither the lock nor one of Skarn's dialogs is up.

A granted token used within 10 s activates the window (as above: its workspace is shown, it is
focused and raised). Any other token only marks the window **urgent**, so a background program
cannot steal the focus but can still ask for attention. Tokens are used once and dropped after
60 s. Urgency also comes from X11's `WM_HINTS` urgency flag, from a window opening on a hidden
workspace, and from the IPC's `set-window-urgent`; the window getting the focus clears it. A
workspace is urgent while one of its windows is.

---

## The lock

A lock screen (Quickshell's `WlSessionLock`, swaylock) takes the session through ext-session-lock:

* The screens go to `[lock] color` at once. From then on every output shows only its lock surface
  (with the pointer over it), or the colour until the locker has drawn one; nothing else of the
  session is on screen, and an output capture shows what the screen shows. Window captures go on.
* `locked` is sent to the locker once every output has presented a locked frame (with its lock
  surface, or after 500 ms without one), is off, or belongs to a session on another VT.
* Keys go to the lock surface that has the keyboard; VT switching and bindings with
  `when-locked = true` are all that still act. Pointer bindings, focus follows mouse, applications'
  global shortcuts, the IPC's input actions and virtual devices reach nothing. Skarn's dialogs are
  suspended and come back at unlock; an open screenshot editor is cancelled, and screenshots are
  refused (`locked`) while the session is locked. Idle inhibitors do not count while locked.
* One locker at a time: a second one is refused. If the locker dies the session **stays locked** on
  `[lock] color`, and `[lock] recovery` is run once; a new locker (another instance of the lock
  screen, or `WAYLAND_DISPLAY=wayland-1 swaylock` from another VT) takes over, and only its unlock
  unlocks.
* At unlock the keyboard goes back where it would have gone.

| `[lock]` key | Default | |
|--------------|---------|-|
| `color` | `"#000000"` | what an output shows before the lock screen has drawn, and while no locker is left |
| `recovery` | unset | a command run once when the locker dies while locked (a string runs through `sh -c`, a list as it is) |

A change applies at the next lock.

**The panel's own lock screen** (`[general] panel = true`, [docs/PANEL.md](PANEL.md)) is Skarn's, not
a client's: `Super+L`, the `lock` action, the power grid, `[idle] lock_after`, `loginctl lock-session`
and going to sleep lock the session; only a PAM success in skarn-auth unlocks it (there is no
`unlock` action, and a client's `unlock_and_destroy` or logind's `Unlock` does nothing to it). Its
whole UI is drawn in a band that screenshots and screencasts never contain: a locked output captures
as `[lock] color`. The keyboard focus is none for the whole lock; physical keys reach the password
field. A client locker is refused while it holds, unless skarn-auth has failed. If skarn-auth dies
the lock stays and comes back with it; starting a lock is refused ("Locking is unavailable") when
skarn-auth cannot check passwords at all. These keys belong to it:

| `[lock]` key | Default | |
|--------------|---------|-|
| `pam_service` | `"skarn-lock"` | the PAM service that checks the password (`/etc/pam.d/skarn-lock`, `pam_unix` only: typos never lock the account) |
| `pam_config_dir` | unset | a directory of your own for that service, which it and its file must own or be root's and not writable by others |
| `lock_on_sleep` | `true` | lock before suspend or hibernate: logind's delay inhibitor is held until the lock is drawn (4 s at most) |
| `lock_on_logind_request` | `true` | lock on `loginctl lock-session` |

## Idle and idle inhibitors

ext-idle-notify tells idle daemons when nobody has used the machine for their timeout. **Activity**
is a person's input: physical keys, pointer motion, buttons and scrolling (the test socket's input
on a headless session), and virtual keyboards and pointers (a remote desktop is a person too).
The IPC's input actions and Skarn's typist are not, so a script neither keeps the session awake nor
tells an idle daemon that someone is there. Activity reaches the notifier at most every 16 ms,
without being lost; the IPC shows its time as `last_activity_ms`.

Idle is **inhibited** while the session is not locked and either:

* a `zwp_idle_inhibitor_v1` is **visible**: its surface belongs to a window in the scene (its
  workspace is shown and it is not minimized) on a lit output, to a layer surface on a lit output,
  or to a popup of either. A video player on a hidden workspace or a switched-off screen keeps
  nothing awake; or
* something holds `inhibit-idle`: each IPC connection holds at most one inhibitor, released when
  it disconnects (a crashed script cannot keep the screens on for ever), and all bindings share one
  (a caffeine toggle: `"Super+I" = "inhibit-idle"`).

Inhibition only holds back notifications that asked to respect it
(`get_idle_notification`, Quickshell's `respectInhibitors`); `get_input_idle_notification` ignores
it, as the protocol says. The IPC lists what holds the session awake.

## Output power (DPMS)

Outputs are switched off and on by the `set-output-power` action
(`{ set-output-power = "off" }`, `skarn msg set-output-power off`) and by
wlr-output-power-management (`wlopm`, or swayidle running `wlopm --off '*'`). `"toggle"` turns every named output on if any of them is
off, else every one off.

* **Off** disables the output's CRTC (waiting for a flip in flight). Nothing is rendered for it and
  its captures stall, as the screen does, while a 1 Hz pacer keeps the frame callbacks of clients
  on it going slowly rather than stopping them. It stays off across a VT switch and back, and across
  the mode-setting fall-backs of a hotplug or mode change. A headless output reads back black.
* **On** re-enables it at the next frame, with any colour (HDR) change asked for meanwhile applied.
* **Waking**: input turns every output that is off back on, whoever switched it off. Only a key
  going *down* wakes, so the release of the key that ran `set-output-power off` does not light the
  screens again at once. The IPC's input actions and the typist never wake them.

| `[idle]` key | Default | |
|--------------|---------|-|
| `wake_on_key` | `true` | a key press turns outputs that are off back on |
| `wake_on_pointer` | `true` | pointer motion, a button or a scroll does too |

Without the native panel Skarn has no idle timeout of its own: an idle daemon (swayidle,
Quickshell's `IdleMonitor`) decides when to lock and when to switch the screens off, through these
protocols or `skarn msg`. With `[general] panel = true` two more keys act, counted from the last
activity (or the last config save), held off by the inhibitors above, and both `0 … 86400` seconds
with 0 meaning never:

| `[idle]` key | Default | |
|--------------|---------|-|
| `lock_after` | `300` | lock the session with the panel's lock screen |
| `screen_off_after` | `600` | turn every output off (a key turns them back on, still locked) |

An idle daemon of your own beside the panel is redundant: drop it.

## Selections

The clipboard and the primary selection (middle-click paste) each have one owner at a time: a
Wayland client, an X11 client (bridged through XWayland in both directions, for both selections),
or Skarn itself (a screenshot's PNG, OCR text). Skarn serves its own selections without ever
waiting for the reader: each read is written as the reader drains it, at most 32 at once, and given
up after 30 s; selections over 256 MiB are refused. Text is offered as `text/plain;charset=utf-8`,
`text/plain` and the X11 targets `UTF8_STRING`, `STRING` and `TEXT`; images as `image/png`.

Clipboard managers use ext-data-control or wlr-data-control, which read and set every selection
in the background, so only regular clients see them. The primary selection follows the keyboard
focus like the clipboard, so every client gets it.

## Keyboard shortcuts inhibit

A virtual machine or a remote desktop viewer asks for every key, Skarn's chords included, so that
`Super+Q` closes a window inside the guest rather than the viewer. With `[input] shortcuts_inhibit
= true` (the default) Skarn honours the request only while that surface has the keyboard focus: the
inhibitor is active then, and inactive as soon as the focus goes elsewhere. While it is active,
every key goes to the client except VT switching, bindings with `when-inhibited = true`, and
`toggle-shortcuts-inhibit` (`Super+Escape`), which takes the keyboard back, suspending the
inhibitor until pressed again or the client destroys it. While a Skarn dialog is up the dialog
alone decides (its passing bindings still fire). `false` (applied on reload) ignores every
inhibitor.

## single-pixel-buffer

`wp_single_pixel_buffer_manager_v1` lets a client attach a one-pixel colour buffer and scale it
with the viewporter: a solid background or a black letterbox without allocating a buffer.

---

## For `docs/ARCHITECTURE.md`

These paragraphs describe the code; they are written to be moved into `docs/ARCHITECTURE.md`
(DOC.1).

**Glossary.** *Workspace*: a numbered or special virtual desktop (`src/workspace/`), nothing else.
*All outputs*: the composite of every output that capture shares (`CaptureSource::AllOutputs`,
`"all-outputs"` on the IPC, "All monitors" in the picker); the restore-token kind `"workspace"`,
the mapping id `skarn-workspace` and the probe alias `--workspace` keep the old name for
compatibility.

**Wayland state, the shell subsystems.** Each owns its globals, as the portal's subsystems do:
`WorkspaceState` (`src/workspace/`) has ext-workspace-v1 (`protocol.rs`);
`src/toplevel_management.rs` has wlr-foreign-toplevel-management v3; `CaptureState` also has
hyprland-toplevel-export v2 (`src/capture/export.rs`, whose frames are export sessions of the
capture engine); `LockState` (`src/lock.rs`) ext-session-lock; `IdleState` (`src/idle.rs`)
ext-idle-notify and idle-inhibit; `OutputPowerState` (`src/power.rs`)
wlr-output-power-management; `ActivationState` (`src/activation.rs`) xdg-activation;
`SelectionState` (`src/selection.rs`) the primary selection and ext/wlr data-control;
`src/shortcuts_inhibit.rs` keyboard-shortcuts-inhibit; `state.rs` creates single-pixel-buffer. Who
sees a global is decided in `src/capture/policy.rs` alone (`may_manage_windows`,
`may_control_selection`, `may_control_output_power`, `may_lock`, `may_capture`). The events
several subsystems care about go through `src/hooks.rs`: `on_window_opened`, `on_window_changed`,
`on_focus_changed`, `on_workspaces_changed`, `on_focused_output_changed`, `on_output_bound`,
`on_output_power_changed`, `on_lock_changed`, `on_idle_inhibit_changed` and `on_user_activity`,
each with a line per subsystem.

**Workspaces (`src/workspace/`).** `model.rs` is the pure model (`WorkspaceSet<W>`, generic over
the window type, so every operation and a 10 000-step random run are tested without a
compositor): which workspaces exist, which output each is on, what every output shows, and each
hidden member's offset from its output's origin. Operations return `Change`s (`Hide`, `Show`,
`Translate`, `Moved`, `Focus`, `FocusOutput`, `Updated`) and `Skarn::apply_workspace_changes`
(`shell.rs`) is the only place that maps and unmaps the windows of a workspace shown or hidden:
`Hide` records offsets and unmaps, `Show` maps bottom to top, re-based on the output and clamped
into its work area, then the keyboard focus settles. `reference.rs` resolves `skarn-ipc`'s
`WorkspaceRef`; `actions.rs` runs the workspace and output actions for `run_action`; `config.rs` is
`[workspaces]`; `protocol.rs` is ext-workspace. Windows out of the space (hidden workspaces,
minimized) are "parked": `Skarn::map_window` keeps a parked window parked, and the capture pass
draws parked windows where they are and suspends idle ones (`hidden_suspension_refresh`).

**Layer shell (corrected).** `Skarn::arrange_layers` runs for every new, committed and destroyed
layer surface and after an output's mode or scale changes. `LayerMap::arrange` reports a change
only when a surface's own geometry changed (and unmapping arranges already), so the zone left to
windows is also compared with the last one, kept in the output's user data (`LastZone`); when
either says so, the maximized windows of the workspaces the output shows are re-fitted
(`remaximize`). Keyboard focus is looked at again only when a commit changes a surface's
`FocusMemo`; `exclusive_layer` picks the topmost exclusive surface across outputs (overlay before
top, a top one under a fullscreen window excluded, none while locked), and
`focus_before_layer` is what the focus returns to. Popup grabs whose root is a layer surface are
honoured (`KeyboardFocusTarget::Layer`), layer popups are constrained to their output, and window
popups to the work area.

**Lock, idle, power.** `src/lock.rs` is the lock's state machine: every output carries a
`LockView` in its user data while locked, which the render path draws instead of the scene and the
pointer path hit-tests; `locked` waits for each output's first presented locked frame; an unlock
is only a flag that `lock_refresh` checks against the lock that holds the session.
`src/power.rs` switches CRTCs with `OutputSink::set_power` (`DrmCompositor::clear()`, waiting for
a flip in flight; the headless sink's `powered`), re-clears them after a VT return or the output
manager's fall-back commits (`reclear_powered_off`), and runs a 1 Hz pacer for the frame callbacks
of an output that is off. `src/idle.rs` throttles activity to the notifier (16 ms, with a trailing
call) and applies the inhibition rule once per turn in `idle_refresh`. `on_user_activity`
(physical input and virtual devices only) feeds both idle and waking.

**Selections.** Skarn's own selection is a compositor selection marked `SkarnSelection::Owned`;
reads are served by `SelectionWriters`, non-blocking fds in the event loop, never by a blocking
write. X11 selections are compositor selections marked `SkarnSelection::X11`, relayed to the XWM;
`XwmHandler::send_selection` serves an owned selection before asking Wayland clients.

**Input.** The key filter order (VT, lock, dialogs, shortcuts inhibit, binds with repeat, global
shortcuts, client) is in `src/input.rs`'s module docs. Pointer binds (`src/pointer_binds.rs`) are
matched in `pointer_button` for physical input, before focus-on-click; their move and resize grabs
end on their own button's release. Focus follows mouse runs after pointer motion through
`activate_window_no_raise`.

**A main-loop turn.** `dispatch → space.refresh → layer cleanup → popups.cleanup →
workspace_refresh → lock_refresh → refresh_focus → capture_refresh (with the hidden-window
suspension) → ftm_refresh → workspace_protocol_refresh → idle_refresh → ipc_refresh →
color_management.flush_information → reap_children → flush_clients`. Each step returns at once when
nothing changed.
