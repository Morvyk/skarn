# The screenshot tool

Skarn takes screenshots itself. There is no grim, slurp or screenshot script behind `Print`: the
image is rendered by Skarn's own renderer, offscreen, from the scene it composites, and written as
an 8-bit sRGB PNG. What that buys:

* **what you see is what you get**: the image is drawn from the same elements the display draws,
  at each output's native resolution, with Skarn's titlebars, borders and rounded corners, and SDR
  content comes out bit-exact;
* **nothing of Skarn's own on it**: the editor, the portal's pickers and dialogs, the colour picker
  and the screen sharing indicator are never in a screenshot, since they are only drawn for the
  display;
* **HDR content that still looks right in SDR**: HDR highlights are rolled off smoothly instead of
  clipped, and white stays white (see [HDR content](#hdr-content));
* **an editor**: the screen freezes, you select a region, a window or an output, annotate it with
  a pen, arrows, rectangles, ellipses and text, and then save it, copy it or read its text (OCR);
* **one pipeline for keys and programs**: a binding, `skarn msg screenshot` and the IPC's
  `screenshot` method are the same request, with the same errors and limits.

This document describes what the tool does, how it is configured and what programs can ask of it.
Every key it names is also in `config.example.toml`, with the same defaults; `skarn --check-config
[path]` parses a file and prints a `screenshot:` line with the path the next screenshot would get
and whether the OCR program is found. The rest of the IPC is `docs/IPC.md`; colour management and
the tone curve in full are `docs/HDR.md`; the portal's own Screenshot interface (the one sandboxed
applications use) is `docs/PORTAL.md`. The design and the decisions behind it are in
`docs/design/shell/` (`00-contract.md` is authoritative, `03-screenshot.md` has the detail).

---

## Taking a screenshot

### The default keys

| Key | Action | What happens |
|-----|--------|--------------|
| `Print` | `"screenshot"` | the editor: select, annotate, then save and copy |
| `Shift+Print` | `{ screenshot = "focused-output" }` | the focused output, at once |
| `Alt+Print` | `{ screenshot = "focused-window" }` | the focused window's content, at once |

Pressing a screenshot key while the editor is up cancels the editor (so `Print` `Print` takes
nothing). While any other Skarn dialog is up (a portal picker, the exit dialog) a screenshot key
does nothing. A screenshot that takes the screen at once saves and copies as `[screenshot] save`
and `clipboard` say, and shows a notification when `notify` is on.

### The `screenshot` action

The action has a short form, the target alone, and a table form:

```toml
[binds]
"Print" = "screenshot"                                          # = { screenshot = "interactive" }
"Ctrl+Print" = { screenshot = "all-outputs" }                   # every output, at once
"Super+Print" = { screenshot = { target = "focused-output", edit = true } }
"Super+Shift+Print" = { screenshot = { target = { output = "DP-1" }, clipboard = false } }
"Super+Alt+Print" = { screenshot = { target = { region = { x = 0, y = 0, width = 800, height = 600 } } } }
```

| Field | Default | Means |
|-------|---------|-------|
| `target` | `"interactive"` | what to take: the targets below |
| `edit` | `false` | with `focused-output`, `focused-window` or `all-outputs`: open the editor with that already selected instead of taking it at once (an error with any other target) |
| `cursor` | `[screenshot] cursor` | draw the pointer |
| `freeze` | `[screenshot] freeze` | the editor freezes the screen |
| `save`, `clipboard`, `notify` | `[screenshot]`'s | override the table's key of the same name for this binding |

The same action runs from the IPC (`skarn msg action '{"screenshot": …}'`, or a `batch`, where it
is refused as not batchable): it then behaves exactly as a binding, taking its deliveries from
`[screenshot]`. The IPC's `screenshot` *method* is different: it delivers only what it asks for
(see [Over the IPC](#over-the-ipc)).

### Targets

| Target | What it takes | Pixels |
|--------|---------------|--------|
| `"interactive"` | the editor | the selection, on the export grid below |
| `"focused-output"` | the focused output (the one workspace actions act on) | its native resolution, upright, opaque |
| `{ output = "DP-1" }` | that output | as above |
| `"all-outputs"` | every output, composed over their bounding box | the export grid; gaps between outputs are black |
| `{ region = { x, y, width, height } }` | a rectangle of the global layout, in logical pixels | the export grid; opaque |
| `"focused-window"` | the window with the keyboard focus: its content, without Skarn's titlebar and border | the window's scale, with transparency (straight alpha) |
| `{ window = "<id>" }` | that window (an id from `skarn msg windows`), also when it is minimized or on a hidden workspace | as above |

A window's content is its geometry as the client drew it: without client-side shadows, without
the rounded corners the display cuts, with its open popups (cut off where they reach out of the
window) and, for an X11 window, the menus and tooltips of its process that lie over it. Over the
IPC, `decorations` takes the frame (Skarn's titlebar and border) instead; a window that is not on
screen is taken without it.

### The export grid

An image that is not one output's still (a region, all outputs, the editor's selection) is
exported at the **largest scale of the outputs it touches**, lowered only when a side would be
longer than the renderer can draw (at most 16384 pixels). Its pixel grid is anchored at one output
of that scale, the one holding most of the region, so that output's part is its pixels 1:1,
bit-exact at any fractional scale; parts on outputs of a lower scale are resampled (bilinear). A
region inside one output, not lowered, is simply cut out of that output's still.

### What is in the image

| In | Not in |
|----|--------|
| every window on the outputs, with Skarn's decorations and rounded corners as the display draws them | Skarn's overlays: the editor, the portal's pickers and dialogs, the colour picker, the sharing indicator |
| layer surfaces of every layer: the bar, notifications, the wallpaper, a lock screen | the pointer, unless `cursor` |
| a drag icon, as content | windows on hidden workspaces and minimized windows (except with a window target) |
| HDR content, tone-mapped | anything scanned out on a plane without an element (nothing is, today) |

The PNG is 8-bit sRGB, with an `sRGB` chunk and no HDR metadata whatever the screen was: RGB when
every pixel is opaque (outputs, regions), RGBA with straight alpha otherwise (windows). A
screenshot is not a capture session: the screen sharing indicator does not light for it, as it
does not for grim.

---

## The editor

`Print` (or any interactive request) opens the editor. It is a dialog like the portal's pickers,
and as modal: the keyboard and the pointer are its alone while it is up, `Esc` leaves it, and VT
switching (`Ctrl+Alt+F1…F12`) and `exit` still work.

### The frozen screen

With `freeze` on (the default), every output is frozen the moment the editor shows: each gets a
copy of the picture it was showing, in its own encoding (FP16 PQ on an HDR output, so highlights
look as they did), drawn 1:1 behind everything the editor draws. Clients keep running
underneath, but what you select is what was on screen when you pressed the key, and that is what
is saved. While frozen, `hdr = "auto"` makes no decision (it neither switches nor starts its
timer; it decides again once the editor has closed), and the screen is composited rather than
scanned out directly, so a fullscreen game or video underneath slows to the throttled frame rate
until the editor closes.

With `freeze = false` the editor draws over the live screen and the image is taken at the moment
you confirm.

### Selecting

* **Drag** to select a rectangle. A **click** without a drag selects the output under the pointer,
  or, with window snap on, the window under it (highlighted as the pointer moves).
* **Drag a handle** to resize the selection (the handles show with the selection tool), **drag
  inside** it to move it. `Esc` during a move or a resize puts it back.
* **Arrows** move the selection by one pixel of the image (`Alt`: ten), **`Shift`+arrows** move
  its right or bottom edge instead.
* **`W`** turns window snap on and off; **`F`** selects the output under the pointer.
* Window snap selects the window with its titlebar and border (`[screenshot] window_snap =
  "frame"`) or its content only (`"client"`). It starts on when the editor was opened for the
  focused window (`{ screenshot = { target = "focused-window", edit = true } }`).

The selection always lies on the export grid, so the size label shows the image's size in
pixels, and the file has exactly the pixels inside the border. The screen outside it is dimmed
(`[screenshot] dim`).

### The toolbar

Once there is a selection, the toolbar shows under it (or above it, or inside its bottom edge,
whichever fits), on the output that holds it, and hides while you drag:

```text
[caption]  select pen arrow rectangle ellipse text | ● ● ● ● ● ● ● ● | ∙ • ● | undo redo | OCR copy save | ✓ ✕
```

On a narrow output it wraps into two rows. `Tab` moves the keyboard focus through it and `Enter`
or `Space` presses the focused button. When a program asked for the editor over the IPC, the
caption names it ("Screenshot for skarn"), and for its first half second clicks and keys that
would finish it are ignored, so a click meant for a window cannot confirm an editor that appeared
under it. Cancelling always works.

### Annotating

| Tool | Key | Draws |
|------|-----|-------|
| Select | `1`, `V` | nothing: moves and resizes the selection |
| Pen | `2`, `P` | a freehand stroke |
| Arrow | `3`, `A` | an arrow; `Shift` keeps it at a multiple of 45° |
| Rectangle | `4`, `R` | a rectangle outline; `Shift` makes a square |
| Text | `5`, `T` | a text box: click and type |
| Ellipse | `6`, `E` | an ellipse outline; `Shift` makes a circle |

* The colour is one of `[screenshot] colors`, the width one of `widths` (text boxes use the
  matching entry of `text_sizes`). With a drawing tool the **wheel** steps the width and
  **`Shift`+wheel** the colour (up is more); **`[`** and **`]`** step the width.
* **Right-click** while drawing drops the shape being drawn; `Esc` does too.
* In a text box, `Enter` starts a new line and `Esc` or `Ctrl+Enter` ends the box; clicking an
  existing text with the text tool edits it again. Text is typed as the keyboard layout gives it;
  there is no compose key, dead key or input method support in the editor.
* **`Ctrl+Z`** undoes, **`Ctrl+Shift+Z`** or **`Ctrl+Y`** redoes.

Annotations are drawn with one rasteriser for the screen and for the file, so the file shows
exactly what the editor showed; they are drawn over the image, clipped to the selection.

### Finishing

| Key or button | Does |
|---------------|------|
| `Enter`, ✓, or a double click inside the selection | **Done**: saves and copies, as `[screenshot] save` and `clipboard` say (both on by default) |
| `Ctrl+C`, the copy button | **Copy**: copies the image; also saves it when `copy_saves` is on (the default) |
| `Ctrl+S`, the save button | **Save**: saves only |
| `Ctrl+T`, the OCR button | **OCR**: reads the text and copies it; also saves the image, without annotations, when `ocr_save` is on (the default) |
| `Esc`, ✕ | cancels: nothing is taken |

The editor is gone on the next frame; saving, copying and OCR then run in the background. Each
notifies as `[screenshot] notify` says (for an editor a program opened, as the program asked).

The editor also closes without a screenshot when an output is added, removed or changes mode,
scale, transform or position (`outputs-changed`), and when the session locks (`locked`), before
the lock screen shows.

---

## Where a screenshot goes

### Saving

`[screenshot] path` is a template: an absolute path ending in `.png`, with strftime items (`%Y`
year, `%m` month, `%d` day, `%H%M%S` the time; items that produce `/`, like `%D`, make
subdirectories). A leading `~/`, `$HOME` and `$XDG_PICTURES_DIR` (from `user-dirs.dirs`, else
`~/Pictures`) are expanded; any other `$NAME` is a config error, so a misspelt variable cannot make
a directory named after it. The template is checked when the config is parsed, not when the first
screenshot is saved.

* Missing directories are made.
* **An existing file is never overwritten.** The PNG is written whole to a hidden temporary file
  beside it, synced, and renamed into place without replacing anything (`RENAME_NOREPLACE`, else a
  hard link), so no program ever sees half a PNG. When the name is taken, `-2`, `-3`, … `-999` are
  tried (`Screenshot_20260926_101500-2.png`). On filesystems with neither (exFAT, some FUSE
  mounts) the file is created with `O_EXCL` and written in place, which is the one case a crash can
  leave a partial file.
* The saved file is compressed as `png_compression` says (`"fast"`, `"balanced"`, `"high"`); the
  copy on the clipboard is always compressed fast.

### The clipboard

Skarn owns the clipboard selection a screenshot sets, so the image stays pasteable after the editor
is gone, without any helper process: Wayland clients, clipboard managers (data-control) and X11
clients (through Xwayland) all read it. An image is offered as `image/png`; OCR text as
`text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `STRING` and `TEXT`.

The clipboard is set as soon as a fast PNG exists, before the file is encoded and written, and a
save that fails afterwards leaves it there. A selection larger than 256 MiB is not offered (the
screenshot is still saved; the reply's `clipboard` says nothing was copied).

**cliphist** and other `wl-paste --watch` histories need a watcher for images next to the one for
text: without `--type`, `wl-paste` picks a text type and ignores an image-only selection.

```toml
[general]
startup = [
    "wl-paste --type text --watch cliphist store",
    "wl-paste --type image --watch cliphist store",
]
```

### OCR

OCR runs the user's tesseract (`ocr_command`, looked up on `PATH`; `skarn --check-config` says
whether it is found) on the selection without annotations: the image made grey and twice as large,
as the old `magick -colorspace gray -resize 200%` flow did, handed over on stdin, with
`-l <ocr_language>` and a `--dpi` from the output's scale. It runs with the environment of a
program Skarn starts, in a process group of its own, and is killed after 30 seconds.

Text it finds replaces the clipboard (trailing whitespace and blank lines at the end removed); "No text found"
leaves the clipboard alone. Tesseract missing is `ocr-unavailable`, a failed run `ocr-failed`
with its first line of stderr.

### Notifications

With `notify` on, a finished or failed screenshot shows a desktop notification. Skarn has no D-Bus
connection of its own: notifications go through xdg-desktop-portal-skarn (the portal Skarn starts,
`docs/PORTAL.md`) to the session's notification server (Quickshell's, in the port). Without the
portal, or without a server, nothing is shown and the screenshot is otherwise unaffected.

| Outcome | Summary | Body | Image | Buttons |
|---------|---------|------|-------|---------|
| saved and copied / saved | "Screenshot copied" / "Screenshot saved" | "Saved as <file name>" | the file | **Open** (`xdg-open` the file), **Show in Folder** (the file manager, else `xdg-open` the directory) |
| copied, not saved | "Screenshot copied" | | a thumbnail | |
| written to a program's fd only | "Screenshot taken" | | a thumbnail | |
| OCR found text | "Text copied" | the first 200 characters | | |
| OCR found none | "No text found" | | | |
| failed | "Screenshot failed" | why | | |
| cancelled | no notification | | | |

The buttons are shown only when the server supports actions. Thumbnails (at most 256 pixels on
the long side) are written to `$XDG_RUNTIME_DIR/skarn/screenshots/` (mode 0700, since a screenshot
is as private as the screen); the newest 8 are kept, since the server may read one again when its
history shows it. A screenshot a binding took but that was refused at once (the session locked, no
focused window) is only logged.

---

## HDR content

A screenshot is SDR, whatever the output was showing: the PNG is 8-bit sRGB and carries no HDR
metadata (an HDR file beside it is a possible follow-up, not built). How HDR content gets there is
`[screenshot] tone_mapping`:

* **SDR content is never touched.** Every surface whose description is not HDR comes out exactly
  as in any other capture: an sRGB window is a byte-for-byte copy of its buffer, 255 where it is
  white, on an SDR and an HDR output alike.
* **`"rolloff"`** (the default) touches only HDR-tagged surfaces (PQ, HLG, extended-range), each
  in the shader: identity up to a knee (`tone_mapping_knee`, 0.90 of reference white), then a
  smooth curve that brings the content's peak to white exactly. The peak is the content's
  metadata (`max_cll`, else the mastering display's maximum), capped at the peak of the display
  the screenshot is of (about 1015 cd/m² on an HDR monitor in HDR mode; 1000 in SDR mode) or at
  `tone_mapping_peak` when set. HDR paper white lands at 0.95, 249 of 255; highlights keep their
  order in the few code values above it. A lower knee keeps more highlight detail at the cost of
  paper white (0.80 gives 243).
* **`"clip"`** brings reference white to 1.0 and clips everything brighter, per channel, as the
  display in SDR mode, the portal's Screenshot and every protocol capture do.

A region spanning outputs takes each output's part with that output's display peak; a window
target uses the peak of the output it is shown on. The reply's `hdr_content` says whether any
pixel came from an HDR surface. The curve, its parameters and how it is tested are in
`docs/HDR.md` ("HDR content on SDR targets").

---

## `[screenshot]`

A reload applies from the next screenshot; an open editor keeps what it started with. Every value
is checked when the file is parsed, and a bad one fails the whole file with its line and column.

| Key | Default | Means |
|-----|---------|-------|
| `path` | `"$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"` | where saved screenshots go ([Saving](#saving)) |
| `save` | `true` | Done, and a binding that takes a screenshot at once, save the PNG |
| `clipboard` | `true` | … and copy the image |
| `notify` | `true` | … and show a notification (the editor's every outcome too) |
| `copy_saves` | `true` | Copy (`Ctrl+C`) also saves the image, as Done does |
| `freeze` | `true` | freeze the screen while the editor is up |
| `cursor` | `false` | draw the pointer |
| `tone_mapping` | `"rolloff"` | `"rolloff"` or `"clip"`: how HDR content is brought to SDR |
| `tone_mapping_knee` | `0.90` | where the roll-off starts, relative to reference white: 0.5 … 0.98 |
| `tone_mapping_peak` | `0` | the brightest the HDR content is taken to be, cd/m²: 0 = the display's peak, else 100 … 10000 |
| `png_compression` | `"balanced"` | the saved file's: `"fast"`, `"balanced"` or `"high"` |
| `ocr_command` | `"tesseract"` | the OCR program (a name looked up on `PATH`, or a path) |
| `ocr_language` | `"eng"` | tesseract's `-l`: names of letters, digits and `_` joined by `+` (`"eng+swe"`) |
| `ocr_save` | `true` | OCR also saves the image, without annotations |
| `colors` | `["#da4453", "#f67400", "#fdbc4b", "#27ae60", "#3daee9", "#9b59b6", "#fcfcfc", "#232629"]` | the palette: 1 … 16 colours, `"#rrggbb"` or `"#rrggbbaa"` |
| `widths` | `[2.0, 4.0, 8.0]` | stroke widths in logical pixels: 1 … 8 of them, each 0.5 … 64 |
| `text_sizes` | `[18.0, 24.0, 36.0]` | the text size for each width: as many as `widths`, each 6 … 200 |
| `text_font` | `""` | the text boxes' font family; `""` is `[decorations] font` |
| `text_bold` | `true` | text boxes are bold |
| `dim` | `0.45` | how much the screen outside the selection is darkened: 0 … 1 |
| `window_snap` | `"frame"` | window snap selects a window with its titlebar and border (`"frame"`) or its content only (`"client"`) |

The user's own config sets `path = "/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"`.
Related keys elsewhere: `[capture] clients` decides which programs may take a screenshot without
the editor, and `[ipc] allow` must include `capture` for any screenshot over the IPC.

---

## Over the IPC

### `skarn msg screenshot`

```text
skarn msg screenshot [TARGET] [--edit] [--cursor] [-o FILE|-] [--save] [--clipboard] [--notify]
                     [--decorations] [--hide-caller]
    TARGET: interactive (default), focused-output, focused-window, all-outputs,
            output NAME, window ID, region X,Y WxH
```

```sh
skarn msg screenshot                                 # the editor; Done saves by the path template
skarn msg screenshot focused-output                  # saved by the template; prints the path
skarn msg screenshot region "$(slurp)" -o ~/cut.png  # exactly there (refused if it exists)
skarn msg screenshot focused-window -o - | wl-copy   # the PNG on stdout, nothing saved
skarn msg screenshot all-outputs --clipboard --notify
```

Without `-o` the image is saved by `[screenshot] path`, as with `--save`; `-o -` writes it to
stdout instead (refused when stdout is a terminal) and `--save` then saves it too. `--clipboard`
and `--notify` are off unless given. The command waits as long as the screenshot takes, the user's
time in the editor included (no default timeout), and prints the path, "Copied to the clipboard"
or "Screenshot N taken"; `--json` prints the reply. `region` takes `slurp`'s output as it is.

### The `screenshot` method

```json
{"method": "screenshot", "params": {"target": "focused-output", "save": "config", "clipboard": true}}
```

| Param | Default | Means |
|-------|---------|-------|
| `target` | `"interactive"` | `"interactive"`, `"focused-output"`, `"focused-window"`, `"all-outputs"`, `{"output": name}`, `{"window": id}`, `{"region": {x, y, width, height}}` |
| `edit` | `false` | open the editor with a `focused-*` or `all-outputs` target preselected |
| `cursor` | `[screenshot] cursor` | draw the pointer |
| `freeze` | `[screenshot] freeze` | the editor freezes the screen |
| `save` | `"config"`, or `"none"` with `fd` | `"none"`, `"config"` (the path template) or `{"file": "/abs/path.png", "overwrite": false}` |
| `fd` | `false` | write the PNG to the file descriptor sent with the request line (`SCM_RIGHTS`) |
| `clipboard` | `false` | copy the image |
| `notify` | `false` | show the notification |
| `decorations` | `false` | window targets: the frame (Skarn's titlebar and border) instead of the content |
| `hide_caller` | `false` | leave the caller's own Wayland windows (the same pid) out of output, region, all-outputs and editor images |

Unlike the action, the method never takes `[screenshot]`'s `save`, `clipboard` or `notify`: it
delivers what it asks for, and a request that asks for nothing (no save, no clipboard, no fd) is
`invalid-params`. For the editor these deliveries are Done's; Copy, Save and OCR do what they say
there.

The reply comes once everything asked for is done: the file renamed into place, the fd written and
closed, the clipboard set.

```json
{"screenshot": {"id": 12, "action": "done", "width": 2560, "height": 1440, "scale": 1.5,
  "target": {"output": "DP-1"}, "region": {"x": 0, "y": 0, "width": 1706.67, "height": 960},
  "path": "/home/me/Pictures/Screenshots/Screenshot_20260926_101500.png", "bytes": 1843201,
  "clipboard": "image", "text": null, "hdr_content": false,
  "requester": {"ipc": {"pid": 4242, "program": "skarn"}}, "time_ms": 123456789}}
```

`action` is how the editor was finished (`"done"`, `"copy"`, `"save"`, `"ocr"`; `"done"` for
every screenshot taken at once); `target` is what was taken, resolved (a region for the editor, the
window's id for `focused-window`); `region` is the area in the global layout; `clipboard` is
`"image"`, `"text"` or `null`; `text` is the OCR text. The `screenshot` action's reply carries the
same object.

**The `screenshot-taken` event** goes to subscribers of the `capture` topic for every delivered
screenshot, whoever asked (a binding too), with the same object and `text` always `null`; a bar can
show that a screenshot was taken.

**`pick-color`** lets the user click a pixel (Skarn's colour picker, the portal's) and answers
`{"color": {"r", "g", "b", "hex"}, "output", "x", "y"}`: the pixel's SDR colour exactly as a
screenshot of it would have it (HDR content rolled off). `Esc` answers `{"color": null}`. It
follows the rules of a screenshot taken without the editor.

### Who may, and how often

| Requester | At once | The editor |
|-----------|---------|------------|
| a binding | yes | yes |
| an IPC connection, `[capture] clients = "unsandboxed"` (the default) | yes | yes |
| an IPC connection, `[capture] clients = "portal"` | `capture-denied` | yes: confirming in the editor is the consent; the toolbar names the program |
| any, while the session is locked | `locked` | `locked` |

The IPC admits no sandboxed (Flatpak, Snap) program, and needs the `capture` class (`[ipc]
allow`). Synthetic input from the IPC and virtual keyboards and pointers never reaches the editor,
so a program cannot confirm its own screenshot. Every IPC screenshot is logged at info with the
program, the target and the deliveries.

Limits keep a program from turning screenshots into an unannounced screencast:

* one editor at a time (`busy`);
* one screenshot in flight per connection (`busy`), and at most two taken at once a second per
  connection (`rate-limited`; the editor is not counted);
* at most 4 screenshots waiting to be encoded (`busy`);
* every screenshot finishes within 60 seconds of being accepted, or of the editor being confirmed
  (`timeout`); a descriptor that stops reading for 10 seconds is `fd-write-failed`.

Closing the connection cancels its screenshot. A cancel that arrives after the file has been
renamed into place is too late: the screenshot completes.

### Errors

| Code | When |
|------|------|
| `capture-denied` | at once, under `[capture] clients = "portal"`; `pick-color` too |
| `busy` | the editor is up or waiting; the connection has a screenshot in flight; too many are waiting |
| `rate-limited` | more than two a second from one connection |
| `locked` | the session is locked, or locked while the editor was up |
| `session-inactive` | Skarn's session is on another VT |
| `no-outputs` | there is no output |
| `no-such-output`, `no-such-window` | an unknown name or id; no window has the keyboard focus |
| `invalid-region` | an empty region, or one on no output |
| `invalid-params` | nothing to deliver; `edit` or `decorations` with a target they do not go with; a path that is not absolute, is longer than 4096 bytes or holds a NUL |
| `cancelled` | `Esc` or ✕; the screenshot key again; the connection closed |
| `outputs-changed` | the outputs changed while the editor was up |
| `render-failed` | an offscreen texture, a render or a readback failed |
| `encode-failed` | the PNG could not be encoded |
| `write-failed` | a directory, the write or the rename failed, or 999 names were taken |
| `file-exists` | `save.file` exists and `overwrite` is false |
| `fd-write-failed` | the descriptor could not be written, or stalled |
| `ocr-unavailable`, `ocr-failed` | tesseract is missing; it failed or took more than 30 seconds |
| `timeout` | the screenshot took more than 60 seconds |

When some deliveries succeeded, the most important failure is reported: a copied screenshot whose
save failed is `write-failed`, and the image stays on the clipboard.

---

## Other ways to take screenshots

* **The portal's Screenshot** (`org.freedesktop.portal.Screenshot`, for sandboxed and portal-using
  applications) shows Skarn's picker for one output, all outputs or a window and saves the file the
  portal's way (`docs/PORTAL.md`). It clips HDR content at reference white.
* **grim** (1.5 or later) and other clients of ext-image-copy-capture take screenshots over the
  standard protocol when `[capture] clients` lets them; they also get HDR content clipped, and
  never Skarn's overlays. wlr-screencopy is not implemented.

---

## Known limits

* The editor's text boxes have no compose key, dead keys or input method, and the caret moves by
  characters, not grapheme clusters.
* The roll-off leaves highlights little room: everything from about twice paper white to the peak
  shares the top few code values. That is what keeping white white costs; lower
  `tone_mapping_knee` or use `"clip"`.
* Parts of a multi-output image on outputs of a lower scale are resampled, not bit-exact.
* Freezing costs GPU memory: about 100 MB per 4K HDR output while the editor is up.
* An output that sleeps and wakes as a hotplug while the editor is up cancels it.
* Notifications need the portal and a notification server.

## Testing

* `cargo test -p skarn`: the config, the path template, saving, PNG, OCR (with a fake tesseract),
  notifications, the annotations' rasteriser, the export grid, the policy and limits, and the
  editor's model through the modal manager.
* `cargo test -p skarn -- --ignored` (a Vulkan device): stills, crops, compositions and strip
  readbacks, and whole screenshots on a compositor in the test process; an sRGB scene's still
  equals an ext-image-copy-capture of it byte for byte.
* `skarn --test-renderer`: the roll-off drawn by the shader against the CPU reference (within 1
  LSB), and SDR and below-the-knee pixels identical to the clip.
* `skarn --ui-preview [dir]`: the editor's samples (selection, toolbar, annotations, text, the
  wrapped toolbar) and the pickers, rendered and checked.
* `make e2e` (`SKARN_E2E=1`): SH-1 … SH-8 on a headless Skarn: Done and `Ctrl+C` save and copy
  (read back with `wl-paste` and a cliphist history), the frozen screen, annotations, OCR of a
  window's text, a headless HDR output rolled off, a still that presents no frame, the IPC method,
  and `Print` twice.
* The TTY checklist (`docs/S1-TTY-CHECKLIST.md`) T8, T9, T10 and T27 … T29 on the real monitor.

---

## For `docs/ARCHITECTURE.md`

These paragraphs describe the code; they are written to be moved into `docs/ARCHITECTURE.md`
(DOC.1).

**The screenshot subsystem (`src/screenshot/`).** `ScreenshotState` is `Skarn::screenshot`, and
every screenshot is a `ScreenshotRequest` handled by `Skarn::screenshot` (bindings through the
`screenshot` arm of `run_action`, `screenshot_action`; the IPC method through
`src/ipc/shot.rs`); only the `Requester` (`Bind` or `Ipc(IpcPeer)`) decides the policy
(`may_screenshot`, `[capture] clients`). A request is checked and admitted synchronously
(`admit`: one editor, one per connection, a token bucket, the worker queue); in the same loop turn
its stills are rendered (`freeze.rs`), cropped or composed onto the export grid (`compose.rs`)
and read back in 8 MiB strips, each strip's `sync_file` watched by the event loop, so the main
thread never waits on the GPU. The image then goes to the `skarn-screenshot` worker thread
(`worker.rs`, nice +5, a bounded queue): annotations at export resolution (`annotate.rs`), a fast
PNG for the clipboard first, the configured PNG (`png.rs`), the file (`save.rs`, never replacing)
or the fd, OCR (`ocr.rs`, tesseract in its own process group) and the notification thumbnail. Its
results come back on a calloop channel; delivery calls `on_screenshot_taken` (the IPC's
`screenshot-taken`) and then the requester's reply (`ScreenshotDone::info()`, the one wire
object). Each job carries a cancel flag the worker checks between steps; every job ends within
`TIMEOUT` (60 s). `config.rs` is `[screenshot]`; `notify.rs` builds the notifications sent through
`skarn_notifier_v1` (`src/portal/notify.rs`, the portal's `portal/src/notify.rs`).

**Stills.** A still is an output's capture scene (`capture::scene`, the list a capture draws, so
Skarn's overlays are never in it) drawn whole into a new `Abgr8888` texture in the *still state*:
`OutputColorState::SDR` with `hdr_to_sdr` set from `[screenshot] tone_mapping` and the output's
`display_peak()`. `HdrToSdr::Rolloff` is honoured only in stills; the display, protocol captures,
thumbnails and mirrors keep `Clip` (portal D30). For the editor, `screenshot_ui_prepare` also draws
each output's *display copy* in the output's own colour state and a lossless offscreen format
(FP16 for HDR), unless the still can double as it, and sets `OutputColor::hold` so `hdr = "auto"`
waits until `screenshot_ui_closed`. An output still shows the blur and the rule opacity as the screen does (its blurred surfaces' backdrops
are drawn once, from a context that lives for the screenshot); a window still is the client's raw
pixels. Window stills come from `window_scene`, with the frame from
`decoration_frame` when asked for.

**The editor (`src/ui/screenshot/`).** `ScreenshotUi` is a `Dialog` of the modal manager
(`ModalOwner::Screenshot`), with raw pointer input and a preferred host output. It draws, per
output and front to back, its canvas (`canvas.rs`: caret, size label, handles, snap highlight, and
the border and dim as physical-pixel solids), the annotation layer (`layer.rs`: the shared
rasteriser into a texture, uploaded by dirty rectangles) and the frozen picture, both
`SkarnRenderElement::Physical` (`PhysicalTexture`, placed in physical pixels so they land 1:1 at
fractional scales); the toolbar (`toolbar.rs`) is its card. The selection (`select.rs`) is kept on
the export grid with `compose::snap_region`. Its answer (`ScreenshotOutcome::Finish { action,
selection, annotations }`) comes back through `screenshot_ui_answered`, and `finish_deliveries`
turns Done, Copy, Save or OCR into what is delivered.

**The clipboard.** A screenshot is set with `Skarn::set_compositor_clipboard`
(`CompositorSelection::Png` or `Text`), Skarn's own selection served by non-blocking writers in
the event loop (`src/selection.rs`), which data-control clients and the XWM read like any other.
