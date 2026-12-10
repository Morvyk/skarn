# Switcher — the Alt+Tab window switcher

Design note for package ALT. The user's guide is `docs/SWITCHER.md`; this is what the code does and why.

## What it is

Hold Alt, press Tab: a centred card shows every switchable window as a live preview tile in a
grid (icon, title, the window's picture). Tab and Shift+Tab (also the arrows and the pointer) move the
selection; letting go of the modifiers raises and focuses the selected window, Esc cancels. A quick tap
(Alt up before `delay_ms`) switches without the card ever being drawn.

## Pieces and where they live

| Piece | Where | What |
|-------|-------|------|
| config | `src/switcher.rs` (`SwitcherConfig`), `Config.switcher` | `[switcher]`; `claim_binds` makes its two chords |
| action | `ipc/src/action.rs` `Action::SwitchWindow`, `src/ipc/actions.rs` | `switch-window` forward/backward, bound or sent over IPC |
| key path | `src/input.rs` (`KeyFilter::switcher`, `press_bound`, `passes_modal`) | the chords come after `[binds]`, runtime binds and global shortcuts, and pass a dialog |
| MRU and scope | `src/switcher.rs` (`order`, `Skarn::switcher_candidates`) | the windows to offer, most recently used first |
| model + state machine | `src/ui/switcher.rs` (`Switcher`) | selection, wrap, pending/shown, modifier release, closed windows |
| grid maths | `src/ui/switcher.rs` (`fit`, `arrow`) | pure: tile size, columns and rows for N windows on a host; arrow moves |
| layout | `src/ui/switcher.rs` (`layout`), `kit::widgets::switch_tile` | `Frame` of tiles in a kit scroll view when they do not all fit |
| thumbnails | `ThumbSet` (`src/ui/thumbs.rs`) | live, 20 fps, only changed sources, the tiles nearest the selection (40 at most), dropped on close |
| modal plumbing | `src/ui/mod.rs` | `ModalOwner::Switcher`, `SwitcherOutcome`, `Ui::cycle`, key replay for repeat, selection sync |

## Data model

* **MRU.** There is no separate history: every window carries a focus stamp (`window::focus_stamp`) that
  `activate_only` renews, and closing, minimizing or moving a window to another workspace cannot make it
  wrong (a closed window is gone; a minimized or hidden one keeps its stamp). `order` sorts by stamp, newest
  first; windows never focused (stamp 0) follow in stacking order, topmost first. Stamps are strictly
  increasing, so there are no ties among focused windows.
* **Scope.** `workspace` (default): the windows of the workspaces the focused output shows (its active and
  special one); `output`: every workspace whose output is the focused one, hidden ones included (a
  workspace is on one output at all times); `all`: every window. Activating a window of a hidden workspace
  shows it on the focused output (`activate_window`), which is how `all` switches workspace. `include_minimized`
  drops the minimized ones.
* **Offered windows** are the capture subsystem's toplevels (what the screencast picker lists) that are
  managed (the list is synced once per loop turn, so a window that just closed is dropped by checking the
  managed windows), minus the portal's dialogs and minus a dialog whose parent is offered. Each has an IPC id
  (the thumbnail source), a title and an app id.
* **The set is fixed when the card opens.** A window that opens meanwhile is not added (it would move the
  tiles under the user's eyes); a window that closes leaves, and the selection moves to the tile that took
  its place (the one before it at the end). The tick, and the window closing itself, bring it up to date.
* **Selection** is an index. The window with the keyboard focus leads the list, so the first forward step
  lands on 1 and the first backward step on the last, which makes a tap flip between the last two windows.
  With the focus on no listed window the first forward step lands on 0.

## State machine

```
            chord (Alt+Tab)                    delay_ms elapsed
  idle  ------------------>  pending (hidden) ------------------>  shown
                               |   ^  chord: next                   |  ^  chord / keys / hover: select
                               |   |                                |  |
        modifiers released     |   +--------------------------------+  |
        Esc                    v                                       v
                          confirm / cancel  <-------- modifiers released, Enter, click / Esc
```

* **idle -> pending.** `switch-window` with no switcher up and no other dialog calls
  `Skarn::switcher_action`: fewer than two windows does nothing (a single unfocused one gets the focus);
  else the dialog opens as an ordinary modal. It holds the seat at once, so every later key and the release
  of Alt reach it, but while *pending* it draws nothing: an empty layout and no scrim. The modifiers held
  at that moment (Ctrl, Alt, Super; Shift only when nothing else is held) are what the release must lift;
  none held (the IPC) makes the card *sticky*: it shows at once and waits for Enter, a click or Esc.
* **pending -> shown.** A one-shot timer `delay_ms` after the open (`Skarn::ui_wake_after`: the 250 ms tick
  is too coarse) ticks the dialog, which appears and asks for every output to be drawn (`take_damage`): the
  scrim comes up and the thumbnails start. Steps before then only move the selection.
* **-> confirm.** `Dialog::modifiers_released` sees none of the held modifiers any more: the dialog answers
  `Outcome::Switcher(Activate(id))`, pending or shown alike. That is the quick tap: no overlay element ever
  reached the renderer. Enter and a click on a tile also confirm.
* **-> cancel.** Esc is the manager's own dismissal; nothing is activated and the session restores the focus.
* **answer.** `Skarn::switcher_answered` calls `activate_window` (restores a minimized window, shows its
  workspace, focuses and raises). The seat is still held, so the focus is recorded in the session's
  `FocusRestore` and applied when the session ends. A window that went meanwhile is not activated.

## Hooks `Dialog` got

* `modifiers_released(mods, now) -> Reaction`: `modifiers_changed` only says whether the model changed.
* `hover_changed(hover) -> bool`: called only when the pointer *moves*, not when the card appears or scrolls
  under a pointer at rest (`Ui::pointer_placed` vs `pointer_motion`), so a parked pointer does not take the
  selection from the keyboard.
* `Reaction::Request(Request)`: a dialog that stays asks the compositor for something. The switcher's one
  request is `CloseWindow(identifier)`, from the close button of the tile under the pointer (the kit's
  `tile_close`: its own widget in front of the tile, no focus stop, its parts always in the frame and
  transparent until it shows, so that showing it draws its tile again and nothing else). The window is asked
  as its titlebar's button asks; the tile goes when the window has (`ui_window_closed`).
* `selection() -> Option<WidgetId>`: the manager keeps the keyboard focus on it and scrolls it into view
  when it changes (once the tile is laid out, so a card that appears later scrolls then).
* `repeats(key) -> bool`: a key the dialog took that the manager replays into `Dialog::key` at the keyboard's
  rate.
* `cycle(backward) -> Option<Reaction>`: what the chords and `switch-window` call while the card is up.
* `done() -> Option<Outcome>`: no window is left: it ends as cancelled.

## Keys

The two chords are **not** in `Skarn::binds`: `compile_all_binds` returns them apart
(`Skarn::switcher_binds`), after claiming them: a chord `[binds]` binds stays the user's, one that only
Skarn's defaults bind (`Super+Tab` is `cycle-window`) is taken over, the exit chord is never touched. Two
consequences are the reason: a shell that registers Alt+Tab at run time (`register-bind`) and an
application's global shortcut are neither refused their chord (`ipc_bind_taken`, `revalidate` read
`Skarn::binds`) nor shadowed (`KeyFilter::press_bound` tries the switcher's chords last); and in the modal
path the chords pass a dialog (`passes_modal` for a match of `KeyFilter::switcher`), so they keep stepping
the open switcher, with `repeat = true`: holding Tab walks the windows. The first press opens the card and
then arms the repeat (the bind repeat arms after running for this one action; an action that opens a dialog
normally ends its own repeat). A chord pressed under another dialog runs `switch-window`, which ignores it.
In the card, plain Tab and Shift+Tab, the arrows (index arithmetic on the rows, wrapping), Home and End move
the selection and Enter confirms; Esc cancels.

## Drawing and damage

An ordinary dialog: `Frame` -> `Painter`, retained elements, so an idle card costs nothing and a selection
change repaints two tiles (their ring and hover fills are always laid out, transparent when off, as every kit
widget). Scrim and card are overlay elements (`overlay_elements`): in front of everything including a
fullscreen window, never in a capture. Direct scanout of a fullscreen window needs the window to be alone in
the element list; Smithay's DRM compositor decides that per frame (it damages the whole output when scanout
stops), so scanout ends with the first frame that has the card and resumes with the first frame after it
closed (the session end draws every output again). A pending card has no element at all. HDR: the elements
are sRGB `ColorManaged` like every dialog's, converted by the shaders; the UI preview checks the PQ pixels.

A pointer lock or confinement a client had (a game) ends when the dialogs take the pointer (focus
cleared) and is activated again by `ui_end_session` for the surface under the pointer.

## Config, IPC, tests

* `[switcher]`: `enabled`, `forward`, `backward`, `delay_ms`, `scope`, `include_minimized`, `columns_max`,
  `show_titles`; unknown keys and bad values are errors with line and column; `--check-config` prints a
  `switcher:` line and notes a chord a `[binds]` entry keeps, or a default it replaces. A reload recompiles
  the binds.
* IPC: `switch-window`. The `focus` topic and `modal` state follow `on_modal_changed` like any dialog; no
  event of its own. Headless: `skarn msg switch-window forward`, or `run_action` in the seat-level tests.
* Tests: MRU order and config in `src/switcher.rs`; grid maths (1..60 windows at scales 1, 1.5, 2), the state
  machine on a made-up clock, keys, hover, window updates in `src/ui/switcher.rs`; the key filter in
  `src/input.rs`; whole-compositor tests (real windows and keys: tap, delay, backward, cancel, close,
  minimized, scopes, another dialog, another chord, repeat, pointer, fullscreen) in
  `src/switcher/seat_tests.rs`; `skarn --ui-preview` renders for 2, 7, 30, 60 and 150 windows with checks;
  e2e scenarios ALT-1..5 (`e2e/tests/switcher.rs`, written, run by the lead).
