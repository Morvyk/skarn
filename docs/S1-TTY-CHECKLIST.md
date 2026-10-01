# S1 TTY checklist

What only a real session on the real machine can show: KMS, the monitor itself, real input
devices and real applications. Everything else is checked automatically, by `cargo test`, by
`skarn --test-renderer` and `skarn --ui-preview` under the validation layer, and by the headless
end-to-end suite (`make e2e`, [e2e/README.md](../e2e/README.md)); S1 is done when those pass and
every row below holds.

This list is the S1 contract's §3.2 (`docs/design/shell/00-contract.md`); where the two differ,
the contract is right and this file is out of date.

## Setup

Run from a TTY, not nested in another session, with the Quickshell port started by Skarn
(`[general] startup = ["qs -c skarn"]`) and the config snippet of the port's `README.md` merged
into `~/.config/skarn/config.toml`; check the merged file first with
`skarn --check-config ~/.config/skarn/config.toml`. DP-1 is the 3840×2160 monitor at scale 1.5
with `hdr = "on"`.

A row passes when everything in its "Expected" column holds. For a failing row, note what was
seen, with `RUST_LOG=skarn=debug` output where it helps. Parts marked "if installed" or "if
available" may be left out when the tool or the second monitor is missing.

## Checks

| # | Check | How | Expected |
|---|-------|-----|----------|
| T1 | KMS unchanged after the backend split | normal session; a fullscreen game or mpv; `RUST_LOG=skarn=debug` | zero-copy for the fullscreen window (`element presentation changed … zero_copy`); VT switch and back; unplug and replug a monitor; HDR on/off and VRR as before |
| T2 | Bar | start Skarn | one bar along the bottom of DP-1, full width, crisp at 1.5, no gaps; maximized windows end at its top edge |
| T3 | Popups | calendar, notifications, mixer, a tray menu, a task's right-click menu | open upward, centred on their button, kept on screen; a click outside closes; the button again closes; Esc closes; opening from a keybind works |
| T4 | Menus near the bottom | right-click in Dolphin near the bottom edge | the menu is not under the bar |
| T5 | Task previews | hover each task, a minimized window and one on another workspace included | live previews, right colours with `hdr = "on"`; no "Sharing your screen" pill; per-app volume sliders for Firefox/Helium; MPRIS controls for a player (only in the preview) |
| T6 | Icons in the bar | a Proton/Wine game (XWayland), Helium, an app without a desktop file | the game's own icon; the others as on Hyprland |
| T7 | Workspaces | `Super+1…0`, `Super+Shift+1…0`, `Super+S`, `Super+Shift+S`, the wheel on the pills; an app asking for attention | pills follow; windows keep their positions per workspace; `Super+Shift+<digit>` moves the window and follows it; the urgent app's pill and task turn red |
| T8 | Screenshot | Print, select, annotate (pen colours, arrow, rectangle, ellipse, text "åäö test"), Enter; Print, Ctrl+C; Print, select text, Ctrl+T; Print twice | Enter and Ctrl+C both save to `/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png` and copy (pasting into a chat app works); Ctrl+T copies the text and saves the image; a notification each time, "Show in Folder" opens Dolphin; Print Print saves nothing; the frozen frame lines up; no flicker |
| T9 | Screenshot on HDR | an HDR video or game on DP-1 in HDR mode | highlights roll off to white instead of blowing out; paper white stays white (T27 checks the numbers) |
| T10 | Clipboard | copy in Helium, Dolphin, kitty, an X11 app, and a screenshot; `Super+C`; close the source app and paste | history complete, images included; the picker opens at the pointer; content survives the source closing; `wl-paste --list-types` after a screenshot shows `image/png`; `xclip -selection clipboard -t image/png -o` in an X11 terminal gets it |
| T11 | Lock | `Super+L`; wrong then right password; 5 min idle; 10 min idle; a key; a fullscreen video for 5 min | lock screen on DP-1; unlock works; auto-lock at 5 min; screen off at 10 min and back on at the key; no lock while the video plays |
| T12 | Lock safety | while locked: `Ctrl+Alt+F2` and back; `pkill -9 qs` | still locked; after the kill the screen stays locked on `[lock] color`; `qs -c skarn` started from another TTY locks again and unlocks |
| T13 | Media keys | volume up/down held, mute, play/pause/next/previous, also while locked | volume repeats while held; all work while locked |
| T14 | Notifications and state | `notify-send hi`; right-click the bell (DND); restart Skarn | toast bottom-right above the bar, not over a fullscreen game; DND and wallpaper kept from the Hyprland config |
| T15 | Polkit | `pkexec true` | the dialog on the focused monitor; authentication works |
| T16 | Performance | the bar idle at 240 Hz; hover previews while a game runs | Skarn idle when nothing changes; no frame drops from previews |
| T17 | Portal | share a window of another workspace in Helium | the picker lists it; the stream works |
| T18 | Multi-monitor (if available) | a second monitor | a bar per monitor; overlays on the focused monitor; `Super+<digit>` for a workspace shown on the other monitor swaps the two monitors' workspaces (`on_other_output = "swap"`); focusing a window of a hidden workspace shows that workspace on the focused monitor |
| T19 | IPC CLI | `skarn msg --json event-stream \| head`; `skarn msg windows`; `skarn msg focus-workspace 3` | the snapshot, then events as windows change; window ids are the identifiers `grim -T` accepts (if grim is installed) |
| T20 | Synthetic input | `skarn msg type 'naïve 😀'`, `skarn msg key ctrl+shift+t` into kitty; `wtype 'héllo €'` and `wlrctl pointer click` if installed; the same while the screencast picker and while the lock screen is up; kill `wtype` in the middle of a key | typed exactly into kitty; nothing reaches the picker or the lock screen; no key stays stuck |
| T21 | Runtime output changes | `skarn msg configure-output output=DP-1 scale=1.25`; then save `config.toml` | the scale changes; the reload restores 1.5 |
| T22 | IPC security | a Flatpak shell with `--filesystem=xdg-run/skarn` connecting to the socket | refused, one log line with its app id; `[ipc] allow = ["read"]` makes `skarn msg close-window` answer `permission-denied` |
| T23 | Runtime binds | `skarn msg bind Alt+Tab` in a terminal, press Alt+Tab | one line per press; the focused client does not see the chord |
| T24 | Icons everywhere | Firefox (Flatpak), a Chromium PWA, a Proton game | right icons in the bar and in Skarn's titlebars |
| T25 | DPMS on NVIDIA | `skarn msg set-output-power off`; a key; `wlopm --off DP-1` if installed | DP-1 turns off; the key turns it on with HDR restored; a client waiting for frame callbacks keeps ticking about once a second while off |
| T25b | DPMS across a VT switch | `skarn msg set-output-power off` with `[idle] wake_on_key = false` in a scratch config (so the keys below do not wake it); `Ctrl+Alt+F2`, then back to Skarn's VT; `skarn msg set-output-power on` from an SSH session or a timer | DP-1 stays dark after returning to Skarn's VT (no console picture left on it) until it is turned on, then comes back with HDR restored |
| T26 | Workspaces in detail | a maximized window on workspace 2, switch away and back; a fullscreen mpv on workspace 3, go to 1; `Super+Shift+S` then `Super+S` over a fullscreen window | the window keeps its size; the bar shows on workspace 1; the scratchpad appears over the fullscreen window and hides again |
| T27 | White stays white | an HDR video beside an SDR window (kitty with a white background) on DP-1; the default `Shift+Print` (`{ screenshot = "focused-output" }`, A33); the same with `tone_mapping = "clip"` | the SDR window's pixels are identical in both PNGs and 255 where the terminal is white; HDR paper white is about 249; highlights 252–255 with the roll-off, 255 with clip |
| T28 | Screenshot, scanout, `hdr = "auto"` | a fullscreen mpv, Print, Esc; `hdr = "auto"` with an HDR video, Print, close the player, wait 5 s, Esc | zero-copy right after the editor closes; the output stays HDR while frozen and switches after `auto_hdr_timeout` once it closes |
| T29 | Screenshot over the IPC | `skarn msg screenshot focused-window -o - \| file -`; `[capture] clients = "portal"` and again; `skarn msg screenshot interactive` | a PNG; `capture-denied`; the editor captioned "Screenshot for skarn" |
| T30 | Two scales (if a second monitor is available) | a region across a 1.5 and a 1.0 monitor | saved at 1.5; DP-1's part matches a still of DP-1 |
| T31 | Pointer binds and focus follows mouse | `Super` + left drag on Dolphin's content, on kitty, on a Proton game (XWayland); `Super` + right drag near each corner; the same on a maximized window; then `[input] focus_follows_mouse = true`, move the pointer across two overlapping windows and over the bar | the window follows the pointer and the app sees no click; the nearest corner resizes; a maximized window is restored under the pointer when moved and not resized; with focus follows mouse the window under the pointer gets the keyboard (typing goes there) without coming to the front, the bar never takes it |
| T32 | Control centre | open it from the bar and with `qs -c skarn ipc call controlcentre toggle`; play in Spotify and Firefox; run a GPU load; the power button | clock ring fills with the seconds, `HH:MM` and `dd/MM/yyyy` in the hole and "26th September 2026"-style date beside it; weather for the configured place with its SVG background, high, low, humidity and hourly temperatures; the playing player's tab first, its cover blurred behind, shuffle, loop, seek work; CPU, RAM, GPU and VRAM dials move under load; the power grid fills DP-1, Esc closes, Lock locks, Log out ends Skarn after the second press, Suspend suspends |
| T33 | Launcher | `Super+Space`: the Favourites tab; add Dolphin to the favourites and restart `qs`; the categories; type "dol", Enter; type `1 + 5`, Enter, paste; `10 eur to sek`, Enter, paste; `wayland protocols`, Enter on the web row | Favourites first and kept after the restart; every XDG category with apps listed; Dolphin starts; `6` and the SEK amount are pasted; the browser opens a search |
| T34 | The other overlays and the mixer | `Super+W`, choose an image with the keyboard; restart Skarn; the mixer's Devices tab, switch a card profile; play audio in Firefox and Helium | the picker opens on the focused monitor and the wallpaper cross-fades, and is kept after the restart; the profile switches; each app has its own stream slider that moves its volume |
| T35 | Windows scRGB game | DOOM: The Dark Ages through Proton, launch option `PROTON_ENABLE_WAYLAND=1 DXVK_HDR=1 %command%`, on DP-1 with `hdr = "on"`; `RUST_LOG=skarn=debug`; the Proton log (`PROTON_LOG=1`) | no "windows_scrgb" warning in the Proton log; the HDR option in the game's menu is available and stays on; no "Display supports compatible HDR mode. Enabling..." repeating several times a second, no "Failed to create HDR swapchain"; Skarn logs `image description: ExtLinear/sRGB (min 0 max 80 ref 203 cd/m²)` once; highlights are bright (not clipped at paper white) and colours are not swapped; the game's window is composited (never `zero_copy`); `hdr = "auto"` switches DP-1 to HDR while it shows |
