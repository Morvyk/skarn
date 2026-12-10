# 04 — Skarn shell, milestone S2: testing, configuration and delivery

> **Contract.** This draft is amended by `00-contract.md`, whose §0 wins over it. Sections that 00
> overrides start with a **Contract** note naming the amendment; everything else stands as
> written. Package ids, dependencies, lanes, hot files and waves are 00 §2's; decisions to revisit
> are settled in 00 §0.3.

Design for the areas **CFG** (configuration), **TEST** (the test layers, seams, fakes and
scenarios) and **DEL** (build, installation, D-Bus names, coexistence with the Quickshell port,
migration, documents, the S2 wave plan skeleton and the exit criteria) of milestone S2: a native
desktop panel drawn by Skarn, fed by two supervised helpers.

| Tag | Source | Where |
|-----|--------|-------|
| [AP] | S2 research: architecture and the private panel protocol | `target/shell-reports/s2/architecture-protocol.md` |
| [HS] | S2 research: the helpers' services | `target/shell-reports/s2/helper-services.md` |
| [KR] | S2 research: UI kit and renderer | `target/shell-reports/s2/kit-renderer.md` |
| [UX] | S2 research: UX specification | `target/shell-reports/s2/ux-spec.md` |
| [S1] | The S1 contract | `docs/design/shell/00-contract.md` |
| P | The user's original prompt | `/mnt/HDD/Documents/Notes/qs_prompt.txt` |
| Q | The Quickshell port, the behavioural reference | `~/.config/quickshell/skarn` (read only) |

**References.** `file:line` references are to the Skarn tree at `91738dd` (branch `main`, S1
merged) and were checked by reading the code. Commands quoted as evidence were read-only.

**Sibling documents.** This document is one of four S2 designs written in parallel. It does not
know their package ids, so it names what it needs from them by **interface** (§12) with a short
tag, and assumes these area names; the lead's contract maps them:

| Tag | Assumed area | Provides (what this document relies on) |
|-----|--------------|-------------------------------------------|
| KIT | UI kit, renderer and scene integration | the panel in the scene (so readbacks see it), the reserved zone, input routing, the wall-clock scheduler, `--ui-preview` hosting of panel frames |
| HELP | helper transport, supervision and the helpers' services | `skarn-panel-proto`, the helper supervisor, the two helper binaries, per-service status, name claiming |
| UI | panel components | the bar and every popup, overlay, the lock screen and the polkit dialog; the new actions |
| CFG, TEST, DEL | this document | config, tests, delivery |

**Contents.** §0 decisions · §1 configuration · §2 testing · §3 build and delivery · §4 threading
and budgets · §5 security · §6 error cases · §7 work packages · §8 the S2 wave plan skeleton ·
§9 exit criteria and the TTY checklist · §10 risks · §11 decisions the user might revisit ·
§12 interfaces provided and consumed.

---

## 0. Decisions

> **Contract (00):** D3 → A4 (the panel keys are `panel_*` with 03's names, plus `accent`;
> `Theme::danger` unchanged). D6 → A10 (`pam_unix` only, U6). D7 → A11 (limited to three states).
> D10 → A13 (`set-wall-clock` fields). D12 → A16 (`GateWaiter { Portal, PanelNames, AuthAgent }`,
> 01's `Status`, no `Ready`). D16 → A5 (L2's binds).

The user's binding decisions (from the task) are not repeated as decisions; they are applied.
Everything below that is not binding is also listed in §11.

| # | Decision | Why |
|---|----------|-----|
| D1 | **The switch is `[general] panel = true \| false`, default `false`.** Every other panel key lives in a `[panel]` table (with sub-tables), the colours in `[decorations]`, the idle timeouts in `[idle]`, the lock's PAM keys in `[lock]`. | The user's literal spelling (`panel = true`) and the precedent of `[general] portal` (`config.example.toml:47-56`). `false` by default keeps every existing Skarn setup (the port, waybar, mako) as it is after an upgrade; the user sets `true`. |
| D2 | `panel = false` draws nothing, starts no helper, claims no bus name, reserves no zone and changes no default bind: Skarn behaves exactly as S1. | "false draws nothing; the Quickshell port keeps working" (task). |
| D3 | **The panel's colours are new `[decorations]` keys with Breeze Dark defaults** (§1.3), and **the titlebar defaults move to Breeze Dark too** (the `[WM]` group of `/usr/share/color-schemes/BreezeDark.colors`). A new `accent` key (`#3daee9`) replaces `active_border` as the kit's accent (`src/ui/kit/mod.rs:143-150` today). Keys the user's file sets keep their values. | The user asked for the panel's colours in `[decorations]` with Breeze Dark defaults; one palette makes titlebars, Skarn's dialogs and the panel read as one desktop. **Flagged** (§11 R3): it changes how every Skarn looks for users who did not set colours. |
| D4 | `[panel] font = "JetBrainsMono Nerd Font"`, `font_size = 13` (logical px; 10 pt at 96 dpi = 13.3 px, as the port's 13 px), `height = 46`, `position = "bottom"` (the only accepted value in S2). | User decisions; `fc-list` finds `/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf` (family `JetBrainsMono Nerd Font`). |
| D5 | `[idle] lock_after = 300` and `screen_off_after = 600` (seconds, 0 = never) are **Skarn's own timers and act only with `panel = true`** in S2 (they need the native lock). With `panel = false` the port's `IdleMonitor` keeps doing both, as in S1. | P: "trigger after 5 min of idle … turn off the screen after 10 min"; D2. |
| D6 | The lock's PAM service is `[lock] pam_service = "skarn-lock"`, shipped as `auth include login` (faillock applies), with `[lock] pam_config_dir` for a private stack (`pam_start_confdir`, verified exported by libpam here [HS §7]). Tests use `pam_config_dir` with a `pam_exec` stack, exactly the S1 harness's trick (`e2e/src/quickshell.rs:6-8,152-177`). | Standard distribution behaviour; tests never touch a real password. |
| D7 | **Locking is refused, not attempted, when the auth helper cannot check passwords** (binary missing, PAM service missing): `Super+L`, the idle lock and the sleep lock log and notify instead. A lock already held stays held whatever happens to the auth helper (fail closed). | A lock that cannot be unlocked locks the user out of every unsaved window. **Flagged** (§11 R6). |
| D8 | **Test seams:** the panel helper reads a few `SKARN_PANEL_*` variables at run time (offline mode, forecast URL, GPU command, a fake `/proc`); **skarn-auth has seams only when built with the cargo feature `test-seams`**, which only `make e2e-build` enables. Everything else is steered through the environment a real session has anyway (`DBUS_SYSTEM_BUS_ADDRESS`, `XDG_*`, `PATH`, `TZ`). | The auth helper handles secrets: redirecting where a password goes must not be possible in an installed binary. The panel helper's seams only replace data sources. |
| D9 | **Every e2e session has a private system bus** (a second `dbus-daemon`) when it runs the panel, with fake `org.freedesktop.login1` and `org.freedesktop.PolicyKit1`; sessions without the panel keep today's address that leads nowhere (`e2e/src/dirs.rs:152-153`). | No test can reach the real logind or polkit [AP §9 "Hard rule"]. |
| D10 | **Wall-clock injection** through a new test-socket verb `set-wall-clock` (absolute or offset, running or frozen); panel sessions run with `TZ=UTC`. **Introspection** through `panel-layout` (every anchor's rectangle and label) and `panel-stats` (counters, helper states) test-socket verbs. No OCR, no golden images in e2e. | The test socket is the headless-only channel for exactly this (`src/backend/testctl.rs:1-8`); labels let a test check text exactly without reading pixels. |
| D11 | **`--ui-preview` gains the panel with PNG goldens** compared with a tolerance, keyed by the font file's SHA-256 and cosmic-text's version, re-blessed with `--bless`; the CPU-model and damage checks of S1 stay the primary check. | Skarn's text is its own renderer's, so goldens are stable on one machine; the key keeps a font update from failing the suite silently wrong. |
| D12 | **The helpers claim their singleton names before `[general] startup` runs:** the startup gate (`src/portal/supervisor.rs:51-56, 520-557`) waits for the portal *and* the panel helper's and skarn-auth's `Ready` report, within the same 2 s cap. No D-Bus activation file is installed for any Skarn name. | [HS §1.2]: `/usr/share/dbus-1/services/org.kde.plasma.Notifications.service` activates `plasma_waitforname org.freedesktop.Notifications` (read here); a notification sent before the helper owns the name would activate it. The user's startup has `gdbus wait … org.freedesktop.Notifications && …` lines (port `README.md:62-64`) that rely on the owner. |
| D13 | **With `panel = true` the native panel wins the singleton names deterministically** (it claims first, D12) and never replaces an owner (`DO_NOT_QUEUE`, no `REPLACE_EXISTING`); what it could not claim is reported per service and shown in the panel as "Handled by another program" [UX §16]. `--check-config` warns about startup commands that compete (§1.7). | Coexistence with the port without fights [AP §8]. |
| D14 | `cargo run [--release]` always builds both helpers (the runner, `tools/cargo-runner.sh`), even with `panel = false`; `make install` installs them into `$(SKARN_LIBEXECDIR)` with the PAM file. | A plain `cargo run` must give a working panel; an up-to-date build is a no-op. |
| D15 | **One-time import of the port's state** (favourites, DND, wallpaper, weather place) by the panel helper, only when exactly one Quickshell state directory has it and Skarn has none; no cliphist import. | Continuity for the user without guessing between two Quickshell configs. |
| D16 | **Default binds added when `panel = true`:** `Super+Space` launcher, `Super+L` lock, `Super+V` clipboard. The user's `Super+C`, `Super+W`, `Super+A` go in their own `[binds]` (migration §3.7). | S1 U11: defaults must be universal; these three are the common conventions (KDE, GNOME, Windows). |
| D17 | Areas: `S2.CFG.n`, `S2.TEST.n`, `S2.DEL.n`; branches `pkg/S2.<AREA>.<n>` from an integration branch `panel`; lanes under `target/lanes/<lane>` as in S1 [S1 §1.8]. | House style. |

---

## 1. Configuration

All new tables follow [S1 §1.3]: `#[serde(default, deny_unknown_fields)]`, validated newtypes
through `try_from`, every error with line and column, a bad value fails the whole file, every
type derives `Serialize` mirroring its `Deserialize` (so `config-get` and the JSON round trip of
`config.example.toml` keep working), `Config` gains one field per table, `--check-config` one line
per table.

### 1.1 The switch: `[general] panel`

`GeneralConfig` (`src/config/mod.rs:206-250`) gains:

```rust
/// Draw Skarn's own panel and run its helpers (skarn-panel-helper, skarn-auth). false: nothing
/// of the panel exists, as in S1.
pub panel: bool,   // default false (D1)
```

### 1.2 `[panel]` and its sub-tables

> **Contract (00):** A3: also `sandbox`; `calculator` is `auto | qalc | builtin | off`; `terminal`
> "" = `xdg-terminal-exec`; `[panel.clipboard]` gains `record_sandboxed`, `history_size` is 1…1000
> and `ignore_apps` defaults to KeePassXC; `[panel.wallpaper]` gains `enable`; `favourites_file`
> "" = `$XDG_STATE_HOME/skarn/panel/favourites.json`.

New file `src/panel/config.rs` (the panel module's directory is KIT's; this file is CFG's).
`Config` (`src/config/mod.rs:48-73`) gains `pub panel: crate::panel::config::PanelConfig`.

```rust
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    pub position: PanelPosition,            // "bottom" (the only value S2 accepts)
    pub height: u32,                        // 46, 32..=96 logical px
    pub font: String,                       // "JetBrainsMono Nerd Font"; "" = fontconfig monospace
    pub font_size: f32,                     // 13.0, 8.0..=32.0 logical px
    pub outputs: PanelOutputs,              // "all" | ["DP-1", …]
    pub workspace_pills: bool,              // true (user decision: pills next to the launcher)
    pub clock_format: ClockFormat,          // "%H:%M"
    pub clock_tooltip_format: ClockFormat,  // "%H:%M:%S"
    pub date_format: ClockFormat,           // "%d/%m/%Y" (in the doughnut clock's hole, P)
    pub first_weekday: Weekday,             // "monday" (ISO; the calendar's week numbers are ISO 8601)
    pub polkit_agent: bool,                 // true: skarn-auth registers as the session's polkit agent
    pub launcher: LauncherConfig,
    pub weather: WeatherConfig,
    pub notifications: NotificationsConfig,
    pub clipboard: ClipboardConfig,
    pub wallpaper: WallpaperConfig,
    pub mixer: MixerConfig,
    pub tray: TrayConfig,
    pub system_monitor: SystemMonitorConfig,
}
```

| Key | Type, range | Default | Validation and errors (all name line and column) |
|-----|-------------|---------|--------------------------------------------------|
| `position` | `"bottom"` | `"bottom"` | `"top"`, `"left"`, `"right"`: `panel position "top" is not supported yet (only "bottom")` |
| `height` | integer 32…96 | 46 | out of range is an error (not clamped: the zone is layout-critical) |
| `font` | string | `"JetBrainsMono Nerd Font"` | any string; a family not installed is **not** an error (`--check-config` notes it, the panel falls back to the fontconfig monospace family and logs once) |
| `font_size` | float 8…32 | 13.0 | non-finite or out of range: error |
| `outputs` | `"all"` or array of 1…16 output names | `"all"` | names are not checked against connected outputs (hot-plug) |
| `workspace_pills` | bool | true | — |
| `clock_format`, `clock_tooltip_format`, `date_format` | strftime string, ≤ 64 bytes | `"%H:%M"`, `"%H:%M:%S"`, `"%d/%m/%Y"` | parsed with `chrono::format::StrftimeItems`; an `Item::Error` is an error; `%n`/`%t` (line breaks) are errors |
| `first_weekday` | `"monday"` … `"sunday"` | `"monday"` | — |
| `polkit_agent` | bool | true | — |

`ClockFormat` also answers `resolution() -> Resolution::{Second, Minute}`: `Second` when the
items contain a seconds field (`%S`, `%T`, `%X`, `%r`, `%c`, `%s`, `%+`, fractional seconds).
The wall-clock scheduler (KIT) arms its timer at the next second only while something that shows
seconds is visible, otherwise at the next minute (§4.2).

**`[panel.launcher]`** (`LauncherConfig`):

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `search_url` | `SearchUrl` | `"https://duckduckgo.com/?q=%s"` | must parse as a URL with scheme `https` or `http` and contain `%s` exactly once; Skarn substitutes the percent-encoded query (RFC 3986 unreserved characters kept) and spawns `xdg-open <url>` **as an argv**, never through a shell |
| `favourites_file` | `ConfigPath` or `""` | `""` = `$XDG_STATE_HOME/skarn/favourites.json` | "the launcher favourites file" (task); absolute after expansion (§1.2.1) |
| `terminal` | string | `""` = `$TERMINAL`, else `kitty` | for `Terminal=true` entries; the same rule as the default `Super+Return` bind |
| `calculator` | string | `"qalc"` | the command run as `<calculator> -t <expr>`; `""` = the built-in engine only (fend-core [HS §12]); looked up in `PATH` by the helper; `--check-config` says whether it is found |
| `currency_rates` | bool | true | daily download of the ECB rates; false keeps the calculator's own |

**`[panel.weather]`** (`WeatherConfig`):

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `enable` | bool | true | false: the card shows "Weather is off" and nothing is fetched |
| `place` | string ≤ 128 bytes | `""` | a place name, geocoded once through Open-Meteo |
| `latitude`, `longitude` | float −90…90, −180…180 | unset | both or neither (one alone is an error); they win over `place` |
| `units` | `"celsius"` \| `"fahrenheit"` | `"celsius"` | |
| `refresh_minutes` | integer 5…180 | 15 | Open-Meteo's terms allow far more [HS §10] |
| `ip_location` | bool | true | with no place and no coordinates, look the place up once by IP (`ipinfo.io`, as the port); false: "Set the weather place in the config" |

**`[panel.notifications]`** (`NotificationsConfig`):

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `enable` | bool | true | own `org.freedesktop.Notifications`; false leaves the name to another daemon (the bell then shows only Skarn's own history, which stays empty) |
| `history_size` | integer 0…1000 | 200 | 0 keeps no history (toasts only) |
| `history_days` | integer 0…365 | 7 | 0 keeps entries until `history_size` pushes them out |
| `toast_min_seconds`, `toast_max_seconds` | float 1…60, min…300 | 4.0, 20.0 | the reading-time clamp [UX §6.3]; `max < min` is an error |
| `honour_app_timeout` | bool | false | false: the sender's `expire_timeout` is ignored as in the port; true: a toast lasts at least that long [HS §3] |
| `critical_in_dnd` | bool | true | critical notifications still toast while Do Not Disturb is on |

**`[panel.clipboard]`** (`ClipboardConfig`):

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `enable` | bool | true | false: Skarn feeds nothing to the helper; the history on disk stays |
| `history_size` | integer 1…5000 | 500 | [AP §4.4] bound |
| `max_item_mib` | integer 1…256 | 32 | bigger offers are skipped (logged at debug) |
| `persist` | bool | true | false: memory only, the directory is emptied at start |
| `ignore_apps` | array of app ids | `[]` | offers from these windows are never recorded; offers carrying `x-kde-passwordManagerHint = secret` never are, whatever this says [AP §6] |

**`[panel.wallpaper]`** (`WallpaperConfig`):

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `folder` | `ConfigPath` | `"$XDG_PICTURES_DIR/Wallpapers"` | scanned recursively, symlinks followed. P names `/mnt/STORAGE/Pictures/Wallpapers/`, which does not exist on this machine (`ls`: no such file); the port and the user's real folder are `/mnt/HDD/Pictures/Wallpapers` [UX §12]: the user's config sets that |
| `fill` | `"cover"` \| `"contain"` \| `"stretch"` | `"cover"` | |
| `transition_ms` | integer 0…2000 | 400 | the cross-fade [UX §15] |

**`[panel.mixer]`**: `max_volume` integer 100…150, default 100 [UX §7.2 Q10]; `step` integer
1…25, default 5 (wheel and keys).

**`[panel.tray]`**: `enable` bool, default true: be the `org.kde.StatusNotifierWatcher` and host;
false draws no tray and claims no name.

**`[panel.system_monitor]`**: `gpu` = `"auto"` \| `"nvidia"` \| `"amd"` \| `"none"`, default
`"auto"` (NVML, then amdgpu sysfs, else "No GPU" [UX §8.6]).

#### 1.2.1 `ConfigPath`

A path with the same expansion as the screenshot path (`src/screenshot/config.rs:28-70`): a
leading `~/`, `$HOME`, `${HOME}`, `$XDG_PICTURES_DIR` and `${XDG_PICTURES_DIR}`, and in addition
`$XDG_STATE_HOME`, `$XDG_DATA_HOME`, `$XDG_CACHE_HOME` (from `dirs`). Any other `$NAME` is an error;
the result must be absolute. CFG.1 makes `pieces` of `src/screenshot/config.rs` `pub(crate)` and
adds the three variables to `PathEnv` (append-only), so there is one expander. Paths are
expanded by Skarn; helpers receive absolute paths only.

### 1.3 `[decorations]`: the panel's colours and the Breeze Dark defaults

> **Contract (00):** A4: the keys are `accent` and fourteen `panel_*` (`panel_popup_background`,
> `panel_subtext`, `panel_card_hover`, `panel_card_active`, `panel_negative`, `panel_neutral`,
> `panel_positive`, `panel_desktop`, …); `inactive_border` defaults to `#202428`; `Theme::danger`
> stays `close_hover`.

`DecorationsConfig` (`src/decor/mod.rs:100-134`) gains the keys below; every colour is `"#rrggbb"`
or `"#rrggbbaa"` and `""` keeps the default, as for the existing keys
(`config.example.toml:378-380`). Values are from `/usr/share/color-schemes/BreezeDark.colors`
(read here) and the port's Breeze Dark theme [UX §14].

| Key | Default | Breeze Dark source | Use |
|-----|---------|--------------------|-----|
| `accent` (new) | `#3daee9` | `DecorationFocus` 61,174,233 | selection, focus rings, progress lines, today, dials, primary buttons in Skarn's dialogs (replaces `active_border` as `Theme::accent`) |
| `negative` (new) | `#da4453` | `ForegroundNegative` 218,68,83 | danger, urgent, errors, critical |
| `neutral` (new) | `#f67400` | `ForegroundNeutral` 246,116,0 | warnings, stale weather, dials 60–85 % |
| `positive` (new) | `#27ae60` | `ForegroundPositive` 39,174,96 | success |
| `panel_background` (new) | `#202326f0` | `Window BackgroundNormal` 32,35,38 at 94 % | the bar |
| `popup_background` (new) | `#202326f5` | the same at 96 % | popups, toasts, overlays, the polkit dialog |
| `panel_text` (new) | `#fcfcfc` | `ForegroundNormal` | text |
| `panel_text_dim` (new) | `#a1a9b1` | `ForegroundInactive` | secondary text |
| `panel_card` (new) | `#ffffff0d` | white 5 % | cards, tiles, fields |
| `panel_hover` (new) | `#ffffff1a` | white 10 % | hover |
| `panel_selected` (new) | `#3daee940` | accent 25 % | selection, an open button, the current tab |
| `panel_border` (new) | `#ffffff14` | white 8 % | the bar's top line, card edges |
| `panel_divider` (new) | `#ffffff1a` | white 10 % | dividers, slider and ring tracks |
| `desktop_background` (new) | `#1b1e20` | [UX §10] | behind everything when no wallpaper is set; the lock screen without a wallpaper |
| `active_background` | `#272c31` (was `#2b2b31`) | `[WM] activeBackground` 39,44,49 | titlebar |
| `inactive_background` | `#202428` (was `#1e1e22`) | `[WM] inactiveBackground` 32,36,40 | titlebar |
| `active_text` | `#fcfcfc` (was `#ececee`) | `[WM] activeForeground` | title |
| `inactive_text` | `#a1a9b1` (was `#8c8c94`) | `[WM] inactiveForeground` | title |
| `close_hover` | `#da4453` (was `#e0443e`) | `ForegroundNegative` | close button |
| `active_border` | `#3daee9` (was `#4c5a78`) | `DecorationFocus` | focused window's border |
| `inactive_border` | `#292c30` (was `#26262c`) | `Header BackgroundNormal` 41,44,48 | other windows' border |
| `button_hover` | `#ffffff28` (unchanged) | — | |

Rules:

* **Theme mapping** (KIT owns `src/ui/kit/mod.rs`; CFG.1 changes one line there, (A)):
  `Theme::accent` becomes `config.accent.with_alpha(255)` instead of `active_border`
  (`src/ui/kit/mod.rs:143`), `Theme::danger` becomes `negative` instead of `close_hover`. The
  panel's own theme (KIT) reads the `panel_*`, `accent`, `negative`, `neutral`, `positive`
  keys; nothing in the panel derives from the titlebar keys.
* **The user's file** sets the old titlebar colours explicitly (`~/.config/skarn/config.toml`
  `[decorations]` lines 56-62: `#2b2b31`, `#ececee`, `#1e1e22`, `#8c8c94`, `#ffffff28`,
  `#e0443e`), so their titlebars do not change until they delete those lines; `docs/PANEL.md`
  says so (§3.7).
* The panel ignores `corner_radius` and `font` of `[decorations]`: its radii are fixed by the UX
  spec [UX §14] and its font is `[panel] font`.

### 1.4 `[idle]` and `[lock]`

> **Contract (00):** A10: the shipped `skarn-lock` is `pam_unix` only (U6), not `include login`; a
> skarn-auth running from a cargo target directory, with no system service file, uses the tree's
> `data/pam/`. A4: `desktop_background` below is `panel_desktop`.

`IdleConfig` (`src/power.rs:124-138`) gains, in the same `Copy` struct:

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `lock_after` | integer seconds, 0…86400 | 300 | 0 = never. With `panel = true` only (D5): Skarn's native lock after this long without physical input; idle inhibitors (video players, `inhibit-idle`) postpone it |
| `screen_off_after` | integer seconds, 0…86400 | 600 | 0 = never. With `panel = true` only: every output off (the existing `set_output_power`); input wakes them per `wake_on_key`/`wake_on_pointer` |

Both count from the later of the last physical activity (`Skarn::last_activity_ms`, [S1 §1.6
WM.15]) and the moment the value was last applied, so saving the file never locks at once.

`LockConfig` (`src/lock.rs:78-93`) gains:

| Key | Type | Default | Notes |
|-----|------|---------|-------|
| `pam_service` | `PamService` (`[A-Za-z0-9._-]{1,64}`) | `"skarn-lock"` | D6 |
| `pam_config_dir` | absolute path or unset | unset | `pam_start_confdir`; skarn-auth refuses a directory (and a service file in it) that is not owned by root or the user, or is group- or world-writable, and says so; `--check-config` checks the same |
| `lock_on_sleep` | bool | true | lock before suspend and hibernate (logind `PrepareForSleep`, delay inhibitor) [HS §8] |
| `lock_on_logind_request` | bool | true | lock on logind's `Lock` signal (`loginctl lock-session`) |

`[lock] color` and `recovery` keep their S1 meaning for external lockers (`ext-session-lock`).
The native lock uses `desktop_background` or the blurred wallpaper, not `[lock] color`.

### 1.5 Binds

> **Contract (00):** A5: the layer is L2's (`Super+Space`, `Super+C`, `Super+L`, `Super+W` and the
> media keys), owned by CMP.2.

With `panel = true`, `default_binds()` (`src/config/mod.rs:876`) is extended by a second,
panel-only default table merged exactly like the first ("none" unbinds, `[general] default_binds
= false` drops both):

```toml
"Super+Space" = { panel-toggle = "launcher" }
"Super+L" = "lock"
"Super+V" = { panel-toggle = "clipboard" }
```

The action names are **consumed from UI** (§12); if UI names them differently its names win and
CFG.1's table follows. `config.example.toml`'s `[binds]` prose gets a paragraph listing these
three as "added when `[general] panel = true`", and the other panel actions (`{ panel-toggle =
"control-centre" }`, `"wallpaper"`, `"notifications"`, `"mixer"`, `"calendar"`) as examples.
Media keys are not defaulted in S2 (they stay `spawn = "wpctl …"` in the user's own binds).

### 1.6 Live reload

Everything is applied on reload (`Skarn::try_reload_config`, `src/config/mod.rs:1579-1605`)
through one new call, `self.apply_panel_config(&old, &config)`, placed after `apply_config`.
It classifies the change (`PanelConfigDiff`, CFG.3) and calls the new hook
`on_panel_config_changed(&PanelConfigDiff)` whose bodies the owning areas add (A).

| What changed | Effect | Owner of the effect |
|--------------|--------|---------------------|
| `[general] panel` false → true | build the panel on every output in `outputs`, start both helpers (their `Ready` does not gate anything: the startup gate is spent), add the panel default binds | KIT, HELP, CFG |
| `[general] panel` true → false | close popups, toasts and overlays; remove the bar and its zone (maximised windows are reconfigured); stop both helpers (SIGTERM, SIGKILL after 2 s), releasing their names; drop the panel default binds. **Except while the native lock holds the session:** the change is recorded, logged ("panel stays until unlock") and applied at unlock | KIT, HELP, UI |
| `position`, `height`, `font`, `font_size`, `outputs`, `workspace_pills` | relayout at the next frame; a new height moves the zone and reconfigures maximised windows; `outputs` adds or removes bars | KIT |
| `clock_*`, `date_format`, `first_weekday` | next tick; the scheduler re-arms (a format gaining seconds switches to 1 Hz) | KIT, UI |
| any `[decorations]` colour | restyle at the next frame (the existing generation bump, `Theme` rebuilt) | KIT |
| `[panel.launcher] search_url`, `terminal` | next use | UI |
| helper-facing keys (`favourites_file`, `calculator`, `currency_rates`, `[panel.weather]`, `[panel.notifications] enable/history_*`, `[panel.clipboard]`, `[panel.wallpaper] folder`, `[panel.tray] enable`, `[panel.system_monitor]`, `polkit_agent`, `[lock] pam_*`) | Skarn sends the new `PanelHelperConfig` / `AuthHelperConfig` (§1.8); the helper applies it: a new weather place drops the place cache and fetches; `notifications.enable`/`tray.enable` false releases the name, true claims it (`DO_NOT_QUEUE`); a lower `history_size` truncates at once; a new wallpaper folder rescans; `polkit_agent` false unregisters the agent | HELP |
| `toast_*`, `honour_app_timeout`, `critical_in_dnd`, `[panel.mixer]`, `fill`, `transition_ms` | the next toast, drag or wallpaper change | UI |
| `[idle] lock_after`, `screen_off_after` | re-armed as §1.4 says | UI (lock) |
| `[lock] lock_on_sleep` | helper takes or drops the sleep delay inhibitor | HELP |

A file that fails to parse changes nothing (existing rule). A value that parses but cannot be
applied (a font that is not installed, a missing wallpaper folder) is applied as far as it goes
and reported in the log and in the affected component ("<folder> does not exist" [UX §12]).

### 1.7 `--check-config`

> **Contract (00):** A5: the note for a `[binds]` entry over a panel default chord is CMP.2's,
> appended to `src/config/lint.rs`. A10: the `lock` line names the PAM file that will be used,
> the development tree's `data/pam/skarn-lock` included. A4: `desktop_background` is
> `panel_desktop`.

`src/main.rs:300-387` gains, in this order, after the `general` line (which gains `panel=`):

```
  general: xwayland=true portal=true panel=true export_environment=true chromium_prefer_qt6=true env=[]
  …existing lines…
  panel: position=bottom height=46 font="JetBrainsMono Nerd Font" (installed) font_size=13 outputs=all workspace_pills=true clock_format="%H:%M" clock_tooltip_format="%H:%M:%S" date_format="%d/%m/%Y" first_weekday=monday polkit_agent=true
  panel.launcher: search_url="https://duckduckgo.com/?q=%s" favourites_file=/home/u/.local/state/skarn/favourites.json terminal=kitty calculator=qalc (/usr/bin/qalc) currency_rates=true
  panel.weather: enable=true place=(IP lookup) units=celsius refresh_minutes=15 ip_location=true
  panel.notifications: enable=true history_size=200 history_days=7 toast_seconds=4..20 honour_app_timeout=false critical_in_dnd=true
  panel.clipboard: enable=true history_size=500 max_item_mib=32 persist=true ignore_apps=[]
  panel.wallpaper: folder=/mnt/HDD/Pictures/Wallpapers (exists) fill=cover transition_ms=400
  panel.mixer: max_volume=100 step=5
  panel.tray: enable=true
  panel.system_monitor: gpu=auto
  panel helpers: skarn-panel-helper=/usr/lib/skarn/skarn-panel-helper skarn-auth=/usr/lib/skarn/skarn-auth
  idle: wake_on_key=true wake_on_pointer=true lock_after=300 screen_off_after=600 lock_inhibit_fullscreen=true lock_inhibit_mpris=true screen_off_inhibit_fullscreen=true screen_off_inhibit_mpris=true
  lock: color=#000000 recovery=unset pam_service=skarn-lock (/etc/pam.d/skarn-lock) pam_config_dir=unset lock_on_sleep=true lock_on_logind_request=true
  decorations colours: active_background=#272c31 inactive_background=#202428 … accent=#3daee9 … desktop_background=#1b1e20
  note: …
```

* With `panel = false` the `panel` line reads `panel: off (the [panel] keys apply when panel =
  true)` followed by the same lines, so a config can be checked before switching.
* `(installed)` / `(not installed: falls back to monospace; the panel's glyph icons need a Nerd
  Font)`: the font check loads cosmic-text's font database (blocking is fine in the CLI).
* `(/usr/bin/qalc)` / `(not found: the built-in calculator answers)`; `(exists)` / `(missing)`
  for the wallpaper folder; `(/etc/pam.d/skarn-lock)` / `(missing: locking will be refused, D7)`
  searched in `pam_config_dir`, else `/etc/pam.d` then `/usr/lib/pam.d`.
* `panel helpers:` uses the supervisor's own lookup (§3.4) and prints `NOT FOUND` when absent.
* **Conflict notes** (never an error; exit status unchanged), only when `panel = true`, one per
  matching `[general] startup` command (matched on the first word of the command, after `env
  VAR=…` prefixes):

| Command starts with | Note |
|---------------------|------|
| `qs`, `quickshell` | `startup runs "qs -c skarn": the native panel claims the notification, tray and polkit names first; a second panel and lock would run beside it (docs/PANEL.md "Moving from the Quickshell port")` |
| `waybar`, `ironbar`, `eww`, `ags`, `nwg-panel` | `another bar: both reserve space at the bottom` |
| `mako`, `dunst`, `swaync`, `fnott`, `notification-daemon` | `another notification daemon: it will find org.freedesktop.Notifications taken` |
| `hyprpolkitagent`, `polkit-gnome-authentication-agent-1`, `lxqt-policykit-agent`, `polkit-kde-authentication-agent-1` | `another polkit agent: the first to register wins` |
| `wl-paste --watch`, `cliphist`, `clipman` | `a clipboard history: the panel keeps its own` |
| `swayidle`, `hypridle` | `an idle daemon: [idle] lock_after and screen_off_after already lock and turn the screens off` |
| `swaybg`, `hyprpaper`, `swww`, `wpaperd` | `a wallpaper setter: the panel draws the wallpaper under the background layer` |

  Plus: `[lock] recovery` set with `panel = true` → note that it only concerns external
  lockers.

### 1.8 What the helpers are told

> **Contract (00):** A6: the structs live in PROTO.2 with the union of 01's and these fields (no
> `terminal`; `sandbox`, `icon_theme` added; `ignore_apps` stays in Skarn); CFG.3 builds them.

The helpers cannot read Skarn's config (they must not depend on the Skarn crate, and a second
parser would drift). Skarn sends them the relevant, already expanded and validated subset in the
handshake and on every reload. These structs are **provided by CFG to HELP's
`skarn-panel-proto`** (CFG.3 adds them as append-only lines to the proto crate, §12):

```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelHelperConfig {
    pub favourites_file: PathBuf,             // absolute
    pub terminal: String,                     // resolved ("kitty" when $TERMINAL is unset)
    pub calculator: Option<String>,           // None = built-in only
    pub currency_rates: bool,
    pub weather: Option<WeatherSettings>,     // None = off
    pub notifications: Option<NotificationSettings>, // None = do not own the name
    pub clipboard: Option<ClipboardSettings>, // None = off
    pub wallpaper_folder: PathBuf,            // absolute
    pub tray: bool,
    pub gpu: GpuSource,                       // Auto | Nvidia | Amd | None
    pub lock_on_sleep: bool,
    pub lock_on_logind_request: bool,
}
pub struct WeatherSettings { pub place: Option<String>, pub coordinates: Option<(f64, f64)>,
                             pub units: TemperatureUnits, pub refresh_minutes: u32, pub ip_location: bool }
pub struct NotificationSettings { pub history_size: u32, pub history_days: u32 }
pub struct ClipboardSettings { pub history_size: u32, pub max_item_bytes: u64,
                               pub ignore_apps: Vec<String>, pub persist: bool }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthHelperConfig {
    pub pam_service: String,
    pub pam_config_dir: Option<PathBuf>,
    pub polkit_agent: bool,
}
```

Search URLs, toast timings, formats, colours and the idle timers stay in Skarn: the helpers never
see them.

### 1.9 State and cache files (not configuration)

> **Contract (00):** A17: the layout is 01 §7.4's under `$XDG_STATE_HOME/skarn/panel/`; the helper
> persists the wallpaper choice in `prefs.json`; Skarn writes no file.

Written by the helpers (and Skarn for the wallpaper), never by the config. Directories are made
0700, files 0600. Agreed with HELP (§12):

| Path | Owner | Content |
|------|-------|---------|
| `$XDG_STATE_HOME/skarn/favourites.json` (or `favourites_file`) | panel helper | desktop ids in add order |
| `$XDG_STATE_HOME/skarn/notifications.json` | panel helper | history, id counter [AP §5] |
| `$XDG_STATE_HOME/skarn/dnd` | panel helper | `1` or absent |
| `$XDG_STATE_HOME/skarn/clipboard/` | panel helper | index and blobs |
| `$XDG_STATE_HOME/skarn/wallpaper` | Skarn | the chosen image's absolute path |
| `$XDG_STATE_HOME/skarn/weather-place.json` | panel helper | geocoded or IP place |
| `$XDG_STATE_HOME/skarn/imported-quickshell` | panel helper | the D15 marker (what was imported, when) |
| `$XDG_CACHE_HOME/skarn/{weather.json, rates.xml, art/, notifications/}` | panel helper | regenerable |
| `$XDG_CACHE_HOME/thumbnails/{normal,large}/` | panel helper | freedesktop thumbnails [HS §14] |

### 1.10 `config.example.toml`

> **Contract (00):** A5: the clipboard history's key is `Super+C`.

One new commented section per table, appended after `[lock]` (append-only, [S1 §1.3]):
`[general] panel` goes into `[general]` next to `portal` with this prose:

```toml
# Draw Skarn's own panel: a bar along the bottom of each output with the launcher, workspaces,
# open applications, system tray, notifications, volume, the control centre and the clock, plus
# the lock screen (Super+L, [idle] lock_after), the polkit password dialog, the clipboard
# history (Super+V) and the wallpaper picker. Two helper programs Skarn starts itself do the
# talking to D-Bus, PipeWire and the network (skarn-panel-helper) and check passwords
# (skarn-auth). false: none of it exists, as with a bar of your own (Quickshell, waybar).
# Switching it on while another panel runs: see docs/PANEL.md. Its settings are [panel] below,
# its colours are in [decorations].
panel = false
```

`[panel]` and each sub-table get a header block in the file's style (what it is, then each key
with its default and range), `[decorations]` gets the new keys with their Breeze Dark names in
comments, `[idle]` and `[lock]` their new keys. The `[binds]` prose gets §1.5's paragraph.
`skarn --check-config config.example.toml` must pass and list every new key; the IPC's JSON
round-trip test [S1 IPC.7] must pass.

---

## 2. Testing

### 2.1 Layers and what each proves

[S1 §1.7] stays the law: acceptance names the lowest layer that proves it, an e2e scenario when
behaviour crosses processes, a TTY item when only real hardware or the user's session shows it.

| Layer | Runs with | Proves |
|-------|-----------|--------|
| Unit | `cargo test --workspace` | config parsing and validation, `--check-config` lines, the conflict lint, the diff classifier, `ClockFormat::resolution`, the startup gate's waiters, migration parsing, the runner script (hermetic) |
| In-process seat harness | `cargo test` (`src/panel/testkit.rs`, `src/panel/tests.rs`) | input routing, popups, grabs, focus return, the lock and polkit UI against **fake helper peers** on SEQPACKET pairs, stale-generation handling, crash of a peer mid-interaction, the synthetic-input gate on the lock and the polkit dialog |
| `--ui-preview` | `cargo run -- --ui-preview <dir>` under validation | every panel surface at 1, 1.5, 2 in SDR and PQ: CPU pixel model, damage invariants, PNG goldens (D11) |
| GPU unit | `cargo test -- --ignored` | image upload of sealed memfds, blur (KIT/HELP own these) |
| Headless e2e | `make e2e` (`SKARN_E2E=1`, `SKARN_E2E_VALIDATION=1` for the exit) | the real Skarn with the real helpers on private buses and a private PipeWire, with fakes: every scenario of §2.7 |
| TTY | the user | real PAM and polkit, real PipeWire devices and profiles, NVML, KMS, real tray apps, sleep (§9.2) |

### 2.2 Test seams

> **Contract (00):** A13: `set-wall-clock` is KIT.6's (parsing, `TestCtl::set_wall_clock`) and
> KIT.7's (its effect) with `unix_ms`/`offset_ms`, `utc_offset_s`, `frozen`; TEST.1 adds
> `Session::set_wall_clock`; `panel-layout.lock.internal` is filled by CMP.14;
> `panel-stats.helpers` also carries 01's `PanelStatus`. 00 §1.7's seam table adds 01's
> URL variables and `SKARN_PANEL_QALC`.

**Skarn** (headless only, the test socket, TEST.2):

| Verb | Fields | Reply | Notes |
|------|--------|-------|-------|
| `set-wall-clock` | `epoch_ms: i64` or `offset_ms: i64` (one of them, or neither = back to the system clock), `frozen: bool = false` | `{}` | sets the panel's `WallClock` (KIT's scheduler, §12): absolute time that then runs (or stays), or the system time plus an offset. The scheduler re-arms at once. Monotonic timers (toasts, hover delays, animations) are not affected |
| `panel-layout` | `output` | `{"bar": Rect \| null, "anchors": [Anchor], "popups": [{"kind", "rect"}]}` with `Anchor = {"key", "rect", "label"?, "state": [..]}` | logical rectangles relative to the output; `key` is the component's stable key (`launcher`, `pill:3`, `divider:left`, `task:<app_id>`, `tray:<item id>`, `notifications`, `mixer`, `control-centre`, `clock`, `tooltip`, `calendar:day:2026-09-27`, `calendar:week:39`, `menu:item:<n>`, `toast:<id>`, `launcher:app:<desktop id>`, `launcher:result`, `launcher:web`, `polkit:field`, …; UI fixes the full list in its document and every component registers its anchors); `label` is the text drawn (the password field's label is its dot count, never the text); `state` ⊆ `hover`, `pressed`, `open`, `selected`, `disabled`, `stale`, `focused` |
| `panel-stats` | — | §2.2.1 | counters since start, never reset (tests take deltas) |

The verbs answer `no-panel` when `[general] panel = false`, and are never on KMS (the socket
does not exist there, `src/backend/testctl.rs:5-8`).

#### 2.2.1 `panel-stats`

> **Contract (00):** A30: `PanelStats` (`src/panel/stats.rs`) is CFG.1's, created whole in wave 1;
> KIT.7 increments `timer_wakeups`, `layouts`, `rasters`, `frames`, `last_damage`, CORE.2 the
> link's counters; TEST.2 owns only the verbs.

```json
{"enabled": true,
 "timer_wakeups": 12, "layouts": 40, "rasters": 18, "max_apply_us": 850,
 "frames": {"HEADLESS-1": 31}, "last_damage": {"HEADLESS-1": [{"x":1210,"y":674,"width":58,"height":46}]},
 "images": {"count": 7, "bytes": 1843200},
 "helpers": {
   "panel": {"state": "running", "pid": 4242, "restarts": 0, "packets_in": 310, "packets_out": 22,
             "services": {"notifications": "owned", "status-notifier-watcher": "owned", "pipewire": "ok",
                          "logind": "ok", "weather": "ok"}},
   "auth":  {"state": "running", "pid": 4243, "restarts": 0,
             "services": {"polkit-agent": "registered", "pam": "ready"}}}}
```

* `state` ∈ `disabled`, `starting`, `running`, `restarting`, `failed`, `missing`, `outdated`.
* service values: `owned`, `taken:<comm>`, `off`, `ok`, `unavailable:<reason>`,
  `registered`, `ready`.
* **Who increments what** (each an (A) one-line edit by the owning package, §12): KIT's clock
  scheduler `timer_wakeups`, the panel layout `layouts`, the painter `rasters`, the scene
  `frames`/`last_damage` (panel outputs only, filled at render), HELP's link `packets_*` and
  `max_apply_us` (time from the first packet of a turn to the applied `Done`), HELP's
  supervisor `state`, `pid`, `restarts`, `services`. The struct `PanelStats` and the verb are
  TEST.2's (`src/panel/stats.rs`, `src/backend/testctl.rs`).
* Counting is a few integer increments; it runs in every build (no feature flag), so the tests
  measure the binary that ships.

**The panel helper** (run-time environment, read once at start; HELP implements them, TEST uses
them; the names are binding):

| Variable | Effect |
|----------|--------|
| `SKARN_PANEL_OFFLINE=1` | no network request of any kind: no IP lookup, no geocoding, no rates, no `https` album art |
| `SKARN_PANEL_WEATHER_URL=<url>` | the forecast is read from this URL instead of Open-Meteo; `file://` is read from disk (e2e uses `e2e/fixtures/open-meteo.json`) |
| `SKARN_PANEL_GPU_STATS=<command>` | run through `sh -c` once a sample, printing `util,used_mib,total_mib` (the port's `QS_SKARN_GPU_STATS`, `e2e/src/quickshell.rs:59-65`) instead of NVML/sysfs |
| `SKARN_PANEL_PROC=<dir>` | `stat` and `meminfo` are read from this directory instead of `/proc` |

Everything else the helper touches is steered by a real session's environment:
`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS` (logind, polkit), `XDG_RUNTIME_DIR`
(PipeWire's `pipewire-0`), `XDG_DATA_DIRS`/`XDG_DATA_HOME` (desktop entries, icons), `HOME`,
`XDG_STATE_HOME`, `XDG_CACHE_HOME`, `PATH` (`qalc`), `TZ`, `LC_ALL`.

**skarn-auth** (compiled only with `--features test-seams`, D8):

| Variable | Effect |
|----------|--------|
| `SKARN_AUTH_POLKIT_SOCKET=<path>` | the polkit agent-helper socket instead of `/run/polkit/agent-helper.socket` |

Without the feature the variable is ignored. `skarn-auth --build-info` prints one line
`skarn-auth <version> proto=<build id> test-seams=<yes|no>`; the e2e harness refuses a binary
without seams (the lock and polkit scenarios would otherwise talk to the real socket), and
`make install` checks the installed one says `no` (§3.3).

**Nothing else is a seam.** The lock uses `[lock] pam_config_dir` (a real config key); power
actions go to the fake logind on the private system bus; web searches reach a fake `xdg-open`
first in `PATH`; the wallpaper folder and favourites file are config keys.

### 2.3 Unit tests owned by this document

| Where | What |
|-------|------|
| `src/panel/config.rs` tests | every key's default equals the table in §1.2–1.4; every range bound accepted and the next value refused with line and column; `position = "top"` refused with the "not supported yet" text; `latitude` without `longitude` refused; `search_url` without `%s`, with two, with `javascript:` refused; `ClockFormat` refuses `%Q` and `%n`; `resolution()` is `Second` for `%T`, `%H:%M:%S`, `%c` and `Minute` for `%H:%M`, `%a %d`; `ConfigPath` expands `~/`, `$XDG_STATE_HOME`, refuses `$FOO` and relative results; unknown keys refused in every sub-table |
| `src/decor/mod.rs` tests | the new defaults equal the Breeze Dark values of §1.3; `""` keeps each default; `Theme::new` takes `accent` and `negative` |
| `src/power.rs`, `src/lock.rs` tests | `[idle]` and `[lock]` new keys, ranges, `PamService` charset |
| `src/config/mod.rs` tests | `[general] panel` default false; with `panel = true` `compile_binds` contains the three panel defaults marked `(default)`; `"Super+L" = "none"` removes one; `default_binds = false` removes all; with `panel = false` none of them exists |
| `src/panel/config.rs` (`PanelConfigDiff`) | a change of each key lands in the right class of §1.6; equal configs give an empty diff |
| `src/config/lint.rs` (new) | each row of §1.7's conflict table matches its commands (`env FOO=1 qs -c skarn`, `sh -c 'waybar'` is **not** matched: only the first word after `env` assignments), and nothing matches with `panel = false` |
| `src/main.rs` check (a test in `src/config/lint.rs` calling the formatter used by `--check-config`) | the example config's output contains one line per table in §1.7's order |
| `src/portal/supervisor.rs` (`StartupGate`) | the gate with waiters {portal, panel, auth}: opens only when all three reported, or at the 2 s timer; a waiter that failed or is disabled counts as reported; commands run once; waiters added after it opened are ignored |
| `panel-helper/src/migrate.rs` | D15 rules on fixture trees: one Quickshell state dir → imported and marker written; two dirs with the file → nothing imported, logged; Skarn state present → nothing imported; malformed file → skipped, others imported |
| `e2e/tests/delivery.rs` (plain tests, no session) | the runner script with a fake `CARGO` and a fake `skarn` (§3.2): the build line names the four helper packages with the profile, and `--check-config`, `--ui-preview`, `msg` build nothing |
| `e2e/src/*` unit tests | the fakes' own logic (dbusmenu layout encoding, the agent-helper line protocol, the PipeWire config text), the private bus config with a service directory |

### 2.4 The in-process seat harness

> **Contract (00):** A12: `PanelHarness` is the whole-compositor `src/input/seat_tests.rs` harness
> with the panel on; there is no `PanelHost` trait (R4 settled). TEST.4 gives it `click_at`,
> `hover_at` and `key`; `anchors()`, `click(anchor)` and `hover(anchor, for)` are appended by CMP.1,
> which depends on KIT.13's `Panel::anchors`.

`src/panel/testkit.rs` (TEST.4), used by every area's in-process panel tests:

* **`FakeHelper`**: the far end of a `socketpair(AF_UNIX, SOCK_SEQPACKET)` speaking
  `skarn-panel-proto` as the panel helper would, driven by the test on the test thread:
  `hello()`, `ready(services)`, `snapshot(domain, objects)`, `upsert(obj)`, `remove(domain, id)`,
  `done()`, `image(id, w, h, rgba)` (a sealed memfd), `reply(req, result)`, `event(ev)`,
  `next_request() -> ToHelper` (what Skarn sent), `close()` (a crash), `send_raw(bytes, fds)`
  (malformed input: must make Skarn drop and restart the link, never panic).
* **`FakeAuth`**: the same for skarn-auth: `pam_prompt(echo_off, text)`, `pam_result(ok)`,
  `polkit_begin(request)`, `next_request()`; it asserts the password arrives only in the one
  message variant that carries it and that the variant's `Debug` output is redacted.
* **`PanelHarness`**: a `TestState` in the style of `src/ui/seat_tests.rs:1-16` (Smithay's seat,
  a pointer, a keyboard, wayland-client clients over socket pairs), hosting the panel through
  the **`PanelHost` trait** that KIT provides (§12): the panel's model, layout and input
  routing run against the harness instead of `Skarn`. It has a fake clock (monotonic and wall),
  one or two outputs with a scale, `click(anchor_key)`, `hover(anchor_key, for)`, `key(chord)`,
  `anchors()` (the same data as `panel-layout`), and records what clients receive.

What it must be able to show, for the component areas to write their tests (the tests are
theirs): an outside click closes a popup and the client under it receives no button event; Esc
closes and the keyboard focus returns to the client that had it; hovering a task for 299 ms shows
nothing and 300 ms shows the preview; a `FakeHelper` crash turns the tray `stale` and a click on
it sends nothing; a request naming a stale `gen` is answered `Gone`; with the session locked by
the native lock an IPC `key` answers `input-blocked` and the password field is unchanged; the
password buffer is zeroed after submit (checked through a test-only accessor that returns its
length and whether all bytes are zero).

If KIT cannot host the panel outside `Skarn` (no `PanelHost`), those tests move to e2e scenarios
and TEST.4 shrinks to the fake peers (used by the helpers' own crate tests); §10 R4.

### 2.5 `--ui-preview`: panel scenes and goldens

> **Contract (00):** A12: the fixture is CMP.1's `src/panel/fixtures.rs`; each component adds its
> scene to `src/panel/preview.rs`; TEST.5 is one package adding the goldens at the end.

`src/panel/preview.rs` (TEST.5), called from `ui::preview::run` (`src/ui/preview.rs:140`) with
one (A) line. It renders through KIT's panel painter with a **fixture model**
(`src/panel/preview/fixture.rs`): three apps (one focused, one urgent, one minimised), workspace
pills 1–4 with 2 active, four tray items (theme icon, pixmap, needs-attention, passive), three
notifications (plain, with actions, critical with an image), a playing and a paused player with a
checkerboard cover, stats 23/38/41/20 %, the weather fixture's first hour, the clock frozen at
2026-09-27 14:05:10 UTC.

Scenes, each on a 1280×720 logical output at scales 1, 1.5 and 2, SDR and PQ:

| Scene | Content |
|-------|---------|
| `panel-bar` | the bar alone, nothing hovered |
| `panel-bar-hover` | the pointer over the mixer button |
| `panel-tooltip` | the clock tooltip open |
| `panel-calendar` | the calendar popup, September 2026 |
| `panel-launcher` | Favourites, then All Apps with a query and a result strip |
| `panel-task-preview` | the hover preview of the focused app (a stand-in thumbnail, as S1's picker previews) with a volume row and MPRIS row |
| `panel-task-menu` | the task context menu |
| `panel-tray-menu` | a tray menu with a submenu open |
| `panel-notifications` | the history popup |
| `panel-toasts` | two toasts, the newer at 50 % of its line |
| `panel-mixer`, `panel-mixer-devices` | both tabs |
| `panel-control-centre` | the whole popup |
| `panel-power` | the power grid |
| `panel-clipboard` | the clipboard manager with text, image and file rows |
| `panel-wallpaper` | the picker with six stand-in thumbnails |
| `panel-lock` | the lock screen, one wrong attempt shown |
| `panel-polkit` | the polkit dialog with two identities |

Checks per render (S1's pattern, `src/ui/preview.rs:21-35`):

1. **Model**: on a grid over the output, rendered pixels match the CPU model (fills and images
   blended back to front; text, icon, glyph and edge points excluded), tolerance as S1.
2. **Damage**: a second idle render damages nothing; the pointer moving from one button to the
   next damages exactly those two buttons' rectangles; advancing the fixture clock by one second
   with the tooltip open damages only the tooltip's text rectangle; by one minute with no
   tooltip, only the clock's.
3. **Goldens** (SDR only; PQ is covered by the model): each render is compared with
   `tests/golden/panel/<scene>-<scale>x.png` cropped to the scene's union of anchor
   rectangles (so the flat desktop is not stored): a pixel differs when any channel differs by
   more than 2; the check fails when more than 0.2 % of pixels differ or any pixel differs by
   more than 48. `tests/golden/panel/manifest.json` records `{"font_sha256", "cosmic_text",
   "fixture_version"}`; when the running font or cosmic-text version differs, the golden checks
   are **skipped with one line** (`goldens skipped: font differs; run --bless`) and the model and
   damage checks still decide; `SKARN_PREVIEW_STRICT=1` turns the skip into a failure (the exit
   criterion runs strict on this machine).
4. `skarn --ui-preview <dir> --bless` rewrites the goldens and the manifest from this render (the
   source directory is `env!("CARGO_MANIFEST_DIR")/tests/golden/panel`, or `--golden-dir <dir>`).
   A bless is its own commit, with the PNGs looked at.

Budget: about 19 scenes × 3 scales cropped PNGs; expected under 3 MiB in the repository, checked
by TEST.5's acceptance.

**Real Vulkan validation** [S1 §1.7]: `VK_ADD_LAYER_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/share/vulkan/explicit_layer.d
LD_LIBRARY_PATH=/mnt/HDD/Projects/Bounce/.cache/validation/usr/lib SKARN_VK_VALIDATION=1
VK_KHRONOS_VALIDATION_VALIDATE_SYNC=true VK_KHRONOS_VALIDATION_ENABLE_MESSAGE_LIMIT=false cargo
run -- --ui-preview <dir>`: the log says "enabling VK_LAYER_KHRONOS_validation", no `VUID-`, no
hazard line.

### 2.6 The e2e harness for the panel

> **Contract (00):** A12: the fakes and the private PipeWire are TKIT.1's `skarn-testkit`, which
> `e2e/` uses; TEST.3 keeps the probes and fixtures.

All in `e2e/` (TEST.1, TEST.3). `SessionBuilder` gains:

| Method | Effect |
|--------|--------|
| `panel()` | `[general] panel = true`; starts a second private bus as the **system bus** with fake `login1` and `PolicyKit1` (D9); sets `TZ=UTC`, `LC_ALL=C.UTF-8`, `SKARN_PANEL_OFFLINE=1`, `SKARN_PANEL_WEATHER_URL=file://…/open-meteo.json`, `SKARN_PANEL_GPU_STATS`, `SKARN_PANEL_PROC=<fixture>`, `SKARN_PANEL_HELPER`/`SKARN_AUTH_HELPER` to the build's binaries, `SKARN_AUTH_POLKIT_SOCKET=<run>/polkit-agent-helper.socket`; writes `[lock] pam_config_dir` to a session PAM dir whose `skarn-lock` is the `pam_exec` stack of `e2e/src/quickshell.rs:152-177` (the same `TEST_PASSWORD`); `[panel.wallpaper] folder` to a session fixture folder; private `XDG_DATA_DIRS` with fixture desktop entries and an icon theme; a private bin directory first in `PATH` with a fake `xdg-open` that appends its argument to `<logs>/opened-urls`; waits after Skarn's ready line until `panel-stats` shows both helpers `running` |
| `pipewire()` | a private PipeWire daemon (§2.6.3) whose socket is `$XDG_RUNTIME_DIR/pipewire-0` of the session, so the helper finds it by default |
| `bus_services_dir()` | the session bus gets a `<servicedir>` (for the activation canary, PN-39) |
| `startup(cmd)` | adds a `[general] startup` command |

`Session` gains `system_bus_address()`, `helper_pid(kind)`, `panel_layout(output)`,
`panel_stats()`, `set_wall_clock(..)`, `anchor(output, key) -> LogicalRect` (waits until it
exists), `click_anchor(output, key)`, `restart_skarn()` (SIGTERM Skarn, wait for its exit and the
helpers' — they exit when the link closes — and start it again in the **same** directories,
reusing the buses and PipeWire), and `logs_contain(text) -> Vec<String>` over every log of the
session (Skarn's, which carries the helpers' stderr; the fakes' records; `opened-urls`).

The **stale-binary guard** (`e2e/src/session.rs:214-230`, 04 TD15) extends to
`skarn-panel-helper` (sources `panel-helper/src`, `panel-proto`) and `skarn-auth` (`auth/src`,
`panel-proto`), and refuses a `skarn-auth` whose `--build-info` says `test-seams=no`.

#### 2.6.1 Fakes on the private buses (`e2e/src/services.rs`, `e2e/src/system.rs`)

Each runs its own zbus connection on a tokio runtime in a thread, records what it receives in
order, and goes away with its names when dropped (the pattern of `e2e/src/services.rs:1-50`).

| Fake | Bus | Surface | Records / test API |
|------|-----|---------|--------------------|
| `FakeLogind` | system | `org.freedesktop.login1` `/org/freedesktop/login1`: `CanSuspend`, `CanHibernate`, `CanReboot`, `CanPowerOff` (answers configurable, default `"yes"`, hibernate `"na"`), `Suspend(b)`, `Hibernate(b)`, `Reboot(b)`, `PowerOff(b)`, `Inhibit(ssss) → h` (a pipe's write end; the fake keeps the read end and notes when it closes), `GetSessionByPID(u) → o`; session object `/org/freedesktop/login1/session/c1` with `Id = "c1"`, `SetLockedHint(b)`, signals `Lock`, `Unlock`; manager signal `PrepareForSleep(b)` | `calls()`, `inhibitors()` with open/close times, `emit_prepare_for_sleep(bool)`, `emit_lock()`, `locked_hint()` |
| `FakePolkit` | system | `org.freedesktop.PolicyKit1` `/org/freedesktop/PolicyKit1/Authority`: `RegisterAuthenticationAgent((sa{sv})ss)`, `RegisterAuthenticationAgentWithOptions`, `UnregisterAuthenticationAgent`, `AuthenticationAgentResponse2(u s (sa{sv}))` | `agents()` (subject, locale, path, time); `begin(action_id, message, icon, details, cookie, identities)` calls the registered agent's `BeginAuthentication` asynchronously and returns a handle whose `outcome()` is `Ok`, `Cancelled` or `Failed(name)`; `cancel(cookie)`; `reject_registration(true)` makes the next registration fail with `org.freedesktop.PolicyKit1.Error.Failed: An authentication agent already exists for the given subject` |
| `FakeAgentHelper` | Unix socket at `<run>/polkit-agent-helper.socket` | the line protocol of [HS §6]: reads `<user>\n<cookie>\n`, writes `PAM_PROMPT_ECHO_OFF Password: \n`, reads one line, writes `SUCCESS\n` when it equals `TEST_PASSWORD` (then calls `AuthenticationAgentResponse2` on `FakePolkit`) else `FAILURE\n` | `sessions()`: user, cookie, `correct` / `wrong` — never the response text |
| `FakeSniItem` | session | an `org.kde.StatusNotifierItem` at `/StatusNotifierItem` under a well-known name `org.kde.StatusNotifierItem-<pid>-<n>`, registered with the watcher; properties `Id`, `Title`, `Status`, `IconName` or `IconPixmap` (a 22×22 solid colour, ARGB32 network order), `ToolTip`, `ItemIsMenu`, `Menu = /MenuBar`; methods `Activate`, `SecondaryActivate`, `ContextMenu`, `Scroll`, `ProvideXdgActivationToken`; `com.canonical.dbusmenu` at `/MenuBar` with a fixed tree (`Open`, separator, `More` → {`Check` (checkmark, on), `Radio A`/`Radio B`}, `_Quit` with a mnemonic), `GetLayout`, `AboutToShow`, `Event`, `GetGroupProperties`; **re-registers when the watcher's owner changes** (`NameOwnerChanged` on `org.kde.StatusNotifierWatcher`), as real items do [HS §1.3] | `calls()` (`ProvideXdgActivationToken <token>`, `Activate <x> <y>`, `Event <id> clicked`), `set_status(..)`, `set_icon(..)`, `unregister()` |
| `FakeMpris` (extends `FakeService::mpris`) | session | adds `Metadata` (`mpris:trackid`, `mpris:length`, `xesam:title`, `xesam:artist`, `mpris:artUrl` = `file://` of a fixture PNG), `Position`, `Rate`, `CanSeek`, `Shuffle`, `LoopStatus`, `DesktopEntry`, `SetPosition`, `Seek`, signal `Seeked` | `calls()`, `set_playing(bool)`, `emit_seeked(us)` |
| `notify(..)` client | session | calls `org.freedesktop.Notifications.Notify` like `notify-send`, and a signal listener | `NotifyClient::send(app, replaces_id, icon, summary, body, actions, hints, timeout) -> u32`; `signals()` in order (`ActivationToken <id> <token>`, `ActionInvoked <id> <key>`, `NotificationClosed <id> <reason>`) |

#### 2.6.2 Probes and fixtures

`e2e-probe` (`e2e/src/bin/e2e-probe.rs`) gains verbs (TEST.3):

| Verb | Does |
|------|------|
| `clip-set --mime M --data TEXT \| --file PATH [--mime M2 --data …]` | sets the clipboard through `zwlr_data_control` (offered to regular clients, [S1 §1.2]) with those types, serves them until replaced |
| `clip-get [--mime M]` | prints the current selection's content |
| `bus-owners --out FILE NAME…` | writes `NAME owner_pid` lines for each name on the session bus (run from `[general] startup` in PN-38) |
| `canary FILE` | writes FILE and exits (the Exec of the fake activation file in PN-39) |

Fixtures (`e2e/fixtures/`): `applications/` (six `.desktop` files: a plain app whose `Exec`
starts `e2e-solid-window --app-id fixture-app`, one with two `[Desktop Action]`s, one
`NoDisplay`, one `TryExec` of a missing program, one `Terminal=true`, one per two main
categories), `icons/hicolor/…` (`fixture-app`, `fixture-tray` as 16/22/48 px PNGs),
`wallpapers/` (generated at run time as solid 64×36 PNGs red/green/blue, plus one committed
64×36 JPEG), `proc/{stat,meminfo}` (two `stat` snapshots the fake `/proc` alternates between, so
CPU reads 25 %; `meminfo` 8 GiB of 32 used), `art/cover.png` (a 64×64 checkerboard),
`open-meteo.json` (exists).

#### 2.6.3 The private PipeWire daemon

`e2e/src/pipewire.rs`, adapted from the portal's (`portal/tests/common/pipewire.rs:1-20,79-128`):
the same daemon-without-session-manager design, its socket in the session's runtime directory,
plus `libpipewire-module-metadata` and `libpipewire-module-adapter`, and `context.objects` that
create two null sinks (`node.name = "test-sink-a"`/`"test-sink-b"`, `node.description = "Test
Sink A"`/`"B"`, `media.class = Audio/Sink`, `audio.position = [FL FR]`) and one virtual source
(`Audio/Source/Virtual`, `test-mic`), and a `default` metadata object with
`default.audio.sink = {"name":"test-sink-a"}`. `TestStream::play(pw, app_name, pid, sink)` is a
pipewire-rs client on its own thread playing silence with `application.name`,
`application.process.id` and `target.object`, linked to the sink with the link factory (no
WirePlumber, as the portal's consumer links itself). Device profiles and routes need a real
`Device` and are not faked: HELP unit-tests their pod builders on captured pods, the TTY checks
them (§9.2 P8). Skipped (`SKIP: pipewire`) when the `pipewire` binary is missing (`/usr/bin/pipewire`
exists here).

#### 2.6.4 Rules

* **Never the real system bus**: panel sessions get the private one (D9); others keep the
  address that leads nowhere. PN-50 checks `/proc/<helper pid>/environ` holds the private
  address.
* **Never a real password**: the lock uses the session PAM dir; polkit uses `FakeAgentHelper`.
* **Never the user's files or session** [S1 §1.7]: the port is exported, not the live directory;
  helpers see only the session's XDG directories; `HOME` is private.
* **Waiting**: on state (`panel-layout`, `panel-stats`, IPC events, fake records), never sleeps;
  time-window assertions (§2.8) use generous bounds and the monotonic clock of the test.
* **Validation**: `SKARN_E2E_VALIDATION=1` covers panel sessions like every other.

### 2.7 The scenario catalogue

> **Contract (00):** A14: owners are TEST.6, TEST.7, TEST.8 (00 §1.7); PN-51…PN-55 are added;
> PN-23 opens the manager with `Super+C`; PN-36/PN-37 follow A11; PN-40 asserts zone option A
> (A22). A3, A4, A13 renames: "clock" is `set_wall_clock(unix_ms = …)`; PN-1 blends over
> `panel_desktop` (not `desktop_background`); PN-10 sets `calculator = "builtin"` (`""` is refused
> by A3's enum). A29: PN-19's `TestStream` runs in a child process of the fixture window's pid (or
> sets `application.process.id` to it), so the pid path is the one matched.

`e2e/tests/panel.rs` (A per scenario). Every scenario begins with `gate()?` and
`SessionBuilder::new().panel()`; "clock" means `set_wall_clock(epoch of 2026-09-27T14:05:10Z)`
unless stated. Owners: **TEST.6** (cross-cutting) and **TEST.7** (component scenarios owed to the
component packages, [S1 A32]'s pattern).

**Rendering and configuration** (TEST.6)

| Id | Scenario | Expected |
|----|----------|----------|
| PN-1 | 1280×720 at scale 1; a maximised solid red window | the bottom 46 rows: every pixel outside the anchors' rects equals `panel_background` blended over `desktop_background` (computed by the test from `config-get`, tolerance 3), the first row the `panel_border` blend; `bar.rect = {0,674,1280,46}`; the window's bottom edge is at y = 674; the clock anchor's label is `14:05` and ≥ 2 % of its pixels are near `panel_text` |
| PN-2 | 1920×1080 at scale 1.5 | the bar is 69 physical rows (1011…1079), no row of another colour between it and the screen edge; the clock label `14:05`; the maximised window ends at physical row 1011 |
| PN-3 | `panel()` then the config rewritten with `panel = false` (no helpers from the start in a second session) | no bar pixels; `panel-layout` answers `no-panel`; no `skarn-panel-helper`/`skarn-auth` in the process tree; no owner of `org.freedesktop.Notifications`; the maximised window fills the output |
| PN-4 | live toggle true → false → true by rewriting the file | the helpers exit within 3 s of false (pids gone, names released); the strip goes and comes back; the maximised window resizes both times; the second start's helpers are new pids |
| PN-5 | a fullscreen window | no bar pixels on that output; `panel-stats.frames` of that output does not grow while the clock ticks a minute (set 14:05:58) |
| PN-6 | two outputs; then `outputs = ["HEADLESS-2"]` | a bar on each; then only on HEADLESS-2, and HEADLESS-1's work area is the full output |
| PN-48 | `skarn --check-config` on `config.example.toml` and on a config with `panel = true`, `startup = ["qs -c skarn", "mako"]` | exit 0; the lines of §1.7 in order; two `note:` lines |
| PN-49 | `height = 60` saved while running; then `height = 20` | the strip is 60 rows and the maximised window follows; the invalid value is logged with its line and the strip stays 60 |

**Performance** (TEST.6; §2.8)

| Id | Scenario | Expected |
|----|----------|----------|
| PN-43 | idle: clock 14:05:10 running, no pointer on the bar, no popup; `wait_idle`; measure 5 s | `frames` delta 0, `timer_wakeups` delta 0, helper `packets_in` and `packets_out` delta 0, the helpers' `utime+stime` (from `/proc/<pid>/stat`) delta ≤ 2 ticks each |
| PN-44 | clock 14:05:58 running | exactly 1 frame on the output within 4 s, at the minute; its `last_damage` ⊆ the clock anchor's rect; the label becomes `14:06` |
| PN-45 | the clock tooltip open (hover the clock 600 ms) for 5 s | `timer_wakeups` and `frames` deltas each 5 ± 1; `last_damage` ⊆ the tooltip rect; the tooltip label advances one second per wakeup |
| PN-46 | the control centre open 5 s, then closed 5 s | stats packets arrive at 1 Hz (4…6) while open; none from 1.5 s after it closed |
| PN-47 | 500 notifications sent back to back | Skarn renders at most one frame per refresh interval plus 2 over the burst; `max_apply_us` < 4000; the history holds `history_size` (200) newest; the bell's count label is `200` |

**Helpers: crash, restart, failure** (TEST.6)

| Id | Scenario | Expected |
|----|----------|----------|
| PN-33 | a `FakeSniItem` and one notification in the history; `kill -9` the panel helper | within 100 ms the bar is still drawn (the strip outside the tray area unchanged); the tray anchor is `stale`; within 3 s: state `running` with a new pid, `restarts = 1`, `org.freedesktop.Notifications` owned by the new pid, the tray item back (re-registered), the history still holds the notification (from disk), a new `Notify` returns an id greater than the old one |
| PN-34 | `SKARN_PANEL_HELPER` = a script that exits 2 | state `outdated`, no restart within 5 s, the bar shows its "Panel services outdated: rebuild" state, one log line naming both build ids |
| PN-34b | a script that records its start time and exits 1 | restarted after ~1 s, then ~2 s (the S1 `RestartPolicy`, `src/portal/supervisor.rs:219-268`); the give-up after five restarts is `RestartPolicy`'s unit tests, not waited for here |
| PN-35 | locked with the native lock (Super+L); `kill -9` skarn-auth | the session stays locked (IPC `session.locked`); the field shows the "restarting" state; after the restart the test password unlocks |
| PN-36 | `SKARN_AUTH_HELPER=/nonexistent` | auth state `missing`; `Super+L` does **not** lock (D7), a notification "Locking is unavailable" appears in the history; `lock_after = 2` does not lock after 4 s |
| PN-37 | `pam_config_dir` without a `skarn-lock` file | auth `pam: unavailable:service-missing`; locking refused as PN-36 |

**Names, startup gate, coexistence** (TEST.6 with DEL.2)

| Id | Scenario | Expected |
|----|----------|----------|
| PN-38 | `startup("e2e-probe bus-owners --out <f> org.freedesktop.Notifications org.kde.StatusNotifierWatcher")` | the file names the panel helper's pid for both; `FakePolkit.agents()` holds one registration whose time precedes the probe's start |
| PN-39 | `bus_services_dir()` with `org.freedesktop.Notifications.service` whose `Exec` is `e2e-probe canary <f>`; `startup` sends a `Notify` at once | the canary file never appears (checked 2 s after the notification arrived in the history); the notification is in the history |
| PN-40 | `quickshell()` (the port, exported) started by the harness after the helpers are `running` | the helper owns both names; the port logs no QML error beyond S1's allowlist (`e2e/src/quickshell.rs:36-52`) plus "already owned"/"already exists" lines; a maximised window's bottom edge is above both the native bar and the port's bar; the native bar's top 12 rows show `panel_background` (with KIT's zone option A the port's bar is drawn over the rest, with option B beside it; the scenario asserts the variant KIT chose, §10 R5) |
| PN-41 | `quickshell()` with `panel = false` | S1 behaviour: the port owns `org.freedesktop.Notifications`; no helper process |
| PN-42 | PN-40, then `panel = false` saved | the helpers exit and the names are free (`GetNameOwner` fails); the port is untouched |
| PN-50 | any panel session | `/proc/<helper pid>/environ` has the private `DBUS_SYSTEM_BUS_ADDRESS` and none of `dirs::NEVER` (`e2e/src/dirs.rs:41-54`) |

**Components** (TEST.7, owed; each depends on the component it tests)

| Id | Scenario | Expected |
|----|----------|----------|
| PN-7 | hover the clock 600 ms | anchor `tooltip` with label `14:05:10` (+ elapsed seconds), above the clock, bottom edge 5 px above the bar |
| PN-8 | click the clock | anchor `calendar`; header label `Sunday 27 September 2026`; week anchors `calendar:week:36` … `calendar:week:41`; `calendar:day:2026-09-27` is `selected`; PageDown shows October; Esc closes and the clock is no longer `open` |
| PN-9 | `Super+Space`; type `fix`; Enter | the launcher popup's left edge ≥ 8 and its bottom 5 px above the bar, left-aligned with the launcher button (anchored, not centred); the `launcher:app:fixture-app.desktop` anchor exists; Enter starts the fixture window, which gets the keyboard focus (activation token) and the popup closes |
| PN-10 | `calculator = ""`; type `1 + 5`; Enter | `launcher:result` label `6`; `e2e-probe clip-get` prints `6` |
| PN-11 | type `wayland protocols`; select the web row; Enter | `opened-urls` holds `https://duckduckgo.com/?q=wayland%20protocols` |
| PN-12 | two windows `fixture-app`, one minimised, one on workspace 2 hidden | one task anchor; hover 300 ms → preview with two blocks whose thumbnails are the windows' colours; right-click → menu with the fixture's two desktop actions, `Close window`, `Close all windows`; `Close all windows` closes both |
| PN-12 (fullscreen) | a window `fixture-app` and a focused window of another app | right-click the first app's cell → `Fullscreen`: its window is fullscreen with the focus, has the whole output, and the bar's strip shows the window; the other window focused again: the bar is back, the row reads `Leave fullscreen` and the window has its size again |
| PN-12b | workspace pills | pills `pill:1` and `pill:2` between the launcher and the divider; clicking `pill:2` focuses workspace 2 (IPC event) |
| PN-13 | a `FakeSniItem` with a red pixmap | the tray anchor's centre is red; left click → `ProvideXdgActivationToken`, then `Activate` with coordinates on the output; right click → menu anchors `Open`, `More`, `Quit` (mnemonic stripped); hover `More` 200 ms → the cascading submenu with a checked `Check`; click `Open` → `Event <id> clicked`; `unregister()` → the anchor goes |
| PN-14 | `notify("fixture", "Hello", "World", actions ["default", ""], hints {desktop-entry: fixture-app})` | a `toast:<id>` anchor at the bottom right, 5 px above the bar; its icon is `fixture-app`'s; it goes between 3.5 s and 6 s later (reading time 4 s for two words); click on a second such toast → `ActivationToken` then `ActionInvoked default`, in that order |
| PN-15 | hover a toast 6 s | still shown; after leaving, gone within its remaining time + 1 s |
| PN-16 | a fullscreen window; a notification | no toast anchor; the bell's count label is `1` |
| PN-17 | a notification, then `set_wall_clock(offset_ms = 65 000)` | its history entry's age label is `1m`; offset 3 700 000 → `1h`; 90 000 000 → `1d` |
| PN-18 | right-click the bell; send a normal and a critical notification | DND on (`notifications` anchor state/label); no toast for the normal one, a toast for the critical one |
| PN-19 | `pipewire()`; `TestStream::play("fixture-audio", <fixture-app window pid>, test-sink-a)`; open the mixer | an `Output` row labelled with `Test Sink A` and a percentage; a stream row `fixture-audio` with output `Test Sink A`; dragging its slider to the middle sets the stream node's `channelVolumes` to 0.125 ± 0.01 on both channels (cubic, read back through pipewire-rs); the task's preview shows the same stream's slider |
| PN-20 | two `FakeMpris` players, `b` playing, `DesktopEntry = fixture-app` for `a` | the control centre's player tabs put `b` first and select it; its play/pause → `PlayPause` recorded on `b`; seek click at 50 % → `SetPosition(trackid, length/2)`; the task preview of `fixture-app` shows `a`'s controls |
| PN-21 | open the control centre | labels: `14:05` and `27/09/2026` in the ring, `27th September 2026`; the weather's temperature label from the fixture's `current.temperature_2m`; the dials `CPU 25%`, `RAM 25%` (8 of 32 GiB), `GPU 42%`, `VRAM 3%` (1024 of 32768 MiB, the S1 `GPU_LINE`) |
| PN-22 | power button → grid; `Sleep`; then `Shut down` once, then twice | `Sleep` locks first (IPC `session.locked`) and then `Suspend(false)` is recorded; one `Shut down` press records nothing, the second within 3 s records `PowerOff(false)`; `Log out` twice → Skarn exits with status 0 (`wait_skarn_exit`) |
| PN-23 | `clip-set` text `alpha`, then an image PNG, then `text/uri-list` of the fixture folder, then text `secret` with `x-kde-passwordManagerHint=secret`; `Super+V` | the popup's top-left is the pointer + (12, 12) (flipped when near an edge); three entries (the secret one absent); choosing `alpha` makes `clip-get` print `alpha` |
| PN-24 | open the wallpaper picker; choose the green image; `restart_skarn()` | the centre pixel of the output turns green after `transition_ms`; after the restart it is green without any action |
| PN-25 | `Super+L`; type `wrong-S2-sentinel`, Enter; then `TEST_PASSWORD`, Enter | locked: a readback shows no window pixels; after the wrong one still locked, the error anchor label `Wrong password`; after the right one unlocked, focus back on the window |
| PN-26 | `lock_after = 2`, `screen_off_after = 4` | locked after ≥ 1.5 s, outputs off after ≥ 3.5 s; a key wakes them and the session stays locked (the S1 QS-9 shape, `e2e/tests/port.rs:845-880`) |
| PN-27 | `lock_after = 2` and an IPC `inhibit-idle` | not locked after 4 s; released → locked 2 s later |
| PN-28 | `FakeLogind.emit_prepare_for_sleep(true)` | locked, and the sleep inhibitor's pipe closed **after** the IPC `session` event reporting the lock; `emit_prepare_for_sleep(false)` → a new inhibitor is taken; `SetLockedHint(true)` recorded |
| PN-29 | `FakePolkit.begin("org.test.action", "Test wants to act", …, identities [unix-user <uid>])` | the polkit dialog on the focused output with the message label; typing `TEST_PASSWORD` + Enter → `FakeAgentHelper` session `correct`, the outcome `Ok`, the dialog gone; a second request with a wrong password → `FAILURE`, the dialog stays with `Authentication failed, try again`; Esc → outcome `Cancelled` |
| PN-30 | a polkit request while the native lock holds | no dialog while locked; it appears after unlock |
| PN-31 | `FakePolkit.reject_registration(true)` before the session starts | auth `polkit-agent: taken`; a `begin` gets no dialog; the control centre shows "Handled by another program" for polkit |
| PN-32 | after PN-25 and PN-29 in one session | `logs_contain(TEST_PASSWORD)` and `logs_contain("wrong-S2-sentinel")` are empty across Skarn's log, the fakes' records, `panel-layout` labels and `opened-urls` |

### 2.8 Performance checks

What §4.1's budgets become in tests, with bounds loose enough for a loaded machine under the
validation layer:

| Budget | Test |
|--------|------|
| Idle panel does no work | PN-43 (0 frames, 0 wakeups, 0 packets over 5 s) |
| The clock ticks at most once a second, and only as often as what is shown changes | PN-44, PN-45, and the damage checks of §2.5 |
| One repaint per turn under floods | PN-47; HELP's in-process flood test (100 000 upserts → one repaint) |
| Nothing sampled nobody sees | PN-46 |
| Helper idle CPU | PN-43's `/proc/<pid>/stat` check |
| Startup | the helper's `Ready` arrives ≤ 500 ms after spawn (logged at debug with the time; PN-38 asserts < 2 s, the gate's cap) |

### 2.9 Security tests

PN-32 (no secret in any log or label), PN-35/36/37 (fail closed; no lockout), PN-50 (private
system bus), FakeAuth's redaction check (§2.4), the `test-seams=no` check of `make install`
(§3.3), and the config tests refusing an unsafe `pam_config_dir` (group-writable directory, a
service file owned by another user) and `search_url` schemes other than http(s).

---

## 3. Build and delivery

### 3.1 Crates

> **Contract (00):** A6: the build id is 01's 16-byte `BUILD_ID`. A25: `rust-version = "1.87"`,
> edition 2024, and `testkit/` is a fourth crate.

The workspace (`Cargo.toml` `[workspace] members`) gains the three crates HELP creates:
`panel-proto` (`skarn-panel-proto`), `panel-helper` (`skarn-panel-helper`, binary of the same
name), `auth` (`skarn-auth`, binary of the same name, feature `test-seams`). Edition 2024 and
`rust-version = "1.87"` like the portal; formatting per [S1 §1.8].

**The build id** (HELP owns the crate; the requirement is DEL's): `skarn-panel-proto`'s build
script computes `PROTO_BUILD_ID: [u8; 20]`, the first 20 bytes of the SHA-256 over the crate's
`src/**` files (sorted by path) and its version, and exports it as a `const`. Skarn and both
helpers compile it in; `Hello` compares it exactly [AP §7]. A change to the protocol therefore
rebuilds all three, and an out-of-date helper found in `/usr/lib/skarn` exits 2 ("outdated").
No git or clock input: two builds of the same tree agree.

### 3.2 `cargo run` builds the helpers

`tools/cargo-runner.sh:25-26` becomes:

```sh
"${CARGO:-cargo}" build $profile_args --manifest-path "$manifest" \
    -p xdg-desktop-portal-skarn -p skarn-file-chooser -p skarn-panel-helper -p skarn-auth || exit
```

and its header comment names the two new programs. The skip list (`--test-renderer |
--check-config | --ui-preview | --help | -h | msg`) is unchanged: `--check-config` reports a
missing helper instead of building it. `skarn-auth` is built **without** `test-seams` here (D8).
`.cargo/config.toml`'s comment gets the new names.

### 3.3 Makefile

> **Contract (00):** A10: `data/pam/skarn-lock` is `auth required pam_unix.so` and `account
> required pam_unix.so` (U6); no `include login`.

```make
PAMDIR           ?= /etc/pam.d
build:
	SKARN_LIBEXECDIR=$(SKARN_LIBEXECDIR) CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build --release --workspace

install: build
	…existing lines…
	install -Dm755 $(RELEASE)/skarn-panel-helper $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-panel-helper
	install -Dm755 $(RELEASE)/skarn-auth         $(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-auth
	install -Dm644 data/pam/skarn-lock           $(DESTDIR)$(PAMDIR)/skarn-lock
	@$(DESTDIR)$(SKARN_LIBEXECDIR)/skarn-auth --build-info | grep -q 'test-seams=no' || \
		{ echo "make install: skarn-auth was built with test seams" >&2; exit 1; }

uninstall: …existing…, plus the two helpers and $(DESTDIR)$(PAMDIR)/skarn-lock

e2e-build:
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build -p skarn -p xdg-desktop-portal-skarn \
		-p skarn-panel-helper -p skarn-e2e
	CARGO_TARGET_DIR=$(CARGO_TARGET_DIR) $(CARGO) build -p skarn-auth --features test-seams
```

* `data/pam/skarn-lock` (new, DEL.1):

  ```
  #%PAM-1.0
  # Skarn's lock screen. pam_faillock (through login → system-auth) counts failures here as
  # for any login. [lock] pam_service / pam_config_dir in Skarn's config choose another stack.
  auth       include      login
  account    include      login
  ```

  Distribution packages may set `PAMDIR=/usr/lib/pam.d` (Linux-PAM's vendor directory).
* The binaries are never setuid and carry no capabilities; the file modes above are the whole
  story (§5).
* The header comment's "no D-Bus .service file" paragraph gains: "nor for the panel's names
  (org.freedesktop.Notifications, org.kde.StatusNotifierWatcher): the helper is started by Skarn
  over a socket pair, and an activation file would start it without one" (D12).
* `make e2e` needs nothing else: the port export stays for PN-40..42 and the S1 suite.
* Runtime dependencies documented in `README.md` and `docs/PANEL.md` (Arch names): a Nerd Font
  (`ttf-jetbrains-mono-nerd`), `pipewire` (+ WirePlumber for policy), `polkit` ≥ 126 for the
  socket-activated agent helper (older: the setuid helper, [HS §6]), `pam` ≥ 1.4
  (`pam_start_confdir`); optional `libqalculate` (`qalc`), NVIDIA's NVML (in the driver),
  `xdg-utils` (`xdg-open`). Build: nothing beyond the workspace's (zbus, tokio and pipewire are
  already locked [HS §0]).

### 3.4 Finding the helpers

The same three places as the portal (`src/portal/supervisor.rs:282-319`), in order: the
override variable (`SKARN_PANEL_HELPER`, `SKARN_AUTH_HELPER`; relative to the start directory,
never `PATH`), next to Skarn's executable (`target/<profile>/` in a dev tree, where the runner
put them), then `LIBEXECDIR` (`/usr/lib/skarn` unless the Makefile baked another,
`src/portal/supervisor.rs:111-117`). HELP generalises the lookup; DEL's `--check-config` line
uses it (§1.7).

### 3.5 D-Bus names and the startup gate

> **Contract (00):** A16: the waiters are `{Portal, PanelNames, AuthAgent}`, cleared by 01's
> `Status` messages (CORE.1, CORE.2, CORE.5); there is no `Ready` message and no DEL.2.

Startup order (`src/backend/mod.rs:302-326` today: apply config, XWayland, IPC, portal, config
watcher, gate):

1. `finish_startup` starts the portal, **then the panel helper and skarn-auth** when `[general]
   panel = true` (HELP's supervisor; spawned at once, in parallel, nothing waits).
2. `arm_startup_gate(commands)` registers the waiters: `Portal` when `[general] portal`,
   `PanelHelper` and `Auth` when `panel`.
3. **The panel helper's first actions**, before any scan or network (HELP implements; DEL's
   acceptance): read `Hello`, connect to the session bus, `RequestName("org.kde.StatusNotifierWatcher",
   DO_NOT_QUEUE)` if the tray is on, `RequestName("org.freedesktop.Notifications", DO_NOT_QUEUE)`
   if notifications are on, then send `Ready { services }` with `owned`, `taken` (owner's pid and
   `comm` through `GetConnectionUnixProcessID`) or `off` for each, and only then start the rest.
   **skarn-auth**: connect to the system bus, resolve the session (`GetSessionByPID`), register
   the agent if `polkit_agent`, probe PAM (`pam_start_confdir` + `pam_end`, no authentication),
   send `Ready { polkit_agent, pam }`.
4. `Skarn::startup_gate_ready(GateWaiter)` is called for each `Ready`, and for a helper that
   exits, fails to start or is missing; when every waiter has reported, or 2 s after startup
   (`STARTUP_GATE_TIMEOUT`, unchanged), `[general] startup` runs once.

`StartupGate` (`src/portal/supervisor.rs:520-557`) becomes `{ waiting, timer, open, pending:
BTreeSet<GateWaiter> }` with `enum GateWaiter { Portal, PanelHelper, Auth }`;
`release_startup_gate(why)` stays the one opener. A reload turning the panel on later never
touches the gate (it is open).

**The activation conflict** (D12): `/usr/share/dbus-1/services/org.kde.plasma.Notifications.service`
(`Exec=/usr/bin/plasma_waitforname org.freedesktop.Notifications`, read here) makes the bus
start a Plasma waiter when a notification is sent while nobody owns the name; the user's bus is
dbus-broker (`systemctl --user is-active dbus-broker.service` → active), which starts it as a
transient unit. With the gate, nothing the session starts can send before the helper owns the
name. What remains: a helper crash leaves the name free until the restart (≤ 1 s + backoff); a
notification sent then activates the waiter, which exits once the restarted helper owns the name
(the pending message is delivered to the new owner). Documented in `docs/PANEL.md`
"Troubleshooting"; PN-39 checks the gate with dbus-daemon, the TTY item P15 with dbus-broker.
Skarn installs no activation file (§3.3).

### 3.6 Coexistence with the Quickshell port

| Situation | What happens |
|-----------|--------------|
| `panel = false`, `qs -c skarn` in startup | S1, unchanged (D2) |
| `panel = true`, `qs -c skarn` still in startup | the helpers claim `org.freedesktop.Notifications`, `org.kde.StatusNotifierWatcher` and the polkit agent first (§3.5); the port's `NotificationServer` and `PolkitAgent` fail to register (Quickshell logs it) and its `SystemTray` becomes a second host (harmless: hosts are not singletons [AP §8]); MPRIS and PipeWire work in both. Both draw a bottom bar: the native zone is reserved first, the port's layer surface arranges per KIT's zone option (§10 R5); windows avoid both. The port's lock (`WlSessionLock`) and the native lock are both `ext-session-lock`-exclusive: whichever locks first holds, the other is refused [S1 WM.13]. The port's idle monitors and Skarn's timers both run; the first lock wins, DPMS off twice is harmless. `--check-config` notes it (§1.7) |
| `panel = true`, qs started by hand later | the same, qs loses the names |
| `panel` switched false while qs runs | the helpers release the names; qs does not pick them up until it restarts (Quickshell does not retry) — documented |
| Other bars (waybar), daemons (mako) | the same rules: whoever owns a name first keeps it; the native panel shows "Handled by another program" in that section |

### 3.7 Moving from the Quickshell port

> **Contract (00):** A5: `Super+C` and `Super+W` are defaults with the panel; only `Super+A` goes
> in the user's own `[binds]`.

`docs/PANEL.md` "Moving from the Quickshell port" (DEL.4) gives, in order:

1. **Config**: `[general] panel = true`; remove `"qs -c skarn"`, the two `wl-paste --watch
   cliphist store` watchers and any polkit agent from `startup`; keep the `gdbus wait … &&
   arch-update --tray` style lines (the helper owns the names they wait for); remove `[lock]
   recovery = "qs -c skarn"`.
2. **Binds**: the port's README binds (`qs -c skarn ipc call launcher toggle` …) map to native
   actions:

   | Port bind | Native |
   |-----------|--------|
   | `Super+Space` → launcher | default (D16) |
   | `Super+C` → clipboard | `"Super+C" = { panel-toggle = "clipboard" }` (the user's own) |
   | `Super+L` → lock | default |
   | `Super+W` → wallpaper | `"Super+W" = { panel-toggle = "wallpaper" }` |
   | `Super+A` → control centre | `"Super+A" = { panel-toggle = "control-centre" }` |
   | `Print` → screenshot | unchanged (S1, native) |

3. **Settings**: the port's `settings.json` maps to `[panel.weather] place/latitude/longitude/units`
   and `[panel.launcher] search_url`; the wallpaper folder to `[panel.wallpaper] folder =
   "/mnt/HDD/Pictures/Wallpapers"`.
4. **State** (automatic, D15): at its first start, when `$XDG_STATE_HOME/skarn/` has none of
   them, the panel helper imports from `$XDG_STATE_HOME/quickshell/by-shell/*/` — only when
   exactly one such directory holds the file: `favourites.json` (desktop ids),
   `dnd`, `wallpaper` (a path; Skarn validates it exists), `weather-place.json` (the place, so no
   IP lookup is needed). `weather.json` is not imported (it is refetched). The marker
   `imported-quickshell` lists what was taken; the import never runs twice and never writes the
   Quickshell directory. Here there is one such directory holding `dnd`, `wallpaper`,
   `weather-place.json`, `weather.json` (listing only; contents not read).
5. **Clipboard history**: not imported (cliphist's store is its own); the history starts empty.
6. **Titlebar colours**: to get the Breeze Dark titlebars, delete the explicit colour lines in
   `[decorations]` (§1.3).
7. **Going back**: `panel = false` and the old startup lines; nothing of the port was changed.

The port repository itself is not modified by S2 (it is the behavioural reference and the S1
fallback).

### 3.8 Documents

| Document | Change | Package |
|----------|--------|---------|
| `docs/PANEL.md` (new) | what the panel is, every config key (the tables of §1.2–1.5 in prose), binds and actions, the helpers and their files (§1.9), coexistence, migration, troubleshooting (names taken, helper outdated, PAM service missing, faillock, fonts, activation), privacy (IP lookup, what the clipboard stores) | DEL.4 |
| `docs/S2-TTY-CHECKLIST.md` (new) | §9.2 verbatim | DEL.4 |
| `README.md` | the panel in the feature list, runtime dependencies, `make install` files | DEL.4 |
| `docs/ARCHITECTURE.md` | the panel module, the two helpers, the link, the gate, the test seams | DEL.4 (with text from KIT and HELP) |
| `docs/WORKSPACES.md` | `[idle] lock_after`, `screen_off_after`, `[lock]`'s new keys, the native lock | DEL.4 |
| `docs/IPC.md` | the new actions and any panel query UI/HELP add (their name test must pass) | the owning areas; DEL.4 reviews |
| `e2e/README.md` | panel sessions, the fakes, the seams, `SKARN_PREVIEW_STRICT`, what needs PipeWire and `pam_exec` | TEST.6 |
| `config.example.toml` | §1.10 | CFG.1–CFG.2, DEL.4 review |

---

## 4. Threading and performance budgets

### 4.1 Threading (this document's code)

[S1 §1.1] holds: nothing here blocks the compositor loop.

* Config parsing on reload is synchronous as today (allowed: reading the config file); the font
  and helper checks run only in the `--check-config` CLI.
* The startup gate is timers and callbacks; `startup_gate_ready` is called from the helper
  links' non-blocking sources.
* The test-socket verbs read counters and cached layouts; `set-wall-clock` re-arms a timer.
* Migration runs in the panel helper's blocking pool before its first catalogue scan.
* The preview harness and e2e harness are separate processes or CLI modes.

### 4.2 Budgets (verified by §2.8)

| Budget | Value |
|--------|-------|
| Idle panel (no popup, nothing changing) | 0 frames, 0 timer wakeups, 0 helper packets per second; one wakeup and one frame per output per minute for `%H:%M` |
| Seconds shown (tooltip, doughnut, ages ≤ 59 s visible) | 1 wakeup per second, aligned to the second; damage limited to the changing text |
| Helper idle | no packets, ≤ 0.1 % CPU |
| Panel apply per turn | ≤ 1 ms typical, < 4 ms under a 500-notification flood |
| Startup | helper `Ready` ≤ 500 ms; the gate's cap 2 s (unchanged) |
| Test suite | a panel session starts in ≤ 3 s more than an S1 session (two buses, helpers); PipeWire only where asked |

---

## 5. Security (this document's parts)

* **Test seams**: runtime seams only in the panel helper and only for data sources (D8);
  skarn-auth's socket override exists only with `test-seams`, which `make install` refuses; the
  harness refuses the opposite.
* **Private buses**: panel sessions never see the real system bus (D9, PN-50).
* **PAM**: `pam_config_dir` must be owned by root or the user and not group- or
  world-writable, and so must the service file in it (checked by skarn-auth at each use and by
  `--check-config`); the installed default includes `login` (faillock active, §11 R7). A lock
  never unlocks because the auth helper failed (fail closed), and never starts when it cannot
  unlock (D7).
* **Secrets**: PN-32 and FakeAuth's redaction check; `panel-layout` never exposes the password
  field's text.
* **Config values reaching commands**: `search_url` is restricted to http(s) and spawned as an
  argv; `calculator` and `terminal` are commands the user chose, like `[binds] spawn`.
* **Names**: `DO_NOT_QUEUE`, never `REPLACE_EXISTING` (D13); no activation files (D12).
* **Installed files**: helpers 0755 in `LIBEXECDIR`, not setuid, no capabilities; state
  directories 0700, files 0600 (§1.9).
* **Migration**: reads only the Quickshell state files named in §3.7, never writes there;
  the imported wallpaper path is checked to be a regular file before use.

---

## 6. Error cases

| Case | Behaviour | Where tested |
|------|-----------|--------------|
| Unknown key, bad range, bad strftime, bad URL, one of latitude/longitude | the file fails with line and column; the running config stays | §2.3 |
| `position` not `"bottom"` | error "not supported yet" | §2.3 |
| Font not installed | fallback to monospace, one log line, `--check-config` note | §2.3, P16 |
| Wallpaper folder missing | "<folder> does not exist" in the picker; the current wallpaper stays | PN-24 variant, P13 |
| Helper binary missing | state `missing`, one log line, the panel draws with its "unavailable" states; no restart loop | PN-36 |
| Helper outdated (exit 2) | state `outdated`, both build ids logged, no restart | PN-34 |
| Helper crash | restart per `RestartPolicy`; replica stale meanwhile | PN-33, PN-35 |
| Name taken | per-service `taken:<comm>`, "Handled by another program" | PN-31, PN-40 |
| PAM service missing or unsafe `pam_config_dir` | auth `pam: unavailable:…`; locking refused (D7) | PN-37 |
| Polkit agent already registered | `polkit-agent: taken` | PN-31 |
| `panel` switched off while locked | deferred to unlock | §1.6, in-process test (TEST.4 harness, UI owns) |
| Two Quickshell state dirs | no import, one log line | §2.3 |
| `pipewire`/`pam_exec`/`dbus-daemon` missing in tests | `SKIP: <tool>`; `SKARN_E2E_STRICT=1` fails | harness |
| Font or cosmic-text changed since the goldens | golden checks skipped with one line; strict mode fails | §2.5 |

---

## 7. Work packages

> **Contract (00):** 00 §2 is the plan (§2.5 lists each change; DEL.2 and DEL.4 are dissolved,
> TEST.8 is new).

Rules as [S1 §2.0] (DAG, the parallel rule, (A) = append-only edits, `[H]` = hot file).
Dependencies on sibling areas are written as interface tags (§12); the lead replaces them with
package ids.

### 7.1 CFG — configuration

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| S2.CFG.1 | `[general] panel`; `[panel]` and sub-tables (`src/panel/config.rs`); `ConfigPath` (the `PathEnv` extension); `[decorations]` new keys and the Breeze Dark defaults; `Theme::accent`/`danger` mapping; the panel default binds; `--check-config` lines for these tables; `config.example.toml` sections; `Serialize` derives | `src/panel/config.rs` (new), `src/panel/mod.rs` (A: `pub mod config;` — creates the file if KIT has not yet), `src/config/mod.rs` [H] (field, `default_binds`), `src/decor/mod.rs` [H], `src/ui/kit/mod.rs` (A: two lines), `src/screenshot/config.rs` (A), `src/main.rs` (A), `config.example.toml` (A) | — | §2.3 rows for config, decorations and binds; `skarn --check-config config.example.toml` passes and prints every new key; the JSON round trip of the example passes; `cargo run -- --ui-preview` still passes under validation (the dialogs' accent changed, their models follow the config) |
| S2.CFG.2 | `[idle] lock_after`, `screen_off_after`; `[lock] pam_service`, `pam_config_dir` (with the ownership check as a pure function `pam_dir_safe(meta…)`), `lock_on_sleep`, `lock_on_logind_request`; their `--check-config` text and example sections | `src/power.rs` [H], `src/lock.rs` [H], `config.example.toml` (A), `src/main.rs` (A) | S2.CFG.1 (files) | §2.3 rows for `[idle]`/`[lock]`; the unsafe-directory cases |
| S2.CFG.3 | Reload: `apply_panel_config`, `PanelConfigDiff`, the hook `on_panel_config_changed`; `PanelHelperConfig`/`AuthHelperConfig` (§1.8) in the proto crate and `PanelConfig::helper_config()`/`auth_config()` building them | `src/panel/config.rs`, `src/config/mod.rs` [H] (one call in `try_reload_config`), `src/hooks.rs` (A), `panel-proto/src/config.rs` (new, (A) `mod` line in the crate) | S2.CFG.2, [HELP-proto] | diff unit tests; `helper_config()` of the example equals a hand-written value; postcard round trip of both structs |
| S2.CFG.4 | The conflict lint and the helper/PAM/font/`qalc`/folder annotations of `--check-config` | `src/config/lint.rs` (new), `src/main.rs` (A) | S2.CFG.3, [HELP-supervisor] (the lookup function) | §2.3 lint rows; PN-48 |

### 7.2 TEST — testing

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| S2.TEST.1 | e2e infrastructure: a second private bus (system), `servicedir` option, `SessionBuilder::{panel, pipewire, bus_services_dir, startup}`, `TZ`/`LC_ALL`, the private bin dir with the fake `xdg-open`, `Session::{restart_skarn, helper_pid, logs_contain, system_bus_address}`, the stale-binary guard for the helpers and the `test-seams` check, `e2e/src/pipewire.rs` | `e2e/src/{bus,dirs,session,lib}.rs` [H], `e2e/src/pipewire.rs` (new), `e2e/Cargo.toml` (A: pipewire, zbus already) | [HELP-skeleton] (binaries exist), S2.DEL.1 | harness unit tests; a `panel()` session starts and both helpers reach `running` (the smoke scenario PN-0: start, `panel-stats`, stop, no stray processes by `XDG_RUNTIME_DIR`) |
| S2.TEST.2 | Test-socket verbs `set-wall-clock`, `panel-layout`, `panel-stats`; `PanelStats` and its counters' definitions; the e2e client methods | `src/backend/testctl.rs` [H], `src/panel/stats.rs` (new), `e2e/src/testctl.rs` [H] | [KIT-scene], [KIT-clock], [KIT-anchors] | testctl unit tests (verb parsing, `no-panel`); e2e: `set-wall-clock` moves the clock label; counters move as documented |
| S2.TEST.3 | The fakes (§2.6.1), `e2e-probe` verbs (§2.6.2), fixtures | `e2e/src/{services,system}.rs` [H], `e2e/src/bin/e2e-probe.rs` [H], `e2e/fixtures/**` | S2.TEST.1 | each fake's unit tests (in-process client ↔ fake on a private bus); `FakeAgentHelper` matches polkit 127's line protocol as read in `polkitagentsession.c` [HS §6] |
| S2.TEST.4 | `src/panel/testkit.rs`: `FakeHelper`, `FakeAuth`, `PanelHarness` over `PanelHost` | `src/panel/testkit.rs` (new), `src/panel/mod.rs` (A) | [HELP-proto], [KIT-host] | self-tests: a snapshot/done round trip reaches the harness's model; a malformed packet closes the link without a panic; the fake clock drives a hover delay |
| S2.TEST.5 | `--ui-preview` panel scenes, the fixture model, goldens, `--bless`, `SKARN_PREVIEW_STRICT` | `src/panel/preview.rs`, `src/panel/preview/fixture.rs` (new), `src/ui/preview.rs` (A: one call), `src/main.rs` (A: `--bless`, `--golden-dir` parsing), `tests/golden/panel/**` (new) | [KIT-painter], [UI-bar] first; each scene lands with its component (the package is split per wave: .5a bar scenes, .5b popups, .5c overlays) | under validation: model, damage and goldens pass at 1, 1.5, 2 in SDR and PQ, strict; goldens < 3 MiB |
| S2.TEST.6 | Cross-cutting scenarios PN-1…6, 33…50 (not 39's gate part, which is DEL.2's), `e2e/README.md` | `e2e/tests/panel.rs` (A), `e2e/README.md` | S2.TEST.1–3, [KIT-scene], [HELP-supervisor], [UI-bar] | the scenarios pass with `SKARN_E2E_VALIDATION=1` |
| S2.TEST.7 | Component scenarios PN-7…32 (owed) | `e2e/tests/panel.rs` (A) | S2.TEST.6 and each component (§12) | the scenarios pass, or each failure has a fix package in the owning area |

### 7.3 DEL — delivery

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| S2.DEL.1 | Workspace members, the runner, the Makefile (build, install, uninstall, `e2e-build`, `PAMDIR`, the `test-seams=no` check), `data/pam/skarn-lock`, the `.cargo/config.toml` comment, the runner test | `Cargo.toml` (A), `tools/cargo-runner.sh`, `Makefile`, `data/pam/skarn-lock` (new), `.cargo/config.toml`, `e2e/tests/delivery.rs` (new) | [HELP-skeleton] (the crates exist) | the runner test (§2.3); `make install DESTDIR=$(mktemp -d)` lists the helpers 0755 and the PAM file 0644 and passes the seams check; `make uninstall` with the same `DESTDIR` leaves nothing |
| S2.DEL.2 | The startup gate's waiters; `startup_gate_ready`; the helpers' `Ready` handling in the supervisor's callbacks (calls only); PN-38, PN-39 | `src/portal/supervisor.rs` [H], `src/backend/mod.rs` (A: waiters when arming), `e2e/tests/panel.rs` (A) | S2.TEST.1, S2.TEST.3, [HELP-supervisor], [HELP-ready] | gate unit tests (§2.3); PN-38, PN-39 |
| S2.DEL.3 | Migration import (D15) in the panel helper | `panel-helper/src/migrate.rs` (new), `panel-helper/src/main.rs` (A: one call before the catalogue scan) | [HELP-skeleton], S2.CFG.3 | §2.3 migration rows; an e2e check in PN-24's session with a fake Quickshell state dir: the favourite and the wallpaper are there at first start, the marker is written |
| S2.DEL.4 | Documents (§3.8), `docs/S2-TTY-CHECKLIST.md` | as §3.8 | every other S2 package (reviews their text) | review; every S2 config key appears in `docs/PANEL.md` and `config.example.toml`; `skarn --check-config config.example.toml` passes |

### 7.4 Lanes and hot files

| Lane | Packages |
|------|----------|
| `s2-config` | CFG.1 → CFG.2 → CFG.3 → CFG.4 |
| `s2-harness` | TEST.1 → TEST.3 → TEST.6 |
| `s2-testctl` | TEST.2 |
| `s2-testkit` | TEST.4 |
| `s2-preview` | TEST.5a → TEST.5b → TEST.5c |
| `s2-scenarios` | TEST.7 |
| `s2-delivery` | DEL.1 → DEL.2 → DEL.3 |
| `s2-docs` | DEL.4 |

| File | This document's packages (merge order) | Kind |
|------|----------------------------------------|------|
| `Cargo.toml`, `Cargo.lock` | DEL.1 | (A) |
| `config.example.toml` | CFG.1, CFG.2 (A); DEL.4 (review) | (A) |
| `src/main.rs` | CFG.1, CFG.2, CFG.4, TEST.5 | (A) |
| `src/config/mod.rs` | CFG.1, CFG.3 | serialize |
| `src/decor/mod.rs` | CFG.1 | serialize (with KIT's edits there: KIT first) |
| `src/ui/kit/mod.rs` | CFG.1 | (A) |
| `src/power.rs`, `src/lock.rs` | CFG.2 | serialize (UI's lock work there merges after) |
| `src/hooks.rs` | CFG.3 | (A) |
| `src/portal/supervisor.rs` | DEL.2 (after HELP's supervisor generalisation) | serialize |
| `src/backend/testctl.rs` | TEST.2 | serialize |
| `src/ui/preview.rs` | TEST.5 | (A) |
| `e2e/src/{session,bus,dirs}.rs` | TEST.1 | serialize |
| `e2e/src/{services,testctl}.rs`, `e2e/src/bin/e2e-probe.rs` | TEST.3, TEST.2 | serialize |
| `e2e/tests/panel.rs` | TEST.6 (creates), DEL.2, TEST.7 | (A) |
| `tools/cargo-runner.sh`, `Makefile` | DEL.1 | serialize |
| `README.md`, `docs/*.md` | DEL.4 only | — |

---

## 8. The S2 wave plan skeleton

> **Contract (00):** 00 §2.4's waves replace this skeleton.

Across all areas (the lead fills in the sibling ids). Principle: **kit primitives and the helper
transport first**, so every component lands on a working scene, link and harness; components
after; the lock and polkit (security-critical) with their tests in the same wave; documents and
the exit last.

| Wave | KIT | HELP | UI | CFG / TEST / DEL |
|------|-----|------|----|------------------|
| 1 | `build.rs` includes `rounded.glsl` [KR K.0]; kit generalisation (font family, translucency, measurement) [K.5] | `skarn-panel-proto` (framing, messages, build id, golden bytes) | — | CFG.1 |
| 2 | panel module, scene slot, reserved zone, `PanelHost` [K.1–K.3]; wall-clock scheduler with injection [K.13] | helper supervisor (generalised from the portal's), the two binaries' skeletons: `Hello`, `Ready` with name claims, exit codes | — | CFG.2; TEST.4 (fake peers) |
| 3 | input routing and popup grab [K.4]; anchors for `panel-layout` | link in Skarn (non-blocking source, replica, stale marking) | the bar: launcher button, pills, divider, tasks (icons), tray (icons), buttons, clock | DEL.1; CFG.3; TEST.1; TEST.2 |
| 4 | images, shapes, SVG, paragraphs [K.6–K.9]; widgets [K.10] | notifications, tray + dbusmenu, desktop catalogue, MPRIS, PipeWire, stats, weather | calendar, tooltips, tray menus, notification history and toasts, mixer, task previews and menus, launcher | CFG.4; DEL.2; TEST.3; TEST.5a |
| 5 | animation clock [K.12]; blur of covers [K.15]; wallpaper band [K.17]; overlay-hosted modals [K.20] | skarn-auth: PAM, polkit agent; logind (power, sleep inhibitor); clipboard store; wallpaper scan and thumbnails | control centre, power grid, native lock [K.21], polkit dialog, clipboard manager, wallpaper picker | DEL.3; TEST.6; TEST.5b |
| 6 | fixes | fixes | fixes | TEST.7; TEST.5c; DEL.4 |
| 7 | — | — | — | the exit run (§9.1) and the user's TTY checklist (§9.2) |

Critical path: proto → supervisor + skeletons → link → bar → TEST.6 → TEST.7 → exit, with the
kit's scene work in parallel from wave 1. The harness (TEST.1–3) lands before the first
components need scenarios.

---

## 9. S2 exit criteria

> **Contract (00):** 00 §3 replaces this section (its TTY checklist adds P16, P25–P27 and follows
> U6 and L2).

### 9.1 Automated

S2 is done when all of the following hold on the integration branch `panel`:

1. Every S2 package of every area is merged with its acceptance.
2. `cargo test --workspace` and `cargo clippy --workspace --all-targets --all-features` are
   clean; `cargo test --workspace -- --ignored` passes on this machine.
3. Under the validation layer [S1 §1.7]: `skarn --test-renderer` and `skarn --ui-preview <dir>`
   pass with no `VUID-` and no hazard line, with `SKARN_PREVIEW_STRICT=1` (goldens checked, not
   skipped).
4. `skarn --check-config config.example.toml` passes and lists every S2 key; with `panel = true`
   it prints the helper paths as found.
5. `SKARN_E2E_VALIDATION=1 make e2e` passes: every S1 scenario and every PN scenario; skips only
   for tools not installed here, none of them for a PN scenario (`pipewire`, `pam_exec.so`,
   `dbus-daemon`, `qalc` are installed: checked with `ls`/`which` above).
6. `make install DESTDIR=<tmp>` passes the seams check and installs both helpers and the PAM
   file; the runner test (§2.3) proves that `cargo run [--release]` builds both helpers with the
   run's profile, and `make e2e` (which starts the real helpers from the build directory) passes.
7. The documents of §3.8 exist and agree with the code.

### 9.2 The TTY checklist (the user, on the real machine)

Run from a TTY with `[general] panel = true`, the config of §3.7 applied, the port **not** in
`startup`. DP-1 is 3840×2160 at scale 1.5 with `hdr = "on"` (S1's setup). DEL.4 copies this
table into `docs/S2-TTY-CHECKLIST.md`.

| # | Check | How | Expected |
|---|-------|-----|----------|
| P1 | The bar | start Skarn | one bar along the bottom of DP-1, 69 physical px, crisp text in JetBrains Mono Nerd Font, Breeze Dark colours; order: launcher, pills, divider, apps … tray, divider, bell, volume, control centre, clock at the far right; maximised windows stop above it |
| P2 | Fullscreen | mpv fullscreen; `RUST_LOG=skarn=debug` | the bar is hidden; zero-copy for the video as in S1 T1; no toast over it |
| P3 | Idle cost | the desktop idle at 240 Hz for a minute; `top -p $(pgrep -d, -x skarn),$(pgrep -d, skarn-panel)` | Skarn and the helpers near 0 % CPU; the clock changes at the minute |
| P4 | Launcher | `Super+Space`; favourites (add Dolphin, restart Skarn); categories; `dol` Enter; `1 + 5` Enter, paste; `10 eur to sek` Enter, paste; `wayland protocols` on the web row; right-click an app | opens above its button (not centred); favourites kept; Dolphin starts focused; `6` and the SEK amount pasted; the browser searches; the menu offers Favourites and the app's desktop actions |
| P5 | Tasks | hover Firefox (playing audio), a minimised window, one on another workspace; right-click; middle click | live previews off-screen with HDR-correct colours; the volume slider and mute change Firefox's volume; MPRIS back/play/forward work; the menu shows the desktop actions and Close; middle click closes |
| P6 | Workspaces | the pills, `Super+1…9` | pills beside the launcher follow |
| P7 | Clock | hover; click; next/previous month; wheel | `HH:MM:SS` tooltip ticking; a calendar with ISO week numbers (27 Sep 2026 is in week 39), Monday first |
| P8 | Mixer | the button's wheel and middle click; the Mixer tab with Firefox and Helium playing; the Devices tab: switch a card's profile, set one to Off | master and per-app sliders move the real volumes with the app's output name; Off hides the card's devices from the Mixer tab and switching back restores them |
| P9 | Tray | apps with tray icons (`arch-update --tray`, Steam, Discord, nm-applet if installed) | left click activates (the app's window raises), right click shows the D-Bus menu with submenus and checkmarks; tooltips |
| P10 | Notifications | `notify-send hi`; one with two actions; one with a single unlabelled default action; a critical one; DND; a fullscreen game | toasts bottom right above the bar with a shrinking line, gone after the reading time, paused while hovered; actions work, the single unlabelled one by clicking anywhere; ages 1s…1m…1h in the history; DND silences all but critical; none over the game (they go to the history) |
| P11 | Control centre | open it; Spotify and Firefox playing; a GPU load | doughnut ring filling with the seconds, `HH:MM` and `dd/MM/yyyy` in the hole, `27th September 2026`; weather for your place with its SVG, high, low, humidity, hourly; the playing player first with the blurred cover, shuffle, loop, seek; CPU/RAM/GPU/VRAM dials (NVML) move |
| P12 | Power grid | the power button; Esc; Sleep; Log out twice | grid on DP-1, Esc closes; Sleep locks then suspends, and the machine wakes to the lock screen; Log out ends Skarn after the second press |
| P13 | Clipboard | copy in Helium, Dolphin (files), kitty, an X11 app, a screenshot; KeePassXC password; `Super+V`; close the source app and paste | history with text, images, files with their icons; the KeePassXC entry absent; the picker at the pointer; content survives the source closing |
| P14 | Lock | `Super+L`; one wrong then the right password; 5 min idle; 10 min idle; a key; a video for 6 min | real PAM; wrong password message; auto-lock at 5 min, screens off at 10 and back on the key still locked; no lock while the video plays. Do not mistype three times in a row: faillock (§11 R7) |
| P15 | Lock safety and sleep | while locked: `Ctrl+Alt+F2` and back; `pkill -9 skarn-auth`; `systemctl suspend` unlocked | still locked; unlock works after the auth helper restarts; the lock screen is presented before the machine sleeps and shows at wake |
| P16 | Polkit | `pkexec true`; wrong then right password; Cancel; `pkexec true` while locked | the dialog on DP-1; retry works; Cancel ends pkexec with an error; while locked it waits until unlock |
| P17 | Wallpaper | `Super+W` on `/mnt/HDD/Pictures/Wallpapers`, the keyboard to choose; restart Skarn; HDR on | 386 thumbnails appear progressively; the cross-fade; kept after the restart; colours right in HDR |
| P18 | Helper crash | `pkill -9 skarn-panel-hel` (`comm` is truncated to 15 characters, so `-x skarn-panel-helper` matches nothing) | the bar stays; tray dims and returns within about a second; history kept; a new `notify-send` works |
| P19 | Names and activation | start Skarn with `startup = ["gdbus wait --session --timeout 30 org.freedesktop.Notifications && notify-send started"]`; `pgrep plasma_waitforname` | the toast appears at login; no `plasma_waitforname` running |
| P20 | Coexistence | add `qs -c skarn` back to `startup`, restart | the native panel keeps notifications, tray and polkit; the port's bar sits as KIT's zone option says; `--check-config` notes it. Remove it again |
| P21 | Reload | change `[decorations] accent`, `[panel] height = 50`, `font_size = 14`; `panel = false`, then `true` | restyled at once; the bar resizes and windows follow; off removes the bar and stops the helpers (`pgrep skarn-panel`), on brings them back |
| P22 | Titlebars | delete the explicit `[decorations]` colour lines | Breeze Dark titlebars and dialogs with the blue accent |
| P23 | Delivery | `cargo run --release` from the tree; `sudo make install` (or a `DESTDIR` staging) | the helpers next to `target/release/skarn`; installed under `/usr/lib/skarn` (or the staging) with `/etc/pam.d/skarn-lock` |
| P24 | Multi-monitor (if available) | a second monitor | a bar per monitor; popups on the clicked monitor; toasts on the focused one |

---

## 10. Risks

| # | Risk | Mitigation |
|---|------|------------|
| R1 | Goldens depend on the font file, cosmic-text and the fixture; routine updates make them skip (non-strict) or fail (strict) | the manifest key and `--bless`; the model and damage checks carry the correctness; goldens are cropped to the widgets |
| R2 | `FakeAgentHelper` drifts from polkit's real line protocol (its wire is [unverified] in [AP §6]; [HS §6] read the sources) | the fake follows `polkitagentsession.c` as read in [HS §6]; P16 on the real polkit 127; a unit test in HELP against captured transcripts |
| R3 | The private PipeWire has no WirePlumber: no routes, no profiles, no restore; mixer scenarios cover streams and sinks only | profiles and routes by unit tests on captured pods (HELP) and P8 |
| R4 | KIT cannot host the panel outside `Skarn` (`PanelHost`), so the in-process harness is thin | move the affected checks to e2e scenarios (slower but equivalent); TEST.4 keeps the fake peers |
| R5 | The zone option (KIT: A subtracts from the work area only; B arranges layer surfaces above the panel) changes PN-40's expectations and the coexistence story | PN-40 asserts the chosen variant; §3.6 documents both until KIT decides |
| R6 | Timing-based scenarios flake under validation or load (reading time, idle timers, 1 Hz ticks) | wide bounds (§2.7), waits on state, the monotonic clock of the test, `E2E_THREADS` |
| R7 | dbus-daemon (tests) and dbus-broker (the user) differ in activation details | PN-39 proves the gate; P19 proves the user's broker |
| R8 | A same-uid process can set the panel helper's seams (`SKARN_PANEL_WEATHER_URL`) | they only replace data sources; same-uid code can already edit the config or ptrace the helper [AP §6]; skarn-auth has no runtime seams |
| R9 | faillock locks the user out after typos at the lock screen (default `include login`) | documented; `pam_config_dir` gives the port's `pam_unix`-only stack; §11 R7 |
| R10 | The Breeze Dark titlebar defaults surprise users who never set colours | release note in `docs/PANEL.md` and the README; one line per key restores the old look |
| R11 | Startup waits up to 2 s for a slow helper (the gate) | the helper claims names before any other work; ≤ 500 ms budget; the cap is unchanged from S1 |
| R12 | `pkill`/`pgrep` by name: `comm` is truncated to 15 characters (`skarn-panel-hel`) | the checklist gives the truncated form; tests use pids from `panel-stats` |
| R13 | Two Quickshell configs (the port and the Hyprland one) both have state dirs, so the import skips | logged; `docs/PANEL.md` shows the manual copy |
| R14 | e2e runtime grows (two buses, PipeWire, helpers per panel session) | PipeWire only on request; the smoke test measures start time; parallel threads |

---

## 11. Decisions the user might revisit

> **Contract (00):** Settled in 00 §0.3: R7 and R8 changed (U6, L2), R6 narrowed (A11), the rest
> accepted.

| # | Decision | Alternative |
|---|----------|-------------|
| R1 | `[general] panel` defaults to `false` (D1) | `true`, making the native panel Skarn's default desktop (breaks setups with another bar until they opt out) |
| R2 | The switch in `[general]`, the settings in `[panel]` (D1) | `[panel] enable = true` with everything in one table |
| R3 | Titlebars and dialogs move to Breeze Dark; `accent` replaces `active_border` as the dialogs' accent (D3) | keep the old titlebar defaults and only give the panel Breeze Dark |
| R4 | `font_size = 13` logical px for 10 pt (D4) | a size in points (`font_size_pt = 10`) converted with 96 dpi |
| R5 | Idle lock and screen-off timers only with `panel = true` (D5) | Skarn's own DPMS timer for everyone (`screen_off_after` applying with `panel = false` too) |
| R6 | Locking is refused when the auth helper cannot check passwords (D7) | lock anyway and rely on the VT switch / `[lock] recovery` |
| R7 | `skarn-lock` = `auth include login` (faillock) (D6) | the port's `pam_unix`-only stack (no faillock) as the shipped default |
| R8 | Default binds with the panel: `Super+Space`, `Super+L`, `Super+V` (D16) | none (only the user's `[binds]`), or also `Super+C`/`Super+W`/`Super+A` |
| R9 | History sizes: notifications 200 / 7 days, clipboard 500 | other numbers |
| R10 | IP geolocation on by default (`ip_location = true`), through ipinfo.io | off by default; a place must be configured |
| R11 | The sender's `expire_timeout` ignored (`honour_app_timeout = false`) [UX Q9] | honour it as a minimum |
| R12 | No cliphist import | a one-time import through `cliphist list/decode` |
| R13 | Automatic one-time import of the port's state (D15) | manual only |
| R14 | Goldens kept in the repository (≈ 3 MiB) | model checks only |
| R15 | `max_volume = 100` [UX Q10] | 150 as KDE |

---

## 12. Interfaces

### 12.1 Provided by this document

| Interface | To | Package |
|-----------|----|---------|
| `Config::panel: PanelConfig` and every type of §1.2; `GeneralConfig::panel`; the new `DecorationsConfig` keys; `IdleConfig::{lock_after, screen_off_after}`; `LockConfig::{pam_service, pam_config_dir, lock_on_sleep, lock_on_logind_request}`; `ClockFormat::resolution()`; `ConfigPath` | KIT, HELP, UI | CFG.1, CFG.2 |
| The panel default bind table (with UI's action names) | UI | CFG.1 |
| `Skarn::apply_panel_config`, `PanelConfigDiff`, hook `on_panel_config_changed(&PanelConfigDiff)` | KIT, HELP, UI (bodies) | CFG.3 |
| `PanelHelperConfig`, `AuthHelperConfig` in `skarn-panel-proto` (§1.8); `PanelConfig::{helper_config, auth_config}` | HELP | CFG.3 |
| `GateWaiter`, `Skarn::startup_gate_ready(GateWaiter)` | HELP (calls it on `Ready`, exit, spawn failure, missing binary) | DEL.2 |
| `PanelStats` (`src/panel/stats.rs`) with the counters of §2.2.1 | KIT, HELP (increment) | TEST.2 |
| Test-socket verbs `set-wall-clock`, `panel-layout`, `panel-stats` | the harness | TEST.2 |
| `FakeHelper`, `FakeAuth`, `PanelHarness` (`src/panel/testkit.rs`) | KIT, HELP, UI tests | TEST.4 |
| The e2e harness additions, fakes, probes, fixtures (§2.6) | every area's scenarios | TEST.1, TEST.3 |
| The fixture model and the preview scenes (§2.5) | KIT, UI (their preview checks) | TEST.5 |
| Build wiring, install layout, `PROTO_BUILD_ID` requirement, `--build-info` requirement | HELP | DEL.1 |
| The migration import | HELP (calls it) | DEL.3 |

### 12.2 Consumed

> **Contract (00):** A1 maps every tag to its package.

| Tag | Interface | From | Used by |
|-----|-----------|------|---------|
| [HELP-proto] | `skarn-panel-proto`: framing, `ToSkarn`/`ToHelper`/auth messages, `PROTO_BUILD_ID` (§3.1), a `Ready { services }` message with the service states of §2.2.1 (or an equivalent per-service status that says owned / taken with the owner's pid / off / unavailable) | HELP | CFG.3, TEST.4, DEL.2 |
| [HELP-supervisor] | the generalised helper supervisor: lookup (§3.4) as a pure function, states (`disabled`…`outdated`), restart policy, SIGTERM/SIGKILL, `PR_SET_PDEATHSIG` | HELP | CFG.4, DEL.2, TEST.6 |
| [HELP-skeleton] | the crates `panel-proto`, `panel-helper`, `auth` and their binaries; `skarn-auth --build-info`; the `test-seams` feature; the `SKARN_PANEL_*` seams (§2.2) | HELP | DEL.1, TEST.1, DEL.3 |
| [HELP-ready] | the helpers' startup order of §3.5 (names claimed before anything else, then `Ready`) | HELP | DEL.2 |
| [HELP-services:*] | notifications, tray, MPRIS, PipeWire, stats, weather, catalogue, clipboard, wallpaper scan, logind, PAM, polkit, each with the behaviour its scenario expects | HELP | TEST.7 |
| [KIT-scene] | the bar in the output's scene (in readbacks), the zone, hidden under fullscreen and lock | KIT | TEST.2, TEST.6 |
| [KIT-clock] | `WallClock` with `set(WallClockOverride::{Absolute{epoch_ms, frozen}, Offset{ms}, System})`, re-arming at once, recomputing after clock jumps and resume; the second/minute scheduling of §1.2 (00 A15: `set_override(Option<WallClockOverride>)`, the realtime `timerfd` for jumps and resume) | KIT | TEST.2, PN-7/17/43–45 |
| [KIT-anchors] | `Panel::anchors(output) -> Vec<Anchor { key: String, rect: Rectangle<i32, Logical>, label: Option<String>, state: AnchorState }>`, filled by every component with the keys of §2.2 | KIT (+ UI keys) | TEST.2 |
| [KIT-host] | `trait PanelHost` hosting panel model, layout and input outside `Skarn` | KIT | TEST.4 |
| [KIT-painter] | rendering panel frames offscreen from a model, as `--ui-preview` needs | KIT | TEST.5 |
| [UI-*] | the components and their anchors; the action names `panel-toggle` (`launcher`, `clipboard`, `control-centre`, `wallpaper`, `notifications`, `mixer`, `calendar`) and `lock`; the reading-time formula [UX §6.3]; the lock/polkit UI states named in PN-25/29/35–37 | UI | CFG.1 (binds), TEST.5, TEST.7 |
| S1 | `RestartPolicy` (`src/portal/supervisor.rs:219-268`), `StartupGate` (`:520-557`), `PathEnv`/`pieces` (`src/screenshot/config.rs:28-70`), the test socket (`src/backend/testctl.rs`), the e2e harness (`e2e/src/**`), `last_activity_ms`, `set_output_power`, `ext-session-lock`, `inhibit-idle` | S1 code | throughout |
