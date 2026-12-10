# The native panel

Skarn can draw its own desktop panel: a bar along one edge of each output (the bottom by default)
with the launcher,
workspaces, open applications, system tray, notifications, volume, control centre and clock, and
around it the popups, the notification server, the lock screen, the polkit password dialog, the
clipboard history, the wallpaper and the wallpaper picker. It is the S2 milestone; the Quickshell
port ([README](GUIDE.md#a-desktop-shell-the-quickshell-port)) is what it replaces, and still
works beside it or instead of it.

It is **on by default**. `[general] panel = false` is exactly S1: no helper is started, no D-Bus
name is claimed, no space is reserved, no key is bound. Everything below applies with
`[general] panel = true`.

Skarn draws every pixel and holds all of the panel's state, on its own renderer, with its own
widget kit ([docs/UI-KIT.md](UI-KIT.md) describes the kit, the panel host and the surface bands).
Two small programs it starts itself do what should not happen inside a compositor: talk to D-Bus,
PipeWire and the network, decode images from other programs, and check passwords. They are described
under [The helpers](#the-helpers-and-their-sandbox).

Contents: [Requirements](#requirements-and-installing) · [Enabling it](#enabling-it) ·
[The bar](#the-bar) · [The parts](#the-parts) · [Actions and keys](#actions-and-default-keys) ·
[Configuration](#configuration) · [Colours](#colours) · [The helpers](#the-helpers-and-their-sandbox) ·
[Files](#files-the-panel-keeps) · [Security and privacy](#security-and-privacy) ·
[Test hooks](#the-ipc-the-test-socket-and-the-test-seams) ·
[Coexistence](#coexistence-with-other-programs) ·
[Moving from the Quickshell port](#moving-from-the-quickshell-port) ·
[Troubleshooting](#troubleshooting)

## Requirements and installing

* **A Nerd Font.** The panel's icons are Nerd Font glyphs and its font is `JetBrainsMono Nerd Font`
  by default (Arch: `ttf-jetbrains-mono-nerd`). Without one the icons show as boxes; a family that is
  not installed is not an error, the panel falls back to the monospace font and `skarn --check-config`
  says so.
* **PipeWire** (with WirePlumber for policy) for the volume and the mixer; `polkit` 126 or newer,
  whose socket-activated agent helper skarn-auth talks to (older polkits use the setuid helper, which
  is the fallback); `pam` 1.4 or newer (`pam_start_confdir`). Optional: `libqalculate` (`qalc`) for
  the launcher's calculator (a built-in engine answers without it), `xdg-utils` (`xdg-open`) for web
  searches and links, `curl` for the weather and the exchange rates, NVIDIA's NVML (in the driver) for
  the GPU dials, `xdg-terminal-exec` for applications that need a terminal, `upower` for the control
  centre's batteries.
* **The helpers**, `skarn-panel-helper` and `skarn-auth`, found like the portal: the path in
  `SKARN_PANEL_HELPER` / `SKARN_AUTH_HELPER`, else next to Skarn's own executable (`target/<profile>/`
  in a source tree: `cargo run` builds them, `cargo build --release` alone does not, use
  `--workspace`), else `$(LIBEXECDIR)/skarn`.
* **`make install`** puts both helpers under `$(LIBEXECDIR)/skarn/` and the lock screen's PAM service
  at `$(PAMDIR)/skarn-lock` (`/etc/pam.d/skarn-lock`; packages may set `PAMDIR=/usr/lib/pam.d`). The
  service is two lines, `auth required pam_unix.so` and `account required pam_unix.so`: the password is
  checked against the account and nothing else, and typing it wrong never locks the account (no
  faillock). It refuses to install a `skarn-auth` built with test seams. Both helpers are ordinary
  unprivileged programs: never setuid, no capabilities.
* **Without an install** the lock still works from a source tree: when `skarn-auth` itself runs from a
  cargo target directory (`<tree>/target/<profile>/skarn-auth` with `<tree>/Cargo.toml`) and no
  `/etc/pam.d/skarn-lock` or `/usr/lib/pam.d/skarn-lock` exists, it reads the tree's
  `data/pam/skarn-lock` and logs one line naming the file. An installed `skarn-auth` never falls
  back. `skarn --check-config` prints which PAM file will be used.

## Enabling it

```toml
[general]
panel = true
```

Then reload (`Super+Shift+R`) or restart. `panel` switches live in both directions: on starts both
helpers and builds the bar; off removes the bar (windows grow back), stops the helpers and drops the
panel's keys. If the session is locked with the panel's lock screen when it is switched off, the
switch waits for the unlock.

`skarn --check-config` checks the `[panel]` tables whether the panel is on or off, prints where it
found the helpers and the PAM file, and adds a note (never an error) for each thing it sees that will
run beside the panel: a `qs` or `quickshell`, another bar, another notification daemon, another polkit
agent, a clipboard history, an idle daemon or a wallpaper setter in `[general] startup`, a `[binds]`
entry over one of the panel's default keys, and a `[lock] recovery` (which only concerns lock screens
of your own).

The settings are the `[panel]` tables below; the colours are `[decorations]` keys. Most apply on
reload at once; `sandbox` and `polkit_agent` apply when the helpers next start.

## The bar

One bar on the **bottom** edge of every output (`[panel] outputs` limits which; `position` moves it
to another edge, see [The bar's edge](#the-bars-edge)), 46 logical pixels
tall (`height`, 32 to 96; 69 physical pixels at scale 1.5). By default it **floats**: a rounded card
(`radius`, 14) that keeps `margin` (8) logical pixels from the output's sides and bottom edge, with a
hairline `panel_border` rim and a soft shadow (`[shadows] panel`: `"drop"`, `"even"` or `"off"`, for
the bar, the popups, the menus and the toasts alike), the desktop showing around it. The rim is one physical
pixel wide at every scale below 2 (two at 2), the same on all four sides, and lies on the card, not
around it. `floating = false` is the
docked bar: one strip along the whole edge, a 1 px line along its top, no rounding and no shadow.
Maximised windows and new windows fit above it, and a fullscreen window covers it. Left to right:

1. the **launcher** button, then the **workspace pills** (`workspace_pills`), a divider and the
   **open applications**;
2. on the right, the **tray** and its divider (both absent without tray items), the **notification
   bell**, the **volume** button, the **control centre** button and the **clock** at the far right.

The bar has one strip and one exclusive zone: a layer-shell bar of your own anchored to the bottom is
drawn over the native one, and windows keep clear of both.

**The floating bar's geometry.** The zone (the strip) is the output's bottom `height + margin` rows,
full width: the card and the gap under it, so maximised and new windows end above the gap, as KDE's
floating panels do, and `work_area` in `skarn msg outputs` is the output less that strip. The card is
the strip less `margin` at both sides and at the bottom, and it is all that takes the pointer: a
click, a hover or the wheel in the gap goes to whatever is below it (a window's resize handle at the
screen's bottom edge, the wallpaper), and the panel's cursor shows only over the card. Popups,
tooltips and toasts keep off the whole strip: they sit 5 px above the card's top (the toasts 10 px
from the right edge), and a popup's side is kept 8 px from the output's edge as before. Sizes are
logical pixels and each corner of the card is rounded to whole physical pixels, so at 1.5 the 8 px
gap is 12 physical pixels and the card, its shadow and its blur share their edges. `radius` is cut
to half the height (a pill) and is the radius of the blur too: `[panel.effects.bar] blur = true`
blurs the card only, not the corners or the gap, and still blurs only the wallpaper and the layers
below the windows by default (`blur_xray`). With `margin = 0` the card touches the sides and bottom
and the zone is `height`. `margin` and `radius` do nothing with `floating = false`. A fullscreen
window that covers the output hides the bar and reserves no zone, floating or not. The bar, toasts and popups are part of
what screenshots and screencasts see; the lock screen never is.

### The bar's edge

`[panel] position` is the edge of the output the bar is along: `"bottom"` (the default), `"top"`,
`"left"` or `"right"`. It applies on reload; what is open closes as the bar moves. Everything said of
the bottom bar holds turned to the other edge:

* **The strip** is the rows (top, bottom) or the columns (left, right) along that edge, `height`
  thick (`height + margin` while the bar floats), from end to end. `height` is therefore the bar's
  *thickness*: the width of a bar along the left or the right. Windows lose that strip from that side
  (`work_area` in `skarn msg outputs`), and a floating bar keeps `margin` from the edge it is along
  and from the two at its ends. The docked bar's 1 px line is on the side that faces the windows.
* **Popups, menus and tooltips** open on the side away from the edge, 5 px from the bar: under a bar
  along the top, to the right of one along the left, to the left of one along the right, and they
  slide in from the bar. The launcher keeps the corner at its button (it grows down and to the right
  from a bar along the top or the left, down and to the left from one along the right) and its resize
  handles are on the two edges away from that corner.
* **Toasts** are in the corner at the bar's end (where the clock and the bell are), beside the bar:
  bottom right above a bar along the bottom, top right under one along the top (the newest nearest
  the bar, the older ones below it), bottom left right of one along the left (they slide in from the
  left there), bottom right left of one along the right. Toasts that show move when `position`
  changes.
* **`autohide` and `dodge`** are revealed at the edge the bar is along (its `autohide_hot_zone_px`
  rows or columns), and the bar slides out over that edge.

**Along the left or the right the bar is a column.** The same items run down it in the same order:
the launcher at the top, the workspace pills, a divider, the open applications, and from the bottom up
the clock, the control centre, the volume, Bluetooth, the network, the bell, a divider and the tray.
Every item is as wide as the bar and draws itself to fit:

* a button's highlight is inset from the bar's two sides, and an open application's indicator is on
  the output's edge side of its icon (as it is under the icon in the bottom bar);
* the workspace pills are 24 px squares, the active one longer;
* the volume's percentage and the bell's unread count go under their icons;
* the clock's text is stacked: each word of `clock_format` on its own line, and a word too wide for
  the bar is cut at its `:` (or `.`, `/`, `-`), so `12:56` in a 46 px bar is `12` over `56`. A bar
  thick enough for the whole time (about 50 px or more at the default font) shows it on one line. At
  most six lines are shown;
* open applications that do not fit go to the `…` cell as before, now counted down the column.

### The reactive bar

The bar reacts to the windows. Two settings, `[panel] visibility` and `reactive_maximized`, decide how.
Each output's bar reacts to the windows of **its own** output's shown workspace; windows on other
workspaces and minimized windows are not mapped and count for nothing.

**Flat under a maximized window** (`reactive_maximized = true`, the default). While a window
that is maximized (the xdg state, or an X11 window the shell maximized) is on an output's shown
workspace, that output's bar stops floating and loses its rounding: margin 0, radius 0, flush with the
output's sides and bottom edge, drawn as the docked strip. It floats again when none is left. The
change takes `reactive_duration_ms` (180) and is a time-based ease-out: the margin and the radius
interpolate, and the card, its shadow and its blur follow the interpolated shape; a change of mind
half way turns round from where the bar is. Nothing happens for a bar that is flush already
(`floating = false`, or `margin` and `radius` both 0). The key applies in every `visibility`, whenever
the bar is shown. There is no tiling model in Skarn, so only the maximized state counts, not a window
that merely fills the area.

**The work area and the maximized window.** The strip the windows lose (`work_area` in `skarn msg
outputs`) is a function of the bar's *targets*, never of the animation in between: `height + margin`
while the bar floats, `height` while it is flat, nothing while `visibility` lets it hide. A maximize
request flattens the bar's target first and then fits the window, so the window is configured once, to
exactly the area above the flush bar; the other maximized windows of the output are fitted again
when the strip changes, and a window that is unmaximized leaves the strip alone because the bar
grows its margin back only when the *last* maximized window is gone. While the bar glides (180 ms) the
card, drawn over the windows, may cover the window's last 8 rows (maximizing) or leave them to the
wallpaper (restoring): no window is resized per frame, which is the price of not resizing clients on
a timer. There is no ping-pong: the bar follows the windows' *state*, the strip follows the bar's
target, the windows' size follows the strip, and nothing reads a size back. Toast and popup positions
follow the target too.

**`visibility = "autohide"`.** The bar is hidden until the pointer touches the output's bottom edge
(the edge the bar is along, with another `position`):
the bottom `autohide_hot_zone_px` (2) rows of the output, corners included (no pointer barrier is
needed: the pointer is clamped to the output, so it rests in the zone). The bar slides in and fades in
over `reactive_duration_ms`. It stays while the pointer is over the bar's strip, and `autohide_delay_ms`
(400) after the pointer left it, and nothing in the panel is open, it slides away again; the pointer
coming back before the delay ends cancels it. A popup, a menu, a tooltip, a toast or an OSD of the
panel on that output, or a panel surface holding the keyboard, keeps the bar shown (so the
keyboard-driven ones, a tap of `Super`, `Super+C` and `skarn msg panel-toggle`, show it, and an
incoming toast shows it for as long as the toast is up). The delay counts from when the last of them
closes. A hidden bar is not in the scene (nothing is drawn, nothing is damaged, no frame is asked
for), takes no input (clicks in its place go to the windows below), and is not in screenshots or
screencasts. The pointer never reveals it while a client holds the pointer locked (a game), while a
button is held and a grab runs (a window being moved or resized, a drag and drop, a client's menu or
text selection) or while Skarn's own dialogs (the Alt+Tab switcher, polkit) hold the seat. A
fullscreen window covers the output and hides the bar as ever (the bar is drawn hidden when it
returns); the lock screen likewise.

**`visibility = "dodge"`.** The bar is hidden while any window of the output's shown workspace
overlaps the bar's card (floating, tiled or maximized alike: its frame, titlebar and borders
included, intersects the rectangle), and shown when none does, with no delay on the way in and the
usual delay on the way out. The pointer at the edge reveals it temporarily as in autohide. A
maximized window always overlaps it, so under one the bar is revealed by the pointer only, and then
it is flat.

**What windows get.** With `autohide` or `dodge` the bar reserves **no strip** in either state:
windows use the whole output and the bar overlays them while it is shown (a maximized window is
as high as the output). That is the same for both modes and changes nothing when the bar appears,
so no window is resized by the bar coming and going. Popups and toasts still keep off where the bar
would be, so they do not move either.

The state is in `skarn --check-config` (`panel:` line, `visibility=` and the keys after it) and in
the test control socket's `panel-layout` (`bar_visibility`: `shown` or `hidden`, `bar_flat`).

## The parts

Every popup opens **above** its button, closes on a click outside it, on a second click of its button
and on Esc, and stays on screen. Opening one from a key opens it on the focused output. Input to
the lock screen, the power grid and the polkit dialog is **physical only**: `skarn msg key`, `type`,
the virtual devices and the typist never reach them.

### Launcher

a tap of `Super` or the button. A card above the button (its left edge on the button's) with a
search field, a left pane (Favourites, All Apps and the XDG categories that have applications) and a
grid of applications. Favourites is selected on every open.

* **Resizing**: drag the card's top edge, right edge or top-right corner. It keeps its bottom-left
  corner, never gets smaller than the size its whole pane and three columns of applications fit in
  (628 × 501), nor larger than its output leaves it above the bar. The size is kept in the helper's
  `prefs.json` (`launcher_size`) and used on every open after.

* **Search** ranks by name prefix, word prefix, substring, generic name, keywords and comment, as you
  type. Typing always edits the field; the arrows move through the grid, `Ctrl+Tab` through the
  panes, `Enter` starts the selection, `Esc` closes the menu, then clears the query, then closes.
* **Calculator.** What looks like arithmetic, a unit or a currency conversion (`1 + 5`, `10 eur to
  sek`) is asked of `qalc` (or the built-in engine) and shown as `= 6` above the grid; `Enter`
  copies the answer to the clipboard. Currency rates are the European Central Bank's, fetched once a
  day (`currency_rates`).
* **Web search.** The last row searches `search_url` for the query, through `xdg-open`.
* **Right click** an application (or press the menu key) for its desktop actions and
  "Add to Favourites" / "Remove from Favourites". Favourites are kept in `favourites_file`.
* Applications start through Skarn with a fresh activation token, so their window comes forward.
  `Terminal=true` entries run in `terminal` (default `xdg-terminal-exec`).

### Workspace pills

One pill per (non-special) workspace of the output, the active one wider; left click switches, the
wheel over the pills moves to the previous or next one without wrapping; an urgent workspace is red.

### Open applications

One cell per application (its windows grouped), in the order they appeared, with an accent bar
under the focused one and a dot per extra window. A cell shows its application's icon; a window
that has none anywhere (no icon of its own, no desktop entry, nothing in the icon theme) shows the
mark of the protocol it speaks instead, Wayland's or X11's, so that no cell is empty. The mark is
your icon theme's `wayland` or `xorg` icon, and Skarn's own where the theme has none. Left click
focuses the application (again: the next window); middle click closes; right click opens a menu of
its desktop actions, "New window", "Pin to panel" (or "Unpin from panel"), "Fullscreen", a "No
screen cast" tick, "Close window" (or "Close all windows") and "Force kill". "Fullscreen" is about
one window, the application's active one, else the one it used last: it is focused and put
fullscreen, and reads "Leave fullscreen" while that window is fullscreen. "No screen cast" keeps
every window of the app, the ones it opens later included, out of screen captures: black there, as
ever on your screen (`docs/GUIDE.md`, "Keeping a window out of captures").
More cells than fit end in a `…` cell whose popup holds the rest.

**Pinned apps** come first, in the order they were pinned, whether they run or not. A running pinned
app is its usual cell; one that does not run shows its desktop entry's icon, starts on a left or
middle click, and its menu offers its actions, "New window" and "Unpin from panel". Drag a pinned
cell along the bar to put it elsewhere among the pinned ones (a press that does not move is a
click). Pinning needs a
desktop entry (an app without one has no "Pin to panel"); the list is kept in the helper's
`prefs.json` (`pinned`).

**Hovering** a cell for 300 ms shows a live preview of each window, minimised ones and ones on other
workspaces included, at up to 30 frames a second (the screenshot and screen-share pickers keep 15).
Below them: a mute button and volume slider for each audio stream of the application that is playing,
and MPRIS controls (back, play/pause, forward, a progress line) for its media players. Streams and
players are matched to windows through the process tree, then app ids, then names, so a Firefox stream
from `pipewire-pulse` is still Firefox's. Screen captures show the previews' placeholder ("No
preview"), not the previews.

### System tray

StatusNotifierItem icons, one 32 px cell each. Left click activates (the window comes forward),
middle click is the secondary action, right click shows the item's D-Bus menu (submenus cascade,
with check marks and radio dots), the wheel scrolls it, hovering shows its tooltip. While the helper
is restarting the icons dim and do nothing.

### Notifications

Skarn's helper is the session's `org.freedesktop.Notifications` server; Skarn draws what it receives.

* **Toasts** appear on the focused output, bottom right above the bar (in the corner at the bar's end
  when it is along another edge, see `position`), newest nearest the bar. A toast
  stays for a reading time from its words (clamped to `toast_min_seconds` .. `toast_max_seconds`, 4 to
  20 s), shown as a shrinking line, and pauses while hovered. A sender's own timeout is ignored unless
  `honour_app_timeout`, and then only lengthens it. **Critical** notifications never time out and
  toast in Do Not Disturb (`critical_in_dnd`). Nothing toasts while the session is locked, while a
  fullscreen window is shown on the focused output or while the history is open; everything is in the
  history all the same. Clicking a toast's action runs it; a single unlabelled action, or the
  `default` one, is the whole card.
* **The bell** shows the history's size. Left click opens the **history** (newest first, ages `5s`,
  `3m`, `2h`, `1d`, each notification with the icon of the application's window); right or middle
  click toggles **Do Not Disturb**, which is kept across restarts. Notifications marked transient
  toast but never enter the history.
* The history is kept on disk (`history_size` entries for `history_days` days).

### Volume and the mixer

The volume button shows the default output's level: the wheel changes it by `step`, middle click
mutes, left click opens the mixer. The **Mixer** tab has the output and input devices (a dropdown
picks the default) and one slider per application stream, with its output's name; the **Devices** tab
switches a card's profile, "Off" included (which hides that card's devices from the Mixer tab).
Sliders go to `max_volume` (100 to 150 percent). Changing a volume unmutes.

### Network and Bluetooth

Two buttons sit between the bell and the volume button, **Network** (Wi-Fi and Ethernet, through
NetworkManager) and **Bluetooth** (through BlueZ), each a glyph for the state it is in with a tooltip.
Left click opens the button's popup above it; **middle click** switches the radio, Wi-Fi or the
Bluetooth adapters. `skarn msg panel-toggle network` and `panel-toggle bluetooth` open the popups
too, even for a button that is hidden. `[panel.network]` and `[panel.bluetooth]` switch them off,
hide them and tune them ([the keys below](#panelnetwork)); the design is
[design/panel/05-network-bluetooth.md](design/panel/05-network-bluetooth.md).

* **The helper does all the D-Bus work** (`org.freedesktop.NetworkManager`, `org.bluez`, both on the
  system bus) and never starts either daemon: a popup that cannot work says why ("NetworkManager is
  not running", "Bluetooth is not installed", "No system D-Bus") and, for the two daemons, offers a
  button that copies the `systemctl enable --now …` command. With `enable = false` no D-Bus call is
  made and no agent is registered.
* **Visibility.** The Network button shows whenever `enable` is on once the helper has reported
  (`show_in_bar = "never"` hides it, `"always"` shows it from the start). The Bluetooth button shows
  when BlueZ is running, an adapter exists or `/dev/rfkill` lists a Bluetooth switch, so a machine
  without Bluetooth has no icon; `"always"` and `"never"` override that.
* **Scanning only while the popup is open.** The popup asks the helper for Wi-Fi scans (every
  `scan_seconds`) and Bluetooth discovery (for at most `scan_timeout_seconds`) and nothing runs while
  it is closed.
* **Secrets.** A Wi-Fi password or a Bluetooth PIN is typed into a masked field, goes to the helper
  in one message and from there to NetworkManager or BlueZ in one call, and is never stored by Skarn,
  logged, put on a command line or kept in the clipboard history; NetworkManager keeps the Wi-Fi
  password in its own profile. The helper is made non-dumpable (`PR_SET_DUMPABLE 0`, no core files)
  for that reason: `/proc/<pid>/environ` and its memory are hidden from your other processes, while
  `comm`, `stat` and `status` stay readable.

#### The Bluetooth popup

A 400 px card above the button, drawn from the helper's view of BlueZ (`org.bluez`):

* **Header.** The Bluetooth switch (with the adapter's name and `hciN` under it), what the scan is
  doing ("Searching for devices..." while the popup holds a discovery session, a **Scan again**
  button once the cap ended it), an airplane button when rfkill is readable and the Network service
  is running (it switches Wi-Fi, Bluetooth and mobile data together), and the **Bluetooth settings**
  button, which runs `[panel.bluetooth] settings_command` (blueman-manager when it is installed;
  hidden when nothing is). A line under it says when pairing requests are handled by another
  program (`agent = false`, or another agent holds the default).
* **Lists.** *Connected*, then *Paired devices* (connected first, then by name, case-insensitive),
  then *Nearby devices*, which update while the popup is open: devices with a name first, then, below
  a divider ("Unnamed devices (n)"), the ones BlueZ knows only by their address (`hide_unnamed = true`
  hides those, as KDE does); each group by signal, strongest first. A nearby device that has not been
  heard of for 45 s leaves the list. Blocked devices are never listed.
* **Rows.** A glyph for the kind of device (computer, phone, headphones, headset, audio device,
  keyboard, mouse, game controller, drawing tablet, camera, printer, scanner, watch and other
  wearables, health devices, toys, modems, network devices), the name, and under it the kind, the
  battery when BlueZ reports one ("80% battery") and, for a nearby device, the signal. The button at
  the right is the default action: **Connect**, **Disconnect** or **Pair**; a spinner stands in for it
  while an attempt runs, and a failed attempt says why in the subtitle with a red mark. A click on the
  row opens its details (address, adapter, services, the **Trust** switch and **Forget**, which asks
  first); Enter does the default action, Right and Left open and close the details, Delete asks to
  forget, Escape closes the question, then the details, then the popup.
* **Pairing.** Pairing a device starts from its Pair button; the popup becomes a card: for numeric
  comparison the six digits and "Make sure this code is shown on the device" with **Cancel** and
  **Pair**; for a PIN or a passkey a masked field (a dot per character, paste allowed, zeroed after 30 s
  without a key) and **Pair**; for a keyboard, the code to type on it with dots for the digits already
  typed. When it works the device is trusted and connected, as KDE does. A request that a nearby
  device starts (a phone pairing with the computer, or a paired device asking for a service) **opens
  the popup by itself without taking the keyboard** (no key you type into another window can land in
  it; click the card to use the keyboard there) with Reject, Accept and Accept and trust; the
  button shows a dot while a request waits. An unanswered request is rejected after 55 seconds, and
  none is shown while the session is locked.
* **Discovery** runs only while the popup is open (the helper stops 1.5 s after it closes), on the
  first powered adapter, for at most `scan_timeout_seconds`, and BlueZ ends it by itself if the helper
  dies. Skarn never starts `bluetoothd`: without it the card says so and offers
  `systemctl enable --now bluetooth` to copy.
* **A failed attempt** while the popup is closed raises one notification ("Could not connect to
  ..."); a successful one raises none.
* The popup's tooltips (hovering the bar button) list the connected devices with their batteries;
  there are no tooltips inside the popup.
#### The Network popup (Wi-Fi and Ethernet)

The popup is 400 px wide and as tall as its list needs (560 px at most, then it scrolls). Its header
has the **Wi-Fi switch** (dimmed, with "Turned off by a hardware switch", when a hardware switch has
the radio off), the **airplane mode** toggle (one `rfkill` write for Wi-Fi, Bluetooth and WWAN; shown
only when `/dev/rfkill` can be read), **rescan**, and **Network settings**, which runs
`nm-connection-editor` or `settings_command` (hidden when neither exists). The list has KDE's two
sections, **Connected** (connected, connecting, disconnecting) and **Available**, ordered as
Plasma's applet orders them: activated first, then connecting, then known networks before unknown
ones, wired before Wi-Fi, the most recently used first, the stronger signal first, then the name
(case-insensitive). Every Ethernet device has a row ("Cable unplugged" when the cable is out); a saved
network that is out of range is not listed there but on the **Saved networks** page.

* **Rows.** A signal glyph (four levels) with a lock for a secured network, the name, a subtitle (the
  security of an unknown network, "Saved · Last used …" of a known one, "Connected · 866 Mbit/s", the
  progress of a connection being made, or the failure in the negative colour), and a button:
  Connect, Disconnect, Cancel. A click on the row expands its **details** (IPv4, gateway, DNS,
  speed, signal, security, band and channel, BSSID, MAC address, interface; a right click on a value
  copies it) and, for a saved network, **Connect automatically** (NetworkManager's `autoconnect`,
  which it honours itself at login and when the network comes into range) and **Forget** (asks first).
  While a row is expanded the list does not move; changes to it show when the row closes.
* **Joining a secured network.** Connect opens the password card at the bottom of the popup: a
  masked field (a dot per character, **no reveal button**, paste allowed), the length rule of the
  security (WPA and WPA3: 8 to 63 characters or 64 hex digits; WEP: 5 or 13 characters or 10 or 26 hex
  digits) and Enter or Connect. The password goes in the new profile NetworkManager makes, which is
  **system-wide and autoconnects**; NetworkManager stores the password in its own root-owned profile
  and Skarn keeps none. **A wrong password** asks again in the same card ("Wrong password, try
  again"), the way NetworkManager asks its secret agent; cancelling, or three wrong answers, fails
  the attempt and **deletes the half-made profile**, so it never autoconnects. Enterprise (802.1X)
  networks that have a profile are connected like any other (the card asks for the password); one with
  no profile is listed with a **Network settings** button, because creating EAP profiles is the
  editor's job.
* **Hidden networks.** "Connect to hidden network…" asks for the name, the security (Open, WPA/WPA2,
  WPA3) and the password, and makes a profile with `hidden = true`; a saved profile of that name is
  used instead of a second one.
* **States** the list area shows instead of a list: NetworkManager not installed or not running (with
  a button that copies `systemctl enable --now NetworkManager`), no system bus, Wi-Fi off, airplane
  mode, looking for networks, no networks found, no network devices, the helper restarting (rows
  dimmed and every control off). A line under the header says when the secret agent is not Skarn's
  ("Password prompts are handled by another program"), and a bar offers **Log in** when NetworkManager
  says the network is behind a captive portal (only `http` and `https` addresses are opened).
* **Prompts.** When NetworkManager asks for a secret (a wrong password on an autoconnect the user
  started, an 802.1X password) while the popup is closed, the popup opens by itself if no other popup
  is open and **does not take the keyboard until it is clicked**; otherwise the button shows an accent
  dot and the card waits. At most one prompt shows, three more wait; a request that arrives without
  permission to ask the user (autoconnect at login) is answered "no secrets" and never prompts, and
  none is shown or accepted while the session is locked. A prompt left alone for 100 seconds is
  answered and removed.
* **Failures** are told on the row; with the popup closed one notification says "Could not connect to
  *name*" with the reason, at most one per kind every five seconds. A success and your own cancel
  raise nothing.
* **The password** is never in a log, an argument, an environment variable, the clipboard history or
  a notification; the field is zeroed on submit, on cancel, when the popup closes and after 30 seconds
  without a key.
* **Keyboard.** Tab and the arrows move between the controls; on a row, Enter connects or
  disconnects and Space expands; Delete asks to forget a saved network; Escape closes, innermost
  first, the password card, the forget question, the expanded row, the page, the popup.
* **Scans.** One when the popup opens and, with `scan_seconds`, every that many seconds while it
  stays open, never sooner than NetworkManager's own 10 s limit, never while a device is connecting,
  and none after it closes or while the session is locked.

### Clock and calendar

The clock shows `clock_format` (`%H:%M`); hovering for half a second shows `clock_tooltip_format`
(`%H:%M:%S`, ticking each second). Clicking opens the calendar popup, which shows, top to bottom:
the time as `HH:MM:SS` in large bold type (ticking each second while the popup is open), the full date
("Sunday 27 September 2026"), how far through the year it is ("Day 270 of 365", the percentage to one
decimal and a progress bar), and the month grid. Months change by the arrows, the wheel or Page
Up/Down; a click on the month's title, or Home, returns to today. ISO 8601 week numbers sit in an
accent-coloured column of their own and today is filled with the accent. The grid is
**Monday-first with English headings**: `first_weekday` is accepted and checked but not honoured yet.

The wall clock wakes the panel once a minute, and once a second only while something visible shows
seconds; an idle desktop has no timer wake-ups at all.

### Control centre

The button opens a 560-px card:

* a **clock card**: a ring that fills with the seconds, `HH:MM` and `date_format` in the hole, and the
  date in words ("27th September 2026") beside it; its power button opens the power grid;
* the **weather** for your place (Open-Meteo): temperature, condition on one of ten bundled
  drawings, high, low, humidity and the next 24 hours; "Set the weather place in the config" when
  there is none and IP lookup is off;
* the **media** card: one tab per MPRIS player (playing ones first), the cover art blurred behind,
  a seek slider, shuffle, back, play/pause, forward and loop;
* the **system monitor**: four dials, CPU and RAM on the left, GPU and VRAM on the right (NVIDIA
  through NVML, AMD through sysfs; "No GPU" otherwise). It samples only while it is open;
* the **batteries**: one row for every device that has one, with its icon, its name, a bar and the
  percentage. The machine's own battery comes first ("Battery"), then a UPS, then the others by
  name: wireless mice and keyboards, headsets, game controllers, a phone. The bar turns orange at
  20 % and red at 10 %; a battery being charged has a bolt and keeps the accent colour. A device
  that gives no name is called by what it is ("Mouse", "Controller"). The card is only there while
  a device is listed, and the popup is taller by it.

The batteries come from **UPower** (`org.freedesktop.UPower` on the system bus), which gathers
them from the kernel (laptop batteries, HID and Logitech HID++ devices, controllers) and from BlueZ
(Bluetooth devices that report one). The helper follows UPower's signals and polls nothing, so a
percentage moves when UPower says so. A wireless device that is asleep or switched off is not
listed until it is back: UPower drops it meanwhile. Like NetworkManager and bluetoothd, UPower is
used when it is running and never started by the panel; without it (or without the `upower`
package) there is simply no batteries card.

While the card is open its ring moves in half-pixel steps, so the output renders about 20 frames a
second, each painting the ring's 126x126 pixels and nothing else; closed, nothing runs. Opening or
closing a popup, a tooltip or a toast paints that surface, its shadow and (once per session, when the
padding grows) the bar, never the windows behind them (`docs/ARCHITECTURE.md`, "Damage and frame
accounting").

When another program already is the session's polkit agent, the card shows the line "Handled by
another program" (the bell's history and the tray say the same when another program owns the
notification or tray name).

### Power grid

Lock, Log out, Sleep (and Hibernate when logind says it can), Reboot and Shut down as tiles over the
whole output, chosen with the arrows, `Enter` or the mouse, closed with `Esc` or a click outside.
**Log out** (which ends Skarn) and **Reboot** and **Shut down** need two presses within three
seconds; the second press does it, and the tile turns red in between. **Sleep** and **Hibernate** lock
first and then suspend, so the machine wakes locked. A tile whose action logind would ask for a
password for shows "Needs authentication" and is disabled. The grid is a popup: it appears in captures
of the output it is shown on.

### Clipboard manager

`Super+C` opens the history at the pointer. Every clipboard selection (not the primary selection) is
recorded: text, images (PNG, JPEG, WebP, BMP), files and folders (with their icons), colours and links.
Type to filter, `Up`/`Down` to choose, `Enter` or a click to put the entry back on the clipboard (it
moves to the top), `Delete` (with an empty field) or a right click to remove it, the bin button (press
twice) to wipe the history. Offers that carry `x-kde-passwordManagerHint` are never recorded, nor are
applications in `ignore_apps` (KeePassXC by default); a copy from a Flatpak application is recorded
unless `record_sandboxed` is false. The history is kept on disk, **unencrypted**, unless `persist` is
false (see [Files](#files-the-panel-keeps)).

Each row ends with a line saying which application copied it (its desktop entry's name and icon
when the apps list has one, else the last word of its app id) and how long ago ("2 minutes ago",
"yesterday", then a date). A file list shows each file's icon (or a thumbnail), name and path, middle-elided.
The history is also a script's: `skarn msg clipboard-history`, `clipboard-entry`, `clipboard-copy` and
the `clipboard` event topic, behind the `clipboard` IPC class ([IPC.md](IPC.md#clipboard-history)).

#### Persistence and the X11 bridge

What is copied outlives the application that copied it, as `wl-clip-persist` does, and needs no
tool of its own. While the owner of the clipboard is alive Skarn reads every type it offers
(non-blocking, 5 s at most, up to `persist_max_mib` in all); when the owner goes away (the
application exits or crashes, or lets go of its selection source) Skarn becomes the owner and serves
the same bytes in the same types until another application copies. An application that clears the
clipboard on purpose while it runs is obeyed: only an owner that went away is replaced. Offers a
password manager marks secret (`x-kde-passwordManagerHint`) and the applications of `ignore_apps`
are not read and go with their owner, as do types over the limit (a type is dropped, not cut).
`persist_primary = true` does the same for the selected text. This works without the panel
(`persist_max_mib` and `persist_primary` are read from `[panel.clipboard]` regardless of
`[general] panel`); `persist_max_mib = 0` turns it off. The copy is held in memory only, for the
current selection only.

X11 applications share both selections with Wayland ones through XWayland: a copy in either is
pasteable in the other and recorded in the history, and choosing an entry in the manager is pasteable
in X11 applications. Text crosses as `text/plain;charset=utf-8` and `text/plain` (`UTF8_STRING`
and `TEXT`), other types by their mime names (`image/png`, `text/uri-list`,
`x-special/gnome-copied-files`); big transfers use INCR in both directions (Skarn works around two
flaws of Smithay's XWM there by reading each transfer whole before passing it on). Not bridged: the
Latin-1 `STRING` target (an X client offering only that is not seen by Wayland clients, and Wayland text
is not offered as `STRING`). An X owner that exits is persisted like a Wayland one; the XWM cannot tell
an X client that cleared the selection from one that exited, so it is treated as exited.

### Wallpaper and its picker

With `[panel.wallpaper] enable` Skarn draws the wallpaper itself, below the background layer: a
wallpaper program of your own (swaybg) still covers it. `Super+W` opens the picker, a popup over the
whole output with a grid of thumbnails of `folder` and its subfolders, filtered by typing, chosen with
the arrows and `Enter` or a click; the picture cross-fades in over `transition_ms` and is kept across
restarts. `fill` decides what a picture of another shape does: `cover`, `contain` or `stretch`. The
lock screen shows the same picture, blurred. The picker is captured like any popup.

### Window menu

A right click on a window's titlebar opens its menu at the pointer: Minimize, Maximize (Restore
while maximized), Fullscreen (Leave fullscreen), Move to workspace (1 to 9, the window's own
marked), Move to monitor (with more than one, the window's own marked), a "No screen cast" tick
(screen captures show this window black, your screen shows it as ever; the menu of an opened app
on the bar has the same tick for the whole application), Close and Force kill (disabled for a
window without a pid). Applications that draw their own titlebar (GTK, libadwaita)
open the same menu from a right click on their header bar (`xdg_toplevel.show_window_menu`). A row
shows the key bound to its action (`Alt+F4`, `Super+F11` by default). Every row acts on the window
the menu was opened for, through the IPC's window actions. With the panel off there is no menu.

### The lock screen

`Super+L`, the `lock` action, the power grid, `[idle] lock_after`, `loginctl lock-session` and the
machine going to sleep (`[lock] lock_on_sleep`) lock the session. Every output shows the blurred
wallpaper, the time and date, and one password field; type the password and press `Enter`. It is
checked by PAM, in skarn-auth, against the `skarn-lock` service. A wrong password says "Wrong
password" and clears the field; nothing locks you out. `Esc` clears the field.

* **Never captured.** Screenshots and screencasts of a locked output show only the `[lock] color`.
* **Keys.** Only physical keys reach it. VT switching (`Ctrl+Alt+F1..F12`) and binds marked
  `when-locked` (the volume and media keys) keep working.
* **Idle.** With the panel on, `[idle] lock_after` seconds without a key or the pointer lock the
  session, and `screen_off_after` turn the outputs off (a key turns them on, still locked); both are
  held off by idle inhibitors (a playing video). With the panel off, they do nothing. The lock alone
  is also held off while a window is fullscreen and covers its output and while a media player
  (MPRIS) is playing, see `[idle]` below; the lock action (`Super+L`, `skarn msg lock`) is never
  held.
* **Sleep.** Before the machine suspends, the lock is drawn first (Skarn holds logind's delay
  inhibitor for at most four seconds) and it wakes to the lock screen, with the current time.
* **Fails closed.** A lock that is held stays held whatever happens to skarn-auth: while it restarts
  the field waits, and if it cannot come back the field says so and points at a text console
  (`Ctrl+Alt+F2`); `[lock] recovery` runs once. **Starting** a lock is refused, with a notification
  "Locking is unavailable", when skarn-auth cannot check passwords at all (its binary is missing,
  it gave up restarting, or `/etc/pam.d/skarn-lock` is missing): a lock nothing could open is worse
  than none. Restarting is not "cannot": then the lock proceeds and the field waits.
* There is no `unlock` action, and no IPC call, bind, client locker or logind message can end this
  lock: only a PAM success. A client lock screen cannot take an internal lock over unless skarn-auth
  has failed.

### The polkit dialog

skarn-auth registers as the session's polkit agent (`polkit_agent`). When a program asks for
administrator rights (`pkexec`, a settings tool), a dialog appears on the focused output: the
request's message, "Authenticating as <user>" (a dropdown with several identities), a password field
and Cancel / Authenticate. A wrong password keeps the dialog for another try (three in all); `Esc`
or Cancel ends the request with an error. While the session is locked the dialog waits for the
unlock. It is one of Skarn's own modal dialogs, so it is over fullscreen windows and never in captures.
When another program already is the polkit agent, the panel shows no dialog and the control centre says
"Handled by another program".

## Actions and default keys

The panel adds five [IPC actions](IPC.md#the-native-panel), all bindable in `[binds]` and usable
from `skarn msg`. With the panel off they answer `unsupported` with `data.feature = "panel"`.

| Action | Does |
|--------|------|
| `{ panel-toggle = "launcher" }` | opens or closes a popup on the focused output: `launcher`, `calendar`, `notifications`, `mixer`, `network`, `bluetooth`, `control-centre`, `clipboard`, `wallpaper`, `power` (`skarn msg panel-toggle launcher`) |
| `"lock"` | locks with the panel's lock screen |
| `{ volume = "+5" }` | the default output's volume: `"+5"`, `"-5"` or `"40"` (percent); `{ volume = { change = "+5", target = "input" } }` for the microphone |
| `"toggle-mute"` | mutes or unmutes the default output; `{ toggle-mute = "input" }` the microphone |
| `{ media = "play-pause" }` | `play-pause`, `next`, `previous`, `stop` on the media player: the first one that is playing, else the first listed; nothing happens with no player |

**The panel's default binds**, added after Skarn's own defaults and before `[binds]` (so an entry in
`[binds]` replaces one chord by chord, and `"Super_L" = "none"` removes it), only with the panel on
and `[general] default_binds = true`:

| Chord | Action | Flags |
|-------|--------|-------|
| `Super_L` (a tap of Super on its own) | `{ panel-toggle = "launcher" }` | |
| `Super+C` | `{ panel-toggle = "clipboard" }` | |
| `Super+L` | `"lock"` | |
| `Super+W` | `{ panel-toggle = "wallpaper" }` | |
| `XF86AudioRaiseVolume`, `XF86AudioLowerVolume` | `{ volume = "+5" }`, `{ volume = "-5" }` | `repeat`, `when-locked` |
| `XF86AudioMute` | `{ toggle-mute = "output" }` | `when-locked` |
| `XF86AudioMicMute` | `{ toggle-mute = "input" }` | `when-locked` |
| `XF86AudioPlay`, `XF86AudioPause` | `{ media = "play-pause" }` | `when-locked` |
| `XF86AudioStop` | `{ media = "stop" }` | `when-locked` |
| `XF86AudioNext`, `XF86AudioPrev` | `{ media = "next" }`, `{ media = "previous" }` | `when-locked` |
| `XF86MonBrightnessUp`, `XF86MonBrightnessDown` | `{ brightness = "+5" }`, `{ brightness = "-5" }` | `repeat`, `when-locked` |

There is no default for the control centre or the power grid: add
`"Super+A" = { panel-toggle = "control-centre" }` yourself if you want one. If your `[binds]` already
uses `Super+C` (for something else, say), it keeps the chord until you delete it; `--check-config` says so.
See [WORKSPACES.md](WORKSPACES.md#key-bindings) for the order a key goes through.

## Configuration

Every key, its default and what changing it does. Every table refuses unknown keys, so a typo is an
error with its line and column; a value that parses but cannot be used (a font that is not installed, a
wallpaper folder that does not exist) is applied as far as it goes and reported by the log, the
component and `--check-config`. `config.example.toml` has each key with its default. Paths may start
with `~/`, `$HOME`, `$XDG_PICTURES_DIR`, `$XDG_STATE_HOME`, `$XDG_DATA_HOME` or `$XDG_CACHE_HOME`, and
must come out absolute.

### `[general]`

| Key | Default | Meaning |
|-----|---------|---------|
| `panel` | `false` | draws the panel and starts its helpers; `false` is exactly S1 |

### `[panel]`

| Key | Default | Meaning |
|-----|---------|---------|
| `position` | `"bottom"` | the edge of the output the bar is along: `"bottom"`, `"top"`, `"left"` or `"right"` (see [The bar's edge](#the-bars-edge)); windows follow |
| `height` | `46` | the bar's thickness in logical pixels (its height along the top or the bottom, its width along the left or the right), 32 to 96 (an error outside); windows follow |
| `floating` | `true` | a rounded card detached from the output's edges; `false` is the docked strip. Windows follow |
| `margin` | `8` | the floating bar's gap to the output's edges (the one it is along and the two at its ends), 0 to 64 logical pixels (an error outside); the zone is `height + margin`; ignored while docked |
| `radius` | `14` | the floating bar's corner radius in logical pixels, 0 to 64 (an error outside), cut to half the height; ignored while docked. A fixed value, not derived from `[decorations] corner_radius` |
| `visibility` | `"always"` | `"always"`, `"autohide"` or `"dodge"` (see [The reactive bar](#the-reactive-bar)); the last two reserve no zone |
| `reactive_maximized` | `true` | the bar goes flush and square under a maximized window of its output |
| `reactive_duration_ms` | `180` | that change, and the slide of a hiding bar, 0 to 2000 milliseconds (an error outside); 0 is at once |
| `autohide_delay_ms` | `400` | how long a hiding bar stays after the pointer left it and nothing is open, 0 to 10000 |
| `autohide_hot_zone_px` | `2` | the rows (or columns) along the bar's edge of the output that reveal a hidden bar, 1 to 16 logical pixels |
| `font` | `"JetBrainsMono Nerd Font"` | the panel's font family as `fc-list` shows it; `""` is the monospace font |
| `font_size` | `13.0` | in logical pixels, 8 to 32 (13 is 10 pt) |
| `outputs` | `"all"` | `"all"` or a list of output names (1 to 16) that get a bar |
| `workspace_pills` | `true` | the pills next to the launcher |
| `clock_format` | `"%H:%M"` | the bar clock, strftime, at most 64 bytes, one line |
| `clock_tooltip_format` | `"%H:%M:%S"` | the clock's tooltip |
| `date_format` | `"%d/%m/%Y"` | the date in the control centre's clock |
| `first_weekday` | `"monday"` | `"monday"` to `"sunday"`; accepted but not honoured: the calendar is Monday-first |
| `polkit_agent` | `true` | skarn-auth registers as the polkit agent; `false` leaves it to another. Applies at the helper's next start |
| `sandbox` | `true` | Landlock for skarn-panel-helper. Applies at the helper's next start |

### `[panel.launcher]`

| Key | Default | Meaning |
|-----|---------|---------|
| `search_url` | `"https://duckduckgo.com/?q=%s"` | the web row: `http(s)://` with `%s` once, where the query goes, percent-encoded |
| `favourites_file` | `""` | `""` is `$XDG_STATE_HOME/skarn/panel/favourites.json` |
| `terminal` | `""` | shell words that run `Terminal=true` applications (`"kitty"`, `"foot -e"`); `""` is `xdg-terminal-exec` |
| `calculator` | `"auto"` | `"auto"` (`qalc`, else the built-in), `"qalc"`, `"builtin"` or `"off"` |
| `currency_rates` | `true` | fetch the ECB's exchange rates once a day for conversions |

### `[panel.weather]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | `false` fetches nothing and the card says so |
| `place` | `""` | a place name, at most 128 bytes, looked up once |
| `latitude` | unset | -90 to 90; with `longitude` or not at all; coordinates win over `place` |
| `longitude` | unset | -180 to 180 |
| `units` | `"celsius"` | or `"fahrenheit"` |
| `refresh_minutes` | `15` | 5 to 180 |
| `ip_location` | `true` | with no place and no coordinates, find one from your IP address (ipinfo.io), once |

### `[panel.notifications]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be the session's notification server; `false` leaves the name to another |
| `history_size` | `200` | 0 to 1000 (0 keeps none) |
| `history_days` | `7` | 0 to 365 (0: until the count pushes them out) |
| `toast_min_seconds` | `4.0` | 1 to 60 |
| `toast_max_seconds` | `20.0` | `toast_min_seconds` to 300 |
| `honour_app_timeout` | `false` | a sender's timeout can lengthen a toast (never shorten it) |
| `critical_in_dnd` | `true` | critical notifications toast in Do Not Disturb |

### `[panel.clipboard]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | record the clipboard; `false` records nothing (the history on disk stays) |
| `persist` | `true` | keep the history on disk, unencrypted; `false` keeps it in memory |
| `history_size` | `500` | 1 to 1000 |
| `max_item_mib` | `32` | the largest copy recorded, 1 to 256 MiB |
| `ignore_apps` | `["org.keepassxc.KeePassXC"]` | app ids whose copies are never recorded |
| `record_sandboxed` | `true` | record what Flatpak applications copy |
| `persist_max_mib` | `32` | keep a copy of the clipboard for when its owner goes away, up to this many MiB for all its types; `0` keeps nothing (0 to 256). Not the history's `persist`, which is the disk |
| `persist_primary` | `false` | keep the primary selection the same way |

### `[panel.wallpaper]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | draw the wallpaper; `false` leaves `panel_desktop` |
| `folder` | `"$XDG_PICTURES_DIR/Wallpapers"` | what the picker shows, with its subfolders |
| `fill` | `"cover"` | `"cover"`, `"contain"` or `"stretch"` |
| `transition_ms` | `400` | the cross-fade, 0 to 2000 |

### `[panel.mixer]`

| Key | Default | Meaning |
|-----|---------|---------|
| `max_volume` | `100` | the sliders' top, 100 to 150 percent |
| `step` | `5` | a wheel notch or volume key, 1 to 25 points |

### `[panel.tray]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be the session's tray (`org.kde.StatusNotifierWatcher`) and show it |

### `[panel.network]`

The Network button and popup, and NetworkManager's client and secret agent in the helper
([Network and Bluetooth](#network-and-bluetooth)).

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be NetworkManager's client and secret agent and show the button; `false` shows no button, makes no D-Bus call and registers no agent (applies on reload) |
| `show_in_bar` | `"auto"` | `"auto"` and `"always"` show the button while `enable` is on (`auto` once the helper has reported); `"never"` hides it, `panel-toggle network` still opens the popup |
| `scan_seconds` | `10` | how often the open popup asks for a Wi-Fi scan, 10 to 120, or 0 for only on open and on the rescan button; NetworkManager refuses scans closer than 10 s, and scanning briefly disturbs a connected radio |
| `agent` | `true` | register as NetworkManager's secret agent (the prompts for wrong or missing secrets); `false` leaves them to nm-applet or another agent; applies on reload |
| `settings_command` | `""` | what the popup's "Network settings" button runs, as shell words (`"nm-connection-editor"`); `""` runs `nm-connection-editor` when it is installed and hides the button when it is not |

### `[panel.bluetooth]`

The Bluetooth button and popup, and BlueZ's client and pairing agent in the helper.

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be BlueZ's client and pairing agent and show the button; `false`: nothing is called or registered (applies on reload) |
| `show_in_bar` | `"auto"` | `"auto"`: shown when BlueZ is running, an adapter exists or rfkill lists a Bluetooth switch; `"always"`; `"never"` (`panel-toggle bluetooth` still opens the popup) |
| `agent` | `true` | register the pairing agent and ask to be the default one, so that a phone's pairing request reaches the popup; `false` leaves pairing to another program (Blueman); applies on reload |
| `scan_timeout_seconds` | `600` | the longest one open popup scans for devices, 30 to 3600, or 0 until the popup closes; then "Scan again" |
| `hide_unnamed` | `false` | `true` hides devices BlueZ knows only by their address (KDE's behaviour); `false` lists them below the named ones |
| `settings_command` | `""` | what the popup's "Bluetooth settings" button runs, as shell words; `""` is `blueman-manager` when it is installed, and the button is hidden when it is not |

### `[panel.system_monitor]`

| Key | Default | Meaning |
|-----|---------|---------|
| `gpu` | `"auto"` | the GPU dials' source: `"auto"` (NVML, then amdgpu), `"nvidia"`, `"amd"`, `"none"` |

### `[idle]`

The S1 keys `wake_on_key` and `wake_on_pointer` are unchanged; these act only with the panel on.

| Key | Default | Meaning |
|-----|---------|---------|
| `lock_after` | `300` | seconds of inactivity before the panel locks the session; 0 to 86400, 0 = never |
| `screen_off_after` | `600` | seconds before every output is turned off; 0 = never |
| `lock_inhibit_fullscreen` | `true` | `lock_after` does not lock while a window is fullscreen and covers its output |
| `lock_inhibit_mpris` | `true` | `lock_after` does not lock while a media player on the session bus has `PlaybackStatus` `Playing` |
| `screen_off_inhibit_fullscreen` | `true` | `screen_off_after` does not turn the outputs off while a window is fullscreen and covers its output |
| `screen_off_inhibit_mpris` | `true` | `screen_off_after` does not turn the outputs off while a media player is `Playing` |

The two `lock_inhibit_*` keys hold the automatic lock off and the two `screen_off_inhibit_*` keys the
screens on; the four are independent, so music may keep the session unlocked while the screens still
go dark (`screen_off_inhibit_mpris = false`). Idle inhibitors hold both timers off as before. Paused
and stopped players do not hold anything, and a player that quits stops holding at once. A fullscreen
window counts only while it covers its output: one that another window's focus left behind, or that
`[general] fullscreen_unfocus = "minimize"` hid, does not. The screens' holds count only while the
session is not locked: once the lock screen is up, the outputs go off after `screen_off_after`
whatever plays behind it. When the last hold of a timer ends (the film is left, the song pauses) its
count starts again from that moment, so the session never locks and the screens never go dark the
instant playback stops; input restarts it as usual. Changing these keys, like the timeouts, restarts
the count. `skarn msg session` lists the holds as `lock_held_by` and `screen_off_held_by`
(`fullscreen`, `mpris`). The
players come from the panel helper's MPRIS service, which follows `NameOwnerChanged` and each player's
`PropertiesChanged`, so nothing in the compositor waits on D-Bus.

### `[lock]`

`color` and `recovery` are S1's and concern lock screens of your own.

| Key | Default | Meaning |
|-----|---------|---------|
| `pam_service` | `"skarn-lock"` | the PAM service that checks the password: 1 to 64 of `A-Z a-z 0-9 . _ -` |
| `pam_config_dir` | unset | a PAM directory of your own for it; it and the file must belong to root or you and be writable by nobody else, or they are refused. Unset: `/etc/pam.d` |
| `lock_on_sleep` | `true` | lock before the machine suspends or hibernates |
| `lock_on_logind_request` | `true` | lock when logind asks (`loginctl lock-session`) |

### `[decorations]`

`accent` and the fourteen `panel_*` colours; see [Colours](#colours).

| Key | Default | Meaning |
|-----|---------|---------|
| `accent` | `#3daee9` | the accent of the panel and of Skarn's dialogs |
| `panel_background` | `#202326f0` | the bar (the floating card's fill; its 1 px edge is `panel_border`) |
| `panel_popup_background` | `#202326f5` | popups and menus (kept at 90 percent opacity or more; 40 percent or more while a `[panel.effects]` table blurs popups) |
| `panel_card` | `#ffffff0d` | a card or button |
| `panel_card_hover` | `#ffffff1a` | hovered |
| `panel_card_active` | `#3daee940` | selected or pressed |
| `panel_border` | `#ffffff14` | 1 px borders |
| `panel_divider` | `#ffffff1a` | dividers |
| `panel_text` | `#fcfcfc` | text |
| `panel_subtext` | `#a1a9b1` | secondary text |
| `panel_on_accent` | `#1b1e20` | text on the accent |
| `panel_negative` | `#da4453` | errors, urgent, destructive |
| `panel_neutral` | `#f67400` | warnings, stale data |
| `panel_positive` | `#27ae60` | success |
| `panel_desktop` | `#1b1e20` | behind the wallpaper, and the lock screen without one (always opaque) |

### `[panel.effects]`

Opacity and blur of the panel's own surfaces, by kind. `docs/EFFECTS.md` is the guide (the rule
language, how blur works and what it costs, recipes); this is what is specific to the panel.

Every surface of the panel has a **kind**: `bar`, `launcher`, `calendar`, `notifications`, `mixer`,
`network`, `bluetooth`, `control_centre`, `task_preview`, `task_overflow`, `clipboard`,
`wallpaper_picker`, `power_grid`, `task_menu`, `tray_menu`, `tooltip`, `toast` or `lock`. The groups
`popups` (the first ten popups of the list, and any popup nothing names), `menus` (the two menus), `covers` (the wallpaper picker
and the power grid) and `all` stand for several. A table `[panel.effects.<kind or group>]` takes
`opacity`, `blur`, `blur_size`, `blur_passes`, `blur_noise`, `blur_brightness`, `blur_contrast`,
`blur_vibrancy`, `blur_xray` and `unset` (no `"client"`, no inactive or fullscreen opacity, no
`blur_radius`: a surface takes its card's corner radius, 8 px for popups and toasts and none for the
bar and the covers). `[[panel_rule]]` blocks (`kind`, `output`, `exclude` and the same effect fields)
match on top of them. The wallpaper and Skarn's modal dialogs (polkit, the pickers) have no kind and
take no effects.

| Table | Default | Meaning |
|-------|---------|---------|
| `[panel.effects.bar]` | nothing set (the bar blurs only what is below the windows: `blur_xray = true` is built in) | `blur = true` blurs the wallpaper under the bar, and costs nothing while windows move |
| `[panel.effects.popups]` and the named popups | nothing set | `blur = true` blurs what is behind a popup, windows included |
| `[panel.effects.menus]`, `tooltip`, `toast` | nothing set | the same for menus, tooltips and notification toasts |
| `[panel.effects.lock]` | nothing set | `opacity` only: `blur = true` is an error ("nothing is drawn behind the lock screen") |

A surface takes, weakest first: the built-in defaults, `[panel.effects.all]`, its group, its kind,
every matching `[[panel_rule]]` in file order; a later layer's field replaces an earlier one's.

* **The panel is drawn over its blur**, so a blur is seen only through translucent colours: lower the
  alpha of `panel_background` (the bar; `#202326b8` is a good start) and `panel_popup_background`. The
  defaults are 94 % and 96 % opaque, which barely show a blur; `--check-config` notes a blurred table
  or rule that an at-least-94 %-opaque colour hides.
* **The popup clamp lifts.** `panel_popup_background` is held at 90 % opaque or more (the HDR reason
  in `docs/HDR.md`, "Translucent panels"). While a table of `[panel.effects]` other than `bar` and
  `lock` has `blur = true`, it is held at 40 % or more. A `[[panel_rule]]` does not lift it (it lives
  outside `[panel]`); `--check-config` says so.
* **Opacity** multiplies the whole surface (card, shadow and text) with the open transition's fade; a
  blur fades with the transition only. The backdrop sits behind the card's shadow, so the shadow is
  not part of what is blurred, and a hover in a blurred bar repaints the button and not the blur.
* **Covers are full-screen.** Blurring `wallpaper_picker` or `power_grid` is a full-output backdrop.
* **The lock screen** is never blurred (nothing is drawn behind a locked session), and a captured
  locked output shows only the lock colour.

```toml
[decorations]
panel_background = "#202326b8"
panel_popup_background = "#202326c0"

[panel.effects.bar]
blur = true
blur_size = 30.0
[panel.effects.popups]
blur = true
[panel.effects.toast]
blur = true
opacity = 0.95
```

## Colours

The panel's colours are `[decorations]` keys with Breeze Dark defaults (from `BreezeDark.colors`), so
one table styles the titlebars, Skarn's dialogs and the panel, and each keeps its alpha. `accent` is
what selections, focus rings and primary buttons use everywhere in Skarn; `active_border` is only a
border now. The titlebar defaults are Breeze Dark's too (`active_background = "#292c30"`,
`inactive_background = "#202326"`, `close_hover = "#da4453"`, `active_border = "#3daee9"`): a config
that sets the eight titlebar colours explicitly keeps them, delete those lines for the new look.
Translucent panels over HDR are discussed in [HDR.md](HDR.md); blurring what is behind them is
[`[panel.effects]`](#paneleffects) and [EFFECTS.md](EFFECTS.md).

## The helpers and their sandbox

Nothing in Skarn blocks on the network, D-Bus, PipeWire, the disk or an image decoder: Skarn holds the
panel's state and draws it, and two unprivileged processes it starts (at the start, and again after a
crash) do the rest. Each talks to Skarn over one `SOCK_SEQPACKET` socket pair, inherited as an
open descriptor, carrying `postcard` messages and file descriptors. There is no socket path to connect
to: holding the descriptor is the privilege. Their environment has no `WAYLAND_DISPLAY`, `DISPLAY` or
`SKARN_SOCKET`.

**`skarn-panel-helper`** parses everything untrusted the panel meets:

* the session bus: the notification server (markup turned into plain styled spans), the tray watcher
  and host with the D-Bus menus, MPRIS players and their cover art, the desktop-application
  activation; the system bus: logind (power, the sleep inhibitor, lock requests) and UPower (the
  batteries);
* PipeWire (nodes, devices, profiles, defaults) on its own thread;
* the applications catalogue and the favourites, the calculator (`qalc` or a built-in engine),
  `/proc` and NVML and sysfs for the dials, the weather and the exchange rates (one `curl` process each);
* clipboard storage, wallpaper scanning and thumbnails, and **every image**: it decodes icons, covers
  and wallpapers and hands Skarn finished pixels in a sealed memory file. Skarn parses no foreign
  image, markup or network data, and checks every bound of what arrives; a violation restarts the
  helper.

It runs under **Landlock and `no_new_privs`** (`sandbox = true`), applied on its first thread before
any other thread exists: it may write only under `$XDG_STATE_HOME/skarn`, `$XDG_CACHE_HOME/skarn`,
`$XDG_CACHE_HOME/thumbnails`, `$XDG_DATA_HOME/qalculate`, the directory of `favourites_file`,
`/dev/null` and `/dev/nvidia*`, and execute only from the system directories (`/usr/bin`, `/usr/lib`,
`/bin`, …), which is what `qalc` and `curl` need. Reads are not restricted, and neither are
connections to Unix sockets by path or to the network. A kernel without Landlock, or an old one, gives
less protection, never a failure (the log says which). `sandbox = false` keeps `no_new_privs` only.

**`skarn-auth`** does PAM for the lock screen and the polkit agent, and nothing else: no images, no
network, no session bus. It is not sandboxed (`unix_chkpwd` is setuid), but it is non-dumpable, has no
core dumps, a reduced environment, and keeps every password in a locked page that is zeroed after
use. Skarn never puts a password anywhere but into that page and the link to skarn-auth: no log line
at any level holds one.

**Supervision.** A helper that ends is restarted after 1 s, then 2, 4, … up to 30 s; five restarts
within a minute make Skarn give up and the panel shows its "unavailable" states. While one restarts,
Skarn keeps what it last knew: the tray dims, controls are disabled and the notification history is
kept; the state is fresh again about a second after the restart. A helper that does not answer, or
sends something invalid, is terminated and restarted the same way. A helper **built from a
different tree** than Skarn (its build id differs) is refused: rebuild both. A missing binary is
logged once, with where it looked. Startup does not wait for a helper except to let it claim its
D-Bus names first, at most two seconds (so `[general] startup` programs that wait for the
notification name find it).

**D-Bus names** are asked for without queueing and never taken from another owner: the helper claims
`org.freedesktop.Notifications` and `org.kde.StatusNotifierWatcher` (the latter's host name too),
skarn-auth the polkit agent registration. A name someone else holds is reported as taken (the panel
shows "Handled by another program"), and claimed when it is freed. The tray is the exception: next to
another program's `org.kde.StatusNotifierWatcher` the helper is a host of that watcher and the panel shows its
items itself, so there is nothing to say. No D-Bus activation file is installed
for any of them.

## Files the panel keeps

Written by the helper, directories 0700 and files 0600, each atomically, and never by the config:

| Path | Content |
|------|---------|
| `$XDG_STATE_HOME/skarn/panel/notifications.json` | the notification history |
| `$XDG_STATE_HOME/skarn/panel/favourites.json` | the launcher's favourites (or `favourites_file`) |
| `$XDG_STATE_HOME/skarn/panel/prefs.json` | Do Not Disturb, the chosen wallpaper, the launcher's size, the pinned apps, the port-import marker |
| `$XDG_STATE_HOME/skarn/panel/weather-place.json`, `weather.json`, `rates.xml` | the located place, the last forecast, the exchange rates |
| `$XDG_STATE_HOME/skarn/panel/clipboard/` | the clipboard history: **unencrypted** contents |
| `$XDG_CACHE_HOME/skarn/panel/` | notification images and cover art |
| `$XDG_CACHE_HOME/thumbnails/` | wallpaper thumbnails (freedesktop thumbnail cache) |
| `$XDG_STATE_HOME/skarn/panel-helper.<date>.log` | the panel helper's log (also `journalctl --user -t skarn-panel-helper`); skarn-auth logs to stderr, which is Skarn's own log. `SKARN_PANEL_HELPER_LOG` and `SKARN_AUTH_LOG` set their filters (not `RUST_LOG`) |

A corrupt file is renamed `*.corrupt-<time>` and the service starts empty. Deleting the directory
resets the panel's own state.

## Security and privacy

* **What runs untrusted data** is the panel helper, sandboxed; Skarn only draws (see above). Same-user
  processes are trusted as far as the kernel makes them: they can already read the helpers' files.
* **Launching** is Skarn's own: from the catalogue and your click, logged at `info` like any spawn, with
  an activation token only for a click or key on the panel. Links open only as `http`, `https` or
  `mailto` through `xdg-open`, as an argument, never a shell.
* **The network.** With the panel on, the helper contacts: Open-Meteo (forecast and place lookup) when
  the weather is on; **ipinfo.io** to find your place when `ip_location` is on and you set no place
  or coordinates (the answer is cached in `weather-place.json`; set `place` or turn it off to avoid
  the request); the ECB's daily rates when `currency_rates` is on; and the cover art an MPRIS player
  names when it is an `https` address. `SKARN_PANEL_OFFLINE=1` in Skarn's environment (see
  [the test seams](#the-ipc-the-test-socket-and-the-test-seams)) stops all of it.
* **The clipboard history** holds whatever you copy, unencrypted, until it is deleted or pushed out
  (`persist = false` keeps it in memory; `enable = false` records nothing; password-manager offers
  are never recorded, the primary selection never is).
* **Passwords and PINs.** The helper is non-dumpable (`PR_SET_DUMPABLE 0`) and writes no core file
  (`RLIMIT_CORE 0`), as skarn-auth is, so another process of yours cannot read its memory,
  environment or descriptors through `/proc` or `ptrace`; `comm`, `stat`, `status` and `cmdline` stay
  readable. Landlock lets it write `/dev/rfkill` (the Bluetooth unblock and airplane mode) and nothing
  else new. See [Network and Bluetooth](#network-and-bluetooth).
* **Logs** never hold notification text, clipboard contents, menu labels, the weather place or a
  password at `info` and above.
* **Captures.** The bar, toasts, popups (the power grid, the clipboard manager and the wallpaper
  picker included) and the wallpaper are in screenshots and screencasts; task previews show a
  placeholder; the polkit dialog and the lock screen never are, and a locked output captures as the
  lock colour.
* **Locking** needs skarn-auth to check passwords, and a held lock never needs it to stay held
  ([The lock screen](#the-lock-screen)).

## The IPC, the test socket and the test seams

**IPC.** The five actions above are the panel's whole IPC surface (`skarn msg lock`,
`skarn msg panel-toggle clipboard`, `skarn msg volume +5`, `skarn msg toggle-mute`,
`skarn msg media next`), described in [IPC.md](IPC.md#the-native-panel). `panel-toggle` while the
session is locked answers `input-blocked`; for an output without a bar `no-such-output`.

**The test socket** (`skarn --headless --test-socket PATH`, tests only) has three panel verbs:

| Verb | Does |
|------|------|
| `set-wall-clock` | `unix_ms` or `offset_ms` (neither: the system clock again), `utc_offset_s`, `frozen`: sets the panel's clock, so no test depends on the time of day |
| `panel-layout {output}` | the bar's rectangle, every anchor (`key`, `rect`, `label`, `state`), the open popups and toasts and the lock's phase, as the next paint shows them; `no-panel` with the panel off |
| `panel-stats` | counters (frames, layouts, timer wake-ups, last damage, images, the link's packets) and both helpers' state, pid, restarts and per-service states; `no-panel` with the panel off |
| `damage-stats` | (not the panel's: every output's) frames rendered, submitted and empty, the area painted and scissored, and why each render ran; `{"reset": true}` zeroes them after reading |
| `dialog` | the polkit dialog's state, for the scenarios that read it |

**The test seams**, read once at start; none grants anything a same-user process could not do
already.

| Variable | Read by | Effect |
|----------|---------|--------|
| `SKARN_PANEL_HELPER`, `SKARN_AUTH_HELPER` | Skarn | the helper binaries, relative to Skarn's start directory, never `PATH` |
| `SKARN_PANEL_OFFLINE=1` | panel helper | no network request of any kind (`file://` fixtures only) |
| `SKARN_PANEL_WEATHER_URL`, `SKARN_PANEL_GEO_URL`, `SKARN_PANEL_GEOCODE_URL`, `SKARN_PANEL_RATES_URL` | panel helper | fixture URLs, which may be `file://` or `http://127.0.0.1` |
| `SKARN_PANEL_GPU_STATS=<command>` | panel helper | a command printing `util,used_mib,total_mib` per sample |
| `SKARN_PANEL_PROC=<dir>` | panel helper | `stat` and `meminfo` from this directory instead of `/proc` |
| `SKARN_PANEL_QALC=<path or none>` | panel helper | the `qalc` binary, or none |
| `SKARN_PANEL_RFKILL=<file>` | panel helper | a file that stands in for `/dev/rfkill`: read as rfkill events, and a write appends one; the sandbox lets the helper write it |
| `SKARN_PANEL_BT_SYSFS=<dir>` | panel helper | a directory that stands in for `/sys/class/bluetooth` |
| `SKARN_PANEL_DUMPABLE=1` | panel helper | keep the helper dumpable, so that a test reads its `/proc/<pid>/environ` (the headless suite sets it) |
| `SKARN_PANEL_HELPER_LOG`, `SKARN_AUTH_LOG` | the helpers | their log filters |
| `SKARN_AUTH_POLKIT_SOCKET`, `SKARN_AUTH_POLKIT_HELPER` | skarn-auth built with `--features test-seams` | a fake polkit agent-helper socket or binary; ignored otherwise, and `make install` refuses such a build |

`skarn-auth --build-info` and `skarn-panel-helper --build-info` print
`<name> <version> build=<hex> test-seams=<yes|no>`. The end-to-end suite runs the whole panel in a
private session with private buses (`make e2e`; [e2e/README.md](../e2e/README.md)); `skarn --ui-preview
DIR` draws its scenes from a fixture, checks them against `tests/golden/panel/` and writes PNGs. What
only the real machine shows is [S2-TTY-CHECKLIST.md](S2-TTY-CHECKLIST.md).

## Coexistence with other programs

| Situation | What happens |
|-----------|--------------|
| `panel = false` | S1, untouched: the port, waybar, mako and the rest work as before |
| `panel = true` with `qs -c skarn` still in `startup` | the helpers claim the notification, tray and polkit names first, so the port's notification server and polkit agent fail to register, and its tray is a second host; both draw a bar at the bottom (the port's over the native one, windows avoid both); both locks are `ext-session-lock`, whichever locks first holds |
| another notification daemon or polkit agent | whoever owns the name first keeps it; the panel says "Handled by another program" |
| an idle daemon (`swayidle`, `hypridle`) | both run; `[idle] lock_after` and `screen_off_after` already do the job, so drop the daemon |
| a wallpaper setter (`swaybg`, `hyprpaper`) | it covers Skarn's wallpaper, which is drawn below the background layer |
| a clipboard history (`cliphist`) | it keeps its own; the panel's is separate |
| `panel` switched off while a program runs | the helpers release their names; a program that lost a name to the panel does not retry until it restarts |

## Moving from the Quickshell port

1. **Config.** Set `[general] panel = true`. Remove `"qs -c skarn"`, the `wl-paste --watch cliphist
   store` watchers and any polkit agent from `startup`. Keep lines such as `gdbus wait --session
   --timeout 30 org.freedesktop.Notifications && arch-update --tray` (the helper claims the name they
   wait for). Remove `[lock] recovery = "qs -c skarn"`.
2. **Binds.** Delete the rofi `"Super+Space"` bind (or the port's `qs -c skarn ipc call launcher
   toggle`): the panel's defaults are a tap of `Super`, `Super+C`, `Super+L` and `Super+W` and the media
   keys. Add `"Super+A" = { panel-toggle = "control-centre" }` if you want it. `Print` stays S1's.
3. **Settings.** The port's weather place and search URL become `[panel.weather] place` (or
   `latitude` and `longitude`), `units` and `[panel.launcher] search_url`; its wallpaper folder
   becomes `[panel.wallpaper] folder`.
4. **State.** At the first start, when Skarn has no state of its own, the panel helper copies the
   port's favourites, Do Not Disturb, wallpaper and weather place from
   `$XDG_STATE_HOME/quickshell/by-shell/*/`, but only when exactly one such directory holds any of
   them, once (`prefs.json` records it), and it never writes the Quickshell directory. With two, it
   imports nothing and logs which; copy by hand.
5. **The clipboard history** is not imported; it starts empty.
6. **Titlebars.** To get the Breeze Dark titlebars, delete the explicit colour lines in
   `[decorations]`.
7. **Going back.** `panel = false` and the old `startup` lines: nothing of the port was changed.

## Troubleshooting

Start with `skarn --check-config` (paths, helpers, PAM file, notes) and Skarn's log
(`RUST_LOG=skarn=debug`, `journalctl --user -t skarn`, `~/.local/state/skarn/`).

| Symptom | Cause and fix |
|---------|---------------|
| The screen seems to redraw completely on hover, tooltips or popups | run `RUST_LOG=skarn::damage=trace skarn` and read the `damage_percent` and `changed` of the frames; `SKARN_DISABLE_PADDING=1` shows what the padding of the element list saves (`docs/ARCHITECTURE.md`, "Damage and frame accounting") |
| Icons are boxes | no Nerd Font: install one, or set `[panel] font` to one that is installed |
| "Panel helper not installed", the launcher stays empty, no tray, no toasts | `--check-config` shows `NOT FOUND`: run `cargo build --workspace` (or `cargo run`), or `make install`, or set `SKARN_PANEL_HELPER` |
| "Panel helper outdated" | the helper was built from another tree than Skarn: rebuild both (`cargo build --workspace`) |
| The panel keeps losing its tray and toasts for seconds | the helper crashes and restarts: read `panel-helper.<date>.log`; after five restarts in a minute Skarn gives up until the next reload |
| No notifications, "Handled by another program" | another daemon (mako, dunst, Plasma's) owns `org.freedesktop.Notifications`: stop it, or `[panel.notifications] enable = false`; the panel claims it when it is freed |
| A `plasma_waitforname` runs and notifications fail after a crash | between a helper crash and its restart the name is free and D-Bus activates Plasma's waiter; it exits once the restarted helper owns the name |
| `Super+L` does nothing, "Locking is unavailable" | skarn-auth cannot check passwords: `/etc/pam.d/skarn-lock` is missing (`sudo make install`, or `pam_config_dir`), skarn-auth is missing, or it failed; the log says which |
| "Unlocking is not configured" on the lock screen | the PAM service file is missing or `pam_config_dir` is unsafe (not owned by root or you, or group/world-writable) |
| The right password is refused | the service checks the account with `pam_unix`: try `su` with the same password; a custom `pam_service` or `pam_config_dir` is checked as it is written |
| Authentication service restarting | skarn-auth was killed; it returns in a second or two and the field resumes; the lock never opens by itself |
| No polkit dialog | another agent is registered (the control centre says so), you are not in a logind session, or `polkit_agent = false` |
| "The Bluetooth service is not running" or "Bluetooth is not installed" | `systemctl enable --now bluetooth` (and install `bluez` and `bluez-utils`); Skarn never starts the daemon |
| No Bluetooth pairing request reaches the popup | another agent (Blueman, `bluetoothctl`'s) is the default, or `[panel.bluetooth] agent = false`: the popup says "handled by another program" |
| The Bluetooth switch does nothing | a hardware switch is off (the card says so); a soft block is cleared by the switch through `/dev/rfkill` (the session user needs write access, which logind's ACL gives) |
| "NetworkManager is not running" or "not installed" | the daemon is not on the system bus (the helper never starts it): `systemctl enable --now NetworkManager`, or install it |
| No password prompt after a wrong password | `[panel.network] agent = false`, or another secret agent (nm-applet, KDE's) holds the registration: the popup says "Password prompts are handled by another program"; the first connection to a secured network still works |
| Wi-Fi networks do not refresh | the popup scans every `scan_seconds` while open (NetworkManager refuses sooner than 10 s); `0` scans only on open and on the rescan button |
| The airplane toggle is missing | `/dev/rfkill` cannot be read by your user (it needs the uaccess ACL that logind sets up on a seat) |
| No volume, "Audio unavailable" | no PipeWire on the session, or the helper cannot reach it; `volume` and `toggle-mute` answer `unsupported` (`audio`) |
| The weather says to set a place, or is stale | no place, coordinates or IP lookup; or no `curl`, no network, or `SKARN_PANEL_OFFLINE` set |
| The calendar starts on Monday whatever I set | `first_weekday` is not honoured yet |
| The wallpaper does not show | `[panel.wallpaper] enable = false`, the folder does not exist (the picker says so), or a wallpaper program covers it |
| `[panel.effects]` blur is not visible | the panel is drawn over the blur: lower the alpha of `panel_background` or `panel_popup_background` (`--check-config` notes an opaque one); `[blur] enabled = false` switches blur off everywhere; see `docs/EFFECTS.md`, "Troubleshooting" |
| A second bar is over or under the panel | a layer-shell bar of your own overlaps the native one; remove it or use `[panel] outputs` to exclude an output |
| Media or brightness keys or `Super+L` do nothing | the panel is off, or your `[binds]` overrides them (`--check-config` notes it) |
