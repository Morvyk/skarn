# The window switcher

Hold Alt, press Tab: a card in the middle of the output shows every window you can switch to as a live
picture in a grid, each with its icon and title, the most recently used first. Tab and Shift+Tab (or the
arrows, or the pointer) move the ring around the selected one; **letting go of Alt** raises and focuses
it (a minimized window is restored). Esc closes the card and leaves the focus where it was. Tap
Alt+Tab quickly and the card never appears: you are on the window you used before this one, and a
second tap takes you back, as on Windows and in KDE.

It is on by default. This file is the user's guide; the design is in `docs/design/switcher.md`, the code
in `src/switcher.rs` and `src/ui/switcher.rs`, and what to check on a real machine in
[ALT-TAB-TTY-CHECKLIST.md](ALT-TAB-TTY-CHECKLIST.md).

## Keys

| Key | Does |
|-----|------|
| `Alt+Tab` | opens the switcher on the window used before this one; while it is open, the next window |
| `Alt+Shift+Tab` | opens it on the oldest window; while it is open, the previous one (both wrap around) |
| `Tab`, `Shift+Tab` | the same, with the modifier held |
| arrows | move by the grid: left and right walk the tiles in reading order, up and down keep the column |
| `Home`, `End` | the first and the last tile |
| the pointer | moving onto a tile selects it; a click selects and confirms |
| the ✕ on a tile | the tile under the pointer has a close button in the corner of its picture: a click closes that window and the switcher stays open |
| `Enter` | confirms the selected window |
| `Esc` | cancels |
| releasing the modifiers | confirms: every modifier the switcher was opened with, so Alt for `Alt+Tab`, Super for `Super+Tab` |

Holding Tab repeats at the keyboard's rate (`[general] repeat_delay`, `repeat_rate`).

`switch-window` does the same from a script (`skarn msg switch-window forward`, or `backward`; `{
switch-window = "forward" }` in `[binds]`). With no modifier held, as when a script runs it, there is
nothing to let go of: the card appears at once and stays until Enter, a click or Esc, and the action
again moves it on. See [IPC.md](IPC.md).

## Configuration

`[switcher]` in `config.toml`, applied when the file is saved; `config.example.toml` lists every key.

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `true` | `false`: no switcher chords, and `switch-window` does nothing |
| `forward` | `"Alt+Tab"` | the chord that opens it and moves on; its modifiers are the ones whose release confirms |
| `backward` | `"Alt+Shift+Tab"` | the chord that opens it on the last window and moves back |
| `delay_ms` | `150` | how long the modifier must stay down before the card is drawn, 0 ... 5000; 0 draws it at once |
| `scope` | `"workspace"` | `"workspace"`: the windows of the workspaces the focused output shows; `"output"`: those of every workspace on the focused output; `"all"`: every window |
| `include_minimized` | `true` | offer minimized windows (they are restored when chosen) |
| `columns_max` | unset | the most tiles in a row, 1 ... 16; unset, as many as fit |
| `show_titles` | `true` | the icon and title under each picture |

A key that is not there, a chord that is not a chord and a value out of range are errors with the line
and column, as everywhere in the file; `skarn --check-config` prints a `switcher:` line, and a note when
a chord is not used or replaces a default.

### Chords and your own binds

The switcher's chords are not among `[binds]`. They are tried **after** your `[binds]`, after a shell's
runtime binds (`register-bind`) and after an application's global shortcut, so none of those is ever
refused or shadowed: bind `Alt+Tab` to something of your own and the switcher gives it up
(`--check-config` says so; the other chord is still the switcher's). A chord only Skarn's *default*
binds is taken over when you name it: `forward = "Super+Tab"` replaces the default `Super+Tab =
"cycle-window"`, which the check also says. `cycle-window` itself is unchanged. The chords repeat while
held. `[general] default_binds = false` does not remove them; `enabled = false` does.

Any chord with a modifier works, `forward = "Super+grave"` for example; a chord with none (`F9`) opens
the card as a script does: it waits for Enter, a click or Esc.

## Which windows, in which order

* **Most recently used first**, by when each window last became the active one. The window you are on
  leads, so the first step goes to the one before it. Closing, minimizing, restoring and moving windows
  between workspaces cannot put the order wrong: it is not a list that has to be kept up to date.
* Every window the screencast picker would offer: not the portal's dialogs and not X11 menus. A dialog of
  a window that is on the list is left out (focusing its window brings the dialog with it).
* The set is fixed when the card opens. A window that **closes** leaves it, and the selection goes to the
  tile that took its place; a window that **opens** meanwhile is not added until the next time (it would
  move the tiles under your eyes).
* With fewer than two windows nothing opens. A single window that does not have the focus gets it.
* With `scope = "all"` choosing a window on a workspace that is hidden shows that workspace on the focused
  output, as `focus-window` does.

## What it shows

The card is on the focused output, over a scrim that dims every output like other dialogs, in the colours
and fonts of `[decorations]`. The tiles are as big as they can be while every window shows (at most 360
logical pixels wide), in a grid shaped like the output; with so many windows that even 140 pixel tiles do
not fit, the grid scrolls. A tile's picture keeps the window's own shape inside a fixed slot.

The pictures are live: the capture subsystem draws them (at most 20 times a second, and only when the
window changed), so a video keeps playing. A minimized window shows what it showed last, a window that has
not been drawn yet a placeholder. At most 40 tiles around the selection have a live picture; the pictures
are given back when the card closes. Nothing of the card ever appears in a screen capture.

Choosing another window than the fullscreen one lowers the fullscreen window behind it when the session
ends (`[general] fullscreen_unfocus`, see [WORKSPACES.md](WORKSPACES.md)); choosing it covers the output
again. Over a **fullscreen window** the card is drawn over it, and while it is, the window is composited with it
instead of scanned out directly; the moment the card is gone, direct scanout comes back by itself. A quick
tap draws nothing, so it never interrupts it. A pointer lock or confinement the window had (a game's) ends
while the card is up and is back when it closes.

## Limitations

* Windows opened while the card is up are not added to it, as above.
* A minimized window's tile has no mark of its own; it is restored when chosen.
* The card is on the focused output; it does not follow the pointer to another one.
* Keyboard layouts: the chords match the layout-independent key (`Tab` is `Tab` on any layout), but a
  chord on a key a layout lacks does not fire.
* While another dialog is up (a screencast picker, the polkit dialog) the chords do nothing.
* The thumbnails are sRGB captures, as the pickers'; on an HDR output they are converted like every other
  dialog.
