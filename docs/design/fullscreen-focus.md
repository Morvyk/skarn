# A fullscreen window and the focus (FSFOCUS)

Bug: Alt+Tab to another window while a game is fullscreen changed the focus, but the fullscreen
window kept covering the output (nothing else was drawn), so the selected window stayed hidden.
KDE lowers the fullscreen window behind the new one and covers again when it is focused again.

## Model

The output's fullscreen cache (`shell::fullscreen_window(output)`) now means **the covering
window**: the fullscreen window of what the output shows on top, *while it covers*. Every
consumer (renderer element list, hit testing, VRR/HDR auto, direct scanout, bar hiding, layer
exclusive focus, decorations) already reads that cache, so none of them changes. The window's
fullscreen state (xdg, the IPC, the workspace model's `fullscreen`) is untouched: an uncovered
fullscreen window is fullscreen-sized, keeps rendering and is an ordinary window of the stack.

### When does it cover (`[general] fullscreen_unfocus = "lower"`)

Stateless, from stamps already kept per window:

* The *family* of the fullscreen window F is F and its transient descendants (its dialogs).
* `rank(F)` = the largest of F's focus stamp, its descendants' focus stamps and F's *cover
  stamp*, a fresh stamp taken when F goes fullscreen (so a window made fullscreen by the IPC
  covers at once, without being focused).
* The *others* are the other windows of the same workspace (it is shown on one output only; a
  window on another output never counts: edge case 1) that are on screen (in the space, so not
  minimized or parked) and are not override-redirect.
* F covers iff `rank(F) >= focus_stamp(w)` for every other `w`.

Focus stamps are given only when a *window* gets the keyboard (`SeatHandler::focus_changed`), so
a layer-shell surface (rofi), the panel's popups, the lock screen and the modal dialogs of the UI
never uncover (edge 2). A new window that is not focused (xdg-activation refused, only marked
urgent) has stamp 0 and never uncovers (edge 4). A window that is focused uncovers. When the
focused window closes it leaves the others, the fullscreen window ranks highest again and covers
(edge 5, no focus move needed; the MRU logic gives it the keyboard anyway).

Because it is derived, it is refreshed wherever its inputs change, through one function
(`Skarn::refresh_covering`): the focus report, a fullscreen enter/exit, workspace changes (it
replaces the old per-output refresh, so workspace switch, special workspaces, hotplug, move
between workspaces/outputs all go through it), a window being unmapped/minimized/closed, and a
config reload. It is cheap: one pass over the outputs and their workspace's members.

### Stack position

Focus raises, so the focused window is above the lowered fullscreen window. When the focus is
given without a raise (`activate_window_no_raise`, the IPC's `raise = false`) and the fullscreen
window would stay on top of the new focus, the new focus's family is raised at the moment the
window stops covering, so what the user selected is never hidden. Nothing re-raises a lowered
fullscreen window: raising is only done by focusing it.

### Policies

* `"lower"` (default): above.
* `"minimize"`: when a window of the same workspace takes the focus the fullscreen window is
  minimized, with a note on the minimized record; restoring it (switcher, taskbar, bind,
  `cycle-window`) puts it fullscreen again, and it covers (cover stamp). While minimized it is
  not fullscreen for the clients/IPC (the existing minimize machinery unfullscreens).
* `"keep"`: the old behaviour; it covers as long as it is fullscreen.

A per-window rule (`[[window_rule]] fullscreen_unfocus`) was not added: the window rules are the
effects engine's (look fields folded and re-evaluated for painting); a behaviour field does not
fit it cheaply.

### Fullscreen and maximized

A window can be both: maximized when it went fullscreen, or asked to be maximized while it is
(games ask for the two in either order). Fullscreen comes first. The window has its whole output
for as long as it is fullscreen, covering or not: it is left out when the maximized windows are
fitted to a new work area (the bar's strip changes when a maximized window goes fullscreen, for
the reactive bar floats again), a maximize or unmaximize request only changes the state it is
told, and when it leaves fullscreen it fills the work area as that is then, or returns to the
geometry it had before either. An X11 window that is fullscreen or maximized in `_NET_WM_STATE`
before it is mapped opens that way (EWMH; SDL and Wine start a fullscreen game so).

### Other consumers

* Pointer constraints: see the final notes; the lock is released when the pointer focus leaves
  the game's surface (uncovered: the pointer is over what is drawn there) and activates again on
  covering through `refresh_pointer_focus`.
* VRR/HDR `auto` follow covering. Direct scanout needs the covering element list; uncovering adds
  elements, covering again drops them; `reset_buffers` is called on every change of the cache.
* Screenshots/captures use the same element builders, so they show what is on screen in both
  states.
* The switcher holds the seat during a session; the focus change is applied when it ends, which
  is when the window uncovers/covers. The card keeps drawing over a covering window as before.
