# Reactive bar: what only a real display can confirm

The headless suite (`e2e/tests/panel_reactive.rs`) and the unit tests cover the state machine, the
work area, input and the pixels of a still frame. These need a real session (a TTY on the
DRM backend, a real mouse), with `[general] panel = true`:

1. **Smoothness of the flatten.** Maximize and restore a window (`Super+Up` or the titlebar button) with
   the default config: the bar's margin and rounding glide over 180 ms, the shadow and blur follow,
   no tearing, no frame where the card jumps. Try at the display's scale 1 and 1.5.
2. **The seam.** While gliding, the card may cover the window's last 8 rows (maximize) or leave 8 rows of
   wallpaper (restore). Confirm it looks acceptable and that nothing flickers once it settles.
3. **Autohide with a real mouse.** `visibility = "autohide"`: push the pointer into the bottom edge
   (and the bottom corners) with ordinary and fast motion; the bar must appear every time with the
   2 px zone, also on a multi-monitor edge where the pointer crosses between outputs.
4. **Hide delay.** Leave the bar: it goes after 400 ms, and returning inside the delay cancels it.
5. **Keyboard popups.** With the bar hidden, `Super+Space`, `Super+C`, `skarn msg panel-toggle ...`:
   the bar slides in under the popup and goes after it closes.
6. **Dodge.** `visibility = "dodge"`: drag a window over the bar region and off it; the bar hides and
   returns; windows on another workspace and minimized windows must not hide it.
7. **Games.** A game with a locked pointer near the bottom edge (or a confined one): the bar never
   appears. A fullscreen game: no bar, no flicker, direct scanout still reported
   (`skarn msg` outputs / the render log).
8. **Idle power.** With the bar hidden and static, the GPU/render log shows no frames and no
   wake-ups (`panel-stats` frames stand still); with VRR the refresh rate falls back as before.
9. **Lock screen and Alt+Tab.** Locking and unlocking with an autohiding bar leaves it hidden; the Alt+Tab
   switcher never reveals it.
10. **Hot reload.** Switch `visibility` between the three values in the config file while windows are
    maximized: the work area follows at once and no window stays short by the margin.
11. **Capture.** A screenshot or screencast taken while the bar slides shows the bar part way; a hidden
    bar is absent.
