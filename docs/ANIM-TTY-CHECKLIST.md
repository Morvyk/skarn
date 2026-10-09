# Animations: what only a real display shows

The headless suite (`e2e/tests/animations.rs`) proves the frames, the pacing and the idle state.
These need KMS and eyes. Run from a TTY with `[animations] enabled = true`.

## Feel

- [ ] 240 Hz: open, close, workspace slide and maximize look smooth, with no steps (frame
      times follow the target time; `RUST_LOG=skarn::frames=debug` shows the frame rate).
- [ ] VRR (`vrr = "on"`): a slide on a VRR output is smooth and the refresh settles back to idle
      afterwards.
- [ ] 60 Hz output next to a 240 Hz one: both outputs end their animation together; the last
      frame on each is the settled one (nothing stays half-faded).
- [ ] `speed = 2`, `speed = 0.5`, `curve = "spring"` behave as described.

## Fullscreen and direct scanout

- [ ] A fullscreen game on a plane: `RUST_LOG=skarn::frames=debug` says it is scanned out. Open
      another window on another output or a dialog: the game stays scanned out.
- [ ] A fullscreen window opening fades only, is composited during the fade, and is scanned out
      again right after (the log line "the fullscreen window is scanned out").
- [ ] Toggling fullscreen on a window: it grows over the desktop (bar visible meanwhile), then
      covers; leaving fullscreen shrinks back; no black flash.
- [ ] Closing a fullscreen window fades it over the desktop.
- [ ] The pointer stays on the cursor plane through all of it.

## HDR

- [ ] On an HDR output (`hdr = "on"`) open/close/slide an SDR window and an HDR (PQ/scRGB) one:
      no colour shift during the animation, nothing different in the settled frame.
- [ ] Fractional scale 1.5: no seams between titlebar and client, no blurry edge at the end of
      the animation (the settled frame is the normal one).

## Panel and panel-less minimize

- [ ] With the panel on: minimizing flies to the window's task button, restoring flies back from
      it; with several windows of one app it goes to that app's button.
- [ ] With the panel off, or an app without a button: the window goes to the bottom edge's middle.
- [ ] A panel auto-hide (`pkg/PANELREACT`) hides the bar: the fallback target is used when the
      button is not laid out.

## Robustness

- [ ] Switch workspaces as fast as the keys repeat: no leftover ghosts, ends exactly on the last
      workspace.
- [ ] Unplug and replug a monitor during a slide.
- [ ] A slow client (resize a heavy browser window with maximize): the frame arrives, the old
      picture is stretched, the new one replaces it within a quarter of a second.
- [ ] Screencast while animating: no crash (it shows the final layout meanwhile).
- [ ] `damage-stats` / idle: after the last animation no render happens (CPU/GPU at idle).
