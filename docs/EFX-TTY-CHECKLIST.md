# EFX TTY checklist

What only a real session on the real machine can show: the monitor itself, HDR on a real PQ
connector, VRR, the real stacking of real applications (kitty, Firefox, rofi, a Quickshell bar),
direct scanout and the cost of the blur on a real GPU. Everything else is checked automatically, by
`cargo test`, by `skarn --test-renderer` and `skarn --ui-preview` under the validation layer
(every `effects-*` scene at scales 1, 1.5 and 2 in SDR and PQ, against a CPU model of the blur) and
by the headless end-to-end suite (`make e2e`, [e2e/README.md](../e2e/README.md), scenarios EF-1 to
EF-17); the milestone (window, layer and panel rules for opacity and blur) is done when those pass
and every row below holds. It follows [S2-TTY-CHECKLIST.md](S2-TTY-CHECKLIST.md), and
[EFFECTS.md](EFFECTS.md) is the guide to what each row looks at.

This list is the EFX contract's §12.2 (`docs/design/effects/00-contract.md`); where the two differ,
the contract's §14 log and the code are right and this file is out of date. The scenario a row
repeats on the real machine is in brackets after its name (EF-n). A row marked **(real display)**
shows something the headless harness cannot (the picture on the monitor, the scanout path, VRR); a row
marked **(HDR)** needs your PQ output.

## Before you start

* **Setup.** Run from a TTY, not nested in another session, with `[general] panel = true` (rows E12,
  E13 and E15 need the native panel) and the config of the next section. DP-1 is the 3840x2160
  monitor at scale 1.5 with `hdr = "on"` (PQ, `sdr_white = 203`) and `vrr = "auto"`.
* **Check the config first**, from another TTY or before you start Skarn:
  `skarn --check-config ~/.config/skarn/config.toml`. It should print your rules, one line each
  (`window_rule 1 (line 40): app_id=^(?:kitty)$ -> ...`), and its notes should be about things you
  mean.
* **Save your work.** Rows E2, E13 and E17 switch the HDR mode, lock the session or go fullscreen.
  Close or save what you care about first.
* **Heavy rows** are marked **HEAVY**: a full-screen blur under a video or a window dragged over
  a full-screen backdrop. They are a fraction of a millisecond of GPU time on the RTX 5090 by design;
  the row says what to watch if they are not.
* **Needs.** A row marked *(needs: ...)* uses something the automatic suite cannot have: a
  video file, an HDR video, an application that asks for blur, your real password at the lock
  screen (typed only there, never on a command line), OBS or a browser screen share. Leave such a
  part out when you lack it and say so in the notes.
* A row passes when everything in its "Expected" column holds. For a failing row, note what was
  seen, with the evidence of "Capturing evidence" below.

## The config for these rows

Merge this into your file (rule numbers in `skarn msg windows` follow the file order; where a row
says to change a value, change it here, save, and wait for the reload). The panel colours are
translucent so that the blur can be seen under them.

```toml
[blur]
size = 12.0

[[window_rule]]                       # rule 1: E1, E5, E8, E9 (kitty)
app_id = "kitty"
opacity = 0.9
opacity_inactive = 0.75
blur = true
blur_size = 18.0

[[window_rule]]                       # rule 2: E1 (a window with popup menus)
app_id = "org\\.kde\\.dolphin"
opacity = 0.85

[[layer_rule]]                        # rule 1: E10
namespace = "rofi"
blur = true
blur_size = 20.0
opacity = 0.95

[decorations]                         # E12: translucent, or the blur is hidden under it
panel_background = "#202326b8"
panel_popup_background = "#202326c0"

[panel.effects.bar]                   # E12
blur = true
blur_size = 30.0
[panel.effects.popups]
blur = true
[panel.effects.menus]
blur = true
[panel.effects.toast]
blur = true
```

And two keys for E15:

```toml
[binds]
"Super+Shift+O" = { set-window-opacity = 0.6 }
"Super+Shift+B" = { set-window-blur = "toggle" }
```

For a Quickshell bar (E10), add a `[[layer_rule]]` with `namespace = "quickshell.*"`, `blur = "client"`
after reading its namespace from `skarn msg layers`.

## Capturing evidence

Start Skarn from the TTY with the effects and damage logs on, and keep the log:

```sh
RUST_LOG=info,skarn=debug,skarn::effects=debug,skarn::damage=debug skarn 2> ~/efx-session.log
```

From a terminal inside it (or another TTY with the same `SKARN_SOCKET`; see `docs/IPC.md`):

```sh
tail -f ~/.local/state/skarn/skarn.log | grep -E 'blur jobs|damage_px|without blur|opaque over'
```

* A **`blur jobs`** line (`skarn::effects`, at most one every 100 ms) means a blur job ran:
  `output=DP-1 backdrops=2 jobs=1 px=... reason=beneath cpu_us=... gpu_ms=...`. `reason` is `new`,
  `key` (the backdrop moved, was resized, its plan or the output's colour state changed) or `beneath`
  (something behind it changed). No such line while you do something means no job.
* A **`frame`** line of `skarn::damage` has `damage_px` (what was painted), `backdrop_px` (the part of
  it that is blurred backdrops) and `blur_px`. Typing should show small `damage_px` and no
  `backdrop_px`.
* Start Skarn with **`SKARN_EFFECTS_TIMING=1`** in front to get `gpu_ms` in the `blur jobs` line (the
  GPU time of the blur chain; the composite is part of the frame and is not timed). Rows that name a
  GPU time say so.
* `skarn msg windows` (the window's `Effects: opacity ..., blur ..., window rules N`), `skarn msg
  --json layers | jq '.layers[] | {namespace, layer, effects}'`, `skarn msg config blur`,
  `skarn msg event-stream windows` (a `window-changed` with `"effects"` in `changed`).
* The compositor's `effects-state` counters belong to the headless test socket and do not exist in a
  real session: the log lines above are the evidence.
* A warning `a surface is drawn without blur: ...` or `a backdrop could not be blurred: ...` is a
  finding for every row.

## Checks

| # | Check | How | Expected |
|---|-------|-----|----------|
| E0 | The config reads (EF-3) | `skarn --check-config ~/.config/skarn/config.toml` with the config above | exits 0; prints `blur:`, `window_rules: 2` with their two lines, `layer_rules: 1`, `panel effects: popups(blur=on) menus(blur=on) bar(blur=on blur_size=30) toast(blur=on)` and no `note:` lines (the bar's `blur_xray` default is built in and is not printed) |
| E1 | Opacity rule (EF-1, EF-2) *(real display)* | two kittys over a bright window and the wallpaper; click between them; `skarn msg windows`; open Dolphin and right-click a file | the focused kitty is 0.9, the other 0.75 (`Effects: opacity 0.9` and `0.75`); kitty's own background transparency multiplies (a `background_opacity 0.8` shows 0.72); the titlebar and border keep their colours; Dolphin's context menu is **opaque** while Dolphin is 0.85 |
| E2 | Blur rule in HDR (EF-5, EF-17) **(HDR)** *(real display)* *(needs: an HDR video file, optional)* | kitty blur at `blur_size = 18` over a bright window's edge and over a dark wallpaper; toggle HDR with `Super+H` and back; if you have one, play an HDR video so that a corner of it is under the kitty | smooth blur; no black or bright halo at the window's edges or the screen's; colours plausible in PQ; the brightness of the blurred area is the same with `hdr = "off"` and on (SDR white 203); an HDR video corner under it does not flash black. (`Super+H` changes the display mode: the screen blanks for a moment) |
| E3 | Look (EF-5) *(real display)* | vary `[blur] brightness` (1.0, 0.5), `contrast` (1.0, 1.5), `vibrancy` (0, 1), `noise` (0, 0.1) one at a time and save | each visibly does what it says; the default is a slightly darkened glass; the grain does not shimmer while the window or the content behind it moves |
| E4 | Idle (EF-9) *(real display)* | a blurred kitty on a static desktop for a minute: `top -p $(pgrep -x skarn)` and the log | Skarn near 0 % CPU, no `frame` line, no `blur jobs` line; the clock's minute tick is the only thing that may appear |
| E5 | Typing (EF-10) | type in the blurred kitty (hold a key); watch the log | `damage_px` is the typed text's rectangles; `backdrop_px` stays 0; no `blur jobs` line |
| E6 | Video behind (EF-10) **HEAVY** *(needs: a video file and mpv)* | mpv windowed behind a large blurred kitty, and half behind the blurred bar (E12's config); `SKARN_EFFECTS_TIMING=1` | the blur follows the video smoothly at its frame rate; `blur jobs` lines with `reason=beneath` (one per video frame, rate-limited to 10 lines a second, the rest counted in `skipped_lines`); `backdrop_px` is about the video's rectangle plus twice the blur's reach (about 20 physical px a side at `size = 12`), clipped to the window; `gpu_ms` about 0.1 for a screen-sized job; the GPU stays low |
| E7 | The pointer (EF-10) | move the pointer over the blurred window and the blurred bar; hover the bar's buttons | no `blur jobs` line at all; hover repaints only the button; the pointer itself is the cursor plane and touches no frame |
| E8 | Dragging (EF-10) **HEAVY** *(real display)* | drag the blurred kitty across a bright and a dark window and over the screen edge; resize it; maximise it and drag another window under it | smooth at your refresh rate (VRR); no stutter, no artefact at the window's edges; `blur jobs` lines with `reason=key` while it moves (a move re-blurs once per frame) and `gpu_ms` small |
| E9 | Stacked and xray (EF-11, EF-12) **HEAVY** | two blurred kittys overlapping; then `blur_xray = true` in rule 1 and drag a bright window under them | stacked: the upper one shows the blurred lower one; xray: both show only the blurred wallpaper and do not react to the bright window, and dragging it makes no `blur jobs` line |
| E10 | Layer rules (EF-4) *(needs: rofi; a Quickshell bar optional)* | start rofi (`rofi -show drun`, however you bind it) and run `skarn msg layers` while it is open; if your Quickshell bar runs, read its namespace and add `[[layer_rule]] namespace = "quickshell.*" blur = "client"` | the namespace in the list is the one rule 1 matches (`effects.rules` of that layer is `[1]`; fix the rule if rofi's is not `rofi`); rofi is a blurred, slightly translucent card (its own theme must be translucent); a bar that asks for blur is blurred exactly where it asks, nothing where it does not |
| E11 | Client requests (EF-5, EF-6, EF-7) *(needs: an application that asks for blur: a KDE or Qt application with a translucent style, or any `ext-background-effect-v1` client)* | start it; then a rule `app_id = "..." blur = false`; then `[blur] client_requests = false`; then `blur = true` for it | blurred in its requested region only; denied by the rule; nothing once the switch is off; `blur = true` overrides its region with the whole window; `skarn msg windows` says `blur client`, then `off` |
| E12 | The panel (EF-14) *(real display)* | `panel = true`, the config above; open the launcher (`Super+Space`), the calendar, the control centre, a tray menu, a toast (`notify-send hi`); then set `[panel.effects.menus] blur = false` and `[panel.effects.tooltip] blur = true`; move windows under the bar | the bar blurs the wallpaper and does not react to windows moving (xray); popups blur what is under them; each kind is addressable separately (the menus lose their blur, the tooltips gain it); card shadows show only outside the cards; popup animations stay smooth; nothing blurs behind the lock |
| E13 | Lock (EF-8) *(needs: your real password; OBS or a screen share)* | with blur on everything, start a screencast of DP-1, then `Super+L`; unlock | the lock screen is what it was: no window, no blur of the session; the recording shows only the lock colour while locked; unlocking brings the blurred windows back correctly (no stale blur: a `blur jobs` line with `reason=new` or `key`) |
| E14 | Reload (EF-3) | edit `[blur] size`, a rule's `opacity`, add a rule, then break one (`opacty = 0.9`), then fix it | applied at once; only the blurred windows repaint (a `frame` line, `backdrop_px` equal to their shapes); the typo is refused with its line and column in the log and by `skarn --check-config`, and the old rules stay in effect |
| E15 | IPC (EF-13) | `skarn msg set-window-opacity 0.6`, `skarn msg set-window-blur toggle`, `skarn msg windows`; the binds `Super+Shift+O` and `Super+Shift+B`; reload the config; `skarn msg set-window-opacity reset` | applies to the focused window; survives the reload; `reset` returns to the rules; `Effects: ... blur ipc` after `on`; the list shows the effective values and the matching rule numbers; `skarn msg event-stream windows` prints `window-changed` with `effects` |
| E16 | Captures (EF-15) | `Shift+Print` (focused output) and `Alt+Print` (focused window), with a blurred translucent kitty on screen, then look at the two files | the output screenshot has the blur and the opacity as on screen (it is rendered in SDR, so a dark translucent window can differ a little from your HDR display: `docs/EFFECTS.md`, "Captures and screenshots"); the window screenshot is the client's raw pixels: no rule opacity, no blur |
| E17 | Fullscreen and VRR (EF-2) **(real display)** *(needs: mpv or a game)* | mpv or a game fullscreen with `vrr = "auto"` and a blurred window on another workspace; a window rule `fullscreen = true opacity_fullscreen = 0.8` in a scratch copy for the last step | no `blur jobs` line while fullscreen; zero-copy scanout as before (`element presentation changed ... zero_copy` at `RUST_LOG=skarn=debug`); VRR unchanged; with `opacity_fullscreen` set, the window blends with black and is composited (no zero-copy): remove the rule again |
| E18 | Multi-monitor (if available) | a blurred window spanning or moved between monitors | each output blurs its own picture; nothing tears or stalls |

## Reporting

Note the row, what you did and what you saw, with the log lines around it. A row that only fails
because the tool or account it needs is missing is "not run", not "failed". If a blur is missing,
start with [EFFECTS.md](EFFECTS.md)'s "The blur is not visible" list: it is usually a surface that is
opaque, a panel colour that covers the blur, or a rule that did not match (`skarn msg windows` says
which rules did).
