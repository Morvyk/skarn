# S2 TTY checklist

What only a real session on the real machine can show: KMS, the monitor, PipeWire devices, NVML,
real PAM and polkit, sleep and real applications with tray icons. Everything else is checked
automatically, by `cargo test`, by `skarn --test-renderer` and `skarn --ui-preview` under the
validation layer, and by the headless end-to-end suite (`make e2e`, [e2e/README.md](../e2e/README.md),
scenarios PN-0 to PN-55 and K-1 to K-7); S2 is done when those pass and every row below holds. It
follows [S1-TTY-CHECKLIST.md](S1-TTY-CHECKLIST.md), and [PANEL.md](PANEL.md) describes what each row
looks at.

This list is the S2 contract's §3.2 (`docs/design/panel/00-contract.md`); where the two differ, the
contract is right and this file is out of date. The scenario a row repeats on the real machine is in
brackets after its name (PN-n).

## Before you start

* **Setup.** Run from a TTY, not nested in another session, with `[general] panel = true`,
  `[panel.wallpaper] folder = "/mnt/HDD/Pictures/Wallpapers"`, the rofi `Super+Space` bind removed
  from `[binds]`, and **`qs -c skarn` not in `startup`**. Run `sudo make install` first (it installs
  the helpers and `/etc/pam.d/skarn-lock`); row P24 also checks what a source tree does before that.
  Check the config first with `skarn --check-config ~/.config/skarn/config.toml`: it should print
  where both helpers and the PAM file are, and its notes should be about things you mean.
* DP-1 is the 3840x2160 monitor at scale 1.5 with `hdr = "on"`.
* **Save your work.** Rows marked **DESTRUCTIVE** end the session, suspend the machine or stop
  programs. Close or save everything you care about in other programs first.
* **Needs.** A row marked *(needs: ...)* uses something the automatic suite cannot have: the real
  password of your account (typed only at the lock screen and the polkit dialog, never on a command
  line), audio playing, an application with a tray icon, a notification sender, your wallpaper
  folder, the clipboard of real applications, the machine's power capabilities. Leave such a part out
  when you lack it and say so in the notes.
* A row passes when everything in its "Expected" column holds. For a failing row, note what was seen,
  with `RUST_LOG=skarn=debug` output and the helpers' logs
  (`~/.local/state/skarn/panel-helper.*.log`, `journalctl --user -t skarn-panel-helper`) where they help.

## Checks

| # | Check | How | Expected |
|---|-------|-----|----------|
| P1 | The bar (PN-1) | start Skarn | one floating bar (rounded, 12 physical px from the sides and bottom at 1.5; `floating = false` is the full-width docked one) along the bottom of DP-1, 69 physical px tall, crisp JetBrains Mono Nerd Font, Breeze Dark; order: launcher, pills, divider, apps ... tray, divider, bell, volume, control centre, clock at the far right; maximised windows stop above it |
| P2 | Fullscreen (PN-5, PN-16) | mpv fullscreen; `RUST_LOG=skarn=debug`; from another TTY or a notification sender: `notify-send during-video` | no bar; zero-copy for the video as in S1 T1; no toast over it (it is in the history afterwards) |
| P3 | Idle cost (PN-43) | the desktop idle at 240 Hz for a minute; `top -p $(pgrep -d, -x skarn),$(pgrep -d, skarn-panel)` | Skarn and the helpers near 0 % CPU; the clock changes at the minute |
| P4 | Launcher (PN-9 to PN-11) *(needs: Firefox or another browser, `qalc` optional)* | `Super+Space`; favourites (add Dolphin, restart Skarn); categories; `dol` Enter; `1 + 5` Enter, paste; `10 eur to sek` Enter, paste; `wayland protocols` on the web row; right-click an app; with a Firefox context menu open, click the launcher button, then again with `Super+Space` | opens **above its button**, not centred; Favourites first and kept; every XDG category; Dolphin starts focused; `6` and the SEK amount pasted; the browser searches; the menu offers Favourites and the app's desktop actions; the Firefox menu closes and typing reaches the launcher's field both times |
| P5 | Tasks (PN-12, PN-19, PN-20) *(needs: audio playing in Firefox, a player with MPRIS)* | hover Firefox playing audio, a minimised window, one on another workspace; right-click; middle click | live previews with HDR-correct colours; the volume slider and mute change only Firefox (a pipewire-pulse client); MPRIS back, play/pause, forward; the menu shows the desktop actions and Close; middle click closes |
| P6 | Workspaces (PN-12b) | the pills; `Super+1...9`; the wheel over the pills | pills beside the launcher follow |
| P7 | Clock (PN-7) | hover; click; next and previous month; wheel | an `HH:MM:SS` tooltip ticking; a calendar popup with a large `HH:MM:SS` that ticks, the full date, "Day N of 365/366" with the year's percentage and bar, and a month grid with accent ISO week numbers (27 September 2026 is in week 39), Monday first; the title returns to today |
| P8 | Mixer *(needs: audio, Firefox and Helium playing)* | the button's wheel and middle click; the Mixer tab with Firefox and Helium playing; the Devices tab: switch a card's profile, set one Off | master and per-app sliders move the real volumes, each with its output's name; Off hides that card's devices from the Mixer tab and switching back restores them |
| P9 | Tray (PN-13) *(needs: tray applications such as `arch-update --tray`, Steam, Discord, nm-applet)* | left click each icon, right click, hover | left click activates (the window comes forward); right click shows the D-Bus menu with submenus and checkmarks; tooltips |
| P10 | Notifications (PN-14 to PN-18) *(needs: `notify-send`, a fullscreen game or video)* | `notify-send hi`; one with two actions; one with a single unlabelled default action; a critical one (`notify-send -u critical`); Do Not Disturb (right-click the bell); a fullscreen game | toasts bottom right above the bar with a shrinking line, gone after the reading time, paused while hovered; actions work, the single unlabelled one by clicking anywhere; ages `1s` ... `1m` ... `1h` in the history, each with the app's window icon; DND silences all but critical; none over the game |
| P11 | Control centre (PN-21) *(needs: Spotify and Firefox playing, a GPU load, network for the weather)* | open it; play in both; run a GPU load | the ring filling with the seconds, `HH:MM` and `dd/MM/yyyy` in the hole, "27th September 2026" beside it; the weather for your place with its drawing, high, low, humidity, hourly; the playing player first with its blurred oversized cover, shuffle, loop, seek; CPU, RAM, GPU and VRAM dials (NVML on the RTX 5090) move |
| P12 | Power grid (PN-22) **DESTRUCTIVE** *(needs: the machine's power capabilities)* | the power button in the control centre; `Esc`; **only then**, with everything saved: Sleep; Log out twice | the grid fills DP-1; `Esc` closes it; Sleep locks, then suspends, and the machine wakes to the lock screen (**this suspends the machine**); Log out needs two presses and then **ends Skarn and your session** (**do this last**). Do not press Reboot or Shut down: they need two presses too and would restart or power off the machine; check only that pressing them once turns the tile red and does nothing else, then move away or wait three seconds |
| P13 | Clipboard (PN-23) *(needs: Helium, Dolphin, kitty, an X11 app, a screenshot, KeePassXC)* | copy in Helium, Dolphin (files), kitty, an X11 app, a screenshot; a KeePassXC password; `Super+C`; close the source app and paste; restart Skarn and `Super+C` again | text, images as images, files and folders with their icons; the KeePassXC entry absent; the manager at the pointer; content survives the source closing; the history survives the restart (it is on disk, unencrypted) |
| P14 | Lock (PN-25, PN-26, PN-32) *(needs: your real password)* | `Super+L`; three wrong passwords, then the right one; 5 min idle; 10 min idle; a key; a video for 6 min | real PAM; "Wrong password" each time and **no lockout after the typos**; auto-lock at 5 min, screens off at 10 and back on at the key, still locked; no lock while the video plays |
| P15 | Lock safety and sleep (PN-28, PN-33) **DESTRUCTIVE** *(needs: your real password, a machine that can sleep)* | while locked: `Ctrl+Alt+F2` and back; `pkill -9 skarn-auth` (from a terminal on another TTY); unlocked: `systemctl suspend`, wait two minutes, wake | still locked; unlocking works after skarn-auth restarts; the lock screen is presented before the machine sleeps (**it suspends the machine**) and shows at wake with the current time, not the time of the suspend |
| P16 | Locked captures (PN-51) *(needs: OBS or a browser screen share)* | a screencast of DP-1 running, then `Super+L`; after unlocking, stop it | the recording shows only the lock colour while locked, never the lock screen, clock or dots |
| P17 | Polkit (PN-29, PN-30) *(needs: your real password, `pkexec`)* | `pkexec true`; a wrong then the right password; Cancel; `pkexec true` while locked | the dialog on DP-1; retry works; Cancel ends `pkexec` with an error; while locked it waits until the unlock. Use a harmless command: nothing here should ever be `pkexec` of something that changes the system |
| P18 | Wallpaper (PN-24, PN-54) *(needs: your wallpaper folder, `swaybg`)* | `Super+W`, choose with the keyboard; restart Skarn; HDR on; start `swaybg -c '#ff0000'` (stop it afterwards) | the picker lists `/mnt/HDD/Pictures/Wallpapers` recursively, thumbnails arriving progressively; the cross-fade; kept after the restart; colours right in HDR; `swaybg` covers Skarn's wallpaper; the lock screen shows it blurred |
| P19 | Helper crash (PN-33) | `pkill -9 skarn-panel-hel` (`comm` is 15 characters) | the bar stays; the tray dims and comes back within about a second; the history kept; a new `notify-send` works |
| P20 | Names and activation (PN-39) *(needs: `gdbus`, `notify-send`)* | `startup = ["gdbus wait --session --timeout 30 org.freedesktop.Notifications && notify-send started"]`; `pgrep plasma_waitforname` | the toast appears at login; no `plasma_waitforname` runs |
| P21 | Coexistence (PN-38 to PN-42) *(needs: the Quickshell port)* | add `qs -c skarn` back to `startup`, restart | the native panel keeps notifications, tray and polkit; the port's bar is drawn over the native one; `--check-config` notes it. Remove it again |
| P22 | Reload (PN-34b) | change `[decorations] accent`, `[panel] height = 50`, `font_size = 14`; then `panel = false`, then `true` | restyled at once; the bar resizes and windows follow; off removes the bar and stops the helpers (`pgrep skarn-panel`), on brings them back |
| P23 | Titlebars | delete the explicit `[decorations]` colour lines from a scratch copy of the config | Breeze Dark titlebars and dialogs with the blue accent. Restore your file afterwards |
| P24 | Delivery | `cargo run --release` from the tree before `sudo make install` and `Super+L`; then `sudo make install` (or a `DESTDIR` staging) | the helpers beside `target/release/skarn`; before the install the lock works through the tree's `data/pam/skarn-lock` (`--check-config` names it); installed under `/usr/lib/skarn` with `/etc/pam.d/skarn-lock` |
| P25 | First start | with the port's state still in `~/.local/state/quickshell/by-shell/...` and none of Skarn's (move `~/.local/state/skarn/panel` aside first, and put it back) | the port's favourites, DND, wallpaper and weather place are there at the first start, once |
| P26 | Media keys | volume up/down held, mute, play/pause/next/previous, also while locked | volume repeats while held; all work while locked |
| P27 | Multi-monitor (if available) | a second monitor | a bar per monitor; popups on the clicked monitor, key-opened ones on the focused one; toasts on the focused one; the lock on both |

## Reporting

Note the row, what you did and what you saw, with the log lines around it. A row that only fails
because the tool or account it needs is missing is "not run", not "failed".
