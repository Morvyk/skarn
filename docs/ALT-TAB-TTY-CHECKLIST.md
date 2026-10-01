# Alt+Tab TTY checklist

What only a real session on the real machine can show: KMS and its planes, the monitor, a real keyboard
and real applications. Everything else is checked automatically, by `cargo test` (the key filter, the
dialog's state machine, the grid, and whole-compositor tests in `src/switcher/seat_tests.rs`), by
`skarn --ui-preview` under the validation layer, and by the headless end-to-end suite
(`e2e/tests/switcher.rs`, ALT-1 to ALT-5). The user's guide is [SWITCHER.md](SWITCHER.md).

Run from a TTY, not nested in another session, with at least three windows open (a terminal, a browser,
a video player) on workspace 1, one of them minimized, and `RUST_LOG=skarn=debug,skarn::damage=debug`
for the rows that look at frames. A row passes when everything in its "Expected" column holds.

| # | Check | How | Expected |
|---|-------|-----|----------|
| A1 | Quick tap | focus window A, then B, then tap `Alt+Tab` | the focus goes to A, the window used before; no card, nothing flashes; tap again and it flips back to B |
| A2 | The card | hold `Alt`, press `Tab` once and wait | after about 150 ms a card in the middle of the focused output, a scrim over every output; the second most recent window has the ring |
| A3 | Moving | with the card up: `Tab`, `Shift+Tab`, arrows, `Home`, `End`; hold `Tab` | the ring follows; wraps around at both ends; holding `Tab` walks at the keyboard's repeat rate |
| A4 | Confirm | let go of `Alt` | the selected window is raised and focused; the card and the scrim are gone at once; nothing stuck in the keyboard (type into the window) |
| A5 | Backward | hold `Alt`, `Shift+Tab` | starts on the oldest window and goes back; letting go of `Shift` alone does not close the card |
| A6 | Cancel | hold `Alt`, `Tab`, `Esc`, let go of `Alt` | the card closes at `Esc`; the focus is where it was; no window changed |
| A7 | Pointer | with the card up, move onto a tile, then click another | hovering selects; the click selects and confirms |
| A8 | Live pictures | play a video in a window, open the card | its tile keeps playing (about 20 fps); the others are still; the pictures keep each window's shape |
| A9 | Minimized | select the minimized window, confirm | it is restored and focused; its tile showed its last content before |
| A10 | Scale | on the 1.5 output (and 2 if there is one) | the card is crisp: the text, rings and pictures sit on whole pixels, the picture slots have no seams |
| A11 | Fullscreen | play a video fullscreen (direct scanout: `skarn::damage` says `frame="scanout"`), hold `Alt+Tab` | the card appears over the video; while it is up the log says `frame="primary"` and the video goes on; on `Esc` it says `scanout` again within a frame or two; a quick tap logs no `primary` frame (a frame for the pointer's plane at most) |
| A12 | Fullscreen HDR / VRR | repeat A11 on the HDR output (`hdr = "on"`) with an HDR video, and with VRR on | the card's colours are right (not washed out, not clipped), the video's HDR is unchanged when the card is gone; VRR does not flicker the refresh rate on a tap |
| A13 | Pointer lock | in a game or a pointer-locking client, hold `Alt+Tab` and move the mouse | the pointer moves over the card (it is not locked); after `Esc` the lock is back at once, without a motion |
| A14 | Workspaces | `scope = "all"` with windows on workspaces 1 and 2; select one on 2 | its workspace is shown on the focused output and the window focused |
| A15 | Another chord | `forward = "Super+Tab"`, `backward = "Super+Shift+Tab"`, save the file; hold `Super` and `Tab` | the new chords work at once (reload); letting go of Super confirms; `Alt+Tab` no longer opens the card |
| A16 | Your own bind | add `"Alt+Tab" = { spawn = "foot" }` to `[binds]` and save | `Alt+Tab` runs it, no card; `skarn --check-config` notes it |
| A17 | Dialogs | open the screencast picker (a portal request), press `Alt+Tab` | nothing happens to the picker; no switcher opens |
| A18 | A window that closes | open the card, ask the selected window to close from another session (`skarn msg close-window`) | the selection moves to the next tile; the card stays |
| A19 | Many windows | open 40 or more windows (`foot` in a loop) | tiles shrink; with 60 or more at a small output the grid scrolls and the ring stays in view; no stutter |
| A20 | The shell's own bind | with the Quickshell port or a client that registers `Alt+Tab` through `register-bind` | the client's bind wins; the switcher's chord is not refused to it |
| A21 | A game, Alt+Tab away | run a real fullscreen game (`RUST_LOG=skarn::damage=debug,skarn::backend=debug`; VRR `auto` on the output), `Alt+Tab` to a terminal | the terminal is in front of the game with the bar and the wallpaper around it; the log says `the covering window changed` with no window, then `frame="primary"` (no `scanout`); VRR goes off (`vrr` lines); the game keeps rendering (its frame counter, audio) and `skarn msg windows` still lists it as fullscreen; the game's mouse lock is released |
| A22 | And back | `Alt+Tab` to the game again | it covers the output at once: the bar is gone, the log says `the covering window changed` with the game, `frame="scanout"` comes back within a frame or two, VRR is on again, the game's mouse lock is back without moving the mouse |
| A23 | Taskbar and click | with the game behind the terminal, click its entry in the panel's task list; repeat with a click on the game's visible part | both put it in front and covering again |
| A24 | Other monitor | with a second output, click a window on it while the game is covering | the game keeps covering its monitor, scanout and VRR unchanged |
| A25 | minimize / keep | set `[general] fullscreen_unfocus = "minimize"` and save; `Alt+Tab` away from the game and back | the game is minimized while away (it leaves the task list as minimized) and is fullscreen and covering when you come back; `"keep"` puts the old behaviour back: a window opened over the game stays hidden |
