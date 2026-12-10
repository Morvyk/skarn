# 03 — Skarn shell, milestone S2: the panel components

> **Contract.** This draft is amended by `00-contract.md`, whose §0 wins over it. Sections that 00
> overrides start with a **Contract** note naming the amendment; everything else stands as
> written. Package ids, dependencies, lanes, hot files and waves are 00 §2's; decisions to revisit
> are settled in 00 §0.3.

Design document for area **CMP** (every panel component, drawn by Skarn on the UI kit from the
helpers' data). Written for the S2 contract (`00-contract.md`, to be written from this and the
other area documents); house style of `docs/design/shell/00-contract.md` and
`docs/design/portal/00-contract.md`. Nothing in the repository, the user's files or the session
was changed to write it; Skarn and `qs` were not started.

**Sources.** The user's prompt (`/mnt/HDD/Documents/Notes/qs_prompt.txt`, **P**), the user's S2
decisions in the task brief (**U**), the research reports `target/shell-reports/s2/`
`ux-spec.md` (**UX**), `kit-renderer.md` (**KR**), `helper-services.md` (**HS**) and
`architecture-protocol.md` (**AP**), the Quickshell port `~/.config/quickshell/skarn` @ `6f124e9`
(**Q**, read-only, the behavioural reference), KDE Plasma 6 (**K**, via UX). Precedence: **U > P >
UX's recommendations > Q > K** (UX §0). Code claims are `file:line` at `main` @ `91738dd`.

**Other areas this document leans on** (their documents are written in parallel; names below
are this document's working names, and the contract reconciles them):

| Area | Owns | This document uses |
|---|---|---|
| **KIT** (01, kit and scene) | kit primitives (`Image`, `Shape`, `Svg`, `Paragraph`, measurement), widgets (slider, tabs, menu, dropdown, tooltip, text field secret mode), scene bands (bar, popup, toast, wallpaper), `PointerTarget::Shell`, popup grab and keyboard routing, reserved zone, animation clock, wall-clock scheduler and `set-wall-clock` test verb, `--ui-preview` extension points | §5.1 lists exactly what is consumed |
| **PROTO** (02, private protocol) | `skarn-panel-proto` crate: framing, `Hello`, `Snapshot/Upsert/Remove/Done`, `ImageDefine`, `Req/Reply/Event`, `PanelModel` replica, `HelperSupervisor`, image cache | §7 lists the payloads the components need, field by field |
| **HELP** (02, `skarn-panel-helper`) | D-Bus services, PipeWire, network, stats, catalogue, clipboard store, wallpaper scan and decode, logind | the payloads of §7 as their producer |
| **AUTH** (02, `skarn-auth`) | PAM conversation, polkit agent | §7.12 |

Where this document needs something a sibling area might also specify, it says so and marks it
**(consumed; if absent, CMP.n adds it)**, so no package is left without an owner.

---

## 0. Decisions

Decisions are binding for this area; **[revisit]** marks the ones the user may want to change
(§14 collects them). `C` ids are this document's.

### 0.1 Architecture of the components

> **Contract (00):** C2's lock row is overridden (L3, A10): the whole lock UI is in the secure
> band and never captured; there is no dots-in-overlay split.

* **C1 Components are models, not actors.** Each component is a plain Rust struct with a pure
  `layout(cx) -> Frame` and input handlers that return a list of `Intent`s (§5.3). Only
  `Skarn::panel_apply` (main thread) turns intents into effects (a helper request, an action, a
  spawn, a selection, a focus change). No component holds `&mut Skarn`, a socket or a timer, so
  every component is unit-testable with a made-up model and clock (the pattern of
  `src/ui/mod.rs:70-78`, time as an argument).
* **C2 Where each component is drawn** (KR §3.1; AP §8):

  | Component | Host | In captures | Over fullscreen |
  |---|---|---|---|
  | Bar | KIT **bar band**: scene, after `layer_elements(ABOVE)`, before windows, non-fullscreen branch only (`src/backend/render_elements.rs:687`, KR §3.1) | yes | no (covered) |
  | Bar popups: launcher, calendar, notification history, mixer, control centre, task preview, task menu, tray menu, overflow | KIT **popup band**: scene, above the top layer; also drawn in the fullscreen branch while a popup is open on that output | yes | yes, when opened by a key (the bar is hidden then) |
  | Toasts | KIT **toast band**: scene, non-fullscreen branch only | yes **[revisit]** | never (P) |
  | Clipboard manager, power grid, polkit dialog, wallpaper picker | the modal manager, `Dialog`s (`src/ui/mod.rs:434`): overlay, never captured | no | yes |
  | Lock screen | the lock branch of the scene (`src/backend/render_elements.rs:703`), password dots in the overlay path | lock UI yes (as S1: output captures show the lock screen), dots no | — |
  | Wallpaper | KIT **wallpaper band**: scene, below `BELOW` layers | yes | no |

* **C3 One source of truth per fact.** Window, workspace, focus, fullscreen, lock and output facts
  come from Skarn directly (a `DeskView` rebuilt when dirty, §5.2), never from the helper. World
  facts (apps, tray, notifications, audio, players, stats, weather, clipboard entries,
  wallpapers, power capabilities) come only from the `PanelModel` replica (PROTO). Timers that
  decide what the user sees (toast durations, ages, clock, idle lock) are Skarn's (HS §17 Q1: Skarn).

### 0.2 Configuration and look

> **Contract (00):** A4: the accent is `[decorations] accent` (not `panel_accent`). A3: `height`
> is 32…96 and an error outside; `workspaces` is `workspace_pills`.

* **C4 `panel = true/false`** is `[general] panel`, default **false** (S1 behaviour unchanged for
  every existing config; `false` draws nothing, starts no helper, reserves no zone). The panel's
  own options are the new table `[panel]` and its sub-tables (§2). *(Consumed; the contract may
  move the switch to `[panel] enable`; nothing here depends on its spelling.)*
* **C5 Colours live in `[decorations]`** as new `panel_*` keys defaulting to Breeze Dark
  (`/usr/share/color-schemes/BreezeDark.colors`, read for this document: Window
  `32,35,38` = `#202326`, Header `41,44,48`, Selection `61,174,233` = `#3daee9`, ForegroundNormal
  `#fcfcfc`, ForegroundInactive `#a1a9b1`, Negative `#da4453`, Neutral `#f67400`, Positive
  `#27ae60`; the port's `common/Theme.qml:13-27` uses the same values). Alphas as the port's
  (Skarn has no blur, Q QD13). §2.3 lists every key.
* **C6 The titlebar defaults also move to Breeze Dark** **[revisit]**: the user said "inside the
  decorations section with defaults to breeze dark", read as the section's defaults. New defaults
  of the existing keys (`src/decor/mod.rs:136-157` today): `active_background = "#272c31"`,
  `inactive_background = "#202428"` (Breeze `[WM] activeBackground`/`inactiveBackground`),
  `active_text = "#fcfcfc"`, `inactive_text = "#a1a9b1"`, `active_border = "#3daee9"`,
  `inactive_border = "#202428"`, `close_hover = "#da4453"`, `button_hover` unchanged
  (`#ffffff28`). Skarn's dialogs follow (their `Theme` is built from these keys,
  `src/ui/kit/mod.rs:143-162`), so the whole desktop reads as one Breeze Dark scheme.
  **The user's own file sets every one of these keys explicitly** (`~/.config/skarn/config.toml`
  `[decorations]`), so nothing changes for them until they delete those lines; the panel keys are
  new, so the panel is Breeze Dark at once.
* **C7 Font:** `[panel] font = "JetBrainsMono Nerd Font"`, `font_size = 13.0` (logical px; the
  user's "10 pt" at 96 dpi, the port's `Theme.fontSize: 13`, `common/Theme.qml:9`). Every icon
  glyph (Nerd Font PUA) is drawn with this family explicitly (KR §1.3: PUA fallback unverified).
  Type scale, from the port's sizes: `caption` 11, `body` 13, `title` 16, `glyph` 16 (panel
  icons), `glyph_small` 14, display 20 / 22 / 30 / 56 / 120; line height 1.25× (the kit's
  `LINE_HEIGHT_SCALE`, `src/ui/kit/mod.rs:101`).
* **C8 The bar** is 46 px tall (`[panel] height`, clamped 30..=96), anchored bottom, full output
  width, no margins or radius, one per output, identical content on every output (every app of
  every output: Q `Windows.apps` is global; UX §1.5), background `panel_background`, a 1 px
  `panel_border` line along its top edge (Q `bar/Bar.qml:42-48`). It reserves an exclusive zone of
  its height at the bottom (KIT).
* **C9 Item order (U):** left: launcher, workspace pills, divider, opened apps; right: system tray,
  divider, notifications, mixer, control centre, clock (the rightmost). Workspace pills are on by
  default (`[panel] workspaces = true`).

### 0.3 Behaviour

> **Contract (00):** C13 → A15 (minute unless seconds are shown). C16 → A18 (`expire_timeout`
> ignored by default). C24, C25 → A10, A11 and `[idle]` (A3). C11 stands (L2).

* **C10 Popups.** One bar popup at a time (Q `common/Popups.qml`); opening one closes the other.
  Anchored above the owning button, bottom edge 5 px above the bar, centred on the button and slid
  to stay ≥ 8 px from the output's edges (UX §1.4); the **launcher** is the same rule (Kickoff
  style, U), which puts it at the output's left edge + 8 px. Clicking the owner again closes it;
  clicks on the bar reach the bar while a popup is open (switching popups is one click); a click
  anywhere else closes the popup and is consumed (xdg_popup semantics, KR §3.6). Esc closes. The
  keyboard focus returns to where it was. Task previews are the exception: they never take the
  keyboard and do not close other popups' owners' state (§6.4.3).
* **C11 Default binds with `panel = true`.** S1's default set (`src/config/mod.rs:817-860`) stays
  universal and unchanged. When the panel is on and `[general] default_binds = true`, a second
  default layer is merged after it and before `[binds]` (chord by chord, as today,
  `src/config/mod.rs:911`):

  | Chord | Action | Flags |
  |---|---|---|
  | `Super+Space` | `{ panel-toggle = "launcher" }` | |
  | `Super+C` | `{ panel-toggle = "clipboard" }` | |
  | `Super+L` | `"lock"` | |
  | `Super+W` | `{ panel-toggle = "wallpaper" }` | |
  | `XF86AudioRaiseVolume` / `XF86AudioLowerVolume` | `{ volume = "+5" }` / `{ volume = "-5" }` | `repeat`, `when-locked` |
  | `XF86AudioMute` | `"toggle-mute"` | `when-locked` |
  | `XF86AudioMicMute` | `{ toggle-mute = "input" }` | `when-locked` |
  | `XF86AudioPlay`, `XF86AudioPause` / `XF86AudioNext` / `XF86AudioPrev` | `{ media = "play-pause" }` / `"next"` / `"previous"` | `when-locked` |

  None of these chords is an S1 default (verified against `DEFAULT_BINDS`). `Super+A` (the
  port's control-centre key) is **not** a default (not in the prompt) **[revisit]**. Note for
  the user: their `[binds]` has `"Super+Space" = { spawn = "rofi -show drun" }`, which overrides
  the launcher default chord by chord; it must be deleted to get the native launcher.
* **C12 New actions** (skarn-ipc `Action`, §3): `lock` (class `session`), `panel-toggle`,
  `volume`, `toggle-mute`, `media` (class `window`). With the panel off they answer
  `ErrorCode::Unsupported` with `data.feature = "panel"`. There is **no `unlock` action**.
* **C13 The clock ticks once a second** (the wall-clock scheduler, KIT), aligned to the second
  boundary, always while the panel is on and some output is lit. A tick that changes nothing
  visible renders nothing (§8). A jump of the wall clock (resume, NTP, time-zone change) is caught
  by the next tick.
* **C14 Task buttons** keep the port's behaviour: left click focuses the app's most recent window,
  or cycles to its next window when the app is focused; middle click closes the focused or latest
  window (Q `bar/TaskButton.qml:82-89`). The indicator is drawn along the **bottom** edge (KDE for a
  bottom panel) **[revisit]**. The menu gains **New window** (KDE) **[revisit]** and keeps **Force
  kill** (Q).
* **C15 Hover previews** are Skarn's off-screen window thumbnails (`src/capture/views.rs:434`,
  `ThumbnailSpec`), drawn from each window's own scene (no overlap, minimised and hidden windows
  included). `MAX_THUMBNAIL_FPS` (`src/capture/views.rs:409`, 15 today) becomes **30**, and the
  screencast picker keeps 15 explicitly (`src/ui/thumbs.rs:159`), so previews are "video-ish" at
  30 fps and the picker's cost does not change.
* **C16 Toasts:** Skarn owns every toast timer. Duration = HS §3 reading-time formula (§6.6.4).
  An app's `expire_timeout > 0` can only lengthen it **[revisit]**; critical toasts never time out.
  While the focused output shows a fullscreen window, no toast shows: a new one goes straight to
  the history, a showing one is hidden at once (it stays in the history); critical ones included
  (P "never") **[revisit]**.
* **C17 Notification actions:** the action key `default` is never a button; it makes the whole card
  clickable. A notification whose only action has an empty label is treated the same (P, Q
  `services/NotifEntry.qml:24-26,34`). All other actions are buttons with their labels.
* **C18 Tray:** every item is shown, `Passive` ones included (Q) **[revisit]**; submenus cascade
  to the side (a "very standard" tray, K) **[revisit]**.
* **C19 Mixer:** sliders 0–100 % (no over-amplification) **[revisit]**; Output row above Input (Q
  and K; order not semantic in P); the popup opens on the Mixer tab each time.
* **C20 Control centre** exactly as P: clock card (doughnut clock, pretty date, power button in its
  top-right corner, UX §8.2 D8), weather card, then two squares: media (left), system monitor
  (right, columns CPU over RAM | GPU over VRAM, P over Q's rows, UX D9). Weather backgrounds are
  bundled SVGs rendered by Skarn (trusted, `include_bytes!`); album art arrives decoded **and**
  pre-blurred from the helper (a 64 px box-blurred copy), which Skarn scales up bilinearly.
* **C21 Power grid:** a 3×2 grid Lock, Log out, Sleep / Hibernate, Reboot, Shut down; Hibernate only
  when logind says it can; Log out, Reboot and Shut down need a second press within 3 s; Sleep and
  Hibernate lock first (UX §8.7).
* **C22 Calendar:** "very standard" (P): full date header, month navigation, ISO week numbers,
  Monday first; the port's big HH:MM:SS header and year progress are dropped **[revisit]**.
* **C23 Clipboard:** the helper stores, Skarn feeds (HS §13, AP §6). Offers carrying the mime type
  `x-kde-passwordManagerHint` are never recorded. The manager is a modal overlay (never
  captured). Wiping all needs a second press within 3 s (K).
* **C24 Lock screen:** Skarn is its own locker (`LockPhase::Internal`, §6.11): a new phase of the
  S1 state machine with the same "locked when every output presented a locked frame" guarantee.
  Unlock only through PAM success reported by `skarn-auth`. **Fail closed**: an unavailable auth
  helper leaves the session locked; the S1 recovery paths apply (§6.11.6). logind `Lock` and
  `PrepareForSleep` lock the session; logind `Unlock` is ignored **[revisit]**.
* **C25 Idle:** lock after 300 s and switch outputs off after 600 s without user activity
  (`[panel.idle]`), using S1's activity clock (`Skarn::last_activity_ms`, `src/idle.rs:285`), its
  inhibition rule (`src/idle.rs:193-197`) and output power (`Skarn::set_all_outputs_power`,
  `src/power.rs:379`). Visible idle inhibitors postpone both (before the lock; while locked
  inhibitors do not count, as S1's rule says).
* **C26 Polkit dialog:** a modal `Dialog` over a 35 % scrim; requests queue; while the session is
  locked it waits (the modal manager already suspends dialogs while locked, `src/lock.rs:8-9`).
* **C27 Wallpaper:** with `panel = true` Skarn draws the wallpaper in its own band **below** the
  background layer. A layer-shell wallpaper client (swaybg, the port's `Background`) is therefore
  drawn over it and wins where it covers: no special case, no fight. The helper scans, thumbnails
  and decodes (untrusted images); Skarn only uploads sealed RGBA memfds. The choice is persisted
  by the helper; without one, `panel_desktop` colour. Changing it cross-fades over 400 ms.
* **C28 D-Bus singletons taken by another program** (Quickshell still running, mako, another
  polkit agent): the affected component shows "Handled by another program" and stays inert (AP §8;
  UX §16).
* **C29 Strings:** every user-visible string is in `src/panel/strings.rs`, British spelling (S1
  §1.5), as `src/ui/strings.rs` does for the dialogs.
* **C30 Multi-output** (UX §1.5): a panel per output; click-opened popups on the clicked panel;
  key-opened bar popups (launcher, control centre, …) on the focused output; toasts on the focused
  output; clipboard manager under the pointer; wallpaper picker, polkit dialog and power grid on
  the focused output (the power grid's scrim on every output); lock on every output. An output
  that goes away closes its popups; toasts move to the new focused output.

---

## 1. Global rules for components

### 1.1 Threading

* Everything in this document runs on the main thread **except** what S1 and the helpers already
  run elsewhere: image decoding and icon lookups (the `skarn-icons` thread and the helper), text
  and shape rasterisation where KIT puts it, and thumbnails (the capture subsystem). No component
  performs I/O, waits for a reply or sleeps (S1 contract §1.1).
* Replies from helpers arrive as `PanelModel` changes or `Event`s at the next `Done`; a component
  that waits for one (a tray menu, a launch argv, a calc answer, a PAM result) keeps a *pending*
  state and shows it (spinner after 100 ms, AP §4.6) and gives up after the deadline in §10.
* Per-turn: one new step `panel_refresh` in the per-turn list after `idle_refresh` and before
  `ipc_refresh` (S1 §1.1 order, `src/backend/mod.rs:269-293`). It returns at once unless
  something is dirty; it rebuilds the `DeskView` when a hook marked it dirty, relayouts the
  components whose inputs changed and schedules repaints of the outputs whose frames changed.

### 1.2 Performance rules

> **Contract (00):** A15: the clock does not tick every second when nothing shows seconds. A6:
> `ToHelper::Visible` is `ToHelper::Watch(WatchSet)`.

* **Idle panel costs nothing**: no render, no relayout, no helper traffic. The only wakeup is the
  1 Hz clock tick (C13), which compares the minute string and returns (budget < 20 µs).
* A component relayouts only when an input to its `layout` changed (model generation, `DeskView`
  generation, hover/press state, wall-clock second it displays, theme generation). The kit's
  painter damages only changed elements (`src/ui/kit/paint.rs:10-20`).
* Anything animated or ticking runs only while visible on a lit output where it is not covered by
  fullscreen, and damages only its own rectangle (§8 lists each).
* The helper is told which popups are visible (`ToHelper::Visible`, AP §4.4) so it samples stats
  only while the control centre is open and fetches art only for shown players.

### 1.3 Input rules

* The bar never takes the keyboard. Popups with a text field or list navigation (launcher,
  history, mixer, control centre, calendar, tray menu, task menu) take it while open; the task
  preview never does.
* Buttons: left, middle, right and wheel reach components (`PanelActivation`, §5.3). Right click
  opens context menus on press release; drags capture the pointer while pressed (sliders).
* Hover delays: tooltips 500 ms, task preview 300 ms open / 250 ms grace close, tray submenu 200 ms
  (UX §1.3, §3.3, §5).
* Synthetic input (IPC pointer/key actions, the typist) reaches the bar and popups like any
  input, **except** the lock screen, the polkit dialog and the power grid, which only take physical
  input (S1 synthetic gate, contract §1.2: "nothing a client sends can click, type into or dismiss
  Skarn's dialogs or the lock screen").

### 1.4 Visual tokens

> **Contract (00):** A4: the `accent` token reads `[decorations] accent`; every other key stands.

`PanelTheme` (KIT builds it from §2; this document fixes its fields):

| Token | Key | Default | Use |
|---|---|---|---|
| `bar` | `panel_background` | `#202326f0` | bar fill |
| `popup` | `panel_popup_background` | `#202326f5` | popups, toasts, dialogs of the panel |
| `card` | `panel_card` | `#ffffff0d` | cards, tiles, fields |
| `card_hover` | `panel_card_hover` | `#ffffff1a` | hover |
| `card_active` | `panel_card_active` | `#3daee940` | selection, open button, current tab |
| `border` | `panel_border` | `#ffffff14` | bar top line, card edges |
| `divider` | `panel_divider` | `#ffffff1a` | dividers, slider and ring tracks |
| `text` | `panel_text` | `#fcfcfc` | text |
| `subtext` | `panel_subtext` | `#a1a9b1` | secondary text |
| `accent` | `panel_accent` | `#3daee9` | progress, today, focus ring, current workspace |
| `on_accent` | `panel_on_accent` | `#1b1e20` | text on accent |
| `negative` | `panel_negative` | `#da4453` | danger, urgent, errors, critical |
| `neutral` | `panel_neutral` | `#f67400` | warnings, stale weather, dial 60–85 % |
| `positive` | `panel_positive` | `#27ae60` | spare (charging, success) |
| `desktop` | `panel_desktop` | `#1b1e20` | behind the wallpaper, lock background without one |
| scrims | — | black 35 % (polkit, weather card), 45 % (album art), 60 % (power grid) | |
| radii | — | 6 cards, 4 buttons and cells, 12 power tiles, pill for the lock field | |
| gap | — | 10 | between cards |

Sizes are logical px at scale 1 (the user's DP-1 is 2560×1440 logical at 1.5,
`~/.config/skarn/config.toml` `[outputs."DP-1"] scale = 1.5`).

### 1.5 Shared panel-button look (UX §1.3)

Every bar button is a full-height hit target (46 px; the screen edge counts), with a visible
32 px tall highlight (radius 4) centred in it: transparent → `card_hover` on hover → plus a
`0x30` stronger overlay while pressed → `card_active` while its popup is open. Colour transitions
120 ms (KIT animation clock). Tooltips: 500 ms after hover, a bubble 5 px above the bar, `body`
text, `popup` fill, radius 4, 6×4 px padding; hidden on press, on leave and while the item's
popup is open.

---

## 2. Configuration

> **Contract (00):** A3 and 00 §1.3 are the configuration: `[panel]` gains 04's and 01's keys,
> `[panel.idle]` is `[idle]`, `[panel.lock]` is `[lock]` with `pam_service = "skarn-lock"`, toast
> times are in seconds. The keys and `[decorations]` are CFG.1's.

S1 conventions apply (contract §1.3): `#[serde(default, deny_unknown_fields)]`, `Serialize`
mirrors `Deserialize`, errors name line and column, `config.example.toml` and `--check-config`
gain one section and one line per table.

### 2.1 `[general]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `panel` | bool | `false` | Skarn draws the panel, its popups, toasts, lock screen and wallpaper, and runs `skarn-panel-helper` and `skarn-auth`. Reload applies it: turning it off closes every panel surface, stops both helpers, frees the zone; an internal lock in progress stays (it is never ended by a reload). |

### 2.2 `[panel]` and sub-tables (`src/panel/config.rs`)

```toml
[panel]
height = 46                       # 30..=96
font = "JetBrainsMono Nerd Font"  # family for text and Nerd glyphs; "" = fontconfig monospace
font_size = 13.0                  # logical px (10 pt); 8.0..=32.0
workspaces = true                 # workspace pills next to the launcher
clock_format = "24h"              # "24h" only in S2 (P: HH:MM); key reserved for "12h"

[panel.launcher]
search_url = "https://duckduckgo.com/?q=%s"   # %s = percent-encoded query; must contain %s
terminal = "${TERMINAL:-kitty} -e"            # prefix for Terminal=true entries (shell words)

[panel.notifications]
history_limit = 200               # 10..=1000 entries kept (the helper persists them)
toast_min_ms = 4000               # reading-time clamp (§6.6.4)
toast_max_ms = 20000

[panel.weather]
place = ""                        # "Stockholm"; empty = latitude/longitude, else IP lookup
latitude = nan                    # both set = used as is (nan = unset)
longitude = nan
units = "celsius"                 # "celsius" | "fahrenheit"

[panel.wallpaper]
enable = true                     # Skarn draws the wallpaper (panel = true only)
folder = ""                       # scanned recursively; "" = $XDG_PICTURES_DIR/Wallpapers

[panel.clipboard]
enable = true                     # record the clipboard history
max_entries = 500                 # 10..=5000
ignore_apps = []                  # app ids whose selections are never recorded

[panel.idle]
lock_after = 300                  # seconds of no activity before locking; 0 = never
screen_off_after = 600            # seconds before outputs switch off; 0 = never

[panel.lock]
pam_service = "skarn"             # /etc/pam.d/<name> (see 02/AUTH for the shipped file)
```

* Validation: `search_url` without `%s` is an error; `terminal` must shell-split; `lock_after` and
  `screen_off_after` ≤ 86400, and `screen_off_after` < `lock_after` is allowed (screens go off
  first, the lock comes later: as the user configured).
* `latitude`/`longitude`: `f64`, `NaN` = unset (TOML has `nan`); both or neither; ranges
  −90..=90, −180..=180.
* Reload: sizes, font and colours restyle at once (theme generation); `[panel.launcher]`
  applies to the next search/launch; `[panel.weather]`, `[panel.wallpaper] folder`,
  `[panel.clipboard]` and `[panel.notifications] history_limit` are forwarded to the helper
  (`ToHelper::Config`, PROTO); `[panel.idle]` re-arms the idle timer; `[panel.lock] pam_service`
  applies from the next attempt.
* The user's values (for the TTY checklist, not a default): `folder =
  "/mnt/HDD/Pictures/Wallpapers"` (P names `/mnt/STORAGE/Pictures/Wallpapers/`, which does not
  exist; UX §12, D11).

### 2.3 `[decorations]` additions (`src/decor/mod.rs`, `DecorationsConfig`)

The fifteen `panel_*` keys of §1.4, type `Rgba` (`#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`,
`src/decor/image.rs:36-55`), `""` keeping the default as every `[decorations]` colour does
(`src/config/mod.rs:727`). Unlike the dialog `Theme` (which forces opaque cards,
`src/ui/kit/mod.rs:146-147`) the panel keeps each colour's alpha. Plus the C6 change of eight
existing defaults, with `config.example.toml` and the default-config test
(`src/config/mod.rs:2134`) updated.

---

## 3. Actions (`ipc/src/action.rs`, `src/ipc/actions.rs`)

> **Contract (00):** A5 as written, plus A11: `lock` answers `unsupported` with `feature = "auth"`
> when locking is refused.

| Action | Fields (primary in bold) | Class | Semantics |
|---|---|---|---|
| `lock` | – | session | Locks the session with Skarn's lock screen (§6.11). Already locked (any locker): `ActionReply` ok, nothing happens. Panel off: `Unsupported{feature:"panel"}`. |
| `panel-toggle` | **`popup`**: `launcher` \| `calendar` \| `notifications` \| `mixer` \| `control-centre` \| `clipboard` \| `wallpaper` \| `power`; `output`: `OutputRef` = `"focused"` | window | Opens the popup on that output's panel (clipboard: at the pointer, C30), or closes it if it is open there. While locked: `InputBlocked{reason:"locked"}`. |
| `volume` | **`change`**: string `"+N"`, `"-N"` (percent points, 1..=100) or `"N"` (0..=100); `target` = `"output"` \| `"input"` | window | Default sink/source volume, clamped 0..=100 %; unmutes on a raise. |
| `toggle-mute` | **`target`** = `"output"` \| `"input"` | window | Default sink/source mute. |
| `media` | **`command`**: `play-pause` \| `next` \| `previous` \| `stop` | window | The preferred player (§6.8.5 rule). No player: ok, nothing. |

* Written forms follow S1 §1.4: `"lock"`, `{ panel-toggle = "launcher" }`, `{ volume = "+5" }`,
  `{ toggle-mute = "input" }`, `{ media = "next" }`; `skarn msg panel-toggle launcher`.
* `volume`/`toggle-mute`/`media` with the helper down or audio unavailable: `Unsupported` with
  `data.feature = "audio"` / `"media"`; these are `when-locked` in the defaults (C11), and the
  key filter already lets `when-locked` binds fire while locked (`src/input.rs:387-405`).
* OSD: a volume change by a key shows no OSD in S2 (not in P); the mixer button's `NN%` updates.
  **[revisit]**

---

## 4. Module layout

> **Contract (00):** A2: `config.rs` is CFG.1's; the feed is `src/panel/core/clipboard.rs`
> (CORE.4) and the manager `src/panel/clipboard.rs`; `seat_tests.rs` is TEST.4's `testkit.rs`;
> `preview_scenes.rs` is `preview.rs`; there is no `coalesce.rs`; `apply.rs` is created by CORE.2;
> the per-turn step is CORE.2's.

```
src/panel/                     (KIT creates mod.rs, host.rs, theme.rs, config glue; CMP adds the rest)
  component.rs     CMP.1  Component/Popup traits, Intent, PanelActivation, PopupId, Cx
  desk.rs          CMP.1  DeskView (windows, workspaces, outputs, focus, fullscreen, lock) + builder
  config.rs        CMP.1  [panel] tables (§2.2)
  strings.rs       CMP.1  every user-visible string (appended per component, (A))
  apply.rs         CMP.1  Skarn::panel_apply(Intent) — the only place intents become effects
  bar.rs           CMP.1  the bar's layout: item order, widths, dividers, overflow slot
  tooltip.rs       CMP.1  tooltip texts and timing per bar item
  clock.rs         CMP.3  clock text, tooltip, WallTime formatting helpers (ordinals, ISO weeks)
  calendar.rs      CMP.3  calendar popup and its pure month model
  workspaces.rs    CMP.4  workspace pills
  tasks/mod.rs     CMP.5  grouping, order, indicator, clicks, overflow
  tasks/menu.rs    CMP.5  task context menu
  tasks/preview.rs CMP.6  hover preview: thumbnails, audio rows, player rows
  tasks/matching.rs CMP.6 stream and player ↔ app matching (pure)
  launcher/mod.rs  CMP.7  launcher popup, panes, grid, result strip, keys
  launcher/search.rs CMP.7 ranking (pure), percent-encoding, web URL
  tray/mod.rs      CMP.8  tray cells, clicks, scroll, tooltips
  tray/menu.rs     CMP.8  DBusMenu tree → cascading kit menus
  notifications/mod.rs   CMP.9 history popup, panel button, DND
  notifications/toasts.rs CMP.9 toast stack, timers, shrinking line, suppression
  notifications/rules.rs  CMP.9 age labels, reading time, click rule (pure)
  mixer.rs         CMP.10 mixer popup (Mixer, Devices tabs), panel button, coalescer use
  control_centre/{mod,clock_card,weather,media,monitor}.rs  CMP.11
  power_grid.rs    CMP.11 the fullscreen power grid (a Dialog)
  clipboard/mod.rs CMP.12 clipboard manager (a Dialog)
  clipboard/feed.rs CMP.12 selection → helper feed, restore → owned selection
  wallpaper/mod.rs CMP.13 wallpaper textures per output, cross-fade (band content)
  wallpaper/picker.rs CMP.13 wallpaper picker (a Dialog)
  lock_screen.rs   CMP.14 lock UI, password field state, auth conversation
  idle.rs          CMP.14 idle lock and screen-off timers (pure decisions + one calloop timer)
  polkit.rs        CMP.15 polkit dialog (a Dialog) and its queue
  preview_scenes.rs CMP.1 (+ (A) per component) --ui-preview panel scenes with a fixture model
  seat_tests.rs    CMP.1 (+ (A)) in-process seat harness scenarios with a fake helper peer
  fixtures.rs      CMP.1  fixture PanelModel + DeskView for unit tests and previews
data/weather/*.svg CMP.11 ten bundled backgrounds (clear-day … thunderstorm)
e2e/tests/panel.rs CMP.1 creates; every CMP package appends its scenarios (A)
docs/PANEL.md      CMP.17
```

---

## 5. The component framework (CMP.1)

### 5.1 Consumed from KIT (01)

> **Contract (00):** A1 maps K.n to KIT packages; A13: `set-wall-clock` takes `utc_offset_s`, not
> `tz`; the kit is file 02.

*(consumed; each item names the KR work item it corresponds to)*

1. Bands and hosting: a per-output **bar surface** of height `h` at the bottom with an exclusive
   zone (KR K.1–K.3), a **popup band**, a **toast band**, a **wallpaper band** (K.2, K.17), and a
   way to include the popup band in the fullscreen branch while a popup is open on that output.
2. Input: `PointerTarget::Shell(ShellHit)` in `Skarn::pointer_target`
   (`src/decor/mod.rs:1091`), left/middle/right/wheel/drag/hover enter-leave delivered as
   `PanelActivation`s (K.4); a light **popup grab** (outside click dismisses and is consumed; Esc;
   bar clicks pass) and keyboard routing to the open popup with focus restore (K.4).
3. Kit: `Font` with a family, translucent colours, text measurement in layout, wrapped paragraphs
   with max lines and spans (bold/italic/underline/link), masked (secret) text fields with
   `Zeroizing` buffers, selection and paste in `TextEdit` (K.5, K.6); `Prim::Image{id, fit, radii,
   alpha}`, `Prim::Shape` (arc/ring with caps, line, rotated needle), `Prim::Svg` (cover/contain)
   (K.7, K.9); widgets slider, tabs, menu (cascading, check/radio, icons, separators, disabled,
   shortcut text), dropdown, tooltip bubble, progress line (K.10); virtualised scroll lists and
   grids (K.11); animation clock with easing and group opacity/offset (K.12); async theme-icon
   loading with a placeholder (K.8).
4. Time: `WallClock` — second-aligned ticks, `now() -> WallTime`, an injectable source for tests,
   the test-socket verb `set-wall-clock {unix_ms, tz}` (K.13).
5. `PanelTheme` built from §1.4/§2 (K.1).

*If 01 does not provide items 4 or 5, CMP.1 adds them (they are small: K.13 is "S").*

### 5.2 `DeskView` (`src/panel/desk.rs`)

A snapshot of compositor facts, rebuilt in `panel_refresh` when a hook marked it dirty
(`on_window_opened/changed/closed`, `on_focus_changed`, `on_workspaces_changed`,
`on_focused_output_changed`, `on_output_added/removed`, `on_output_power_changed`,
`on_lock_changed`; `src/hooks.rs:73-286`, one `panel_desk_dirty()` line each, (A)).

```rust
pub struct DeskView {
    pub generation: u64,
    pub windows: Vec<TaskWindow>,          // managed windows, created_seq order
    pub workspaces: Vec<WorkspaceInfo<WindowId>>, // Skarn::workspace_infos (src/workspace/mod.rs:332)
    pub outputs: Vec<OutputFacts>,
    pub focused_output: Option<String>,
    pub active_window: Option<WindowId>,
    pub locked: bool,
    pub caps_lock: bool,                   // xkb LED state (lock screen hint)
}
pub struct TaskWindow {
    pub id: WindowId,                      // the IPC/ext-foreign-toplevel identifier
    pub created_seq: u64, pub focus_seq: u64,
    pub app_id: String, pub title: String,
    pub pid: Option<u32>,                  // SO_PEERCRED / XRes (src/ipc/model.rs:143)
    pub icon: WindowIcon,                  // skarn_ipc descriptor: name, file, desktop_id, path
    pub workspace: Option<WorkspaceId>, pub workspace_number: Option<u32>,
    pub workspace_special: bool, pub output: Option<String>,
    pub minimized: bool, pub urgent: bool, pub fullscreen: bool,
    pub geometry: Rect,
}
pub struct OutputFacts { pub name: String, pub logical: Rect, pub scale: f64,
    pub lit: bool, pub fullscreen_shown: bool }   // the output's shown workspace has a fullscreen window
```

It is built from the same gathering the IPC uses (`Skarn::ipc_windows`,
`src/ipc/host.rs:247`; `ipc_workspaces`, `:444`; `ipc_outputs`, `:475`) so window identity and
icon descriptors are one implementation. Budget: ≤ 0.3 ms for 50 windows (measured in the CMP.1
unit bench; the IPC already does this per change).

### 5.3 Types (`src/panel/component.rs`)

> **Contract (00):** A6, 00 §1.5: `Intent::Helper` carries 01's `Req`, `Intent::Auth` 01's
> `ToAuth`; launches are `Skarn::panel_launch` (A7); `Intent::Visible` is `panel_set_watch`;
> `PanelActivation` is KIT's `ShellActivation`.

```rust
/// What the user did to a widget of a panel surface (KIT delivers these).
pub enum PanelActivation {
    Click { button: MouseButton, double: bool },     // Left | Middle | Right, on release
    Key(Activation),                                  // Enter | Space (kit nav)
    Wheel { dx: f64, dy: f64, v120: Option<i32> },
    DragStart { x: f64, y: f64 }, DragMove { x: f64, y: f64 }, DragEnd,
    HoverEnter, HoverLeave,
}

pub enum PopupId {
    Launcher, Calendar, Notifications, Mixer, ControlCentre,
    TaskPreview(AppKey), TaskMenu(AppKey), TrayMenu { item: ObjId, gen: u32 }, TaskOverflow,
}

pub struct Cx<'a> {
    pub now: WallTime,                 // mono: Duration, local: chrono::NaiveDateTime, unix_ms: i64
    pub theme: &'a PanelTheme,
    pub model: &'a PanelModel,         // PROTO replica (domains of §7), with per-domain `stale`
    pub desk: &'a DeskView,
    pub output: &'a OutputFacts,       // the host output
}

pub enum Intent {
    Helper(Req),                       // §7 requests; ReqId assigned by apply
    Auth(ToAuth),                      // §7.12; secrets only through here
    Action(skarn_ipc::Action),         // run through Skarn::run_action (S1 IPC.2)
    Spawn { argv: Vec<String>, cwd: Option<PathBuf>, token: bool }, // Skarn::spawn_in + activation env
    Clipboard(CompositorSelection),    // src/selection.rs:164, Skarn::set_compositor_clipboard
    ClipboardEntries(OwnedSelection),  // restore of a multi-mime entry (src/selection.rs:115)
    FocusWindow(WindowId), CloseWindow(WindowId), KillWindow(WindowId),
    OpenPopup { id: PopupId, output: String }, ClosePopup,
    OpenDialog(PanelDialog),           // clipboard, wallpaper, power grid, polkit (§6.10–6.13)
    Lock(LockReason), Unlock { generation: u64 },
    Toast(ToastCmd),                   // hide / pause / resume (Skarn-local)
    Visible(PopupSet),                 // tell the helper what is on screen
}

pub trait PanelPopup {
    fn id(&self) -> PopupId;
    /// Card size for a host of logical size `host` (UX sizes; clamped to host − 2×8 − bar).
    fn size(&self, cx: &Cx, host: Size<i32, Logical>) -> Size<i32, Logical>;
    fn layout(&self, cx: &Cx, state: &WidgetState, size: Size<i32, Logical>) -> Frame;
    fn activate(&mut self, cx: &Cx, id: WidgetId, how: PanelActivation) -> Vec<Intent>;
    fn key(&mut self, cx: &Cx, key: &UiKey, state: &mut WidgetState) -> (Reaction, Vec<Intent>);
    /// Called on every wall-clock tick while shown; true = relayout.
    fn tick(&mut self, cx: &Cx) -> bool { false }
    fn wants_keyboard(&self) -> bool { true }
    fn closed(&mut self, _cx: &Cx) -> Vec<Intent> { Vec::new() }
}
```

* `Reaction` and `WidgetState` are the kit's (`src/ui/mod.rs`, `src/ui/kit/nav.rs`).
* `AppKey` = the task group key (§6.4.1). `ObjId`/`gen` are PROTO's.
* `Skarn::panel_apply(intents, origin_output)` is the only function with effects. It logs every
  `Spawn` at `info` in target `skarn::panel::audit` with the argv (AP §6, as the IPC's `spawn`).

### 5.4 Test harnesses owned here

> **Contract (00):** A12, A13, A14: the seat harness is TEST.4's on `src/input/seat_tests.rs`; the
> fixture is `src/panel/fixtures.rs` and the scenes `src/panel/preview.rs`; `panel-state` is
> TEST.2's `panel-layout`; the e2e file is created by TEST.1 and the component scenarios are owed
> to TEST.7/TEST.8.

* **Fixture model** (`src/panel/fixtures.rs`): a `PanelModel` with 40 apps in all categories and
  two favourites, 3 tray items (one with a 3-level menu), 5 notifications (one critical, one with
  actions, one single unlabelled action, one with an image, one 1 day old), 2 sinks + 1 source +
  3 streams (one running Firefox matched by pid), 2 players (one playing with art), stats, weather
  (partly-cloudy-day), 6 clipboard entries (text, image, files incl. a folder, colour, link), 12
  wallpapers; a `DeskView` with 6 windows of 4 apps on 3 workspaces, one urgent, one minimised.
  Used by unit tests, `--ui-preview` and the seat harness.
* **Seat harness** (`src/panel/seat_tests.rs`): S1's in-process pattern (`src/ui/seat_tests.rs:1-16`:
  `TestState` + wayland-client over a socket pair) plus a **fake helper peer** on a
  `SOCK_SEQPACKET` pair speaking PROTO (PROTO provides the fake's encoder; if not, CMP.1 writes
  one over `skarn-panel-proto`), and a **fake auth peer**. Covers popup grab, focus restore,
  lock key routing, dialogs.
* **Preview scenes** (`src/panel/preview_scenes.rs`, one call line in `src/ui/preview.rs`): the
  bar and every popup at scales 1, 1.5, 2 into sRGB and FP16 PQ targets, pixel checks against the
  CPU model for fills, the S1 damage invariants (idle repaint damages nothing; hover damages only
  the two widgets), plus: a clock minute change damages only the clock's rect; an age tick damages
  only age labels; a toast line step damages only the line. Run under Vulkan validation (S1
  contract §1.7).
* **Test verb `panel-state`** (`src/backend/testctl.rs`, (A) one arm): replies
  `{outputs: {NAME: {bar: rect, items: {launcher: rect, workspaces: [rect…], tasks: {app_key:
  rect}, tray: {item_id: rect}, notifications: rect, mixer: rect, control_centre: rect, clock:
  rect}, popup: {id, rect} | null, toasts: [{id, rect}]}}, lock: {phase, internal}, helper:
  {panel: status, auth: status}}` so e2e clicks buttons wherever the layout puts them (the port's
  `debugState`, Q `bar/Bar.qml:21-36`).
* **e2e** (`e2e/tests/panel.rs`): headless Skarn with `[general] panel = true`, real helpers,
  private session and "system" buses (e2e/src/bus.rs), fake services (e2e/src/services.rs),
  `set-wall-clock` for determinism. Every scenario waits on state, never sleeps (S1 §1.7).

---

## 6. The components

Each subsection gives: **data** (what it reads: `DeskView`, `PanelModel` domains of §7, `WallTime`),
**states**, **layout** (sizes are logical px), **input and keys**, **intents**, **errors**,
**performance** and **tests**. UX's section is named for the full rationale.

### 6.1 The bar (CMP.1; UX §1)

**Data:** `DeskView.outputs` (one bar per output), the widths each item asks for.

**Layout** (x from the left edge; everything vertically centred in the 46 px strip):

```
|4|[launcher 46]|8|[pills …]|8|[divider 1×20]|8|[task 40]|2|[task 40]…      …[tray 32]…|4|[div]|4|[notif][mixer][cc]|4|[clock]|4|
```

* Left group from x = 4, spacing 8 between launcher, pills, divider and tasks (Q
  `bar/Bar.qml:50-56`); tasks 2 apart. Right group ends at W − 4, spacing 4 (Q `:81-83`).
* Widths: launcher 46; pills §6.3; task cells 40; tray cells 32; notifications button =
  12 + glyph 16 + (count: 4 + measured caption) + 12; mixer = 12 + glyph + 4 + measured `100%` +
  12 (fixed width so the bar does not jitter); control centre 46; clock = 12 + measured `"00:00"`
  in bold `body` + 12 (monospace, never jitters).
* The divider in the right group, and the tray with it, take no space when there are no tray
  items (UX §5).
* **Overflow:** the tasks get the space between the left group's divider and the right group minus
  16 px. If `n` cells do not fit, the last visible slot becomes a `…` cell (40 px) whose popup
  (`PopupId::TaskOverflow`, 3 columns of 40×46 cells, anchored like any popup) holds the rest,
  with the same interactions (UX §3.1).
* Empty space is inert (no menu, no drag).

**States:** per item `normal/hover/pressed/open` (§1.5); per bar `stale helper` (the helper's
domains are stale: tray icons 50 % alpha and inert, counts as last known).

**Tests:** unit `bar_order_matches_decision` (item order C9 with and without tray items, pills
off); `bar_overflow_moves_tail_into_ellipsis` (60 apps at 1280 px); `bar_widths_do_not_depend_on_values`
(mixer 5 % and 100 % give the same width, clock 00:00 and 23:59 the same); preview scene `bar`
(pixels of fills, top border line, divider; damage: idle none, hover one button = two widgets);
e2e `panel_bar_reserves_zone_and_draws` (a maximised client's height = output − 46, readback of
the bar's top line colour at (x, H−46)).

### 6.2 Launcher (CMP.7; UX §2)

> **Contract (00):** A7: launches call `panel_launch` (no `Req::Launch`/`Reply::Spawn`); A6: the
> calculator is `Req::Calc { generation, query }` → `Answer::Calc`; favourites `Req::SetFavourite
> { app, favourite }`.

**Data:** `apps` domain (entries, favourites), `calc` events, the `search_url` and `terminal`
config.

**Placement:** anchored above the launcher button (C10) — at the output's left edge + 8 px,
bottom 5 px above the bar. Card **880 × 620** (at 13 px text: left pane 200, grid 5 columns of
128, 12 px margins, 1 px divider; the port's cell size at the same font, Q
`launcher/AppGrid.qml`), clamped to the host area. `popup` fill, 1 px `border`, radius 6. Fade
110 ms + 6 px rise (UX §15).

```
┌──────────────────────────────────────────────────────────────────────┐
│ [  Search apps, calculate, convert, or search the web…             ] │ 36
├───────────────────┬──────────────────────────────────────────────────┤
│ ★ Favourites      │ = 11                                Enter copies │ result strip rows 36
│ ▦ All Apps        │  Search the web for "1 + 10"                    │ (only while searching)
│ ───────────────── │ ┌──────┐┌──────┐┌──────┐┌──────┐┌──────┐          │
│ ♫ Audio & Video   │ │ icon ││      ││      ││      ││      │          │ cells 128×120, icon 56,
│ … Other           │ │ name ││      ││      ││      ││      │          │ name caption ≤ 2 lines
└───────────────────┴──────────────────────────────────────────────────┘
```

* **Search field** on top, 36 px, focused on open, placeholder "Search apps, calculate, convert, or
  search the web…" (Q `modules/Launcher.qml:167`).
* **Left pane** (200 px, rows 30, 16 px glyph + label): **Favourites** (selected on every open,
  P), **All Apps**, divider, then the main categories that have ≥ 1 app, in this order and with
  these names: Audio & Video, Development, Education, Games, Graphics, Internet, Office, Science,
  Settings, System, Utilities, Other (Q `services/Apps.qml:14-29`). Scrolls if it overflows.
* **Grid:** cells 128×120, icon 56 (theme icon via the kit's async loader, placeholder
  `application-x-executable` until loaded), name `caption`, ≤ 2 lines, centred, ellipsised. Hover
  `card_hover`, selected `card_active`, radius 6. Virtualised (only visible rows are laid out).
* **Result strip** above the grid while the query is non-empty: the calc answer row (`= 11` in
  `title`, hint "Enter copies" in `subtext`) when one is known for the current query, then
  "Search the web for “q”" (Q `modules/Launcher.qml:28-32`).
* Empty states: Favourites empty "Right-click an app to add it here"; no match "No apps match" (the
  strip still offers the web row); catalogue not received yet "Loading applications…"; helper
  down with no replica "Applications unavailable".

**States:**
```rust
pub struct Launcher {
    query: TextEdit, pane: Pane /* Favourites | All | Category(MainCategory) */,
    selection: Sel /* Calc | Web | Cell(usize) | Pane(usize) */,
    scroll: i32, calc: CalcState /* Idle | Waiting{seq, since} | Answer{seq, query, text} | None{seq} */,
    accept_when_answered: bool, menu: Option<AppMenu>, generation: u64,
}
```

**Search** (`launcher/search.rs`, pure): case-folded (Unicode lowercase) match of the trimmed
query against each entry; tier 0 name prefix, 1 word prefix in the name, 2 name substring, 3 generic
name substring, 4 keyword prefix, 5 comment or desktop id substring; no tier → excluded; ties by
name (case-folded), then desktop id (Q `services/Apps.qml:88-107`). While searching the pane
highlight is removed and every app is searched. Budget: ≤ 2 ms for 5000 entries per keystroke
(same frame, AP §4.7).

**Calc:** 150 ms after the last keystroke with a non-empty query, `Req::Calc{seq, query}` (the
helper decides whether it is maths or a conversion, runs `qalc -t` with a 2 s limit and replies
`Event::CalcResult{seq, answer: Option<String>}`, HS §12). Answers for an older `seq` are dropped.
Initial selection per query: the answer if any, else the first app, else the web row (Q
`resetSelection`). Enter before the answer arrives sets `accept_when_answered`; the answer is then
taken on arrival, or the first app/web row after 2 s.

**Input and keys** (Q `modules/Launcher.qml:170-201`, UX §2.4):

| Input | Effect |
|---|---|
| typing (any printable key) | always edits the field, whatever has focus |
| ↑ / ↓ | move between strip rows and grid rows |
| ← / → | move in the grid (in the pane when it has focus) |
| Tab / Shift+Tab | next / previous focus stop |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous pane row (Favourites → All Apps → categories) |
| PgUp / PgDn, Home / End | grid pages, first / last cell |
| Enter | pick the selection |
| Esc | close the open context menu, else clear the query, else close |
| click cell | launch, close |
| right click cell / Menu key | context menu: the entry's desktop actions (icon + name), divider, "Add to Favourites" / "Remove from Favourites" (UX Q4, K) |
| wheel | scroll the grid (the pane under the pointer scrolls itself) |
| hover a pane row | nothing (K `switchCategoryOnHover` false) |

**Intents:**
* Launch: `Helper(Launch{desktop_id, action: None, token})` where `token` =
  `ActivationState::child_token()` (`src/activation.rs:74`, a *granted* token: the user asked).
  The helper answers `Reply::Spawn{argv, cwd, terminal}` → `Spawn{argv (prefixed with the
  shell-split `terminal` when `terminal`), cwd, token: true}` (activation env,
  `src/activation.rs:145`); or `Reply::Activated` for `DBusActivatable` entries it activated
  itself with the token (HS §11). Close immediately; if no reply in 5 s, log and drop.
* Desktop action: the same with `action: Some(id)`.
* Calc answer picked: `Clipboard(CompositorSelection::Text(answer))`, close (P "copies the result
  to clipboard").
* Web row: `Spawn{argv: ["xdg-open", url], token: true}` with `url` = `search_url` with `%s`
  replaced by the query percent-encoded (every byte outside `A-Za-z0-9-._~` as `%XX`, RFC 3986
  unreserved), close.
* Favourite toggle: `Helper(SetFavourite{desktop_id, on})`; the list is the `favourites` object
  (add order kept, missing ids kept, Q `services/Apps.qml:62-86`), optimistic locally until the
  helper's upsert.

**Errors:** `Reply::Err(Gone|NotFound)` for a launch (entry removed since): the entry disappears on
the next snapshot; nothing else. `terminal` fails to split: a config error at load, never here.

**Performance:** icons requested only for visible cells (plus one row above/below); the popup
relayouts on keystroke, hover and model change only.

**Tests:** unit `ranking_tiers_and_ties`, `ranking_5000_entries_under_2ms` (bench-style assert
with a generous bound), `percent_encoding_of_query` (`"1 + 5"` → `1%20%2B%205`, UTF-8 `å`),
`initial_selection_rules`, `enter_before_answer_takes_answer`, `stale_calc_seq_dropped`,
`ctrl_tab_cycles_panes`, `favourites_empty_state`; seat harness `launcher_takes_and_returns_focus`
(a client had the focus; open, Esc, focus back), `outside_click_closes_and_is_consumed`;
preview `launcher-{favourites,search}`; e2e `panel_launcher_launches_entry` (a temp
`XDG_DATA_DIRS` entry whose Exec touches a file; type its name, Enter; the file appears and the
child had `XDG_ACTIVATION_TOKEN`), `panel_launcher_calc_copies` (`SKIP: qalc` when missing;
"1 + 5", Enter, clipboard reads `6` through a data-control client), `panel_launcher_web_search`
(a fake `xdg-open` first on `PATH` records its argument).

### 6.3 Workspace pills (CMP.4; U, Q `bar/Workspaces.qml`)

**Data:** `DeskView.workspaces` directly (Skarn's model, `WorkspaceInfo`,
`src/workspace/mod.rs:116-136`) — no helper, no ext-workspace round trip.

**Which pills:** the non-special workspaces whose `output` is this bar's output, sorted by
`number` (numbered first, ascending), then named ones without a number in creation order. Special
workspaces are never shown (Q: `shouldDisplay` drops them). Hidden when `[panel] workspaces =
false`.

**Layout:** pills 22 px tall, radius 4, 4 apart; width 24, the active one 34 (width animates 150
ms OutCubic); label = `name` if set, else `number`, `caption`, bold on the active one. Colours: active
`accent` with `on_accent` text; else urgent `negative`; else hovered `card_hover`; else `card`
(Q `bar/Workspaces.qml:29-44`).

**Input:** left click → `Action(FocusWorkspace{workspace: <reference>, output: Some(this
output)})` (S1 §1.4); wheel over the pills: up = previous, down = next within this output's list,
no wrap (Q `:57-66`, horizontal-only scrolls ignored); middle/right: nothing. Tooltip: "Workspace
3 · 2 windows" / "web · 1 window" (K-like) **[new]**.

**Tests:** unit `pills_for_output_sorted_numbered_then_named`, `special_never_shown`,
`wheel_moves_without_wrap`; e2e `panel_workspace_pill_switches` (two workspaces, click pill 2,
IPC `workspaces` shows 2 active on that output).

### 6.4 Opened apps (CMP.5, CMP.6; UX §3)

#### 6.4.1 Grouping and order (`tasks/mod.rs`)

* Listed windows: every `TaskWindow` not on a special workspace, with geometry larger than 1×1
  (Q `services/Windows.qml:71-75`), minimised ones included.
* Group key `AppKey` = lower-cased `app_id`; without one `pid-<pid>`; without a pid `id-<window
  id>` (Q `:77-85`).
* Order: a group keeps its slot while it exists; new groups are appended (Q `:86-90`). Within a
  group, windows sort by workspace number, then x, then y (Q `:91-95`).
* Icon: the first window's `WindowIcon` descriptor (the titlebar's chain, S1 IPC.13): its own
  pixels (`path`) → theme `name` → the entry's absolute `file` (Q `services/Windows.qml:21-31`) →
  the mark of the protocol the window speaks (`decor::icons::ProtocolIcon`, set as the
  `IconSource`'s `fallback` by `tasks::window_icon`): the icon theme's `wayland`, or `xorg` then
  `x11`, else Skarn's own picture (`data/icons/`, built in), so that a cell is never empty. The
  titlebars have no such fallback, and a pinned app that is not running is no window.
* The `.desktop` entry of a group: `icon.desktop_id` (Skarn's match), else the `apps` domain
  entry whose id or `StartupWMClass` equals the app id case-insensitively.

#### 6.4.2 Cells and clicks

* Cell 40×46, icon 24 (UX §3.1), 2 px apart. Indicator along the **bottom** edge, 2 px above the
  screen edge (C14): focused app a 14×2 `accent` bar, others a 4×2 `subtext` dot, plus one 2×2
  dot per extra window (≤ 3); urgent: `negative`; width animates 150 ms (Q
  `bar/TaskButton.qml:55-80`). All windows minimised: icon at 60 % (Q `:55`).
* Tooltip: none (the preview is the hover affordance).

| Input | Intent |
|---|---|
| left click | focused group: `FocusWindow(next window after the active one)`; else `FocusWindow(latest)` = highest `focus_seq`; minimised windows are restored by `focus-window` (S1 IPC.6) |
| middle click | `CloseWindow(active window of the group if focused, else latest)` |
| right click | open `TaskMenu(key)` (closes the preview) |
| hover 300 ms | open `TaskPreview(key)` (§6.4.3) |
| wheel, drag | nothing |

#### 6.4.3 Hover preview (`tasks/preview.rs`, CMP.6)

* Opens 300 ms after the pointer enters the cell; moving to another task while a preview is open
  switches at once; leaving the cell *and* the preview for 250 ms closes it (Q
  `bar/TaskButton.qml:95-114`). Never takes the keyboard (`wants_keyboard() = false`); a task
  menu opening closes it. It opens only while no other popup is open (hovering the tasks while the
  mixer is open does not replace the mixer); it occupies C10's single popup slot while shown, so a
  click on another bar button replaces it as usual.
* Card 360 wide, anchored above the cell. One block per window, vertical list: header row (16 px
  window icon, title bold if active, caption `WS 3 · minimised` / `WS 3`), then the **live
  thumbnail**, aspect-fit, max 336×260 with one window, 336×160 with several; placeholder "No
  preview" until the first frame.
* Thumbnails: `CaptureState::thumbnail_create(ThumbnailSpec{source: CaptureSource::Window(<toplevel
  id>), max_size: <slot px on the host>, max_fps: 30, paint_cursor: false})`
  (`src/capture/mod.rs:358`, `src/capture/views.rs:434-446`), managed by a `ThumbSet`
  (`src/ui/thumbs.rs:102`) so only visible slots hold one; all destroyed on close. The painter
  draws them with the kit's `Thumb` primitive. Thumbnails exist only while the preview shows.
* **Audio rows** (P "if the application is playing audio"): for every playback stream matched to
  the group (§6.4.5) whose state is `Running`: mute glyph (18 px, click toggles), slider (6 px
  track, 14 px knob, drag or wheel ±5 %), `NN%` caption; dragging unmutes. Hidden when nothing
  matched runs. Intents through the volume coalescer (§6.7.4).
* **Player rows** (P "if available"): for every player matched to the group: 64 px row, 48 px art
  (the player's `art` image, radius 4; a music glyph without), title bold, artist caption, a 3 px
  progress line (extrapolated position, §6.8.5), and back / play-pause / forward buttons (34 px,
  disabled at 40 % when the player cannot) (Q `bar/MediaControls.qml`).
* Click a window block: `FocusWindow(id)`, close; middle click a block: `CloseWindow(id)`.

#### 6.4.4 Task menu (`tasks/menu.rs`)

240 px wide, rows 30, anchored above the cell. Entries in order:
1. the entry's desktop actions (`[Desktop Action …]`: icon or the app icon, name) (P);
2. **New window** (runs the entry again, `Launch{desktop_id}`) **[revisit]** — only with an entry;
3. divider (when 1 or 2 are present);
4. **Fullscreen** / **Leave fullscreen** — one window, the group's active one, else the one
   focused last: `FocusWindow(id)` then `FullscreenWindow(id, on)`, since a fullscreen window
   covers the bar only while it has the focus; `FullscreenWindow(id, off)` to leave. Then the
   **No screen cast** tick (the whole application);
5. **Close window** (one window) / **Close all windows** (several) — always present (P
   "permanent close button");
6. **Force kill** in `negative`, disabled without a pid (Q `bar/TaskButton.qml:287-297`) →
   `KillWindow(id)` for each window (S1 `kill-window`).

Keyboard: ↑/↓, Enter, Esc (kit menu).

#### 6.4.5 Matching streams and players to apps (`tasks/matching.rs`, pure)

> **Contract (00):** A29: `s.pids` start from the stream's client: `application.process.id` for a
> pipewire-pulse client (its `pipewire.sec.pid` is the daemon's), `pipewire.sec.pid` for a native
> one. The rules below are unchanged.

For a group with window pids `P`, app id `a`, desktop id `d`, titles `T`:
* **Stream** `s` matches when (in order, first rule that decides): any of `s.pids` (the stream's
  `pipewire.sec.pid` then client `application.process.id`, each followed by its ancestors up to
  but excluding pid 1 and the user's `systemd --user`, provided by the helper, §7.5) is in `P`;
  else `s.app_id` (Flatpak `application.id` / portal app id) equals `a` or `d` without
  `.desktop`; else `s.binary` or `s.app_name` equals `a` case-insensitively; else `s.media_name`
  equals one of `T` (Wine/Proton) (Q `services/Audio.qml:57-78`; HS §4 improvements).
* **Player** `p` matches when any of `p.pids` is in `P`; else `p.desktop_entry` equals `a` or `d`
  case-insensitively; else `p.identity` equals `a`; else `p.bus_name` contains `a` (Q
  `bar/TaskButton.qml:36-41`).
* A stream or player matches at most one group: the first in bar order that it matches by pid,
  else by name.

**Tests:** unit `grouping_keys_and_stable_order`, `click_cycles_focused_group`,
`middle_click_targets_active_or_latest`, `menu_entries_with_and_without_actions`,
`menu_close_label_plural`, `force_kill_disabled_without_pid`, `stream_matching_by_pid_ancestry`,
`stream_matching_flatpak_app_id`, `stream_matching_title_fallback`, `player_matching_rules`,
`preview_open_close_timing` (fake clock: 299 ms no, 300 ms yes, leave + 249 ms still, 250 ms gone,
re-enter within grace keeps it); capture unit `thumbnail_cap_is_30_and_picker_keeps_15`; preview
scenes `tasks` and `task-preview` (thumbnail stand-ins as S1 does); e2e
`panel_task_click_focuses_and_cycles`, `panel_task_menu_close_all`, `panel_task_preview_shows_hidden_window`
(a window on a hidden workspace: the preview's readback is the window's colour, not the desktop).

### 6.5 System tray (CMP.8; UX §5)

> **Contract (00):** 00 §1.5: requests are 01's (`TrayActivate { kind }`, `MenuOpen` →
> `Answer::Menu(MenuTree)`, `MenuEvent`); mnemonics arrive as `access_key`.

**Data:** `tray` domain: items (§7.4), menus by reply.

**Layout:** one 32×46 cell per item in registration order, 20 px icon. Icon choice (the helper
resolves pixmaps; Skarn resolves names): `NeedsAttention` → attention icon if any; else the icon;
`IconRef::Name` with `theme_path` searched first; overlay icon composited at the bottom-right
(10 px). Stale (helper down): 50 % and inert.

| Input | Intent |
|---|---|
| left click | `item_is_menu && has_menu` → open the menu; else `Helper(TrayActivate{id, gen, x, y, token})` with the pointer's global logical position and a granted token (`child_token()`), which the helper passes to `ProvideXdgActivationToken` before `Activate` (HS §2) |
| middle click | `Helper(TraySecondaryActivate{id, gen, x, y})` |
| right click | `has_menu` → open the menu; else `Helper(TrayContextMenu{id, gen, x, y})` |
| wheel | `Helper(TrayScroll{id, gen, delta: v120 / 120 × 120 (steps as the SNI spec's `delta`), orientation})`; horizontal wheel → `"horizontal"` |
| hover 500 ms | tooltip: `tooltip.title` bold + `tooltip.body` (plain, ≤ 4 lines), else `title` |

**Menus** (`tray/menu.rs`): open = `Helper(MenuOpen{id, gen})`; the helper calls `AboutToShow(0)`
and `GetLayout` and replies `Reply::Menu(MenuTree)`; Skarn opens it when it arrives (a spinner row
after 100 ms, "No response" after 2 s, AP §4.6). 260 px wide, rows 30, 16 px icons, labels with the
mnemonic removed (the helper sends `label` stripped and `mnemonic: Option<u16>` char index; `__` →
`_`, Q `bar/TrayMenu.qml:52`), check marks and radio dots, disabled at 50 %, separators 9 px,
shortcut text right-aligned in `subtext`. Submenus **cascade** to the side (right, else left when
it would leave the output), opening after 200 ms hover or →, closing with ← or Esc; opening a
submenu sends `MenuAboutToShow{id, gen, item}` and redraws on the reply. `Event::MenuChanged{id,
gen, tree}` while open replaces the tree, keeping the highlighted item by id. Activation:
`Helper(MenuEvent{id, gen, item, kind: Clicked})`, close the menu. Closing without activation:
`MenuEvent{…, kind: Closed}` for the root.

**Errors:** `Reply::Err(Gone)` (item vanished): close the menu. A menu deeper than 8 levels or
with more than 500 items is cut by the helper (§7.4).

**Tests:** unit `left_click_on_menu_only_item_opens_menu`, `menu_mnemonics_and_toggles_render_model`,
`cascading_side_flip`, `stale_items_inert`; preview `tray-menu` (3 levels open); e2e
`panel_tray_activate_and_menu` (a ksni fake item on the private bus, HS §15: left click → the fake
records `ProvideXdgActivationToken` then `Activate(x,y)`; right click, click the second entry →
`Event(id, "clicked")` recorded).

### 6.6 Notifications (CMP.9; UX §6)

> **Contract (00):** A18: `expire_timeout` is ignored unless `honour_app_timeout = true`, which
> only lengthens; transients never enter the history. 00 §1.5: `Event::NotificationArrived`,
> `Prefs.dnd`, `sender_pids`.

#### 6.6.1 Data

`notifications` domain (§7.6): entries with `received_unix_ms`, `alive`, actions; the
`notif_settings` object (`dnd`); `Event::Notified{id, replaced}` for new or replaced
notifications (not for snapshot entries after a restart: those never toast).

#### 6.6.2 Panel button

Bell glyph `` + history count in `caption` (hidden at 0; `negative` while an unread critical is
in the history); DND: `` in `subtext` (Q `bar/NotifButton.qml:20-36`). Left click: history
popup. Right or middle click: toggle DND → `Helper(SetDnd(!dnd))` (optimistic). Tooltip "3
notifications" / "No notifications" / "Do not disturb".

#### 6.6.3 History popup

400 wide; list ≤ 640 then scrolls. Header "Notifications" (`title`), buttons **Do not disturb**
(toggle, `card_active` when on) and **Clear** (only when non-empty) → `Helper(NotifClearAll)`.
Empty: "No notifications". Newest first, 8 px apart. **Card**:
* 32 px **app icon** (P "the window icon for the app that requested it"): resolved by Skarn in this
  order: (1) a window whose pid is in `sender_pids` (unforgeable, `GetConnectionUnixProcessID` +
  ancestors, from the helper) → that window's icon descriptor; (2) `desktop_entry` hint → the
  `apps` entry's icon; (3) `app_name` → an `apps` entry whose name or id equals it
  case-insensitively; (4) `app_icon` (name, file or image); (5) `dialog-information` (Q
  `services/NotifEntry.qml:48-56`, HS §3).
* Row 1: app name (`caption`, `subtext`), **age**, close `×` (hover `negative`).
* Summary bold ≤ 2 lines; body spans (bold/italic/underline/link; everything else was stripped by
  the helper) in `caption` `subtext`, ≤ 8 lines in the history, ≤ 4 in a toast; image (the
  `image` ImageId, 48 px, radius 4) on the right.
* Actions (C17): buttons in a wrapping row (tile style, 28 px), labelled; the `default` action
  and a single unlabelled action are not buttons and make the card clickable (pointer cursor,
  hover `card_hover`).
* Critical: 1 px `negative` border. Not `alive` (sender gone or after a helper restart): action
  buttons disabled, card not clickable (Q sets `alive = false`).

**Age labels** (`notifications/rules.rs`, pure): `s = max(0, floor((now_unix_ms −
received_unix_ms) / 1000))`; `< 60` → `"{s}s"`, `< 3600` → `"{s/60}m"`, `< 86400` → `"{s/3600}h"`,
else `"{s/86400}d"` (Q `common/Utils.qml:29-37`). They tick with the wall clock while the popup
or a toast is shown; only labels whose text changed are relaid out.

> **Contract (00):** A15: the clock ticks at minute boundaries, so the component asks for the next
> label change through `ShellSource::wall_wants`: `at_unix_ms` = the earliest `received +
> (⌊age / unit⌋ + 1) · unit` over the visible labels (`seconds` while an age under 60 s shows).
> A notification received at :30 reads `2m` at an age of 120 s.

**Input:** click an action button or a clickable card → `Helper(NotifInvoke{id, key, token})`
(token = `child_token()`; the helper emits `ActivationToken` then `ActionInvoked`, HS §3), then
the popup closes and the entry is removed unless `resident` (Q). `×` or middle click →
`Helper(NotifDismiss{id})`. Links in the body: click → `Spawn{["xdg-open", url]}` only for
`http`, `https`, `mailto` schemes. Keyboard: ↑/↓ focus cards, Enter = card click (or the first
action), Delete = dismiss, Esc closes.

#### 6.6.4 Toasts (`notifications/toasts.rs`)

* **Placement:** focused output, 380 wide, right edge 10 px from the output's, bottom 5 px above
  the bar's top; the newest nearest the bar, older ones above, 8 px apart (Q QD14,
  `modules/Toasts.qml`). Same card as the history, on `popup` (P "the exact same way"). Slide in
  from the right + fade 150 ms; restack moves 150 ms.
* **Which notifications toast:** on `Event::Notified` when not DND (critical toasts in DND too:
  Q `services/Notifs.qml` `shouldToast`, K `CriticalInDndMode`), not locked, the history popup not
  open (Q `Toasts.qml:19`), and the focused output not showing fullscreen (C16). A `replaced`
  notification restarts its toast if it is showing, else toasts anew.
* **Duration** (HS §3, `rules.rs::toast_duration`):
  ```
  text  = summary + " " + strip(body)          // spans' text
  units = max(words(text), chars_without_whitespace(text) / 5.0)
  ms    = 2000 + units * 60000 / 230 + (image ? 1000 : 0) + (buttons > 0 ? 1500 : 0)
  ms    = clamp(ms, toast_min_ms, toast_max_ms)                 // 4000, 20000
  if expire_timeout_ms > 0 { ms = max(ms, expire_timeout_ms) }  // C16: only lengthens
  critical → no timeout
  ```
* **Timer state:** `Toast{id, duration, elapsed_before: Duration, running_since: Option<Duration>}`
  on the monotonic clock. Paused (running_since = None) while hovered (Q `Toasts.qml:51`), while
  suppressed and while the session is idle-locked; `remaining = duration − elapsed`. At 0: the
  toast hides (it stays in the history; no `NotificationClosed`, HS §3).
* **Shrinking line** (P): 2 px `accent` along the card's bottom edge, left-anchored, width =
  `card_width × remaining / duration`. It repaints only when its width in **physical** pixels
  changes: the next repaint is scheduled for the instant it crosses the next pixel (at 1.5×, 570
  px over ≥ 4 s ≤ 143 repaints/s, capped by the refresh rate), damaging only the line's rect.
  Critical: no line.
* **Suppression** (C16): while the focused output shows fullscreen (`OutputFacts.fullscreen_shown`)
  or the history popup is open, showing toasts hide at once and new ones are not shown; all of them
  are in the history already. Locked: same. **Cap:** when the stack would exceed 75 % of the host
  height, the oldest toasts hide.
* `×` or middle click on a toast: hide it, keep it in the history (Q `hideToast`). Click an action
  or clickable toast: as in the history.

**Errors:** helper down: history shows the replica (actions disabled), no new toasts; DND toggle
greyed.

**Tests:** unit `age_labels_boundaries` (0 s, 59 s, 60 s, 3599 s, 3600 s, 86399 s, 86400 s,
negative), `reading_time_examples` (empty → 4000; 10 words → 4608 + …; a 300-char URL → units
60; CJK 50 chars no spaces → units 10; image + buttons add 2500; critical → none; clamp 20000;
expire 30000 lengthens, expire 1000 does not shorten), `click_rule` (single unlabelled,
`default`+others, two labelled), `toast_pauses_on_hover_and_suppression`,
`line_repaint_schedule_is_per_physical_pixel`, `dnd_lets_critical_through`,
`stack_cap_hides_oldest`; preview `notifications` and `toasts` (damage: an age tick damages only
labels, a line step only the line); e2e `panel_toast_then_history` (notify-rust-style call on the
private bus → toast at the expected rect within 1 s; set-wall-clock +61 s → the history label
reads `1m`), `panel_notification_action_invoked` (click the action → `ActivationToken` then
`ActionInvoked` recorded in order), `panel_no_toast_over_fullscreen` (fullscreen client, notify,
readback shows the client's colour where the toast would be; the badge counts 1).

### 6.7 Audio mixer (CMP.10; UX §7)

#### 6.7.1 Data

`audio` domain: nodes (sinks, sources, playback and capture streams), devices with profiles, the
defaults, `AudioStatus` (§7.5).

#### 6.7.2 Panel button

Glyph by the default sink (muted ``, < 50 % ``, ≥ 50 % ``) + `NN%` caption (Q
`bar/MixerButton.qml:27-41`). Wheel ±5 % (coalesced); middle click toggles mute; left click opens.
Tooltip "Volume 45% · <sink description>". Audio unavailable: glyph `` in `subtext`, no
percentage.

#### 6.7.3 Popup (400 wide), tabs **Mixer** and **Devices** (P)

Segmented tabs 32 px, two halves (Q `common/Tabs.qml`); opens on Mixer every time (C19).

**Mixer tab** (P): 1. **Output** row: mute glyph (click toggles), "Output" bold, `NN%` right; slider;
a dropdown of the sinks by description, the default checked; choosing one →
`Helper(SetDefault{node})`. 2. **Input** row: the same for sources (microphone glyphs). 3. Divider.
4. One row per stream (playback and capture) (Q `StreamRow`): 28 px app icon (`IconRef` from the
stream's `application.icon-name`, else the matched window's icon via §6.4.5, else
`audio-x-generic`), app name, `NN%`, a caption "  <sink description>" ( for capture streams),
mute glyph + slider. Empty: "No apps playing audio". Sliders 0–100 %, drag or wheel ±5 %,
dragging unmutes (Q `Audio.setVolume`).

**Devices tab** (P): one block per device: 20 px icon, description (`subtext` when its profile is
off), a profile dropdown listing the available profiles by priority with **Off** last, the active
one checked (Q `services/Cards.qml:28-37`) → `Helper(SetProfile{device, index})`. Off removes its
nodes (PipeWire does it), so they vanish from the Mixer tab (P).

Dropdowns expand in place; Esc collapses a dropdown before closing the popup. Audio unavailable:
both tabs show "Audio unavailable".

#### 6.7.4 The volume coalescer (shared with previews and actions)

> **Contract (00):** A2: this is CORE.2's `Controls` through
> `panel_set_control`/`panel_release_control`; CMP.10 writes no coalescer.

Per control (node id + field): the slider value is local while dragging and drawn from the
pointer. Outgoing: **latest value wins, one request in flight**: if none is in flight send now,
else overwrite the pending value; the `Reply` releases the slot and sends the pending one. Echoes
(`Upsert` of the node) are ignored for that control until release + 250 ms (AP §4.6). Volumes are
the cubic UI scale 0.0–1.0 (HS §4: WirePlumber's `SCALE_CUBIC`); the helper converts.

**Tests:** unit `coalescer_one_in_flight_latest_wins`, `echo_ignored_until_release_plus_250ms`,
`off_profile_hides_nodes_in_mixer_model`, `glyph_thresholds`; preview `mixer-mixer`,
`mixer-devices`; e2e `panel_mixer_sets_stream_volume` (`SKIP: pipewire` without the portal's
private PipeWire test daemon, `portal/tests/common/pipewire.rs:145`; a null sink and a test
stream; drag → the stream's `Props` volume changes; wheel on the button changes the sink's).

### 6.8 Control centre (CMP.11; UX §8, C20)

#### 6.8.1 Panel button and popup

Button 46 wide, glyph 16 (Q `bar/ControlCentreButton.qml:15`); left click toggles; tooltip
"Control centre"; `panel-toggle control-centre` opens it on the focused output. Popup **560 wide**,
inner 536, 12 px margins, cards 10 apart, radius 6, `card` fill:

```
┌ clock card 536×160 ───────────────────────────────[⏻]┐
│  ╭ring 136╮   Sunday                                  │
│  │ 14:05  │   27th September 2026                     │
│  │27/09/26│                                           │
├ weather card 536×240 (SVG background) ────────────────┤
│ 14°  Partly cloudy            Stockholm                │
│      H 16°  L 9°  Humidity 72%                         │
│ [15:00][16:00][17:00]… (24 chips, horizontal scroll)   │
├ media 263×263 ──────────┬ monitor 263×263 ────────────┤
│ tabs / seek / title     │  CPU      GPU                 │
│ ⤮ ⏮ (⏯) ⏭ ↻            │  RAM      VRAM                │
└─────────────────────────┴───────────────────────────────┘
```
Height 12 + 160 + 10 + 240 + 10 + 263 + 12 = 707. Clamped to the host (scrolls when shorter).
While it is shown, `Visible` includes `ControlCentre` so the helper samples stats and refreshes
stale weather.

#### 6.8.2 Clock card (`control_centre/clock_card.rs`)

* **Doughnut:** ring 136 px, stroke 12, `divider` track, `accent` arc from 12 o'clock clockwise,
  sweep = 360° × (seconds + sub-second fraction) / 60, snapping to empty at :00 (Q
  `controlcentre/ClockCard.qml:19-50`); a `Prim::Shape` ring re-rasterised only when the arc's end
  moves ≥ 0.5 physical px (≈ 10–20 times/s at 1.5×; §8), only while shown.
* In the hole: `HH:MM` 30 px bold, `dd/MM/yyyy` `caption` `subtext` (P).
* Right of it: weekday (`subtext`) above the **pretty date** 22 px bold: day with its English
  ordinal (`st`, `nd`, `rd`, else `th`; 11–13 → `th`), month name, year — "1st January 2026" (P;
  Q `controlcentre/ControlCentreState.qml:48-65`).
* **Power button:** 28 px round, inside the card's top-right corner, 8 px inset, glyph ``,
  hover `negative` at 35 % (UX D8) → closes the control centre and `OpenDialog(PowerGrid)`.

#### 6.8.3 Weather card (`control_centre/weather.rs`)

* Background: the bundled SVG for (WMO code, is_day) — `clear-day`, `clear-night`,
  `partly-cloudy-day`, `partly-cloudy-night`, `cloudy`, `fog`, `drizzle`, `rain`, `snow`,
  `thunderstorm` (mapping: 0 → clear; 1–2 → partly cloudy; 3 → cloudy; 45, 48 → fog; 51–57 →
  drizzle; 61–67, 80–82 → rain; 71–77, 85–86 → snow; 95–99 → thunderstorm; Q
  `services/Weather.qml:108-137`), `Prim::Svg` cover-fit, under a 35 % black scrim. The SVGs are
  new files in `data/weather/` (vector only; resvg is built without text or raster support,
  KR §1.4), drawn for this project in the port's style **[revisit: or copy the port's ten SVGs,
  which the S1 QS packages authored]**.
* Top row: temperature 56 px bold (`14°`), condition (`title`, English names per code group),
  `H 16°  L 9°`, `Humidity 72%` (P "moisture %"); right-aligned place name bold; when `stale`,
  "  updated HH:MM" in `neutral` (Q `WeatherCard.qml:52-102`).
* Bottom: the next 24 hours as 52×84 chips (time `caption`, weather glyph 20, temperature), 6 apart,
  horizontal scroll; the wheel scrolls sideways (Q `:106-151`).
* States: `Loading` "Loading the weather…"; `NoPlace` "Set the weather place in the config";
  `Unavailable` (no cache) "Weather unavailable"; `Ok{stale}` as above.

#### 6.8.4 System monitor (`control_centre/monitor.rs`)

Four **speed dials** in two columns: **left CPU over RAM, right GPU over VRAM** (P; UX D9). Each:
240° arc open at the bottom, 8 px stroke, needle + 10 px hub, percentage bold in the lower part,
label and optional detail (`12.3 / 31.2 GiB`) in `caption`; arc `accent`, > 60 % `neutral`,
> 85 % `negative`; value eases 300 ms OutCubic (Q `controlcentre/Dial.qml`). Before the first
sample and without a GPU: "–", GPU detail "No GPU" (UX D18). Samples: `stats` object, 1 Hz,
only while shown (HS §9).

#### 6.8.5 Media card (`control_centre/media.rs`)

* **Background:** the selected player's `art_blur` image (64 px, blurred by the helper) drawn
  cover-fit at **1.5×** the card (oversized, P) and centred, under a 45 % black scrim (Q
  `MediaCard.qml:26-51`). No art: plain `card`.
* **Tabs** when ≥ 2 players: ≤ 110 px each, `▶ ` prefix on playing ones, current `card_active`.
  Order: playing players first, then the rest, each by first appearance. **Selection:** the
  user's pick while that player exists; else the first playing player; else the first (P "prefer
  playing tabs", Q `ControlCentreState.qml:36-44`). The same rule picks the `media` action's
  player (§3).
* **Seek slider on top** (P): disabled at 40 % without `can_seek` or a length; dragging shows the
  target; release sends `Mpris{…, SetPosition{us}}` (the helper uses `SetPosition(trackid, us)` or
  a relative `Seek`, HS §5). Position is extrapolated locally: `pos = position_us + (now_mono −
  position_at) × rate` while Playing, clamped to the length; resynced on every upsert. Elapsed and
  remaining time captions under it (K) **[revisit]**.
* Title (`title`, bold, elided), artist (`subtext`).
* Controls row centred: **shuffle, back, play/pause, forward, loop** (P); play/pause a 44 px filled
  circle, the rest 34 px flat; shuffle and loop tinted `accent` when on; loop cycles None →
  Playlist → Track with a "1" badge on Track; shuffle/loop hidden when the player does not expose
  them; disabled buttons 40 % (Q `MediaCard.qml:140-218`).
* The seek knob repaints when it moves ≥ 1 physical px, captions once a second, only while shown.
  Empty: "Nothing playing".

#### 6.8.6 Power grid (`power_grid.rs`, a `Dialog`)

> **Contract (00):** A19: `interactive = false`; a `Challenge` tile is disabled with "Needs
> authentication".

* Full-screen 60 % scrim on every output, grid centred on the focused output (C30). Tiles 150×150,
  24 apart, radius 12, glyph 44 + label `title`: **Lock ``, Log out ``, Sleep `󰒲` / Hibernate
  `󰋊`, Reboot ``, Shut down ``** (P's words, UX §8.7); Hibernate only when `power.can_hibernate`
  is `Yes` (then 3+3, else 3+2 with the second row centred); an action whose capability is `No`
  or `Na` is disabled at 40 %.
* States: hover or keyboard selection `card_active` + 2 px `accent` border; **armed** tile
  `negative` at 45 % with the line "Press again to log out / reboot / shut down" under the grid;
  armed state expires after 3 s (fake-clock testable).
* Actions: Lock → `Lock(User)`; Log out → armed → `Action(Exit)`; Sleep → `Lock(Sleep)` then, once
  locked, `Helper(Power(Suspend))`; Hibernate the same with `Hibernate`; Reboot/Shut down → armed →
  `Helper(Power(Reboot|PowerOff))` (logind with `interactive = false`, HS §8). Hint line
  "←→↑↓ to choose, Enter to press, Esc to close". Arrows move in 2-D, Tab next, Enter/Space
  press, Esc or a click on the scrim closes (Q `controlcentre/PowerMenu.qml`).
* Physical input only (§1.3). Tests use the fake login1 on the private system bus (never the real
  one, AP §9).

**Tests:** unit `ordinal_suffixes` (1st, 2nd, 3rd, 4th, 11th, 12th, 13th, 21st, 22nd, 23rd, 31st),
`ring_sweep_and_snap`, `wmo_mapping_table`, `dial_colour_thresholds`, `player_order_and_selection`,
`position_extrapolation_and_clamp`, `loop_cycle`, `power_grid_arm_expires_after_3s`,
`hibernate_tile_only_when_can`; preview `control-centre` (all four cards with fixtures),
`power-grid`; e2e `panel_control_centre_weather_from_fixture` (`SKARN_PANEL_WEATHER_URL` =
`e2e/fixtures/open-meteo.json`: the card's place and temperature texts via `panel-state` debug
text), `panel_media_play_pause` (the fake MPRIS player records `PlayPause`),
`panel_power_grid_reboot_needs_two_presses` (fake login1 records `Reboot(false)` only after the
second press).

### 6.9 Clock and calendar (CMP.3; UX §4)

> **Contract (00):** A15: local offsets come from `WallClock` (computed on `skarn-ui-raster`); the
> clock does not tick each second unless the tooltip shows.

* **Clock:** `HH:MM` (24 h), `body` bold, 12 px padding; text changes on the minute. **Tooltip**
  `HH:MM:SS` after 500 ms of hover, updating every tick while shown (P). Click toggles the
  calendar.
* **Calendar popup** (300 wide, "very standard", C22):
  * header: the full date "Sunday 27 September 2026" in `subtext`;
  * navigation row: `‹` and `›` (28×28), month and year bold centred (click → current month),
    a **Today** button (K);
  * grid: 8 columns — `W` column 36 px (`accent`, ISO 8601 week numbers), then Mo…Su (Monday
    first); always 6 rows; cells ~32×28, radius 4; days outside the month `subtext` at 50 %;
    today `accent` fill, `on_accent` bold; the keyboard highlight a `card_active` fill.
  * wheel over the grid: previous/next month (K); keys: PgUp/PgDn month, Home today, arrows move
    the highlighted day (crossing months), Esc closes. Clicking a day highlights it (no events).
* Model (`calendar.rs`, pure): `month_grid(year, month) -> [[Day; 7]; 6]` starting on the Monday of
  the week containing the 1st; `iso_week(date)` via chrono's `IsoWeek`.
* Local time: `chrono::Local` (already a dependency, `Cargo.toml:47`; used by the screenshot path,
  `src/screenshot/config.rs:20`). **[unverified]** whether chrono's `Local` re-reads
  `/etc/localtime` per call; if a profile shows a `stat` per tick, the offset is cached per
  minute (a bounded exception to "no disk on the main thread" either way: one `stat` of a cached
  file).

**Tests:** unit `iso_weeks_edge_years` (2020-12-31 = W53, 2021-01-03 = W53, 2021-01-04 = W1,
2026-12-28 = W53), `grid_starts_monday_and_has_6_rows` (Feb 2021 starting on Monday, Feb 2026),
`tooltip_ticks_only_while_visible`, `minute_change_is_the_only_bar_damage` (preview damage
invariant); e2e `panel_clock_shows_injected_time` (`set-wall-clock` 2026-01-01T09:05 → the clock
text `09:05` in `panel-state`; tooltip `09:05:00`).

### 6.10 Clipboard manager (CMP.12; UX §9, C23)

> **Contract (00):** A21: §6.10.1 is CORE.4's feed with 01's messages (one mime per offer; a
> password-manager offer is never offered); CMP.12 is §6.10.2 with `Req::ClipboardRestore`,
> `ClipboardDelete`, `ClipboardWipe`.

#### 6.10.1 The feed (`clipboard/feed.rs`)

* **Recording:** on every new **clipboard** selection (not primary) — a Wayland client's
  (`SelectionHandler::new_selection`, `src/selection.rs:515`), an X11 client's (the XWM selection
  callback in `src/xwayland.rs`, one call line, (A)), or Skarn's own
  (`Skarn::set_owned_selection`, `src/selection.rs:480`) — when the panel and `[panel.clipboard]
  enable` are on and the source's app id is not in `ignore_apps`: `ToHelper::ClipboardOffer{serial,
  mimes, app_id, pid, sensitive}` with `sensitive` = the offer lists
  `x-kde-passwordManagerHint` (then the helper records nothing; Skarn does not even send the
  mimes: it sends `sensitive: true` and an empty list).
* The helper answers `ClipboardWant{serial, mime}` (≤ 2 per offer: one text, one image or
  `text/uri-list`). Skarn, if `serial` is still the current selection: for a client source,
  creates a pipe (`O_CLOEXEC`), asks the source to write into the write end (Smithay's
  `request_data_device_client_selection(seat, mime, fd)` **[verify the exact 0.7 name]**; for X11
  the XWM's equivalent), and sends the read end with `ToHelper::ClipboardData{serial, mime}` (one
  fd, SCM_RIGHTS); Skarn closes its copies at once and never reads. For Skarn's own selection: a
  sealed memfd of the bytes. A stale serial: `ClipboardData{…}` with no fd (the helper drops it).
* **Restoring:** `Helper(ClipPick{id})` → `Reply::ClipData{entries: Vec<(Vec<String> /* mimes */,
  usize /* fd index */)>}` with one sealed memfd per entry (≤ 64 MiB in all). Skarn checks seals
  and sizes (PROTO rules), copies into `Arc<[u8]>` (bounded CPU: ≤ 64 MiB memcpy) and emits
  `ClipboardEntries(OwnedSelection{entries})` → `Skarn::set_owned_selection(Clipboard, …)`. That
  new selection is itself offered to the helper, which deduplicates by hash and moves the entry to
  the top (HS §13).

#### 6.10.2 The manager (`clipboard/mod.rs`, a `Dialog` without scrim)

* Opens on the output **under the pointer**, card's top-left at pointer + (12, 12); if it would
  cross the right or bottom edge it flips to the other side of the pointer (UX §9). Card 440 × 560.
  `Super+C` again, Esc or a click off the card closes (`Dialog::clicked`).
* Top: search field (36 px, placeholder "Search clipboard…", Q `modules/Clipboard.qml:88`) and a
  wipe button (trash glyph; first press arms "Press again to clear the history" for 3 s, second
  → `Helper(ClipWipe)`).
* List, newest first, 4 apart, `card` rows (hover `card_hover`, selected `card_active`), virtualised:
  * **Text:** `caption`, ≤ 4 lines, wrapped anywhere.
  * **Image:** the image itself (`thumb` ImageId), fit to width, ≤ 160 tall; below "1920×1080 · PNG ·
    2.1 MiB" (Q `:173`).
  * **Files / folders** (`text/uri-list`): up to 5 rows of a 32 px freedesktop icon (the helper's
    mime lookup: `inode/directory` → `folder`, …) or a real thumbnail for images, the name
    (dimmed when the file no longer exists) and the path (middle-elided); then "+N more".
  * **Colour** (`#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(…)`): a 36×24 swatch + the value bold.
  * **Link** (a single `http(s)://` URL): `text-html` icon + the URL in `accent`, middle-elided.
* Typing filters locally over each entry's `search_text` (the helper's ≤ 4 KiB of text, file
  names and paths). ↑/↓/Tab move; Enter or click → `Helper(ClipPick{id})` then close; Delete with
  an empty query, or right click → `Helper(ClipDelete{id})`.
* Empty "Clipboard is empty"; not received yet "Loading…"; `[panel.clipboard] enable = false`
  "Clipboard history is off"; helper down: the replica's entries, picking disabled.
* Overlay: never in captures (AP §6, KR §3.1).

**Tests:** unit `sensitive_offer_sends_no_mimes`, `ignore_apps_not_recorded`,
`stale_serial_gets_no_fd`, `flip_placement_at_edges`, `filter_matches_paths`, `wipe_needs_two_presses`,
`colour_and_link_detection`; seat harness `clipboard_feed_passes_pipe_never_reads` (a client
offers text; the fake helper wants `text/plain`; it receives an fd and reads the client's bytes;
Skarn's side holds no fd afterwards); preview `clipboard`; e2e `panel_clipboard_history_and_restore`
(the e2e's own Wayland client sets the clipboard to "one", then "two"; Super+C; the list shows
both, newest first; pick "one"; a data-control client then reads "one").

### 6.11 Lock screen and idle (CMP.14; UX §10, C24, C25)

> **Contract (00):** A10: the lock UI, dots included, is drawn in the secure band (never
> captured), not in the lock branch; the conversation is 01's
> `UnlockTry`/`UnlockPrompt`/`UnlockResult` with a 60 s attempt. A11: locking is refused when
> skarn-auth cannot unlock. A3: the timeouts are `[idle] lock_after`, `screen_off_after`; the PAM
> service `[lock] pam_service = "skarn-lock"`. A10: the keyboard focus stays `None` for the whole
> internal lock (secure surfaces use `keyboard: None`, keys arrive as `KeyAction::LockUi`), and
> `lock_focus_changed`/`lock_give_keyboard` treat `PhaseKind::Internal` as having no surface to
> refocus. A11: §6.11.5's sleep path goes through CORE.5: CMP.14 answers
> `PanelEvent::SleepImminent` with `lock_internal(Sleep)` then `panel_sleep_lock_ready(cookie)`, or
> with `panel_sleep_lock_ready` alone when locking is refused. A23: the background is CORE.3's
> `blurred` image from `panel_wallpaper(output)`.

#### 6.11.1 The internal locker (`src/lock.rs`, serialize)

* New phase `LockPhase::Internal { generation: u64, since: Instant, reason: LockReason }` with
  `LockReason = User | Idle | Sleep | Logind | PowerGrid`, and `PhaseKind::Internal`.
* `Skarn::lock_internal(reason)`: `Unlocked` → blank every output at once (S1's `start_lock`,
  `src/lock.rs:425`), `LockView{surface: None, internal: true, ..}` on every output, phase
  `Internal`, `on_lock_changed(true)`, every panel popup, preview, toast and panel dialog closes
  (the modal manager suspends its dialogs as today, `src/ui/mod.rs:2249`). `Locking`/`Locked`/
  `Abandoned`/`Internal` → nothing (ok).
* **Locked when drawn:** `lock_ready` (`src/lock.rs:269`) counts a presented frame as "with its
  lock surface" when it contained the internal lock UI of this generation (the backend already
  reports the generation per presented frame). Consumers of "locked" (logind's sleep inhibitor,
  §6.11.5) are told then.
* **A client locker while `Internal`:** `lock_request` (`src/lock.rs:225`) answers `Refuse`
  (`finished`), except when the auth helper is **failed** (its restart policy gave up or the
  binary is missing): then `TakeOver`, as for an abandoned lock (S1 recovery semantics).
* **Unlock:** only `Skarn::unlock_internal(generation)`, called by `panel_apply` for
  `Intent::Unlock{generation}` that the lock screen emits on `FromAuth::Done{conv, ok: true}` for
  the conversation of this generation. Anything else — IPC, binds, a client's
  `unlock_and_destroy`, logind `Unlock` — never ends an internal lock. Unlock restores the focus
  recorded by `lock_keeps_keyboard` (`src/lock.rs:398`) and calls `on_lock_changed(false)`.
* **Keys:** the key filter's `press_locked` (`src/input.rs:387-411`) gains: while the phase is
  `Internal` and the key is **physical**, it becomes `KeyAction::LockUi(UiKey)` (instead of
  `Swallowed`) for the lock screen; synthetic keys stay `Swallowed`. VT switch and `when-locked`
  binds keep their priority. Pointer: `lock_pointer_target` (`src/lock.rs:341`) answers the lock UI
  (a `PointerTarget::Shell` hit) for physical input only.
* **Render:** the lock branch (`src/backend/render_elements.rs:703`) draws, for an internal view,
  the `[lock] color` clear, the blurred wallpaper and the lock UI **without the password dots**;
  the dots and the caret are drawn by the overlay path (`src/backend/overlay.rs`), which captures
  never contain — so an output capture of the lock screen (S1 rule) never shows the password's
  length.

#### 6.11.2 The lock UI (`lock_screen.rs`)

Every output, centred column, 16 px spacing (Q `modules/LockContent.qml`):
* background: the wallpaper's `blurred` image for that output (helper-made, §6.13) cover-scaled,
  brightness −15 % and 25 % black on top (a fill); `panel_desktop` without a wallpaper;
* `HH:MM` 120 px bold; the date "Sunday 27 September" 22 px `subtext`;
* 40 px space; user glyph `` + login name (`$USER` at start, else `getpwuid`) 14 px;
* password field 340×46, pill, lock glyph `` (spinner `` while checking), dots `●`, placeholder
  "Password"; a "Caps Lock is on" caption under it when `DeskView.caps_lock` (K);
* error line in `negative`, space reserved ("Wrong password", or PAM's message), so nothing jumps.

One shared state for all outputs (Q). Any key wakes the outputs (S1 wake rule) and focuses the
field; Esc clears it; Enter submits; a failed attempt clears the field and shakes it (±8 px, 200
ms) **[new]**.

**Conversation** with skarn-auth (§7.12): on lock, `Auth(LockBegin{conv, service: pam_service,
user})`; `Prompt{conv, echo, text}` sets the placeholder (trailing colon removed) and the field's
secret mode (`echo == false`); Enter → `Auth(Respond{conv, secret})` with the field's
`Zeroizing<Vec<u8>>` buffer moved into the message (the field is emptied, KIT's secret field),
field disabled + spinner; `Message{conv, error, text}` → the error line (or an info line);
`Done{conv, ok}`: ok → `Unlock{generation}`; not ok → error "Wrong password", a new
`LockBegin` (a fresh conversation). While a conversation is in flight no new submit is taken.
Deadline: 30 s without an answer → "Authentication timed out", conversation cancelled
(`Auth(Cancel{conv})`) and restarted. The field is zeroed on submit, Esc, unlock and after 30 s
without typing.

#### 6.11.3 Idle (`idle.rs`)

* One calloop timer, never re-armed per input event: it fires at `last_activity + next_deadline`;
  when it fires it reads `Skarn::last_activity_ms()` (`src/idle.rs:285`) and
  `Skarn::idle_inhibited()` (`src/idle.rs:250`) and decides (pure `idle_step(now, last_activity,
  inhibited, locked, outputs_off, cfg) -> (Option<IdleDo>, next_deadline)`):
  * not locked, not inhibited, idle ≥ `lock_after` → `Lock(Idle)`;
  * idle ≥ `screen_off_after` (inhibitors count only while unlocked, S1's rule) and some output lit
    → `Skarn::set_all_outputs_power(Off, PowerCause::Idle)` (new `PowerCause::Idle`,
    `src/power.rs:98`, (A));
  * otherwise re-arm for the earliest remaining deadline (from the *last* activity, so activity in
    between only moves the deadline, costing nothing per event).
* Waking is S1's (`power_wake`, `src/power.rs:580`); a lit output after wake stays lit until the
  next `screen_off_after` of idleness.
* `lock_after = 0` / `screen_off_after = 0` disable each. An external idle daemon on
  ext-idle-notify keeps working independently.

#### 6.11.4 Actions and binds

`lock` action (§3), `Super+L` default with the panel (C11), the power grid's Lock tile.

#### 6.11.5 logind (through the helper, §7.10)

* `Event::LockRequested{reason: Logind}` (`loginctl lock-session`) → `Lock(Logind)`.
* `Event::PrepareForSleep` → `Lock(Sleep)`; when the lock is drawn (§6.11.1) →
  `Helper(LockedForSleep{generation})`, which releases the helper's delay inhibitor (HS §8); if
  already locked, answered at once.
* `Event::UnlockRequested` is ignored (C24) **[revisit]**. Skarn sends
  `Helper(SetLockedHint(bool))` on every lock change (other agents read it).

#### 6.11.6 Failure modes (fail closed)

| Situation | Behaviour |
|---|---|
| skarn-auth restarting | the field shows "Authentication service restarting…", disabled; resumes with a new conversation when `Status{pam: Ready}` arrives |
| skarn-auth failed / missing | the field shows "Authentication unavailable. Switch to a text console (Ctrl+Alt+F2) to recover." The session stays locked; `[lock] recovery` (`src/lock.rs:83`) runs once (as for a dead locker); a client locker may take over (§6.11.1) and unlock by its own protocol |
| the panel helper down | no wallpaper blur (plain colour), no logind events; the lock works |
| `panel` turned off by reload while locked | the internal lock stays until PAM unlocks it (skarn-auth is kept running while an internal lock exists) |
| Skarn crash | the session ends (as for any compositor); no state to leak |

**Tests:** unit (lock) `internal_phase_transitions`, `client_lock_refused_while_internal`,
`client_takes_over_when_auth_failed`, `only_auth_success_unlocks`, `ready_counts_internal_ui_frames`;
unit (idle) `idle_step_table` (inhibited, locked, zero disables, screen-off before lock,
activity moves deadlines); seat harness `internal_lock_routes_physical_keys_only` (a typist
key never reaches the field; a physical one does), `unlock_restores_focus`,
`dots_only_in_overlay` (the capture element list of a locked output has no dot elements);
e2e `panel_lock_unlock_with_pam` (PAM test confdir with `pam_permit` for the right password via a
test stack that checks a sentinel, per AUTH's harness: Super+L; readback shows the lock UI; type
the sentinel on the physical headless keyboard; Enter; unlocked; then grep Skarn's, both helpers'
and the bus's logs for the sentinel → absent), `panel_idle_locks_and_blanks` (`[panel.idle]
lock_after = 2`, `screen_off_after = 4` in the test config; wait on `lock.phase` and the output's
`power = off`).

### 6.12 Polkit dialog (CMP.15; UX §11, C26)

> **Contract (00):** A10, 00 §1.5: the messages are 01's
> `PolkitBegin`/`PolkitStart`/`PolkitRespond`/`PolkitResult`/`PolkitCancel`; the queue holds 8. 00
> §0.3: a taken agent is also shown in the control centre.

* A `Dialog` (modal manager): centred on the focused output, 35 % scrim, keyboard exclusive, over
  fullscreen, physical input only. Card 440 wide, 20 px margins, 14 px spacing (Q
  `modules/Polkit.qml`):
  1. 48 px icon (the request's `icon_name`, else `dialog-password`) beside "Authentication
     required" (`title` bold) and the request's message (wrapped, `subtext`);
  2. "Authenticating as <display name>"; with several identities a dropdown (K) →
     `Auth(PolkitSelect{req, identity})` (restarts the conversation);
  3. password field (placeholder = the PAM prompt without its trailing colon; visible text when
     `echo`);
  4. error/info line ("Authentication failed, try again" in `negative`, or PAM's message);
  5. a **Details** expander (K): the action id and vendor;
  6. **Cancel** and **Authenticate** (accent), 34 px, right-aligned.
* Enter submits (`Auth(Respond{conv, secret})`), Esc cancels (`Auth(PolkitCancel{req})`). A
  failed attempt clears the field and keeps the dialog (AUTH restarts the helper session with the
  same cookie). `PolkitDone{req, _}` closes it.
* Queue: at most 8 requests (the modal manager's `MAX_MODALS`, `src/ui/mod.rs:147`); more are
  cancelled with `PolkitCancel`. While locked the dialog waits (suspended by the manager).
* `Status{polkit: Taken(owner)}` (hyprpolkitagent still running): no dialog ever; a one-time
  `warn` log line naming the owner, and the status in `panel-state` (UX §16). **[revisit: surface
  it in the UI, e.g. a line in the control centre]**

**Tests:** unit `identity_switch_restarts_conversation`, `queue_limit_cancels_ninth`; seat harness
`polkit_dialog_takes_keyboard_and_returns_it`, `synthetic_keys_never_reach_polkit_field`; preview
`polkit` (one and three identities); e2e `panel_polkit_fake_authority` (a fake
`org.freedesktop.PolicyKit1.Authority` on the private system bus calls `BeginAuthentication`
through AUTH's test hooks; type the sentinel; the fake agent-helper socket receives it; the
dialog closes on `SUCCESS`; logs have no sentinel).

### 6.13 Wallpaper (CMP.13; UX §12, C27)

> **Contract (00):** A23, A8: Skarn asks `Req::WallpaperDecode` per output size (with `fill`) and
> the blurred variant; the images arrive premultiplied ARGB8888 into the kit's store; there is no
> `ToHelper::Outputs` or `Event::WallpaperImage`. CORE.3 sends both requests (the blurred one at one
> eighth of the size) and holds the handles; CMP.13 draws `sharp` from `panel_wallpaper(output)`.

#### 6.13.1 Drawing (`wallpaper/mod.rs`)

* Per output a `Wallpaper{current: Option<(ImageId, texture)>, previous: Option<…>, fade:
  Option<Anim>}` drawn by the wallpaper band as a `PhysicalTexture`
  (`SkarnRenderElement::Physical`, S1 SHOT.4) exactly covering the output (the helper already
  cover-cropped it to the output's physical size); no wallpaper → a `panel_desktop` solid.
* Skarn tells the helper the physical size of every output (`ToHelper::Outputs`, on add, remove,
  mode or scale change); the helper answers `Event::WallpaperImage{output, image, blurred}` —
  `image` the full-size decoded RGBA (e.g. 3840×2160 = 33 MB sealed memfd), `blurred` a 1/8-size
  blurred copy for the lock screen. Until a new image arrives after a size change, the old texture
  is scaled.
* Change: 400 ms cross-fade (previous at `1 − t`, new at `t`), then the previous texture is freed
  and `ImageRelease` sent. Budget: one full-size texture per output + one during a fade.
* Drawn only when `[general] panel` and `[panel.wallpaper] enable`; a Background-layer client is
  drawn over it (C27). A click on the wallpaper with a popup open closes the popup (consumed).

#### 6.13.2 Picker (`wallpaper/picker.rs`, a `Dialog`)

* Centred on the focused output, card min(1180, W − 80) × min(760, H − 120) (Q
  `modules/WallpaperPicker.qml:12-13`), 35 % scrim.
* Top row: search field + "386 images" count. Grid: columns = ⌊width / 270⌋, 16:9 cells, 4 px
  inset, radius 6; thumbnails (`thumb` ImageIds, 320 px, arriving as the helper makes them, fading
  in) cover-cropped; the current wallpaper a 2 px `accent` border; hover or keyboard selection a 2 px
  `text` border and a 22 px filename strip on 60 % black. Virtualised; thumbnails requested for
  visible rows ± 1 (`Helper(WallpaperThumbs{ids})`).
* Opens scrolled to and selecting the current one. Arrows move, typing filters by relative path,
  Enter or click → `Helper(WallpaperSet{id})` (applies to every output, persisted by the helper)
  and closes; Esc closes.
* States: "Scanning…" while `state = Scanning` with no entries; "No images in <folder>";
  "<folder> does not exist".

**Tests:** unit `crossfade_alpha_curve`, `picker_columns`, `filter_by_relative_path`,
`opens_on_current`; preview `wallpaper-picker`; Vulkan validation of the band (the `--ui-preview`
run); e2e `panel_wallpaper_set_and_drawn` (a temp folder with two generated PNGs of known colours;
Super+W, pick the second; readback at the output's centre, below all windows, is that colour; a
Background-layer client of another colour then covers it).

---

## 7. The payloads the components need (`skarn-panel-proto`)

> **Contract (00):** A6: superseded by 01 §5–§6 (the wire), with the name map in 00 §1.5; the
> fields the components need are all there, `sender_pids` added.

PROTO owns framing, `Hello`, `Snapshot/Upsert/Remove/Done{seq}`, `ImageDefine/ImageRelease`,
`ReqId`, `ObjId(u64)` + `gen: u32`, error codes and limits (AP §4.3–4.5). This section fixes the
**payload types** the components read and the **requests** they send, so PROTO, HELP and AUTH can
produce exactly this. Names are proposals; the contract reconciles. All strings are UTF-8 and
length-capped by the producer (caps in brackets); Skarn treats over-long values as a protocol
error (AP §4.3).

### 7.1 Shared

```rust
pub enum IconRef {                      // what to draw for an icon
    None,
    Name { name: String /*[256]*/, theme_path: Option<PathBuf> }, // resolved by Skarn's icon thread
    File(PathBuf),                      // an absolute SVG/PNG path from a .desktop Icon= (Skarn's icon thread loads it)
    Image(ImageId),                     // pixels the helper decoded (tray pixmaps, notification images, art)
}
pub enum ReplyErr { Gone, NotFound, Unavailable, Failed(String /*[256]*/), Timeout }
```

### 7.2 Apps (`Domain::Apps`, `Domain::Favourites`)

```rust
pub struct AppEntry {
    pub id: ObjId, pub desktop_id: String,              // "org.mozilla.firefox" (no .desktop)
    pub name: String, pub generic_name: Option<String>, pub comment: Option<String>, // localised
    pub keywords: Vec<String>, pub icon: IconRef,
    pub categories: Vec<MainCategory>,                  // empty = Other
    pub actions: Vec<DesktopAction>,                    // id, name, icon
    pub startup_wm_class: Option<String>,
}   // NoDisplay/Hidden/OnlyShowIn/NotShowIn/TryExec already applied by the helper
pub enum MainCategory { AudioVideo, Development, Education, Game, Graphics, Network, Office,
                        Science, Settings, System, Utility, Other }
pub struct Favourites { pub desktop_ids: Vec<String> }  // one object, add order
Req::Launch { desktop_id: String, action: Option<String>, token: String }
    -> Reply::Spawn { argv: Vec<String>, cwd: Option<PathBuf>, terminal: bool } | Reply::Activated
Req::SetFavourite { desktop_id: String, on: bool } -> Reply::Ok
Req::Calc { seq: u64, query: String /*[1024]*/ }    // answered by Event::CalcResult { seq, answer: Option<String /*[256]*/> }
```

### 7.3 Workspaces, windows

None: from Skarn (`DeskView`, §5.2).

### 7.4 Tray (`Domain::Tray`)

```rust
pub struct TrayItem {
    pub id: ObjId, pub gen: u32, pub sni_id: String, pub title: String, pub category: TrayCategory,
    pub status: TrayStatus /* Passive | Active | NeedsAttention */,
    pub icon: IconRef, pub attention_icon: IconRef, pub overlay_icon: IconRef,
    pub tooltip: Option<TrayTooltip { title: String, body: String /* plain, markup stripped [1024] */ }>,
    pub item_is_menu: bool, pub has_menu: bool,
}
pub struct MenuNode {
    pub item: i32, pub kind: MenuKind /* Normal | Separator */, pub label: String /*[256], mnemonics removed*/,
    pub mnemonic: Option<u16>, pub enabled: bool, pub visible: bool, pub icon: IconRef,
    pub toggle: Toggle /* None | Check(bool) | Radio(bool) */, pub shortcut: Option<String>,
    pub submenu: bool, pub children: Vec<MenuNode>,      // depth ≤ 8, ≤ 500 nodes in all (helper cuts)
}
Req::TrayActivate { id, gen, x: i32, y: i32, token: String }
Req::TraySecondaryActivate { id, gen, x, y }
Req::TrayContextMenu { id, gen, x, y }
Req::TrayScroll { id, gen, delta: i32, horizontal: bool }
Req::MenuOpen { id, gen } -> Reply::Menu(MenuNode)       // root
Req::MenuAboutToShow { id, gen, item: i32 } -> Reply::Menu(MenuNode)
Req::MenuEvent { id, gen, item: i32, kind: MenuEventKind /* Clicked | Opened | Closed */ }
Event::MenuChanged { id, gen, root: MenuNode }           // LayoutUpdated while a menu is open
```

### 7.5 Audio (`Domain::Audio`)

```rust
pub struct AudioNode {
    pub id: ObjId, pub name: String, pub description: String,
    pub kind: NodeKind /* Sink | Source | Playback | Capture */,
    pub volume: f32 /* cubic UI scale, 0.0..=1.5 */, pub mute: bool, pub is_default: bool,
    pub device: Option<ObjId>, pub target: Option<ObjId>,  // streams: the node they play to / record from
    pub state: NodeState /* Running | Idle | Suspended */,
    // streams only:
    pub app_name: Option<String>, pub icon: IconRef, pub media_name: Option<String>,
    pub pids: Vec<u32>,            // sec.pid, then application.process.id, each followed by ancestors (HS §4)
    pub binary: Option<String>, pub app_id: Option<String>,  // Flatpak/portal id
}
pub struct AudioDevice { pub id: ObjId, pub description: String, pub icon: IconRef,
    pub profiles: Vec<Profile { index: u32, name: String, description: String, priority: u32, available: bool }>,
    pub active: u32, pub off: Option<u32> }
pub struct AudioStatus { pub available: bool, pub reason: Option<String> }   // one object
Req::SetVolume { node: ObjId, volume: f32 } -> Reply::Ok     // coalesced by Skarn (§6.7.4)
Req::SetMute { node: ObjId, mute: bool } -> Reply::Ok
Req::SetDefault { node: ObjId } -> Reply::Ok
Req::SetProfile { device: ObjId, index: u32 } -> Reply::Ok
```

### 7.6 Notifications (`Domain::Notifications`, `Domain::NotifSettings`)

```rust
pub struct Notification {
    pub id: u32 /* the D-Bus id */, pub app_name: String, pub desktop_entry: Option<String>,
    pub sender_pids: Vec<u32>,     // GetConnectionUnixProcessID + ancestors
    pub app_icon: IconRef, pub image: Option<ImageId>,         // ≤ 256 px
    pub summary: String /*[512]*/, pub body: Vec<Span> /*[4096 chars in all]*/,
    pub actions: Vec<NotifAction { key: String, label: String, icon: Option<IconRef> }>, // ≤ 8
    pub urgency: Urgency /* Low | Normal | Critical */, pub resident: bool, pub transient: bool,
    pub received_unix_ms: i64, pub expire_timeout_ms: i32, pub alive: bool,
}
pub struct Span { pub text: String, pub bold: bool, pub italic: bool, pub underline: bool, pub link: Option<String> }
pub struct NotifSettings { pub dnd: bool }
Event::Notified { id: u32, replaced: bool }       // after the Done that carries the upsert
Req::NotifInvoke { id: u32, key: String, token: String } -> Reply::Ok
Req::NotifDismiss { id: u32 } -> Reply::Ok        // NotificationClosed(2), removed from history
Req::NotifClearAll -> Reply::Ok
Req::SetDnd(bool) -> Reply::Ok
```
`transient` notifications are sent as upserts like the others but are never persisted; the
helper removes a transient entry itself 30 s after it arrived (or at once on `NotifDismiss`), and
Skarn shows it only as a toast, never in the history popup or the badge count.

### 7.7 Players (`Domain::Mpris`)

```rust
pub struct Player {
    pub id: ObjId, pub gen: u32, pub bus_name: String, pub identity: String,
    pub desktop_entry: Option<String>, pub pids: Vec<u32>,
    pub status: PlayStatus /* Playing | Paused | Stopped */,
    pub loop_status: Option<LoopStatus /* None | Track | Playlist */>, pub shuffle: Option<bool>,
    pub title: String, pub artists: Vec<String>, pub album: String,
    pub art: Option<ImageId> /* ≤ 512 px */, pub art_blur: Option<ImageId> /* 64 px, blurred */,
    pub length_us: Option<i64>, pub position_us: i64, pub rate: f64,
    pub position_at_mono_ms: u64,   // CLOCK_MONOTONIC of the sample (same clock as Skarn's)
    pub can_go_next: bool, pub can_go_previous: bool, pub can_play: bool, pub can_pause: bool,
    pub can_seek: bool, pub can_control: bool,
}
Req::Mpris { id, gen, cmd: MprisCmd /* PlayPause | Next | Previous | Stop | SetShuffle(bool)
    | SetLoop(LoopStatus) | SetPosition { us: i64 } | Raise */ } -> Reply::Ok
```

### 7.8 Stats, weather (`Domain::Stats`, `Domain::Weather`)

```rust
pub struct Stats { pub cpu: Option<f32>, pub ram_used: u64, pub ram_total: u64,
    pub gpu: Option<f32>, pub vram_used: Option<u64>, pub vram_total: Option<u64>, pub gpu_name: Option<String> }
pub struct Weather { pub state: WeatherState /* Loading | NoPlace | Unavailable | Ok */,
    pub place: String, pub units: Units, pub temp: f32, pub code: u8, pub is_day: bool,
    pub high: f32, pub low: f32, pub humidity: u8,
    pub hourly: Vec<Hour { unix: i64, temp: f32, code: u8, is_day: bool }> /* next 24 */,
    pub fetched_unix: i64, pub stale: bool }
```

### 7.9 Clipboard (`Domain::Clipboard`) and its feed

```rust
pub struct ClipEntry { pub id: ObjId, pub created_unix_ms: i64, pub kind: ClipKind,
    pub search_text: String /*[4096]*/, pub source_app: Option<String> }
pub enum ClipKind {
    Text { preview: String /* ≤ 4 lines × 200 chars */ },
    Image { thumb: ImageId, width: u32, height: u32, format: String, bytes: u64 },
    Files { items: Vec<FileItem { name: String, path: String, icon: IconRef, exists: bool, thumb: Option<ImageId> }> /* ≤ 5 */, total: u32 },
    Colour { rgba: [u8; 4], text: String },
    Link { url: String },
}
ToHelper::ClipboardOffer { serial: u64, mimes: Vec<String>, app_id: Option<String>, pid: Option<u32>, sensitive: bool }
ToSkarn::ClipboardWant { serial: u64, mime: String }
ToHelper::ClipboardData { serial: u64, mime: String }        // + 1 fd (pipe read end or sealed memfd), or none if stale
Req::ClipPick { id } -> Reply::ClipData { entries: Vec<(Vec<String>, u8 /* fd index */)> } // + sealed memfds
Req::ClipDelete { id } -> Reply::Ok
Req::ClipWipe -> Reply::Ok
```

### 7.10 Power and logind (`Domain::Power`)

```rust
pub struct PowerCaps { pub suspend: Can, pub hibernate: Can, pub reboot: Can, pub power_off: Can } // Can = Yes | No | Challenge | Na
Req::Power(PowerVerb /* Suspend | Hibernate | Reboot | PowerOff */) -> Reply::Ok
Req::LockedForSleep { generation: u64 } -> Reply::Ok     // releases the delay inhibitor
Req::SetLockedHint(bool) -> Reply::Ok
Event::LockRequested { reason: LogindReason /* Lock */ }
Event::PrepareForSleep
Event::UnlockRequested                                    // ignored (C24)
```

### 7.11 Wallpapers (`Domain::Wallpapers`)

```rust
pub struct WallpaperFolder { pub folder: PathBuf, pub state: ScanState /* Scanning | Ready | Missing | Empty */,
    pub count: u32, pub current: Option<ObjId> }         // one object
pub struct WallpaperEntry { pub id: ObjId, pub rel_path: String, pub thumb: Option<ImageId> } // upserted in batches
ToHelper::Outputs { outputs: Vec<(String /* name */, u32, u32 /* physical size */)> }
Req::WallpaperThumbs { ids: Vec<ObjId> } -> Reply::Ok     // thumbnails for visible cells, upserts follow
Req::WallpaperSet { id: ObjId } -> Reply::Ok
Event::WallpaperImage { output: String, image: ImageId, blurred: ImageId }
```

### 7.12 skarn-auth (the auth link only)

```rust
// Skarn -> skarn-auth
ToAuth::LockBegin { conv: u64, service: String, user: String }
ToAuth::Respond { conv: u64, secret: Secret }          // Secret = Zeroizing<Vec<u8>>, Debug redacted
ToAuth::Cancel { conv: u64 }
ToAuth::PolkitSelect { req: u64, identity: u32 /* index */ }
ToAuth::PolkitCancel { req: u64 }
// skarn-auth -> Skarn
FromAuth::Status { pam: Ready | Unavailable(String), polkit: Registered | Taken(String) | Unavailable(String) }
FromAuth::Prompt { conv: u64, echo: bool, text: String }
FromAuth::Message { conv: u64, error: bool, text: String }
FromAuth::Done { conv: u64, ok: bool }
FromAuth::PolkitBegin { req: u64, conv: u64, action_id: String, message: String, icon_name: String,
    vendor: Option<String>, identities: Vec<Identity { kind: User | Group, id: u32, display: String }>, selected: u32 }
FromAuth::PolkitDone { req: u64, outcome: Success | Failed | Cancelled }
```
Polkit conversations reuse `Prompt/Message/Respond/Done` with the `conv` of the request.

### 7.13 Visibility

`ToHelper::Visible { popups: PopupSet }` — bits `ControlCentre`, `Mixer`, `Notifications`,
`Launcher`, `Clipboard`, `WallpaperPicker`, `TaskPreview` — sent when the set changes (the helper
samples stats only with `ControlCentre`, refreshes stale weather on it, and may postpone thumbnail
work otherwise).

---

## 8. Performance budgets

| Situation | Budget | How it is met / checked |
|---|---|---|
| Idle desktop, panel on, no popup | **0 renders**; one wakeup per second (clock tick) costing < 20 µs; no helper traffic caused by Skarn | tick compares the minute string; preview damage test; e2e `panel_idle_renders_nothing` (`frame-counters` unchanged over 3 s with a fixed wall clock) |
| Minute change | one relayout of the bar's clock; damage = the clock rect | preview damage invariant |
| Tooltip / history ages / calendar seconds visible | 1 relayout/s, damage = changed labels | unit + preview |
| Toast shown | repaint only when the line crosses a physical pixel (≤ refresh rate, ≤ 143/s at 1.5×), damage = the line | unit `line_repaint_schedule…` |
| Control centre shown | ring ≤ 20 re-rasters/s (136 px ring ≈ 204 px at 1.5×), dials 300 ms eases, stats 1 Hz, seek knob per physical px | KIT's rasteriser caches by params × scale |
| Hover preview shown | ≤ 30 thumbnail redraws/s per window, only for windows whose content changed; none after close | `ThumbSet` lifetimes; capture unit |
| Launcher keystroke | ranking ≤ 2 ms for 5000 entries; layout of visible cells only | unit bound |
| Window opened/closed/retitled | `DeskView` rebuild ≤ 0.3 ms for 50 windows; relayout of the task strip only | unit bench |
| Helper `Done` with 1000 upserts | one relayout per affected component, one repaint per output | PROTO's flood test + ours |
| Fullscreen output | the bar, toasts and their timers render nothing there (fullscreen branch omits the bands; timers skip outputs with `fullscreen_shown`) | e2e: frame counters of a fullscreen output unchanged across a clock minute |
| Output off (DPMS) | nothing renders (S1, `src/backend/surface.rs:440-450`); panel timers skip unlit outputs | — |
| Memory | wallpaper: one full-size texture per output (+1 during a 400 ms fade) and one 1/8 blurred; images through PROTO's LRU (96 MiB); thumbnails only while shown | — |
| Main-thread work per input event on the bar | ≤ 0.5 ms (hit test on the cached frame, one relayout) | — |

---

## 9. Security

* **No foreign parsing in Skarn.** Every image from outside (tray pixmaps, notification images,
  album art, clipboard images, wallpapers) arrives decoded as a sealed RGBA memfd; markup arrives as
  spans; menus as trees; Skarn decodes only its own bundled SVGs and theme icons (as S1 does). Skarn
  never makes a network request and has no D-Bus connection (AP §2.1, §3).
* **Secrets** (lock and polkit passwords) live only in the kit's secret field buffer
  (`Zeroizing<Vec<u8>>`, no copy/cut/drag, no IME echo, redacted `Debug`), move into
  `ToAuth::Respond` and travel only on the auth link; the field is zeroed on submit, cancel, unlock
  and after 30 s of no typing (AP §4.6). The dots are never in captures (§6.11.1). An e2e test types
  a sentinel and greps every log for it (§6.11, §6.12).
* **Lock integrity:** only physical input reaches the lock UI and the polkit dialog and the power
  grid (§1.3); only a PAM success for the current generation unlocks; the lock fails closed
  (§6.11.6); `panel-toggle` is refused while locked; there is no `unlock` action.
* **Launching:** argv from the helper is trusted (same uid) but audited (§5.3); web search opens
  only `xdg-open <url>`; notification links only `http`, `https`, `mailto`.
* **Activation tokens:** Skarn mints them only for a user's click or key on its own UI
  (`child_token`), so apps raised from the tray, a notification or the launcher come forward,
  others do not (S1 §12 rules).
* **Clipboard:** password-manager offers are never recorded; `ignore_apps` honoured; the manager is
  an overlay (not captured); Skarn never reads client data (pipes go straight to the helper).
* **Captures:** the bar, popups, toasts and wallpaper are in captures like any layer-shell panel
  (KDE-like); the clipboard manager, polkit dialog, power grid and password dots are not.
* **Resource limits:** Skarn bounds what it keeps (AP §4.4): 1000 notifications, 5000 clipboard
  entries, 5000 apps, 64 tray items, menus of 500 nodes, and drops the oldest with one log line.

---

## 10. Error cases

| Case | Component behaviour |
|---|---|
| helper not started yet (startup) | bar drawn at once with launcher, pills, tasks, clock; tray empty; mixer glyph unavailable; launcher "Loading applications…" |
| helper crashes | domains marked stale; tray dim and inert; sliders stop sending; pending calc/menu/launch dropped with their spinners; open tray menu closes; toasts already shown keep running; on the new snapshot everything refreshes without flicker (AP §5) |
| helper outdated (build mismatch, exit 2) | bar shows a `neutral` "!" in the tray slot with the tooltip "Panel helper outdated — reinstall Skarn" **[new]** |
| a D-Bus name taken (C28) | the component shows "Handled by another program" (tray: a single inert cell with that tooltip; notifications: the button tooltip and an empty history with that line); polkit: log + `panel-state` |
| request timeouts | tray menu 2 s → "No response"; launch 5 s → log; calc 2 s → no answer row; PAM 30 s → "Authentication timed out"; logind power verbs 5 s → log |
| stale `gen` in a request | `ReplyErr::Gone` → the object is gone locally at the next `Done`; menus close |
| an image id unknown (evicted) | placeholder, never an error (AP §4.5) |
| output unplugged with a popup open | the popup closes; toasts re-host on the new focused output; the wallpaper texture for that output is freed |
| config reload with bad `[panel]` | the whole reload fails as S1 does (no partial apply) |
| PipeWire absent | mixer "Audio unavailable"; volume actions `Unsupported{feature:"audio"}`; previews show no audio rows |
| no GPU stats | dials "–", "No GPU" |
| weather failure | cached data with the `neutral` stamp, or "Weather unavailable" |
| wallpaper folder missing | the picker says so; the current wallpaper keeps showing |
| auth failures | §6.11.6 |

---

## 11. Work packages

> **Contract (00):** 00 §2 is the plan (§2.5 lists each change); CMP.16 and CMP.17 are dissolved
> into TEST.6–TEST.8 and DOC.1.

Ids `S2.CMP.<n>` (the prefix is left out below), branches `pkg/S2.CMP.<n>`. "Done" is S1 §1.8's
(tests, clippy, `--test-renderer` and `--ui-preview` green under Vulkan validation for every
package that draws, config example + `--check-config`, `make e2e` for packages that own
scenarios). Cross-area dependencies use the other areas' working names (KIT.n, PROTO.n, HELP.n,
AUTH.n); the contract maps them.

| Pkg | Scope | Files | Depends on | Lane |
|---|---|---|---|---|
| **CMP.1** Framework and bar | `component.rs` (§5.3), `desk.rs` (§5.2) and its hook lines, `apply.rs`, `config.rs` (§2.2, all tables so later packages only read them), `strings.rs`, `bar.rs` (§6.1 incl. overflow slot), `tooltip.rs`, `fixtures.rs`, `preview_scenes.rs`, `seat_tests.rs` scaffolding with the fake helper/auth peers, `panel-state` test verb, `panel_refresh` per-turn step, the `[decorations]` `panel_*` keys and C6 default change, `[general] panel` if not provided elsewhere, `e2e/tests/panel.rs` scaffold | `src/panel/{component,desk,apply,config,strings,bar,tooltip,fixtures,preview_scenes,seat_tests}.rs`; `src/decor/mod.rs` [H serialize]; `src/hooks.rs` (A); `src/backend/mod.rs` (A: one per-turn line); `src/backend/testctl.rs` (A: one verb); `src/ui/preview.rs` (A: one call); `src/config/mod.rs` [H serialize]; `config.example.toml` (A); `src/main.rs` (A: `--check-config` line); `e2e/tests/panel.rs` (creates) | KIT: bands, input, kit primitives for text/fills, theme, wall clock (KIT.1–KIT.5 equivalents); PROTO: `PanelModel` types (PROTO.1) | `cmp-core` |
| **CMP.2** Actions and binds | §3 actions in skarn-ipc (`Action`, written forms, classes, `skarn msg`), `run_action` arms, the panel default-bind layer (C11) in `compile_binds`, docs/IPC.md action table rows | `ipc/src/action.rs` [H serialize]; `src/ipc/actions.rs` (A: arms); `src/config/mod.rs` [H serialize after CMP.1]; `docs/IPC.md` (A) | CMP.1 | `cmp-core` |
| **CMP.3** Clock and calendar | §6.9 | `src/panel/{clock,calendar}.rs`; `strings.rs` (A) | CMP.1 | `cmp-core` |
| **CMP.4** Workspace pills | §6.3 | `src/panel/workspaces.rs`; `bar.rs` (A: slot) | CMP.1 | `cmp-core` |
| **CMP.5** Opened apps | §6.4.1, 6.4.2, 6.4.4 (grouping, cells, indicator, clicks, menu, overflow popup) | `src/panel/tasks/{mod,menu}.rs` | CMP.1; KIT menu widget; PROTO apps domain (for actions) | `cmp-tasks` |
| **CMP.6** Hover preview | §6.4.3, 6.4.5; C15 (`MAX_THUMBNAIL_FPS` 30, picker 15) | `src/panel/tasks/{preview,matching}.rs`; `src/capture/views.rs` [H serialize: one constant]; `src/ui/thumbs.rs` (A: explicit 15) | CMP.5; CMP.10 (coalescer); KIT slider; PROTO audio + mpris domains | `cmp-tasks` |
| **CMP.7** Launcher | §6.2 | `src/panel/launcher/{mod,search}.rs` | CMP.1, CMP.2 (`panel-toggle launcher`); KIT text field, virtualised grid, async icons, menu; PROTO apps + calc; HELP catalogue + launch + qalc | `cmp-launch` |
| **CMP.8** Tray | §6.5 | `src/panel/tray/{mod,menu}.rs`; `bar.rs` (A: slot) | CMP.1; KIT cascading menu, tooltip; PROTO tray; HELP SNI/dbusmenu | `cmp-tray` |
| **CMP.9** Notifications and toasts | §6.6 | `src/panel/notifications/{mod,toasts,rules}.rs`; `bar.rs` (A) | CMP.1; KIT paragraph/spans, toast band, animation clock; PROTO notifications; HELP server | `cmp-notif` |
| **CMP.10** Mixer | §6.7 incl. the coalescer (`src/panel/coalesce.rs`) | `src/panel/{mixer,coalesce}.rs`; `bar.rs` (A) | CMP.1; KIT tabs, slider, dropdown; PROTO audio; HELP PipeWire | `cmp-audio` |
| **CMP.11** Control centre and power grid | §6.8; bundled SVGs | `src/panel/control_centre/{mod,clock_card,weather,media,monitor}.rs`, `src/panel/power_grid.rs`, `data/weather/*.svg` | CMP.3 (date helpers), CMP.10 (lane order only), CMP.14 (`Lock` for Sleep; may merge first with a stub `Lock` intent that CMP.14 fills); KIT shape/svg/image prims, blur-free image draw; PROTO stats, weather, mpris, power; HELP | `cmp-audio` |
| **CMP.12** Clipboard | §6.10 (feed + manager) | `src/panel/clipboard/{mod,feed}.rs`; `src/selection.rs` (A: one call in `new_selection`, one in `set_owned_selection`); `src/xwayland.rs` (A: one call) | CMP.1, CMP.2; KIT dialog placement at pointer; PROTO clipboard + fd passing; HELP store | `cmp-clip` |
| **CMP.13** Wallpaper | §6.13 | `src/panel/wallpaper/{mod,picker}.rs` | CMP.1, CMP.2; KIT wallpaper band + `PhysicalTexture` upload from memfd; PROTO wallpapers + `Outputs`; HELP scan/decode | `cmp-wall` |
| **CMP.14** Lock screen and idle | §6.11: `LockPhase::Internal`, key/pointer routing, render split (dots in overlay), lock UI, auth conversation, idle timers, `PowerCause::Idle`, logind events | `src/lock.rs` [H serialize]; `src/input.rs` [H serialize]; `src/backend/render_elements.rs` [H serialize, after KIT's band change]; `src/backend/overlay.rs` (A); `src/power.rs` (A: variant); `src/panel/{lock_screen,idle}.rs`; `src/lock/tests.rs` (A) | CMP.1, CMP.2 (`lock`), CMP.13 (blurred image; optional: plain colour until then); KIT secret field; AUTH lock conversation (AUTH.n) | `cmp-lock` |
| **CMP.15** Polkit dialog | §6.12 | `src/panel/polkit.rs` | CMP.14 (auth link plumbing on the Skarn side); AUTH polkit agent | `cmp-lock` |
| **CMP.16** Panel e2e and TTY checklist | the cross-component scenarios of §12.2 not owned by a single package; the TTY checklist items §12.3; `panel_idle_renders_nothing` | `e2e/tests/panel.rs` (A) | CMP.1–CMP.15; HELP, AUTH binaries | `cmp-e2e` |
| **CMP.17** Docs | `docs/PANEL.md` (user guide: config, binds, colours, migration from the port: remove `qs -c skarn` from `startup`, remove the rofi `Super+Space` bind and the cliphist `wl-paste` lines, set `[panel.wallpaper] folder`), README and ARCHITECTURE sections, `config.example.toml` review | `docs/PANEL.md`, `README.md`, `docs/ARCHITECTURE.md` | CMP.16 | `cmp-e2e` |

**Hot files (this area):**

| File | Packages (merge order) | Kind |
|---|---|---|
| `src/panel/bar.rs` | CMP.1 creates; CMP.4, CMP.8, CMP.9, CMP.10 (A: one slot each) | (A) |
| `src/panel/strings.rs`, `src/panel/preview_scenes.rs`, `src/panel/fixtures.rs`, `e2e/tests/panel.rs` | CMP.1 creates; every later package (A: its own section) | (A) |
| `src/config/mod.rs` | CMP.1, CMP.2 | serialize (with KIT/PROTO's config edits per the contract's table) |
| `src/decor/mod.rs` | CMP.1 | serialize |
| `ipc/src/action.rs` | CMP.2 | serialize |
| `src/lock.rs`, `src/input.rs`, `src/backend/render_elements.rs` | CMP.14 (after KIT's scene/input packages) | serialize |
| `src/capture/views.rs` | CMP.6 | serialize (one constant) |
| `src/selection.rs`, `src/xwayland.rs`, `src/power.rs`, `src/hooks.rs`, `src/backend/testctl.rs`, `src/backend/overlay.rs`, `src/ui/thumbs.rs`, `src/ui/preview.rs` | as listed | (A) |

**Lanes:** `cmp-core` CMP.1 → CMP.2 → CMP.3 → CMP.4; `cmp-tasks` CMP.5 → CMP.6; `cmp-launch`
CMP.7; `cmp-tray` CMP.8; `cmp-notif` CMP.9; `cmp-audio` CMP.10 → CMP.11; `cmp-clip` CMP.12;
`cmp-wall` CMP.13; `cmp-lock` CMP.14 → CMP.15; `cmp-e2e` CMP.16 → CMP.17. After CMP.1 and CMP.2,
lanes `tasks`, `launch`, `tray`, `notif`, `audio`, `clip`, `wall`, `lock` run in parallel (each
waits only for its KIT/PROTO/HELP prerequisites).

### 11.1 Acceptance per package

* **CMP.1:** units `bar_order_matches_decision`, `bar_overflow_moves_tail_into_ellipsis`,
  `bar_widths_do_not_depend_on_values`, `desk_view_from_fixture`, `panel_config_defaults_and_errors`
  (every §2.2 default; `search_url` without `%s` fails with line/column; NaN pair rules),
  `decorations_panel_keys_parse_and_keep_alpha`, `titlebar_defaults_are_breeze_dark`;
  `skarn --check-config config.example.toml` passes; preview `bar` at 1/1.5/2 × SDR/PQ with the
  damage invariants under validation (no `VUID-`, no hazard); e2e `panel_bar_reserves_zone_and_draws`,
  `panel_off_draws_nothing` (`panel = false`: no bar pixels, no helper process), `panel_state_verb`.
* **CMP.2:** units: every new action parses in its three written forms and round-trips JSON;
  `compile_binds` with panel on adds exactly the C11 chords, `[binds]` overrides them chord by
  chord, `default_binds = false` drops them, panel off leaves S1's set unchanged; classes;
  `panel-toggle` while locked → `InputBlocked`; panel off → `Unsupported{feature:"panel"}`; e2e
  `panel_super_space_opens_launcher` (Keysym verb Super+space → `panel-state.popup.id =
  "launcher"`), `panel_volume_action_without_audio_is_unsupported`.
* **CMP.3–CMP.15:** the tests named in each component's subsection (§6.2–6.13), all of them, plus
  preview scenes under validation for every package that draws.
* **CMP.16:** §12.2 in full with `SKARN_E2E_STRICT=1` on a machine with the tools (dbus-daemon,
  pipewire, qalc, wl-clipboard not needed); `panel_idle_renders_nothing`;
  `panel_fullscreen_hides_bar_and_toasts`; `panel_helper_crash_keeps_panel` (`kill -9` the
  helper: the bar still renders, tray items dim, the next snapshot restores them, a toast shown
  before the crash finishes its line).
* **CMP.17:** `docs/PANEL.md` exists and every key of §2 appears in it and in
  `config.example.toml` (a unit test compares the key lists, as S1's binds test does).

---

## 12. Test plan summary

> **Contract (00):** A14: the scenarios are PN-n (00 §1.7 maps these names); the TTY checklist is
> 00 §3.2.

### 12.1 Layers (S1 §1.7)

| Layer | What | Where |
|---|---|---|
| Unit | pure models: ranking, encoding, ages, reading time, click rule, calendar/ISO weeks, ordinals, WMO map, dial thresholds, player selection, position extrapolation, matching, grouping, coalescer, idle steps, lock phases, power-grid arming, toast timers and line schedule | beside each module |
| In-process seat harness | popup grab, focus restore, keyboard routing (lock physical-only), dialogs' seat hold, clipboard fd passing, fake helper/auth peers | `src/panel/seat_tests.rs` |
| `--ui-preview` | bar and every popup/dialog/lock at 1, 1.5, 2 × sRGB and PQ; pixel model; damage invariants (idle, hover, clock minute, age tick, toast line) | `src/panel/preview_scenes.rs` |
| Vulkan validation | the preview and `--test-renderer` runs with the validation layer (S1 §1.7 command), no `VUID-`/hazard | every drawing package |
| Headless e2e | `make e2e`, scenarios in `e2e/tests/panel.rs` with real helpers, private buses, fakes, `set-wall-clock`, `panel-state` | per package + CMP.16 |
| TTY | real hardware only | §12.3 |

### 12.2 End-to-end scenarios (list)

`panel_bar_reserves_zone_and_draws`, `panel_off_draws_nothing`, `panel_state_verb`,
`panel_super_space_opens_launcher`, `panel_volume_action_without_audio_is_unsupported`,
`panel_clock_shows_injected_time`, `panel_workspace_pill_switches`,
`panel_task_click_focuses_and_cycles`, `panel_task_menu_close_all`,
`panel_task_preview_shows_hidden_window`, `panel_launcher_launches_entry`,
`panel_launcher_calc_copies`, `panel_launcher_web_search`, `panel_tray_activate_and_menu`,
`panel_toast_then_history`, `panel_notification_action_invoked`, `panel_no_toast_over_fullscreen`,
`panel_mixer_sets_stream_volume`, `panel_control_centre_weather_from_fixture`,
`panel_media_play_pause`, `panel_power_grid_reboot_needs_two_presses`,
`panel_clipboard_history_and_restore`, `panel_wallpaper_set_and_drawn`, `panel_lock_unlock_with_pam`,
`panel_idle_locks_and_blanks`, `panel_polkit_fake_authority`, `panel_idle_renders_nothing`,
`panel_fullscreen_hides_bar_and_toasts`, `panel_helper_crash_keeps_panel`.

Rules: never the user's session, bus, config or `~/.config/quickshell` (S1 §1.7); power verbs only
against the fake login1 on a private system bus; missing tools skip with `SKIP: <tool>`.

### 12.3 TTY checklist (the user, real machine)

1. `panel = true`, qs removed from `startup`: bar at the bottom of DP-1 at 1.5×, text sharp,
   Breeze Dark; HDR on: colours look right.
2. Super+Space: launcher above its button; type "firefox", Enter; "10 eur to sek", Enter pastes
   the result elsewhere; a web search opens the browser in front.
3. Hover a task playing a video: live preview (smooth), volume slider changes only that app;
   MPRIS buttons work; right click shows desktop actions and Close.
4. Tray: Steam/Discord/nm-applet-like items: left click raises the app; right click menu with
   submenus.
5. `notify-send` with actions; a long message stays longer; line shrinks; nothing over a fullscreen
   game; history ages tick.
6. Mixer: move a stream; Devices: set the HDMI card Off, it disappears from Mixer.
7. Control centre: ring moves, weather for the right place, album art blurred, dials show the RTX
   5090 (NVML).
8. Super+C at the pointer: an image entry shows the image; restoring works after the source app
   quit.
9. Super+L; wrong password shakes; right one unlocks; 5 min idle locks; 10 min blanks; a playing
   video prevents both; lid/`systemctl suspend` locks before sleeping.
10. `pkexec true`: the dialog appears, authenticates; with hyprpolkitagent still running the log
    says the agent is taken.
11. Super+W: 386 wallpapers from `/mnt/HDD/Pictures/Wallpapers`, pick one, cross-fade; lock
    screen shows it blurred.

---

## 13. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| KIT breadth (menus, sliders, paragraphs, images, shapes, virtualised grids, animation) is the critical path for every component | components blocked | CMP.1 starts on KIT's first packages; each component names the exact kit items it needs (§11); components can land with placeholder rendering behind the same models, since models are pure |
| Lock refactor (`Internal` phase) touches security-critical S1 code | a bypass or a stuck lock | pure phase tests, seat harness physical-only routing, fail-closed rules, e2e sentinel test; `src/lock.rs` serialize with no concurrent edits |
| cosmic-text falls back badly for Nerd PUA glyphs (KR §1.3) | missing icons | always request the Nerd family for glyphs (C7); preview test renders every glyph used and checks non-empty coverage |
| JetBrainsMono Nerd Font missing on a user's system | tofu glyphs | `--check-config` warns when `[panel] font` does not resolve; glyphs fall back to short text labels ("Vol", "CC") |
| Smithay 0.7 API for requesting a client selection into our fd differs from the assumed name | clipboard feed blocked | verify in CMP.12's first hour; fallback: a data-control-like internal source reader using the existing `SelectionWriters` plumbing in reverse |
| chrono `Local` does a syscall per call | minor main-thread I/O each second | measure; cache the offset per minute (§6.9) |
| Stream/player ↔ window matching misses (Electron utility processes, Flatpak pid namespaces) | no volume slider in a preview | ancestor pids and app ids (§6.4.5); TTY item 3 |
| DBusMenu apps answer slowly or never | menus late | 100 ms spinner, 2 s "No response" (§6.5) |
| Toast line at high refresh rates wastes power | battery | per-physical-pixel schedule (§6.6.4), not per frame |
| 30 fps previews on several windows cost GPU | load while hovering | only while shown, only changed windows, max size small (336×260) |
| User's config overrides new defaults (`Super+Space` rofi; explicit `[decorations]` colours) | "nothing changed" | `docs/PANEL.md` migration section; `--check-config` notes a `[binds]` entry overriding a panel default chord |
| Wallpaper memory at 4K per output (33 MB each) | memory on multi-monitor | one texture per output, freed with the output; the fade holds two only for 400 ms |

---

## 14. Decisions the user might revisit

> **Contract (00):** Settled in 00 §0.3: C16's first part and C26 changed, the rest accepted.

| Id | Decision | Alternative |
|---|---|---|
| C4 | `[general] panel` defaults to `false` | default `true` for new configs |
| C6 | titlebar defaults move to Breeze Dark (no effect on the user's explicit file) | keep S1's grey defaults; or make the dialogs follow `panel_*` instead |
| C11 | `Super+A` is not a default | add it (the port's control-centre key) |
| §3 | no volume OSD on media keys | a small OSD above the bar |
| C14 | task indicator on the bottom edge; "New window" menu entry | the port's top edge; no entry; KDE's minimise-on-click and middle-click-new-instance |
| C16 | app `expire_timeout` only lengthens toasts; critical toasts also suppressed over fullscreen; toasts appear in screen captures | honour short timeouts; let critical break through; keep toasts out of captures |
| C18 | Passive tray items shown; cascading submenus | KDE's `^` expander; the port's in-place submenus |
| C19 | volume max 100 % | 150 % like KDE |
| C20 | elapsed/remaining times under the seek slider; own weather SVGs | no times; copy the port's SVGs |
| C22 | plain calendar (port extras dropped) | keep the port's HH:MM:SS header and year progress |
| C24 | logind `Unlock` ignored | honour it (KDE does) as a recovery path |
| C26 | polkit "agent taken" only logged | a visible line in the control centre |
| C27 | layer-shell wallpapers draw over Skarn's | hide Skarn's when a Background-layer client covers the output (saves a texture) |
| C30 | identical bars on every output, all apps on each | per-output task lists |

---

## 15. Interfaces

### 15.1 Provided by CMP

| Interface | To |
|---|---|
| `PanelPopup` trait, `PanelActivation`, `PopupId`, `Intent`, `Cx` (§5.3) | KIT's host (calls them); the contract fixes the names |
| `DeskView`, `TaskWindow`, `OutputFacts` (§5.2) | KIT (tooltips/anchors may read it), tests |
| `Skarn::panel_apply`, `panel_refresh`, `panel_desk_dirty` | per-turn list; hooks |
| Actions `lock`, `panel-toggle`, `volume`, `toggle-mute`, `media`; the panel default-bind layer (§3, C11) | IPC, binds, `skarn msg`, docs/IPC.md |
| `LockPhase::Internal`, `Skarn::{lock_internal, unlock_internal}`, `PhaseKind::Internal`, `KeyAction::LockUi` | IPC `SessionState` (reports `locked`), S1 consumers of `is_locked` (unchanged semantics) |
| `PowerCause::Idle` | IPC events that print the cause |
| Clipboard feed: `ToHelper::ClipboardOffer/Data` producers (§7.9) | HELP |
| `ToHelper::Visible`, `ToHelper::Outputs` producers | HELP |
| `[panel]` tables, `[decorations] panel_*` keys, C6 defaults (§2) | KIT's `PanelTheme`, HELP's config (`ToHelper::Config` fields: weather, wallpaper folder, clipboard limits, history limit, search URL not needed) |
| Test verb `panel-state`; fixture model; seat harness fakes | TEST/e2e, every area's tests |
| `docs/PANEL.md` | user |

### 15.2 Consumed by CMP

| Interface | From | Used by |
|---|---|---|
| Bar/popup/toast/wallpaper bands, reserved zone, fullscreen inclusion of popups (§5.1-1) | KIT | all |
| `PointerTarget::Shell`, popup grab, keyboard routing, `PanelActivation` delivery (§5.1-2) | KIT | all |
| Kit primitives and widgets (§5.1-3), `PanelTheme` (§5.1-5) | KIT | all |
| `WallClock`, `set-wall-clock` (§5.1-4) | KIT (else CMP.1) | clock, ages, toasts, ring, seek |
| `PanelModel` replica with per-domain `stale`, `Req/Reply/Event` plumbing with `ReqId`, `ImageId` → texture, fd passing, `HelperSupervisor` status | PROTO | all world-data components |
| Payloads of §7.2–7.11 | HELP | launcher, tray, notifications, mixer, previews, control centre, clipboard, wallpaper, power grid, lock (logind) |
| Payloads of §7.12 | AUTH | lock screen, polkit dialog |
| `Skarn::{ipc_windows, ipc_workspaces, ipc_outputs}` (`src/ipc/host.rs:247,444,475`), `workspace_infos` (`src/workspace/mod.rs:332`) | S1 IPC/WM | `DeskView` |
| `Skarn::run_action` (S1 IPC.2), `focus-workspace`, `focus-window`, `close-window`, `kill-window`, `exit` | S1 | pills, tasks, power grid |
| `ActivationState::child_token`, `activation_env` (`src/activation.rs:74,145`) | S1 WM.12 | launcher, tray, notifications |
| `Skarn::{set_compositor_clipboard, set_owned_selection}` (`src/selection.rs:469,480`) | S1 WM.11 | launcher calc, clipboard restore |
| `CaptureState::thumbnail_create/destroy/view`, `ThumbSet` (`src/capture/mod.rs:358-370`, `src/ui/thumbs.rs:102`) | portal/S1 capture | previews |
| Modal manager `Dialog` (`src/ui/mod.rs:434`) | S1 UI | clipboard, power grid, polkit, wallpaper picker |
| `Skarn::{last_activity_ms, idle_inhibited, set_all_outputs_power}` (`src/idle.rs:250,285`, `src/power.rs:379`) | S1 WM.14/15 | idle |
| `lock_ready`, `start_lock`, `lock_keeps_keyboard`, `lock_pointer_target` (`src/lock.rs:269,425,398,341`) | S1 WM.13 | internal lock |
| `PhysicalTexture` / `SkarnRenderElement::Physical` | S1 SHOT.4 | wallpaper |
