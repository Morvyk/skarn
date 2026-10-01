# Switcher — the Alt+Tab window switcher

Design note for package ALT. The user's guide is `docs/SWITCHER.md`; this is what the code does and why.

## What it is

Hold Alt, press Tab: a centred card shows every switchable window as a live preview tile in a
grid (icon, title, the window's picture). Tab and Shift+Tab move the selection (so do the
arrows and the pointer); letting go of the modifiers raises and focuses the selected window,
Esc cancels. A quick tap (Alt up before `delay_ms`) switches without the card ever being drawn.

## Pieces and where they live

| Piece | Where | What |
|-------|-------|------|
| config | `src/switcher.rs` (`SwitcherConfig`), `Config.switcher` | `[switcher]`; `compile_binds` adds its two chords |
| action | `ipc/src/action.rs` `Action::SwitchWindow`, `src/ipc/actions.rs` | `switch-window` forward/backward, bound or sent over IPC |
| MRU and scope | `src/switcher.rs` (`order`, `Skarn::switcher_windows`) | the windows to offer, most recently used first |
| model + state machine | `src/ui/switcher.rs` (`Switcher`) | selection, wrap, shown/hidden, modifier release, closed windows |
| grid maths | `src/ui/switcher.rs` (`Metrics`, `fit`) | pure: slot size for N windows on a host at a scale, columns, rows |
| layout | `src/ui/switcher.rs` (`layout`) | `Frame` of tiles in a kit scroll view when they do not all fit |
| thumbnails | `ThumbSet` (`src/ui/thumbs.rs`) | live, throttled, only the tiles in view; destroyed on close |
| modal plumbing | `src/ui/mod.rs` | `ModalOwner::Switcher`, three new `Dialog` hooks (below) |
| key path | `src/input.rs` | the bind passes a dialog (`passes_modal`), so Tab keeps stepping while the card is up |

## Data model

* **MRU.** There is no separate history: every window carries a focus stamp
  ([`window::focus_stamp`]) that `activate_only` renews, and closing, minimising or moving a
  window to another workspace cannot make it wrong (a closed window is gone; a minimised or
  hidden one keeps its stamp). `order(candidates)` sorts by stamp, newest first; windows never
  focused (stamp 0) follow in stacking order, topmost first. Ties are impossible (stamps are
  strictly increasing).
* **Scope.** `workspace` (default): the windows of the workspaces the focused output shows (its
  active and special one), minimised ones included when `include_minimized`; `output`: every
  workspace that is on the focused output (the shown ones: hidden workspaces have no output);
  `all`: every window. Activating a window of a hidden workspace shows it on the focused output
  (`activate_window`), which is how `all` switches workspace.
* **Offered windows** are the capture subsystem's toplevels (what the screencast picker lists)
  minus the portal's dialogs, so each has an IPC id, a thumbnail source, a title and an app id.
* **The set is fixed when the card opens.** A window that opens meanwhile is not added (it would
  move the tiles under the user's eyes); a window that closes leaves, and the selection moves to
  the tile that took its place (the previous one at the end).
* **Selection** is an index into the list. The first step lands on 1 (forward) or last
  (backward), so a tap flips between the two last windows. If the keyboard focus is not on a
  listed window (a layer surface had it), the first step lands on 0.

## State machine

```
            bind (Alt+Tab)                     delay_ms elapsed
  idle  ------------------>  pending (hidden) ------------------>  shown
                               |   ^  Tab: select next              |  ^  Tab / arrows / hover: select
                               |   |                                |  |
        modifiers released     |   +--------------------------------+  |
        Esc                    v                                       v
                          confirm / cancel  <-------- modifiers released, Enter, click / Esc
```

* **idle -> pending.** `Action::SwitchWindow` with no switcher up and no other dialog calls
  `Skarn::switcher_open`: fewer than two windows does nothing (one: nothing to switch to); else
  the dialog is opened as an ordinary modal (`ModalOwner::Switcher`). It holds the seat at once,
  so every later key and the release of Alt reach it, but while *pending* it draws nothing: its
  layout is empty and `scrim()` is false. The modifiers held at that moment (minus Shift, unless
  only Shift is held) are what the release must lift; none held (an IPC call) makes the
  card *sticky*: it shows at once and waits for Enter, a click or Esc.
* **pending -> shown.** A one-shot timer `delay_ms` after the open (0: the open itself) asks the
  dialog to appear; it asks for every output to be drawn, the scrim comes up and thumbnails
  start. A key repeat of Tab before then only moves the selection.
* **-> confirm.** `Dialog::modifiers_released` sees none of the held modifiers any more: the
  dialog answers `Outcome::Switcher(Activate(id))` pending or shown alike. That is the quick
  tap: the card was never drawn, so no element reached the renderer and the output's scanout was
  never touched. Enter and a click on a tile also confirm.
* **-> cancel.** Esc is the manager's own dismissal; the answer leaves the focus where it was.
* **answer.** `Skarn::switcher_answered` calls `activate_window` (restores a minimised window,
  shows its workspace, focuses and raises it). The seat is still held, so the focus goes to the
  session's `FocusRestore`, applied when the session ends. The window may have gone meanwhile:
  then nothing is activated.

## The hooks `Dialog` gets

* `modifiers_released(&mut self, mods, now) -> Reaction`: the existing `modifiers_changed` only
  says whether the model changed; confirming needs an answer.
* `hover_changed(&mut self, hover: Option<WidgetId>) -> bool`: the manager calls it only when the
  pointer *moves* onto another widget, so a pointer parked under the card does not override the
  keyboard's selection.
* `repeats(&self, key: &UiKey) -> bool`: a key the dialog took that the manager repeats at the
  keyboard's rate by feeding it to `Dialog::key` again.

## Keys

Tab and Shift+Tab are not read by the dialog: the configured binds pass a dialog
(`passes_modal`), run `switch-window` and step the open switcher, so `Super+Tab`, `Alt+grave` or
anything else works the same; with `repeat = true` set on them (the defaults) holding the key
steps at the keyboard's rate (`RepeatBind`, armed after the card opened for the first press).
Arrows move spatially in the grid by index arithmetic (up and down keep the column, clamped to the
last row), Home and End go to the ends, Enter confirms, Esc cancels.

## Drawing and damage

An ordinary dialog: `Frame` -> `Painter`, retained elements, so an idle card costs nothing and a
selection change repaints two tiles (their ring and hover fills are always laid out, transparent
when off, as every kit widget). Scrim and card are overlay elements (`overlay_elements`): they are
in front of everything including a fullscreen window and never in a capture. Direct scanout of a
fullscreen window needs the window to be alone in the element list, which the card and scrim
break only while shown: the compositor decides per frame, so scanout stops with the first frame
that has the card, and resumes with the first frame after it closed (the output is redrawn when
the session ends). A pending card draws no element at all.

## Config, IPC, tests

* `[switcher]`: `enabled`, `forward`, `backward`, `delay_ms`, `scope`, `include_minimized`,
  `columns_max`, `show_titles`; unknown keys and bad values are errors with line and column
  (`deny_unknown_fields`); `--check-config` prints a `switcher:` line and notes a chord a
  `[binds]` entry already uses (the user's bind wins; defaults of `[binds]` are replaced, so
  `forward = "Super+Tab"` takes the chord from `cycle-window`). A reload recompiles the binds.
* IPC: `switch-window`. The `focus` topic's `modal` flag is true while the card is up; no event
  of its own. Headless: `skarn msg switch-window`, or `run_action` in the seat-level tests.
* Tests: MRU order, grid maths (1..60 windows at scales 1, 1.5, 2), the state machine on a fake
  clock, config parse/validate/binds, the IPC action, seat-level (real `Skarn`, real windows, real
  key events) for tap, delayed show, wrap, cancel, close, scanout-relevant element lists, and
  `skarn --ui-preview` renders for 2, 7, 30 and 60 windows with checks.
