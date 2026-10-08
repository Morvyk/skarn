# Frames TTY checklist (pointer rate, cursor plane, missed repaints)

What only the real machine can show: the pointer's update rate on the 3840x2160 @ 240 Hz HDR output, the
cursor plane on NVIDIA, and a client that stops updating after a click. Everything else is checked
automatically (`pacing.rs` unit tests, `e2e/tests/redraw.rs` RD-1..RD-7 on the headless backend, which has
no planes and no vblank). The design is in [ARCHITECTURE.md](ARCHITECTURE.md), "Frame pacing, the pointer and
presentation feedback".

## Before you start

Run Skarn from a TTY with the log on:

```sh
RUST_LOG=skarn=info,skarn::frames=debug,skarn::gpu=debug skarn 2> /tmp/skarn-frames.log
```

(`skarn::damage=debug` as well if you want the per-frame lines of the damage log.) Then, in a terminal inside
the session: `grep skarn::frames /tmp/skarn-frames.log`. A line appears once a second per output **while the
output draws**; none while the screen is idle.

## Checks

| # | Check | How | Expected |
|---|---|---|---|
| F1 | Pointer rate on the desktop | move the pointer in circles over the desktop for 5 s | lines with `flips/s` 235 to 241 of 240.0 Hz, `cursor-plane-only` close to `flips/s`, `primary frames/s` near 0, `pointer off the plane: none`, `motion events/s` the mouse's report rate (125 to 1000) |
| F2 | Pointer rate over an app | the same over a Wayland window (a terminal, a browser) | the same figures |
| F3 | Pointer rate over an XWayland window | the same over Steam or another X11 window, and over a Firefox page that sets its own cursor | the same: `pointer off the plane: none` (before the fix, `client-surface-not-converted`, `cursor_plane=false`) |
| F4 | The photo test | long-exposure photo of the pointer while it moves, next to Hyprland or KDE | about as many cursor images as the other compositor (the cursor position is updated once per refresh) |
| F5 | If F1 is below 235 | read the line | `late` > 0 or `flip interval max` far above 4.2 ms: the render is committed too late (`render cost` avg/max says by how much); `throttled vblanks` > 0 on a fixed-rate output: the display delivers early flips; `deferred` high: renders arrive while a flip is in flight. Send the lines |
| F6 | Cursor refused | `pointer off the plane:` is not `none` | the word says why (ARCHITECTURE.md lists them); `plane-refused` with `failed to test cursor plane` in the log at `info` is the driver |
| F7 | Click, no motion | in a browser and in Steam, click buttons, open menus, switch tabs, without moving the pointer afterwards | the screen follows the click at once every time (before the fix a client that waits for presentation feedback could stop after an empty frame) |
| F8 | VRR | `vrr = "on"` (or fullscreen with `auto`) and move the pointer | the same rate; no `display running faster than expected` warning |
| F9 | GPU time of the compositor | with a game windowed (not fullscreen) on the 4K HDR output, `grep skarn::gpu /tmp/skarn-frames.log` | `frames N p50 ... ms` once a second: p50 and p95 below 0.15 ms (a 4K FP16 composite is about 0.06 ms on an RTX 5090; [PERFORMANCE.md](PERFORMANCE.md)). `chains` (blur) only while something behind a blurred surface changes |
| F10 | Fullscreen game, scanout | the same game fullscreen, HDR output on, then off | no `skarn::gpu` lines at all while it is on a plane (the compositor draws nothing); `fullscreen window composited: none` in the `skarn::frames` lines. If it is composited, the word after it says why: `colour-conversion` (an SDR game on an HDR output, scRGB), `covered` (something in front: a panel surface, an overlay), `corner-or-opacity`, `planes-off` (`SKARN_DISABLE_DIRECT_SCANOUT`, or the display brightness is not 1.0), `plane-refused` (the buffer's format or modifier, or the plane: look for the DRM compositor's lines at `info`) |

Send the `skarn::frames` lines of F1 and F3 (a few seconds of each), the `skarn::gpu` lines of F9 and the
`skarn::frames` lines of F10 (HDR on and off), and, for F7, the app and what you clicked.
