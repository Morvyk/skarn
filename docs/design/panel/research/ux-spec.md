# S2 native panel: UX specification

Research report for milestone S2 (a Skarn-drawn panel plus a supervised helper). Research only:
nothing in the repository, the user's files or the session was changed; Skarn and `qs` were not
started. Every size is in **logical pixels at scale 1** (the user's only output, `DP-1`, is
3840×2160 at `scale = 1.5`, i.e. 2560×1440 logical: `/sys/class/drm/card1-DP-1/status` =
connected, `~/.config/skarn/config.toml:25-27`).

## 0. Sources and precedence

| Tag | Source | Where |
|---|---|---|
| **P** | The user's original prompt | `/mnt/HDD/Documents/Notes/qs_prompt.txt` (read in full, one paragraph per component) |
| **U** | The user's S2 changes | one full-width panel instead of islands, at the **bottom**, clock on the **right** (task brief; memory `shell-project.md`) |
| **Q** | The working Quickshell port | `~/.config/quickshell/skarn` @ `6f124e9` (read-only) |
| **K** | KDE Plasma 6 defaults | Plasma 6.7.5 installed locally (`pacman -Q plasma-desktop` → 6.7.5-1.1) and KDE's `main.xml` schemas fetched from the GitHub mirrors `KDE/plasma-desktop`, `KDE/plasma-workspace` (`master`) |

**Precedence used everywhere below: P (with U) > Q > K.** The prompt wins unless it is silent;
where it is silent the port wins, because the user runs it daily and said it "seems to work
properly"; KDE fills what neither fixes. Every place where P and Q differ is marked
**[P≠Q]**, where I follow KDE over the port **[K]**, and where the spec invents something that
none of the three fixes **[new]**. §17 lists them all again; §18 holds the questions.

### 0.1 Global facts that shape everything

* **Font.** P: "font: jetbrains mono nerd 10px". Installed as family `JetBrainsMono Nerd Font`
  (`fc-list` shows `JetBrainsMonoNerdFontMono-*.ttf` and the Propo variants). The port's
  `Theme.fontSize` is **13 px** (`common/Theme.qml:9`), as was the Hyprland original's
  (`~/.config/quickshell/hyprland/common/Theme.qml:9`). **[P≠Q]** — I follow P: base size
  **10 px**. Note that 10 **pt** = 13.3 px at 96 dpi, which is exactly the port's 13 px; the user
  may have meant points (question Q1). The spec is written so one token (`font_size`) changes it.
* **Height.** P: "46px tall". Port: `Theme.barHeight: 34` (`common/Theme.qml:32`). **[P≠Q]** —
  46. Coincidentally KDE's own default panel is 46 px: `panel.height = 2 * Math.ceil(gridUnit *
  2.5 / 2)` (`/usr/share/plasma/layout-templates/org.kde.plasma.desktop.defaultPanel/contents/layout.js:9`),
  which is 46 for the usual `gridUnit` of 18 (gridUnit depends on the system font; not measured
  here).
* **Type scale** (derived from the 10 px base the way the UI kit derives its styles,
  `src/ui/kit/mod.rs` `Theme::font`: Title 1.4×, Body 1×, Caption/Heading 0.9×):

  | Token | Size | Use |
  |---|---|---|
  | `caption` | 9 px | ages, percentages, secondary lines, dial labels |
  | `body` | 10 px | everything by default, panel text |
  | `title` | 14 px | popup headings, dialog titles, power-tile labels |
  | display sizes | 20 / 22 / 30 / 56 / 120 px | glyphs, pretty date, clock-in-ring, weather temperature, lock clock (kept from Q, which uses 20, 22, 30, 56, 120) |

  Nerd Font glyphs in the panel are drawn at 14 px (visually matching 20 px icons); line height
  is 1.25× (`LINE_HEIGHT_SCALE`, `src/ui/kit/mod.rs`).

## 1. The panel

### 1.1 Frame

* One panel **per output** (Q: `shell.qml` `Variants { model: Quickshell.screens; Bar {} }`;
  P silent; U "one full-width panel" read per screen). Anchored bottom/left/right, no margins,
  no corner radius, **46 px** tall, full output width (U; Q `bar/Bar.qml:15-18`, QD12).
  **[P≠Q+U]** P had floating islands at the top; U replaced that.
* Background `panel_bg` (§14), a 1 px `border` line along its top edge (Q `bar/Bar.qml:42-48`).
* It reserves an **exclusive zone of 46 px**: maximised windows and window placement stop above
  it (Q QD12).
* Layer: like Top — a fullscreen window on that output covers it (Q QD12, RQ-WS-4: fullscreen
  is per (output, workspace), so a fullscreen window on a hidden workspace does not hide it).
* Inner padding: 4 px left and right (Q `bar/Bar.qml:53,81`). Items are vertically centred.

### 1.2 Item order

```
┌───────────────────────────────────────────────────────────────────────────────────────────────┐
│ [≡] │ [app][app][app][app] …                         [tray][tray][tray] │ [🔔3] [🔊45%] [⚙] │ 14:05 │
└───────────────────────────────────────────────────────────────────────────────────────────────┘
  launcher   opened apps                                 system tray         notif  mixer  cc    clock
```

**Left, from the left edge:** launcher button, 1 px × 20 px divider, opened apps.
**Right, towards the right edge:** system tray, 1 px × 20 px divider, notifications,
audio mixer, control centre, clock (the rightmost item).

Justification:
* P lists the left island as launcher then opened apps, and the right island as tray,
  notifications, audio mixer, control centre — the proposal keeps both orders unchanged.
* U moves the clock to the right. KDE puts it **last**, after the tray
  (`layout.js:73-75`: `systemtray`, `digitalclock`, `showdesktop`), and the far corner is the
  easiest target on a bottom panel (Fitts). Putting it after the control centre keeps P's
  right-island order intact instead of inserting the clock inside it.
* The divider between tray and the three Skarn buttons separates third-party tray icons (which
  come and go) from the fixed Skarn buttons, so they never shift under the pointer.
* **Workspace pills.** Q shows them between launcher and tasks (`bar/Bar.qml:64`); KDE has a
  pager there (`layout.js:26`). P has no workspace widget. **[P≠Q]** Following P "exactly", the
  default panel has **no** workspace pills; a config switch can add them in the Q/KDE place
  (between the launcher and the divider). Question Q2.
* KDE's "Peek at Desktop" (`showdesktop`) is not in P and not added.
* The space between the last task and the tray is empty and inert: no right-click menu on the
  empty panel (KDE opens panel settings there; Skarn has no panel editor) **[new]**.

### 1.3 Shared panel-button behaviour

* Every panel button is a 46 px tall hit target (full height, so the bottom screen edge counts,
  Fitts), with a visible 32 px tall rounded (radius 4) highlight centred in it.
* States: normal (transparent) → hover (`card_hover`) → pressed (hover + `pressed` overlay) →
  **open** (its popup is showing: `card_active`, accent at 25 %) (Q `common/Button.qml:22`).
  Colour transitions 120 ms (Q `Behavior on color`).
* Tooltips **[K]** (P fixes only the clock's): after 500 ms of hover, a small bubble above the
  item, 5 px above the panel, `body` text; hidden on press, on leave and while the item's popup
  is open. Texts in each section below.
* **One popup at a time** (Q `common/Popups.qml`): opening a popup closes the other one first.
  Clicking the button of the open popup closes it. Clicks on the panel still reach the panel while
  a popup is open (Q QD11), so moving from the mixer to the calendar is one click.

### 1.4 Popups (common rules)

* Anchored **above** the owning button: bottom edge 5 px above the panel's top edge
  (`gap/2`, Q `common/BarPopup.qml:53-60`), horizontally centred on the button and **slid** to
  stay ≥ 8 px from the output edges (Q uses Qt's slide; KDE centres and clamps the same way).
  The rightmost popups (calendar, control centre) therefore end 8 px from the right edge.
* Card: `popup_bg`, 1 px `border`, radius 6, 12 px inner margin (Q `BarPopup.qml:57-72`).
* Maximum height: output height − 46 − 2×8; longer content scrolls inside.
* They take the keyboard. **Close on:** Esc, a click anywhere outside Skarn's panel surfaces
  (including the wallpaper, Q `modules/Background.qml:56-61`), clicking the owner again,
  opening another popup, the output going away, a lock. Focus returns to the window that had it.
* Animation: fade in 110 ms (Q `BarPopup.qml:65-66`), plus **[new]** a 6 px upward slide over the
  same 110 ms (KDE popups slide from the panel edge). Closing is immediate (Q).
* Keyboard inside popups: Tab/Shift+Tab move focus, arrows move within lists and grids, Enter or
  Space activates, Esc closes (UI kit `nav.rs` already does focus stops; focus ring only after
  keyboard use, `WidgetState::focus_visible`).

### 1.5 Multi-monitor

| Surface | Where |
|---|---|
| Panel | every output, identical content (all apps, not only that output's: Q `Windows.apps` is global; KDE `showOnlyCurrentScreen` default `false`, `tm.xml:9-11`) |
| Panel popups (click) | on the panel that was clicked (Q `ControlCentreButton.qml` `screenName`) |
| Keyboard-opened popups (Super+Space launcher, Super+A control centre) | the **focused output's** panel (Q `shell.qml` controlcentre handler; QD15) |
| Toasts | the focused output (Q QD15, `modules/Toasts.qml:18`) |
| Clipboard manager | the output under the pointer, at the pointer (Q QD15, `modules/Clipboard.qml:29-41`) |
| Wallpaper picker, polkit dialog, power grid | the focused output; **[new]** the other outputs get the 60 % scrim too for the power grid, so the whole desktop reads as "modal" |
| Lock screen | every output (Q `WlSessionLock`) |

An output unplugged while it shows a popup closes that popup; a toast moves to the new focused
output.

### 1.6 Fullscreen

* A fullscreen window covers that output's panel (Top-layer semantics). The panel stays on other
  outputs.
* **Toasts never show over a fullscreen window** (P). Q hides the toast window when the focused
  output shows fullscreen (`Toasts.qml:16-19`) but its timers keep running unseen. Spec: while
  suppressed, new toasts go straight to the history (badge count rises) and a showing toast is
  moved to the history at once **[new]** (KDE puts notifications in the history during
  fullscreen too). Critical notifications are also held back (P says *never*). Question Q9.
* Keyboard-opened overlays (launcher, clipboard, wallpaper picker, power grid) and the polkit
  dialog **do** show over fullscreen: they are explicit user or system requests (Q uses the
  Overlay layer for all of them).

## 2. Launcher

### 2.1 Panel button

* Leftmost, 46×46 hit area, 32×32 highlight, glyph 18 px. Q uses a Nerd glyph (`bar/Bar.qml:58`);
  KDE uses the `start-here-kde-symbolic` icon (`ko.xml:8-10`). Spec: the distribution's
  `start-here` icon from the icon theme if present (Arch logo on CachyOS), else Q's glyph **[K]**.
* Tooltip: none (KDE shows "Application Launcher"; not needed).
* Left click toggles; Super+Space toggles it on the focused output (Q README `[binds]`).

### 2.2 Placement **[P silent, Q≠K]**

Q opens a **centred full-screen overlay** 960×620 (`modules/Launcher.qml:18-19`, `common/Overlay.qml`).
KDE's Kickoff is a popup **anchored above its button** in the bottom-left corner. For "like a
KDE desktop environment" with the launcher as a panel item, the spec anchors it above the
launcher button (§1.4 rules; left edge 8 px from the output edge) **[K]**. Question Q3.

### 2.3 Layout (820 × 560)

```
┌────────────────────────────────────────────────────────────────┐
│ [🔍 Search apps, calculate, convert, or search the web…      ] │  36 px
├──────────────────┬─────────────────────────────────────────────┤
│ ★ Favourites     │ [= 11                         Enter copies] │  result strip (only while
│ ▦ All Apps       │ [🌐 Search the web for "1 + 10"            ] │  searching), 36 px rows
│ ──────────────── │ ┌────┐ ┌────┐ ┌────┐ ┌────┐ ┌────┐          │
│ ♫ Audio & Video  │ │icon│ │icon│ │icon│ │icon│ │icon│          │  grid, cells 112×100
│ </> Development  │ │name│ │name│ │name│ │name│ │name│          │  icon 48, name 2 lines
│ …                │ └────┘ └────┘ └────┘ └────┘ └────┘          │
│ ? Other          │                                             │
└──────────────────┴─────────────────────────────────────────────┘
      180 px                          ~600 px (5 columns)
```

* **Search field** on top (P "on the top is a search bar"), 36 px tall, full width, focused on
  open. Placeholder as Q (`Launcher.qml:167`).
* **Left pane** 180 px (Q 200 px at 13 px font): `Favourites` (default, selected on every open;
  P, Q `Launcher.qml:152-156`), `All Apps`, a divider, then the XDG main categories that have at
  least one app, in Q's order and names: Audio & Video, Development, Education, Games, Graphics,
  Internet, Office, Science, Settings, System, Utilities, then Other (`services/Apps.qml:14-29`).
  Rows 30 px, 16 px category icon + label. The pane scrolls if it overflows.
  1 px divider between pane and grid.
* **Grid**: cells 112×100, 48 px icon, name in `caption` on ≤ 2 lines centred (Q 128×120 / 56 px
  at 13 px font, scaled down with the font). Cells: hover `card_hover`, selected `card_active`,
  radius 6.
* **Result strip** above the grid while the query is non-empty (Q `launcher/ResultStrip.qml`):
  the calculator/conversion answer (`= 11`, `title` size, hint "Enter copies"), then always
  "Search the web for “q”" last.

### 2.4 Behaviour

* Search (Q `services/Apps.qml:88-107`): name prefix > word prefix > name substring > generic
  name > keywords > comment/id; stable by name. The pane selection is ignored while searching
  (pane highlight removed).
* **Math and conversions** (P): "1 + 5", "10 eur to sek", "=expr"; answer computed by the helper
  (Q uses `qalc -t`, 150 ms debounce, 2 s limit, rates refreshed at most daily,
  `services/Calc.qml`). Enter/click **copies the answer to the clipboard** and closes (P). If Enter
  comes before the answer, it is picked when the answer arrives (Q `acceptWhenAnswered`).
* **Web search**: opens `searchUrl` (default `https://duckduckgo.com/?q=%s`, Q `settings.json`)
  in the default browser, closes.
* Initial selection per query: the answer if any, else the first app, else the web row
  (Q `resetSelection`).
* Keyboard (Q `Launcher.qml:170-201`): typing always goes to the field; ↑/↓ move between strip and
  grid rows; ←/→ move in the grid; Tab = next; **Ctrl+Tab / Ctrl+Shift+Tab** cycle panes; Enter
  picks; **Esc** closes an open context menu, else clears the query, else closes.
* Mouse: click launches and closes; **right-click** an app → menu "Add to Favourites" /
  "Remove from Favourites" (Q `Launcher.qml:261-297`). **[new, K]** the menu also lists the app's
  desktop actions (Kickoff does); question Q4. Wheel scrolls the grid. Hover does not switch
  panes (KDE `switchCategoryOnHover` false, `ko.xml:68-70`).
* Favourites are stored in add order (Q `Apps.qml:62-86`) and carried over from the port's
  `favourites.json` **[new]**; drag-to-reorder is not in P or Q (question Q4).
* Empty states: Favourites empty → "Right-click an app to add it here"; no match → "No apps match"
  (the strip still offers the web search); no desktop entries yet (helper still scanning) →
  "Loading applications…" **[new]**.
* Errors: `qalc` missing → only plain arithmetic is answered (Q fallback evaluator); no network →
  currency conversions use cached rates.

## 3. Opened apps (task manager)

### 3.1 Panel items

* **Icons only**, one per app, windows grouped (P; Q `bar/Tasks.qml`; KDE icontasks). Cell
  **40×46** hit area (Q 32×28), icon **24 px** (Q 20), 2 px between cells. Order: first window's
  creation, new apps appended, existing apps never move (Q `services/Windows.qml:92-96`).
  No pinned launchers (P says *opened* apps; KDE's `launchers` default not adopted).
* Indicator line: focused app = 14×2 px accent bar, other apps = 4×2 px `subtext` dot, plus one
  2×2 dot per extra window (≤ 3), width animates 150 ms (Q `TaskButton.qml:58-80`). Urgent =
  `red`. **[K≠Q]** Q draws it on the **top** edge; KDE on a bottom panel draws it along the
  screen edge. Spec: bottom edge, 2 px above the screen edge (question Q5, minor).
* All windows minimised → icon at 60 % opacity (Q `TaskButton.qml:55`).
* Overflow **[new]** (P/Q silent; KDE wraps into rows): when the apps do not fit before the tray,
  the last visible cell becomes a `…` button whose popup lists the rest as the same cells.

### 3.2 Interactions

| Input | Action | Source |
|---|---|---|
| Left click | focus the app's most recent window; if the app is focused, cycle to its next window; restores minimised windows | Q `TaskButton.qml:82-88` (KDE instead minimises the active task, `minimizeActiveTaskOnClick` true — question Q5) |
| Middle click | close the focused/latest window | Q `:88-89` (KDE default: new instance, `middleClickAction` 2 — Q5) |
| Right click | context menu (§3.4) | P |
| Hover 300 ms | live preview popup (§3.3) | P, Q `:95-114` |
| Wheel | nothing | Q; KDE `wheelEnabled` default None (`tm.xml:87-95`) |
| Drag | nothing (no reorder) | Q; question Q5 |

### 3.3 Hover preview

* Opens 300 ms after hover; moving to another task while one is open switches immediately; leaves
  with a 250 ms grace so the pointer can travel into it (Q `TaskButton.qml:95-114`). Does **not**
  take the keyboard (Q `grabFocus: false`). Anchored above the task, 360 px wide.
* One block per window (vertical list, Q; KDE lays thumbnails side by side — kept vertical):
  header row (16 px window icon, title bold if active, `WS n · minimized` caption), then the
  **live** thumbnail, aspect-correct, max 260 px tall with one window, 160 px with several.
* **"Off-screen if possible, so there is no window overlap"** (P): the thumbnail is the window's
  own surface rendered off-screen by Skarn (as the screencast picker's live tiles and S1's
  toplevel export do), never a crop of the screen, so windows on top of it, minimised windows
  and windows on other workspaces preview correctly. Placeholder "No preview" while no frame.
* Click a block: focus that window, close preview. Middle click a block: close that window.
* **Audio** (P "if the application is playing audio"): per playback stream of the app
  (matched by PID, then binary/app name, then title — Q `services/Audio.qml:58-74`): mute toggle
  glyph (18 px), slider (fills the width; 6 px track, 14 px knob), `NN%` caption. Wheel on the
  slider ±5 %. Moving the slider unmutes (Q `Audio.setVolume`). Hidden when nothing plays.
* **MPRIS** (P "if available"): per matching player a 64 px row: 48 px album art, title (bold),
  artist (caption), a 3 px progress line, and **back / play-pause / forward** buttons; disabled
  buttons at 40 % (Q `bar/MediaControls.qml`). Art, title and progress are Q extras kept.
* The preview disappears when a context menu opens.

### 3.4 Context menu (240 px)

1. The app's `.desktop` **actions** (`[Desktop Action …]`), each with its icon or the app icon (P).
2. Divider (only when there are actions).
3. **Close window** / **Close all windows** — always present (P "a permanent close button").
4. **Force kill** (danger red, disabled without a PID) — Q extra (`TaskButton.qml:287-297`), kept.

**[new, K]** a "New window" entry (runs the desktop entry again) above the divider, as KDE's
context menu has — question Q5. Keyboard: ↑/↓, Enter, Esc.

## 4. Clock (right end)

* Text `HH:MM`, `body` bold (Q bold), 12 px padding each side (Q `bar/Clock.qml:11,27`).
  24-hour always (P). Updates on the minute boundary.
* **Tooltip** `HH:MM:SS` after 500 ms of hover, updating every second while visible (P).
  **[P≠Q]** Q has no tooltip; it shows seconds in the calendar header instead. KDE's default is the
  same as P: seconds in the tooltip (`showSeconds` default 1 = ToolTip, `dc.xml:13-20`).
  KDE also shows the date on the panel (`showDate` true); P says HH:MM only — follow P.
* Click toggles the calendar.

### 4.1 Calendar popup (300 px wide) — "a very standard calendar with week numbers"

```
 Sunday 27 September 2026            (title row, subtext)
 ─────────────────────────────────
 ‹   September 2026   ›   [Today]
  W │ Mo Tu We Th Fr Sa Su
 36 │ 31  1  2  3  4  5  6
 37 │  7  8  9 10 11 12 13
 …  │ …                (27 filled accent)
```

* Header: the full date in `subtext` (Q `Clock.qml:49-53`, format `dddd d MMMM yyyy`).
* **[P≠Q]** Q also shows a 28 px `HH:mm:ss` clock and a "Day n of N / %" year-progress bar
  (`Clock.qml:43-95`). P asks for a *very standard* calendar and puts the seconds in the tooltip,
  so the spec drops both. Question Q6.
* Navigation row: `‹` and `›` buttons (28×28), month and year centred and bold; clicking the
  title returns to the current month (Q `:113-116`); **[K]** a "Today" button.
* Grid: 8 columns — week-number column 36 px (`W` header, accent, ISO 8601 week numbers,
  Q `isoWeek`), then Mo…Su (**Monday first**, ISO; KDE follows the locale, `firstDayOfWeek` −1).
  6 rows always, cells ~32×28, radius 4. Days outside the month in `subtext` at 50 %; today filled
  `accent` with `on_accent` bold text. KDE has week numbers **off** by default
  (`showWeekNumbers` false, `dc.xml:86-88`); P requires them on.
* Wheel over the grid: previous/next month **[K]**. Keyboard: PgUp/PgDn month, Home today,
  arrows move a day highlight, Esc closes. Clicking a day selects it (no events; P silent).

## 5. System tray

* One 32×46 cell per StatusNotifierItem, **20 px** icon (Q 28×28 / 18 px). Order: registration
  order (Q `SystemTray.items`).
* Icon source: `IconName` from the theme (with `IconThemePath`), else `IconPixmap` (largest ≥ 20
  px), `AttentionIconName`/`AttentionIconPixmap` while `Status = NeedsAttention`, `OverlayIcon`
  composited. Q resolves `name?path=` manually (`bar/Tray.qml:28-36`).
* | Input | Action | Source |
  |---|---|---|
  | Left click | `Activate(x, y)`; if the item is menu-only (`ItemIsMenu`) and has a menu, open the menu | P "left click opens the app", Q `Tray.qml:40-44` |
  | Middle click | `SecondaryActivate` | Q |
  | Right click | the item's **DBusMenu** (P "right click shows the dbus options"); `ContextMenu(x,y)` if it has no `Menu` path **[K]** | P, Q |
  | Wheel | `Scroll(delta, "vertical")` **[K]** | KDE; Q has none |
  | Hover 500 ms | tooltip from the SNI `ToolTip` (title bold + description), else `Title` **[K]** | KDE; Q has none |
* **Menu** (anchored above the item, 260 px, rows 30 px): icons (16 px), labels with mnemonic
  underscores stripped (`__` → `_`, Q `TrayMenu.qml:52`), checkmarks and radio dots, disabled
  items at 50 %, separators (9 px), shortcut text right-aligned in `subtext` **[K]**.
  **[K≠Q]** Q opens submenus *in place* with a "Back" row (`TrayMenu.qml:5,22-28`); a "very
  standard" tray (P) cascades submenus to the side, opening on hover after 200 ms or →, closing
  with ← or Esc. Spec: cascading (question Q7). Sends `AboutToShow` before showing, reacts to
  `LayoutUpdated` while open, `Event("clicked")` on activation, then closes.
* Status `Passive` items: shown like the others (Q shows all). KDE hides them behind a `^`
  expander. Question Q7.
* Empty tray: the tray and its divider take no space.

## 6. Notifications

### 6.1 Panel button

* Bell glyph `` + count of history entries in `caption` (hidden at 0); DND: slashed bell
  `` in `subtext` (Q `bar/NotifButton.qml:20-36`). **[new]** unread critical → count in `red`.
* Left click: history popup. **Right click: toggle Do Not Disturb** (Q); **[K]** middle click also
  toggles it (Plasma's behaviour). Tooltip: "3 notifications" / "Do not disturb".

### 6.2 History popup (400 px wide, list ≤ 640 px then scrolls)

* Header: "Notifications" (`title`), buttons "Do not disturb" (toggle, `card_active` when on) and
  "Clear" (only when non-empty) (Q `NotifButton.qml:47-68`).
* Empty: "No notifications", centred, 20 px vertical margin.
* Newest first, 8 px between cards. **Card** (Q `modules/NotifCard.qml`):
  * 32 px **app icon** — P "the window icon for the app that requested it": resolved from the
    sender's `desktop-entry` hint, then the app name through desktop entries, then `app_icon`,
    then `dialog-information` (Q `services/NotifEntry.qml:48-56`).
  * First row: app name (caption, subtext), **age**, close `×` (red on hover).
  * **Age** (P): `1s, 2s, … 59s, 1m … 59m, 1h … 23h, 1d, 2d …` — whole units, floor, ticking
    every second (Q `common/Utils.qml:29-37`).
  * Summary bold, ≤ 2 lines; body (markup subset: b/i/u/a/img, links open in the browser) in
    `subtext` caption, ≤ 8 lines in the history, ≤ 4 in a toast; 48 px `image-data`/`image-path`
    on the right.
  * **Actions** (P): as buttons in a wrapping row, labelled by their text. **A single action
    with an empty label (or the `default` action alone) is not shown; the whole card becomes
    clickable** (pointer cursor, hover `card_hover`) (P; Q `NotifEntry.qml:24-26,34`).
  * Critical urgency: 1 px `red` border.
* Clicking an action or a clickable card: invoke, close the popup, remove the entry (Q). Middle
  click: dismiss. Keyboard **[new]**: ↑/↓ focus cards, Enter default action, Delete dismisses.
* Replacements (`replaces_id`) update the entry in place and move it to the top (Q).
* No per-app grouping (Q; KDE groups) — P silent.
* History survives helper restarts (Skarn keeps the model); actions of a notification whose
  sender has gone are disabled **[new]** (Q sets `alive = false` and drops actions).

### 6.3 Toasts

* Bottom-right of the focused output, 380 px wide, 10 px from the right edge, 5 px above the panel;
  **newest nearest the panel**, older ones stacked above with 8 px spacing (Q QD14,
  `modules/Toasts.qml`; KDE: close to the tray, `PopupPosition` CloseToWidget).
* Same card as the history (P "work basically the exact same way"), on `popup_bg`.
* **Duration — reading-time algorithm** (P): `clamp(2.5 s + 240 ms × words, 4 s, 20 s)`, words
  counted in summary + tag-stripped body (≈ 250 wpm; Q `NotifEntry.qml:28-32`). KDE uses a fixed
  5 s (`PopupTimeout` 5000, notificationsettings.kcfg:30-31) — P overrides it. The sender's
  `expire_timeout` is ignored (Q) — question Q9.
* **Shrinking line** (P): 2 px `accent` bar along the bottom edge of the card, full width → 0,
  left-anchored, linear over the duration (Q `NotifCard.qml:152-160`).
* Hover pauses the countdown (and the line); leaving resumes (Q `Toasts.qml:51`).
* Critical: no auto-hide and no line; stays until dismissed or acted on (Q).
* Click `×` or middle click: hide the toast, **keep it in the history** (Q `hideToast`).
* DND: no toasts except critical (Q `Notifs.shouldToast`; KDE `CriticalInDndMode` true).
* Hidden while the history popup is open (Q `Toasts.qml:19`).
* Fullscreen: §1.6. **[new]** cap: when the stack would cover more than 75 % of the output height,
  the oldest toasts go to the history.
* Animation **[new]**: slide in from the right edge + fade, 150 ms; the others move up/down 150 ms.

## 7. Audio mixer

### 7.1 Panel button

* Volume glyph (muted / < 50 % / ≥ 50 %) + `NN%` caption of the default sink (Q
  `bar/MixerButton.qml:27-41`). Wheel ±5 % (Q; KDE the same), middle click mutes (Q; KDE the
  same), left click opens. Tooltip "Volume 45% · <sink name>" **[K]**.

### 7.2 Popup (400 px), tabs **Mixer** and **Devices** (P)

Segmented tab control 32 px, two equal halves (Q `common/Tabs.qml`). The popup reopens on
Mixer **[new]** (Q keeps the last tab while running).

**Mixer tab** (P: "input and output master volumes on top and then a divider and below it all
opened apps' individual volumes, with the app's icon and the name of their output"):
1. **Output** row: mute glyph (click toggles), "Output" bold, `NN%` right; slider; a dropdown of
   the output devices (choosing one makes it the default) (Q `MasterRow`, `:141-191`).
2. **Input** row: the same for the default source (microphone glyph).
   Order: **P says "input and output"; Q puts Output first.** Order is not semantic in P; the
   spec keeps Output first (KDE and Q both do).
3. Divider.
4. One row per application stream (Q `StreamRow`, `:193-255`): 28 px app icon, app name, `NN%`,
   a caption line "  <output device name>" (headphones glyph for playback, microphone for
   recording streams), mute glyph + slider.
   Empty: "No apps playing audio".
* Sliders 0–100 %, drag or wheel (±5 %); dragging unmutes (Q). KDE allows up to 150 %
  (question Q10, minor).

**Devices tab** (P: "each device that exists on the system … set their profiles including off,
and that hides them from the mixer tab"):
* One block per sound card (PipeWire device): 20 px icon, description (in `subtext` when Off),
  and a profile dropdown listing the available profiles by priority with **Off last**, the
  current one highlighted (Q `services/Cards.qml:28-37`).
* Choosing **Off** removes the card's sinks and sources, so they vanish from the Mixer tab's
  device dropdowns, and streams on them move to the new default (PipeWire does this). Choosing
  a profile again brings them back.
* Dropdown: expands in place (Q `common/Dropdown.qml`); Esc collapses it before closing the popup.
* Errors: PipeWire not running → both tabs show "Audio unavailable" **[new]**.

## 8. Control centre

### 8.1 Panel button

* 32 px highlight, glyph 16 px (Q `bar/ControlCentreButton.qml:15`). Left click toggles on this
  output; **Super+A** toggles on the focused output (Q README). Tooltip "Control centre".

### 8.2 Popup layout (560 px wide; inner 536 px)

P, top to bottom: doughnut clock rectangle with the pretty date to its right and the power button
in "the little space left on the top right"; the weather rectangle; the two squares.

```
┌──────────────────────────────────────────────────────────┐
│ ┌──────────────────────────────────────────────────[⏻]┐  │
│ │  ╭────╮                                              │  │  clock card 536 × 160
│ │ │14:05 │    Sunday                                   │  │
│ │ │27/09 │    27th September 2026                      │  │
│ │  ╰────╯                                              │  │
│ └──────────────────────────────────────────────────────┘  │
│ ┌──────────────────────────────────────────────────────┐  │
│ │ 14°  Partly cloudy          Stockholm                │  │  weather card 536 × 240
│ │      H 16°  L 9°  Humidity 72%                       │  │  (SVG background)
│ │ [15:00][16:00][17:00][18:00] … (scrolls sideways)     │  │
│ └──────────────────────────────────────────────────────┘  │
│ ┌──────────────────────────┐ ┌──────────────────────────┐  │
│ │ [Spotify][Firefox]       │ │  CPU 23%      GPU 41%    │  │  two squares 263 × 263
│ │ ───────●──────── seek    │ │                          │  │
│ │ Title / Artist           │ │  RAM 38%      VRAM 20%   │  │
│ │  ⤮  ⏮  (⏯)  ⏭  ↻        │ │                          │  │
│ └──────────────────────────┘ └──────────────────────────┘  │
└──────────────────────────────────────────────────────────┘
```

Heights: 160 + 10 + 240 + 10 + 263 + 2×12 margins = 707, popup 560 × 712 with the 5 px gap.
Gaps between cards 10 px (`gap`); cards radius 6, `card` fill.

**[P≠Q]** Q puts the power button in a separate header row "Control centre … ⏻" above the clock
card (`controlcentre/ControlCentre.qml:45-71`) and is 560 × 820. P puts it in "the little space
left on the top right side". Spec: a 28 px round power button inside the clock card's top-right
corner (8 px inset), hover `red` at 35 % (Q hover colour); no header row.

### 8.3 Doughnut clock card

* Ring 136 px (card height − 24), stroke 12 px, `divider` track, `accent` arc from 12 o'clock
  clockwise, sweep = 360° × seconds/60, **moving continuously** (1 s linear animation per tick),
  snapping to empty at :00 (Q `ClockCard.qml:19-50`).
* In the hole: `HH:MM` 30 px bold, below it `dd/MM/yyyy` caption `subtext` (P).
* To the right (P): the pretty date "1st January 2026", 22 px bold, English ordinals
  (st/nd/rd/th with 11–13 → th) and English month names (Q `ControlCentreState.qml:48-65`); above
  it the weekday in `subtext` (Q extra, kept).
* Ticks only while the popup is visible (Q).

### 8.4 Weather card

* Background: the SVG for the current WMO code and day/night — clear-day, clear-night,
  partly-cloudy-day/-night, cloudy, fog, drizzle, rain, snow, thunderstorm
  (Q `controlcentre/weather/*.svg`, `services/Weather.qml:119-129`), cover-scaled, under a 35 %
  black scrim.
* Top row: current temperature **56 px bold**; next to it the condition (`title`), "H 16°  L 9°",
  "Humidity 72%" (P "moisture %"); right-aligned place name bold, and when the last fetch failed
  " updated HH:MM" in `yellow` (Q `WeatherCard.qml:52-102`).
* Bottom: the next 24 hours, 52×84 px chips (time caption, weather glyph 20 px, temperature),
  6 px apart, horizontal scroll, wheel scrolls sideways (Q `:106-151`).
* Data: Open-Meteo; place from config (name or lat/lon), else **IP geolocation** once, cached
  (user decision in S1; Q `Weather.qml:8-14`). Refresh every 15 min and on open when stale.
  Units °C / °F from config.
* States: loading "Loading the weather…"; no place "Set the weather place in the config";
  failure without cache "Weather unavailable"; failure with cache → data + yellow stamp
  (Q `:36-44`).

### 8.5 Media player square (left)

* **Album cover oversized (1.5× the card) and blurred** (P) behind a 45 % black scrim
  (Q `MediaCard.qml:26-51`). No art → plain `card`.
* Top: player tabs when there are ≥ 2 players, ≤ 110 px each, `▶` prefix on playing ones,
  current `card_active`; **playing players first** and the selection prefers a playing one unless
  the user picked a tab (kept while that player exists) (P; Q `ControlCentreState.qml:36-44`).
* **Seek slider on top** (P), disabled at 40 % when the player cannot seek; **[K]** elapsed and
  remaining time captions under it (KDE's media controller shows them; question Q11).
* Middle: title (`title` size, bold, elided), artist (`subtext`).
* Bottom controls row centred: **shuffle, back, play/pause, forward, loop** (P); play/pause a
  44 px filled circle, the rest 34 px flat; shuffle and loop tinted `accent` when on; loop cycles
  None → Playlist → Track with a "1" badge for Track; unsupported shuffle/loop hidden; disabled
  buttons 40 % (Q `:140-218`).
* Position refreshed once a second while visible and playing (Q). Empty: "Nothing playing".

### 8.6 System monitor square (right)

* Four **speed dials**, each a 240° arc open at the bottom, 8 px stroke, needle + 10 px hub,
  percentage bold in the lower part, label (`CPU` …) and optional detail
  ("12.3 / 31.2 GiB") in captions; value animates 300 ms OutCubic; arc `accent`, > 60 % `yellow`,
  > 85 % `red` (Q `controlcentre/Dial.qml`).
* **Arrangement [P≠Q]**: P says "2 columns, first one CPU usage and RAM usage, the second GPU usage
  and VRAM usage" — **left column CPU over RAM, right column GPU over VRAM**. Q lays them out as
  rows (row 1 CPU|RAM, row 2 GPU|VRAM, `MonitorCard.qml:19-53`), which puts RAM top-right. Spec
  follows P.
* Sampling 1 s, only while the popup is open (Q `SystemStats.qml:8-13`): CPU from `/proc/stat`,
  RAM from `/proc/meminfo`, GPU from NVIDIA (the user's machine; memory `skarn-build-env`) or
  AMD sysfs.
* No GPU: the right column's dials show "–" with detail "No GPU" **[new]** (Q hides the row,
  which with P's columns would leave a hole). Before the first sample: "–".

### 8.7 Power grid (fullscreen)

* Opened by the power button; the control centre closes. Full-screen 60 % black scrim on every
  output, grid centred on the focused output (Q `controlcentre/PowerMenu.qml`, one output).
* **[P≠Q]** P: "a fullscreen **grid** of options like reboot, shutdown, sleep, logout etc."; Q is
  one row of five 150×150 tiles named Lock, Log out, Suspend, Reboot, Power off. Spec: a 3×2 grid
  of 150×150 tiles, 24 px apart, radius 12, glyph 44 px + label `title`, using P's words:

  | | | |
  |---|---|---|
  | Lock | Log out | Sleep |
  | Hibernate | Reboot | Shut down |

  Hibernate appears only when logind's `CanHibernate` is `yes`; any action logind reports as
  unavailable is disabled at 40 % **[new]**. (A 2×3 grid with 5 items leaves a gap; without
  hibernate the grid is 5 tiles in a 3+2 layout, second row centred.)
* States: hover/selection `card_active` + 2 px `accent` border; **armed** tile `red` at 45 %.
* Log out, Reboot and Shut down need a **second press within 3 s** ("Press again to reboot"
  line below the grid); Lock, Sleep, Hibernate act at once (Q `PowerMenu.qml:24-62`).
  Sleep and Hibernate lock first **[new]** (§10).
* Keyboard: arrows move in 2-D, Tab next, Enter/Space press, Esc closes; hint line
  "←→↑↓ to choose, Enter to press, Esc to close". Click on the scrim closes (Q).
* Log out = Skarn's `exit` (Q). Nothing is run in tests or research (Q `QS_SKARN_POWER_DRYRUN`).

## 9. Clipboard manager (Super+C)

* Opens on the output **under the pointer**, card's top-left at pointer + (12, 12) (P "spawn next
  to the mouse"; Q `Clipboard.qml:27-41`). **[new]** If it would cross the right or bottom edge it
  flips to the other side of the pointer (context-menu rule) rather than being clamped (Q clamps
  to 10 px from the edges). Super+C again or Esc closes; a click outside closes.
* Card 440 × 560. Top: search field (36 px) and a wipe button (trash glyph). **[new, K]** the wipe
  needs a second press within 3 s (Klipper asks for confirmation; Q wipes at once).
* List of entries, newest first, 4 px apart, each a `card` row (hover `card_hover`, selected
  `card_active`), rendered "in a pretty way" (P; Q `Clipboard.qml:150-285`):
  * **Text**: plain, `caption`, ≤ 4 lines, wrap anywhere.
  * **Image**: the image itself, fit to the width, ≤ 160 px tall, then "1920×1080 · PNG · 2.1 MiB".
  * **Files / folders** (`text/uri-list`): up to 5 rows of a 32 px **freedesktop icon** for the
    MIME type (`inode/directory` → folder icon) or a real thumbnail for images, name (dimmed if the
    file no longer exists) and path (middle-elided), then "+N more".
  * **Colour** (`#rrggbb` etc.): 36×24 swatch + the value bold.
  * **Link**: `text-html` icon + URL in `accent`, middle-elided.
* Enter or click: copy the entry back (files as `text/uri-list`), close. Delete (with an empty
  query) or right click: remove the entry. Typing filters (text, file names/paths). ↑/↓/Tab move.
* Empty "Clipboard is empty"; loading "Loading…".

## 10. Lock screen (Super+L, 5 min idle; screens off at 10 min)

* Locks through `ext-session-lock` semantics on **every output**; all popups close first (Q
  `modules/Lock.qml:19-24`).
* Layout (Q `modules/LockContent.qml`), centred column, 16 px spacing:
  * background: the current wallpaper, blurred (radius ~64), brightness −15 %, plus 25 % black;
    `#1b1e20` without a wallpaper;
  * `HH:MM` **120 px bold**; the date "Sunday 27 September" 22 px `subtext`;
  * 40 px space; user glyph + login name 14 px;
  * password field 340×46, pill (radius 23), lock glyph (spinner glyph while checking), dots `●`;
  * error line in `red` ("Wrong password"), reserved space so nothing jumps.
  * **[K]** "Caps Lock is on" caption under the field when it is.
* The field is on every output and shares one state (Q). Any key wakes the screens and focuses
  it; Enter submits via PAM (`auth required pam_unix.so`, Q `pam/password.conf`); failure clears
  the field and shakes it 200 ms **[new]**; Esc clears it.
* Idle (P): lock at **5 min** idle, outputs **off at 10 min** idle (DPMS through Skarn), any input
  wakes them (Q `Lock.qml:57-67`, QD16). Idle inhibitors (video players) postpone both **[new,
  standard]**. Media keys keep working while locked (Q README `when-locked`).
* **[new, K]** also lock on logind `Lock` and before sleep (`PrepareForSleep`) — question Q12.
* Toasts are suppressed while locked; notifications still reach the history.

## 11. Polkit agent dialog (replaces hyprpolkitagent)

* Centred on the focused output over a 35 % black scrim; takes the keyboard exclusively; shows
  over fullscreen windows; waits until unlock if the session is locked **[new]**; concurrent
  requests queue.
* Card 440 px wide, 20 px margins, 14 px spacing (Q `modules/Polkit.qml`):
  1. 48 px icon (the action's icon, else `dialog-password`) beside "Authentication required"
     (`title` bold) and the request message (wrapped, `subtext`);
  2. "Authenticating as <name>" caption; **[new, K]** a dropdown when several admin identities
     are offered (KDE's agent has one);
  3. password field (placeholder from the PAM prompt, trailing colon removed; plain text when
     PAM says the response is visible);
  4. error/info line: "Authentication failed, try again" in `red`, or PAM's supplementary
     message;
  5. **[new, K]** a "Details" expander showing the action id and vendor;
  6. buttons right-aligned: **Cancel** (tile) and **Authenticate** (accent), 34 px tall.
* Enter submits, Esc cancels; a failed attempt clears the field and keeps the dialog.

## 12. Wallpaper picker (Super+W)

* Centred on the focused output, card min(1180, output W − 80) × min(760, output H − 120)
  (Q `modules/WallpaperPicker.qml:12-13`).
* Top row: search field + "386 images" count. Grid: columns = ⌊width / 270⌋, 16:9 cells, 4 px
  inset, radius 6; thumbnail cover-cropped. Current wallpaper: 2 px `accent` border; keyboard
  selection or hover: 2 px `text` border and a 22 px filename strip on 60 % black at the bottom.
* Opens scrolled to and selecting the current wallpaper. Arrows move, typing filters by path,
  Enter or click **applies to all outputs** and closes, Esc closes. The wallpaper cross-fades
  400 ms (Q `modules/Background.qml:40-51`) and is remembered.
* **Folder** — scanned recursively, following symlinks, for jpg/jpeg/png/webp/bmp (Q
  `services/Wallpaper.qml:34-41`). **[P≠Q]** P names `/mnt/STORAGE/Pictures/Wallpapers/`, which
  does not exist (`ls` → "No such file or directory"); Q uses `/mnt/HDD/Pictures/Wallpapers`, which
  exists (386 files, subfolder `Pool`). Follow the brief/port: `/mnt/HDD/Pictures/Wallpapers`,
  as a config key.
* States: "Scanning…" while listing; thumbnails fade in as they arrive; empty "No images in
  <folder>"; missing folder "<folder> does not exist" **[new]**.

## 13. Keyboard shortcuts

| Chord | Action | Source |
|---|---|---|
| Super+Space | launcher | Q README `[binds]` (KDE: Meta alone / Alt+F1) |
| Super+C | clipboard manager at the pointer | P, Q |
| Super+L | lock | P, Q |
| Super+W | wallpaper picker | P, Q |
| Super+A | control centre | Q |
| Print | screenshot editor (S1, not rebuilt) | P, S1 |
| XF86Audio* | volume/mute/media, also when locked | Q README |
| Esc | closes the topmost popup/overlay | Q |

With `panel = true` these become actions of Skarn itself (e.g. `panel-toggle launcher`) rather
than `qs … ipc call`; which of them are **default** bindings (Skarn's defaults must be universal)
is question Q13. Note: the user's live `~/.config/skarn/config.toml` still has
`"Super+Space" = { spawn = "rofi -show drun" }` and `startup = []` (lines 11, `[binds]`), i.e. the
README snippet was not applied there when read; not verified which config the running session
uses.

## 14. Colour scheme (from the port's Theme, Breeze Dark)

From `common/Theme.qml:13-33`:

| Token | Value | Use |
|---|---|---|
| `panel_bg` | rgba(0.125, 0.137, 0.149, 0.94) ≈ `#202326` at 94 % | panel |
| `popup_bg` | same colour at 96 % | popups, overlays, toasts, dialogs |
| `card` | white 5 % | cards, tiles, fields |
| `card_hover` | white 10 % | hover |
| `card_active` | `#3daee9` at 25 % | selection, open button, current tab |
| `border` | white 8 % | panel top line, card edges |
| `divider` | white 10 % | dividers, slider/ring tracks |
| `text` | `#fcfcfc` | text |
| `subtext` | `#a1a9b1` | secondary text |
| `accent` | `#3daee9` | Breeze blue: progress, today, focus |
| `on_accent` | `#1b1e20` | text on accent (Q `Clock.qml:181`) |
| `red` | `#da4453` | danger, urgent, errors, critical |
| `green` | `#27ae60` | (spare) |
| `yellow` | `#f67400` | warnings, stale weather, dial 60–85 % |
| scrims | black 35 % (polkit, weather), 45 % (cover), 60 % (power grid) | |
| radii | 6 (cards), 4 (buttons, cells), 12 (power tiles), pill for the lock field | |
| gap | 10 | |

The alphas are high because Skarn has no blur (Q QD13). **Conflict:** the UI kit's `Theme` is
built from `[decorations]` (`src/ui/kit/mod.rs` `Theme::new`), which for this user is
`#2b2b31`/`#1e1e22`/`#ececee`/accent `#4c5a78` (`config.toml [decorations]`) — a different, greyer
palette with a muted blue accent. The task says to take the scheme from the port; the spec does,
through a `[panel]` palette defaulting to the table above. Question Q14.

## 15. Animations (summary)

| What | Motion | Source |
|---|---|---|
| popup open | fade 110 ms + 6 px rise | Q + [new] |
| overlay open (launcher etc.) | fade 120 ms | Q `Overlay.qml:54-55` |
| close | immediate | Q |
| button colours | 120 ms | Q |
| task indicator width | 150 ms | Q |
| slider knob | scale 0.8 → 1 on hover, 100 ms | Q `Slider.qml:44-45` |
| toast in / restack | 150 ms slide + fade | [new] |
| toast progress line | linear over its duration | P, Q |
| clock ring | 1 s linear per second, snap at :00 | Q |
| dials | 300 ms OutCubic | Q |
| wallpaper change | 400 ms cross-fade | Q |
| power tile colour | 120 ms | Q |

## 16. Errors and the helper

* The helper is supervised (like the portal daemon). While it is down: tray empty, mixer "Audio
  unavailable", launcher and history keep their last snapshot, weather/monitor show their stale
  or "–" states, notification actions greyed. Nothing blocks the compositor.
* If another process already owns `org.freedesktop.Notifications`, `org.kde.StatusNotifierWatcher`
  or the polkit agent registration (e.g. `qs -c skarn` still in `startup` with `panel = true`), the
  affected component shows "Handled by another program" instead of fighting for the name **[new]**.

## 17. Every difference, at a glance

| # | Topic | P | Q | Spec |
|---|---|---|---|---|
| D1 | Font size | 10 px | 13 px | 10 px (Q1) |
| D2 | Height | 46 | 34 | 46 |
| D3 | Shape/position | islands, top | full, bottom | full, bottom (U) |
| D4 | Clock position | centre | centre | right end (U) |
| D5 | Workspace pills | none | yes | none by default (Q2) |
| D6 | Clock tooltip HH:MM:SS | yes | no | yes |
| D7 | Calendar extras (big clock, year progress) | "very standard" | yes | dropped (Q6) |
| D8 | Power button | top-right corner space | header row | in clock card's corner |
| D9 | Monitor dials | columns CPU/RAM, GPU/VRAM | rows CPU|RAM, GPU|VRAM | P's columns |
| D10 | Power menu | fullscreen grid; reboot, shutdown, sleep, logout | one row; Suspend, Power off | 3×2 grid, P's names |
| D11 | Wallpaper folder | /mnt/STORAGE/… (missing) | /mnt/HDD/… | /mnt/HDD/… |
| D12 | Launcher placement | silent | centred overlay | anchored above button [K] (Q3) |
| D13 | Tray submenus | "very standard" | in place + Back | cascading [K] (Q7) |
| D14 | Task indicator edge | silent | top | bottom [K] (Q5) |
| D15 | Mixer order | "input and output" | Output first | Output first |
| D16 | Toasts in fullscreen | never shown | hidden, timers run | go to history (Q9) |
| D17 | Clipboard wipe | silent | immediate | confirm [K] |
| D18 | GPU missing | silent | row hidden | "–" dials |

## 18. Questions for the user (genuinely open)

1. **Q1 Font size.** "10px" literally (small; 15 physical px on your 1.5× screen), or 10 **pt**
   (≈ 13 px, what both of your Quickshell configs use)?
2. **Q2 Workspaces.** The prompt has no workspace widget but you asked for workspaces in S1 and the
   port shows pills. Show them in the native panel (between launcher and apps, like KDE's pager)?
3. **Q3 Launcher position.** Open anchored above the launcher button in the bottom-left corner
   (KDE Kickoff), or centred on screen as in the port?
4. **Q4 Launcher extras.** Show the app's desktop actions in the right-click menu (next to
   Add/Remove Favourites)? Allow dragging to reorder favourites?
5. **Q5 Task buttons.** Click on the already-focused app: cycle its windows (port) or minimise it
   (KDE)? Middle click: close (port) or open a new window (KDE)? Add a "New window" menu entry?
   Drag to reorder? Indicator on the bottom edge (KDE) or top (port)?
6. **Q6 Calendar.** Keep the port's big HH:MM:SS header and year-progress bar, or the plain
   standard calendar the prompt describes?
7. **Q7 Tray.** Cascading submenus (standard) or the port's in-place submenus? Hide "passive"
   tray icons behind a ^ expander like KDE, or always show all?
8. **Q8 Panels on every monitor** with all apps on each (port), or only the focused/primary
   output, or each panel listing only its own output's windows? (You have one monitor today.)
9. **Q9 Toasts during fullscreen.** Send them straight to the history (spec), or queue them and
   show them when fullscreen ends? Should critical ones break through? Should an app's own
   `expire_timeout` ever override the reading-time algorithm?
10. **Q10 Volume above 100 %** (KDE allows 150 %)?
11. **Q11 Player card.** Show elapsed/remaining time under the seek slider?
12. **Q12 Lock on suspend** and on `loginctl lock-session`?
13. **Q13 Default bindings.** With `panel = true`, should Super+Space/C/L/W/A be Skarn defaults, or
    stay in your `[binds]` only (Skarn's defaults must suit other users too)?
14. **Q14 Colours.** The port's Breeze Dark (blue `#3daee9`) for the panel, or follow your
    `[decorations]` colours (`#2b2b31`, accent `#4c5a78`) like Skarn's other dialogs? One palette
    for both?
15. **Q15 Power grid.** Which tiles exactly: Lock, Log out, Sleep, Hibernate, Reboot, Shut down —
    add "Reboot to firmware/UEFI" or "Switch user"? Keep the press-twice confirmation?

## 19. Not verified

* KDE's `gridUnit` = 18 (so 46 px panel) was not measured on this machine.
* Plasma behaviours stated without a schema citation (popup slide, context-menu contents,
  Kickoff showing desktop actions, cascading tray menus, Caps Lock warning, polkit identity
  dropdown/Details, Klipper's clear confirmation, 150 % volume) are from knowledge of Plasma, not
  re-checked in 6.7.5 sources.
* The port was read, not run; behaviour is as the code says.
* Whether the live session uses `~/.config/skarn/config.toml` as read (it lacks the README's
  `startup`/binds) was not checked, to avoid touching the session.
