# 00 — Skarn shell, milestone S2: the native panel, the authoritative contract

This is the one document every S2 implementer follows. It reconciles the four area designs of
milestone S2 with each other, with the user's decisions and with the code:

| Doc | Subsystem | Referred to as |
|-----|-----------|----------------|
| `01-architecture-helpers.md` | the panel core in Skarn (state, link, per-turn step, hooks, the API the drawing areas use), supervision, the SEQPACKET transport, the message catalogue, `skarn-panel-helper` and its services, `skarn-auth` (PAM, polkit), security, the test kit crate | **01** (areas CORE, PROTO, HLP, AUTH, TKIT) |
| `02-kit-renderer-placement.md` | the UI kit (fonts, measurement, paragraphs, images, shapes, shadow, widgets), the non-modal host and its bands, placement, input without a Wayland client, time and animation, scene integration, the exclusive zone | **02** (area KIT) |
| `03-components.md` | every panel component: the bar, launcher, pills, opened apps and previews, tray, notifications and toasts, mixer, control centre, power grid, clock and calendar, clipboard manager, lock screen and idle, polkit dialog, wallpaper; the new actions | **03** (area CMP) |
| `04-testing-config-delivery.md` | configuration, test seams, the in-process and e2e harnesses, preview goldens, the scenario catalogue, build and installation, D-Bus names and the startup gate, coexistence and migration, the exit criteria and the TTY checklist | **04** (areas CFG, TEST, DEL) |
| `research/` | the four research reports the designs cite: `architecture-protocol.md` ([AP]), `helper-services.md` ([HS]), `kit-renderer.md` ([KR]), `ux-spec.md` ([UX]) | — |

**Precedence.** Section 0 of this contract wins over everything, then the rest of this contract,
then the design doc that owns the subsystem. Where a design doc's section is overridden, the section
starts with a **Contract** note naming the amendment. The S1 contract
(`docs/design/shell/00-contract.md`, cited [S1]) and the portal contract stay in force for
everything S2 does not change.

**References.** `file:line` references in this contract are to the Skarn tree at `91738dd` (branch
`main`, S1 merged) and were checked by reading the code for this contract; the four designs cite
the same commit. `smithay:` is `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`.

**Contents.** §0 decisions, amendments, the drafts' open decisions, follow-ups, lessons from S1, the
implementation log · §1 global rules (threading, security, configuration, actions and binds,
naming, shared interfaces, testing, process) · §2 work packages, lanes, hot files and waves · §3
S2 exit criteria and the TTY checklist · §4 conflict log.

---

## 0. Lead decisions and amendments (final — these override everything below and 01–04)

Written on 2026-09-27 from the four drafts, the user's decisions (U1–U8) and the lead's (L1–L5).
Where anything later in this contract, or in 01–04, disagrees with this section, this section
wins.

### 0.1 The user's and the lead's decisions

| # | Decision | Consequence |
|---|----------|-------------|
| U1 | **Follow the user's prompt** (`/mnt/HDD/Documents/Notes/qs_prompt.txt`) exactly, as a KDE-like desktop, **except**: one full-width panel (no floating islands), at the **bottom**, the clock on the **right** (far right). | 03 §6 is the component spec; 02 §7.3 places every popup above the bar; 03 C8, C9. The prompt's centre island becomes the right end of the one bar. |
| U2 | **Font** JetBrains Mono Nerd Font 10 pt (≈ 13 px at scale 1); **panel 46 px** tall. | `[panel] font = "JetBrainsMono Nerd Font"`, `font_size = 13.0` (logical px), `height = 46` (A3). The family name is the one `fc-list` reports (04 D4). |
| U3 | **Workspace pills next to the launcher.** Order: launcher, pills, divider, opened apps \| tray, divider, notifications, mixer, control centre, clock. | 03 C9 and §6.1 as written; `[panel] workspace_pills = true`. |
| U4 | **The launcher opens anchored above its button** (KDE Kickoff), not centred. | 02 §7.3 `Place::Anchored { edge: Above }` for every bar popup, the launcher included; it lands 8 px from the output's left edge. PN-9 checks it. |
| U5 | **Panel colours are configured in `[decorations]`**: new `panel_*` keys and an **`accent`**, defaults Breeze Dark (from `/usr/share/color-schemes/BreezeDark.colors`); the **titlebar defaults also move to Breeze Dark**. The user's own config sets its titlebar colours explicitly, so they do not change. | A4. Verified: `~/.config/skarn/config.toml` sets all eight titlebar colours, `active_border` and `inactive_border` included. |
| U6 | **Lock-screen PAM: `pam_unix` only**, a `skarn-lock` service without faillock, as the Quickshell port does; typos never lock the account. | A10: `data/pam/skarn-lock` = `auth required pam_unix.so` + `account required pam_unix.so`, installed as `/etc/pam.d/skarn-lock`. 04 D6's `include login` is overridden. |
| U7 | **Clipboard history is persisted on disk** (like cliphist), in the helper's data directory. | `[panel.clipboard] persist = true` by default; `$XDG_STATE_HOME/skarn/panel/clipboard/` (A17). |
| U8 | **Architecture:** Skarn holds all panel state and draws every pixel; two unprivileged helpers — `skarn-panel-helper` (D-Bus, PipeWire, network, stats, apps, clipboard and wallpaper storage, untrusted image decoding) and `skarn-auth` (PAM and polkit only) — over `SOCK_SEQPACKET` socketpairs with postcard messages and fds; nothing blocks the compositor. | 01 as written, amended by A6–A9. Skarn parses no foreign image, markup or network data (A8, A9). |
| L1 | **`[general] panel`** (default `false`) turns the panel on; `false` is exactly S1: no helper, no bus name, no reserved space, no extra bind. A `[panel]` table holds the panel's settings. | A3; 01 ARC-13, 03 C4 and 04 D1–D2 agree. |
| L2 | **With the panel on**, these become default binds: `Super+Space` launcher, `Super+C` clipboard manager (the prompt's key, not `Super+V`), `Super+L` lock, `Super+W` wallpaper picker, plus the media keys. S1's universal defaults are unchanged. **No `Super+A` default.** | A5; 03 C11 as written; 04 D16 (`Super+V`) is overridden. |
| L3 | **The lock screen UI is never captured** (the secure band): screenshots and screencasts of a locked output show only the lock colour. | A10; 02 KR-5a as written; 03 C2's "lock UI yes" and its dots-in-overlay split are overridden. |
| L4 | **Skarn draws the wallpaper below the background layer** (a layer-shell wallpaper client still covers it); the helper decodes, Skarn draws. The user's folder is **`/mnt/HDD/Pictures/Wallpapers`** (the prompt's `/mnt/STORAGE/…` does not exist: checked), a config value. | 03 C27, 01 ARC-7, A23; `[panel.wallpaper] folder` defaults to `$XDG_PICTURES_DIR/Wallpapers`, the user's config sets the real folder. |
| L5 | **Everything else: the drafts' recommendations**; where drafts disagree, the lead decides and logs it (§4). | §0.2, §0.3, §4. |

### 0.2 Amendments

Each amendment names what it overrides. "Owner" is the package (§2) that builds it.

**A1 — Area ids, document numbers and the placeholders.** The areas are **CFG, TEST, DEL** (04),
**PROTO, CORE, HLP, AUTH, TKIT** (01), **KIT** (02), **CMP** (03) and **DOC** (this contract);
packages are `S2.<AREA>.<n>`, the `S2.` prefix left out below. 03 calls the kit area "01" and the
protocol area "02": read "02" and "01". The drafts' placeholders map as follows (every dependency in
§2 uses the real ids):

| Placeholder (draft) | Real package(s) |
|---------------------|-----------------|
| `S2.KIT.*` image primitive, `skarn-icons` async lookup (01) | KIT.3 |
| `S2.KIT.*` wallpaper band, overlay placement of private surfaces (01) | KIT.7 (bands and the secure band); the modal dialogs are S1's manager |
| `S2.UI.*` bar / toast / menu packages (01); UI (04) | CMP.1–CMP.15 |
| `S2.LOCK.*`, "LOCK native locker" (01) | CMP.14 |
| "dialog polkit package" (01) | CMP.15 |
| PROTO.n, "PanelModel types" (03) | PROTO.2 (types), CORE.2 (the replica) |
| HELP, HELP.n (03); [HELP-proto] (04) | PROTO.2 |
| [HELP-supervisor] (04) | CORE.1 |
| [HELP-skeleton] (04) | HLP.1, AUTH.1 (the crates), DEL.1 (the runner and `make`) |
| [HELP-ready] (04) | HLP.1 (names claimed before anything else), CORE.2 (the `Status` handling, A16) |
| [HELP-services:*] (04) | HLP.2–HLP.13, AUTH.1, AUTH.2 |
| AUTH.n "lock conversation" (03) | AUTH.1 (PAM), AUTH.2 (polkit) |
| [KIT-scene] (04) | KIT.7, KIT.9 |
| [KIT-clock] (04) | KIT.6 |
| [KIT-anchors] (04) | KIT.13 |
| [KIT-host] `PanelHost` (04) | none: A12 (the whole-compositor harness hosts the real panel) |
| [KIT-painter] (04) | KIT.14 (host scenes), CMP.1 (`src/panel/preview.rs`) |
| [UI-bar] (04) | CMP.1 |
| 03's KR work items K.1–K.3 | KIT.7, KIT.9 |
| K.4 | KIT.8 |
| K.5, K.6 | KIT.1, KIT.2, KIT.12 |
| K.7, K.9 (images, shapes, SVG) | KIT.3, KIT.4 |
| K.8 (async icons) | KIT.3 |
| K.10 (slider, tabs, menu, dropdown, tooltip, progress) | KIT.10, KIT.11 |
| K.11 (virtualised lists and grids) | KIT.12 |
| K.12, K.13 (animation clock, wall clock) | KIT.6 |
| K.15 (cover blur) | HLP.13 (the helper blurs, 02 KR-11) |
| K.17 (wallpaper band) | KIT.7 |
| K.20 (overlay-hosted modals) | S1's modal manager (no package) |
| K.21 (native lock) | CMP.14 |

§2.5 maps every draft package id to its contract id.

**A2 — One `Skarn::panel` and one `src/panel/` layout.** `Skarn` gains one field,
`pub panel: crate::panel::Panel` (`src/state.rs`, append-only next to `pub portal: PortalState`,
`src/state.rs:361`). **CFG.1 creates `src/panel/mod.rs`** (the module root, `Panel` with `enabled`
and `config`) and the field; every later package appends its fields and `mod` lines (A):

```rust
// src/panel/mod.rs
pub struct Panel {
    pub enabled: bool,                   // [general] panel, as last applied (CFG.1)
    pub config: config::PanelConfig,     // [panel] (CFG.1)
    pub theme: theme::PanelTheme,        // KIT.1
    pub clock: WallClock,                // KIT.7 adds the field, `panel_wall_tick` and the effect of
                                         // `set-wall-clock`; the type is KIT.6's (kit/time.rs)
    pub host: host::ShellHost,           // KIT.7
    pub zone: zone::BarZone,             // KIT.9
    pub core: core::PanelCore,           // CORE.2: 01's `PanelState`, renamed; its `enabled` and
                                         // `config` fields are the two above
    pub stats: stats::PanelStats,        // CFG.1 (the whole struct of 04 §2.2.1); KIT.7 and CORE.2
                                         // add the increments; TEST.2 the verbs that read it
    pub ui: PanelUi,                     // CMP.1: components, DeskView, popups (03 §5)
}
```

01's files move under `src/panel/core/` (`{mod,link,model,requests,images,clipboard,auth,launch,
tests}.rs`), so 01's `self.panel.model` is `self.panel.core.model`, and 01's `panel.images` is the
kit's store (A8). The rest of `src/panel/` is 02 §2.1 (`theme.rs`, `host.rs`, `host/*`,
`zone.rs`) and 03 §4, with these changes: `config.rs` is CFG.1's; `clipboard/feed.rs` is
`core/clipboard.rs` (CORE.4) and the manager is `src/panel/clipboard.rs` (CMP.12);
`seat_tests.rs` is `src/panel/testkit.rs` (TEST.4, A12) plus tests beside each module;
`preview_scenes.rs` is `src/panel/preview.rs`; `coalesce.rs` does not exist (01's `Controls` in
CORE.2 is the one latest-wins coalescer, used through `panel_set_control`); `stats.rs` is CFG.1's
(A30: the counters exist before the packages that increment them).
`src/panel/apply.rs` is created by CORE.2 with an empty `panel_ui_refresh` and filled by CMP.1.

**A3 — One configuration tree.** Every key, its default and its owner; 04 §1's tables are the
spec, with the additions and renamings below (§1.3 is the full list):

| Draft key | Contract key | Note |
|-----------|--------------|------|
| 01 `[panel] wallpaper_folder`; 03 `[panel.wallpaper] folder` | `[panel.wallpaper] folder` | default `"$XDG_PICTURES_DIR/Wallpapers"` (L4) |
| 03 `[panel.wallpaper] enable` | kept | Skarn draws the wallpaper (with the panel on) |
| 01 `weather_place`, `weather_latitude`, `weather_longitude`, `weather_units`, `weather_refresh_minutes` | `[panel.weather] place`, `latitude`, `longitude`, `units`, `refresh_minutes` | plus 04's `enable`, `ip_location` |
| 01 `search_url`; 03 `[panel.launcher] search_url` | `[panel.launcher] search_url` | 04's validation (http(s), one `%s`) |
| 01 `terminal = ["xdg-terminal-exec"]`; 03 `"${TERMINAL:-kitty} -e"`; 04 `""` = `$TERMINAL` else kitty | `[panel.launcher] terminal`, shell words, default `""` = `xdg-terminal-exec` | a freedesktop standard, installed here (`/usr/bin/xdg-terminal-exec`); the user's config may set `"kitty"` |
| 01 `calculator = auto\|qalc\|builtin\|off`; 04 `calculator = "qalc"` command | `[panel.launcher] calculator = "auto" \| "qalc" \| "builtin" \| "off"` | 01's semantics; plus 04's `currency_rates` |
| 04 `favourites_file` | kept, default `""` = `$XDG_STATE_HOME/skarn/panel/favourites.json` | A17 |
| 01 `notification_history`, `notification_days`; 03 `history_limit`, `toast_min_ms`, `toast_max_ms` | `[panel.notifications] history_size`, `history_days`, `toast_min_seconds`, `toast_max_seconds` | plus 04's `enable`, `honour_app_timeout`, `critical_in_dnd` (A18) |
| 01 `clipboard_history`, `clipboard_persist`, `clipboard_max_entries`, `clipboard_ignore_apps`, `clipboard_record_sandboxed` | `[panel.clipboard] enable`, `persist`, `history_size`, `ignore_apps`, `record_sandboxed` | `history_size` 1…1000 (the proto bound, 01 §5.7; 03/04 allowed 5000); `ignore_apps` default `["org.keepassxc.KeePassXC"]` (01); plus 04's `max_item_mib` |
| 01 `sandbox`, `polkit_agent` | `[panel] sandbox`, `[panel] polkit_agent` | |
| 03 `[panel] workspaces` | `[panel] workspace_pills` | 04 |
| 03 `height` clamped 30..=96 | `height` 32…96, an error outside | 04 |
| 03 `clock_format = "24h"` | `clock_format`, `clock_tooltip_format`, `date_format` (strftime), `first_weekday` | 04 |
| 03 `[panel.idle] lock_after`, `screen_off_after` | `[idle] lock_after`, `screen_off_after` | 04 (the S1 table); they act only with the panel on |
| 03 `[panel.lock] pam_service = "skarn"`; 01 `[lock] pam_service`, `pam_config_dir` | `[lock] pam_service = "skarn-lock"`, `pam_config_dir` (unset) | A10 |
| 01 `[lock] lock_before_sleep` | `[lock] lock_on_sleep` | plus 04's `lock_on_logind_request` |
| 03 C19 volume 0–100 % | `[panel.mixer] max_volume = 100`, `step = 5` | 04 |
| — | `[panel.tray] enable`, `[panel.system_monitor] gpu` | 04 |

`position = "bottom"` is the only accepted value. CFG.1 owns every key of `[general] panel`,
`[panel]`, its sub-tables and `[decorations]`; CFG.2 `[idle]` and `[lock]`; CMP.2 the panel's
default-bind layer. Overrides 01 §11.1, 02 §13.2, 03 §2, 04 §1.2 where they differ.

**A4 — The colours.** `[decorations]` gains **`accent`** and fourteen `panel_*` keys (U5):

| Key | Default | Breeze Dark source |
|-----|---------|--------------------|
| `accent` | `#3daee9` | `DecorationFocus` 61,174,233 |
| `panel_background` | `#202326f0` | `[Colors:Window] BackgroundNormal` 32,35,38 at 94 % |
| `panel_popup_background` | `#202326f5` | the same at 96 % |
| `panel_card` | `#ffffff0d` | white 5 % |
| `panel_card_hover` | `#ffffff1a` | white 10 % |
| `panel_card_active` | `#3daee940` | accent 25 % |
| `panel_border` | `#ffffff14` | white 8 % |
| `panel_divider` | `#ffffff1a` | white 10 % |
| `panel_text` | `#fcfcfc` | `ForegroundNormal` 252,252,252 |
| `panel_subtext` | `#a1a9b1` | `ForegroundInactive` 161,169,177 |
| `panel_on_accent` | `#1b1e20` | [UX §14] |
| `panel_negative` | `#da4453` | `ForegroundNegative` |
| `panel_neutral` | `#f67400` | `ForegroundNeutral` |
| `panel_positive` | `#27ae60` | `ForegroundPositive` |
| `panel_desktop` | `#1b1e20` | behind the wallpaper; the lock screen without one |

The titlebar defaults move to Breeze Dark: `active_background = "#272c31"`, `inactive_background =
"#202428"` (`[WM] activeBackground` 39,44,49, `inactiveBackground` 32,36,40), `active_text =
"#fcfcfc"`, `inactive_text = "#a1a9b1"`, `close_hover = "#da4453"`, `active_border = "#3daee9"`,
`inactive_border = "#202428"`; `button_hover` unchanged (`src/decor/mod.rs:136-157` today, verified).
**`Theme::accent` comes from `accent`**, no longer from `active_border` (`src/ui/kit/mod.rs:143`), so
the S1 dialogs and the panel share one accent and `active_border` is only a border (02 Q2 resolved);
`Theme::danger` stays `close_hover`. `PanelTheme::accent` reads `accent`; the other tokens of 03 §1.4
read the `panel_*` keys of the same names. The panel keeps each colour's alpha; `panel_popup_background`
is clamped to ≥ 90 % and `panel_desktop` to 100 % (02 §13.1). Owner CFG.1 (keys, defaults, the
`Theme::accent` line, the S1 tests pinning the old defaults); KIT.1 (`PanelTheme`, `Theme::panel`).
Overrides 01 §11.4 (titlebars unchanged; unprefixed names), 02 KR-15 and §13.1 (`panel_accent`), 03
C5–C6 and §1.4 (`panel_accent`), 04 D3 and §1.3 (unprefixed `negative`/`neutral`/`positive`,
`popup_background`, `panel_text_dim`, `panel_hover`, `panel_selected`, `desktop_background`,
`inactive_border = #292c30`, `Theme::danger` from `negative`).

**A5 — Actions and the panel's default binds.** 03 §3 is the vocabulary: `lock` (class `session`),
`panel-toggle` (primary field `popup`: `launcher`, `calendar`, `notifications`, `mixer`,
`control-centre`, `clipboard`, `wallpaper`, `power`; `output` = `"focused"`), `volume` (primary
`change`, `target`), `toggle-mute` (primary `target`), `media` (primary `command`), all in
`skarn_ipc::Action` with S1's three written forms; there is **no `unlock` action**. With the panel
off they answer `unsupported` with `data.feature = "panel"`; `lock` also answers `unsupported` with
`data.feature = "auth"` when locking is refused (A11). The panel's default layer (L2, 03 C11) is
merged after S1's `DEFAULT_BINDS` (`src/config/mod.rs:816`) and before `[binds]`, chord by chord,
only with the panel on and `[general] default_binds = true`:

| Chord | Action | Flags |
|-------|--------|-------|
| `Super+Space` | `{ panel-toggle = "launcher" }` | |
| `Super+C` | `{ panel-toggle = "clipboard" }` | |
| `Super+L` | `"lock"` | |
| `Super+W` | `{ panel-toggle = "wallpaper" }` | |
| `XF86AudioRaiseVolume`, `XF86AudioLowerVolume` | `{ volume = "+5" }`, `{ volume = "-5" }` | `repeat`, `when-locked` |
| `XF86AudioMute` | `"toggle-mute"` | `when-locked` |
| `XF86AudioMicMute` | `{ toggle-mute = "input" }` | `when-locked` |
| `XF86AudioPlay`, `XF86AudioPause`, `XF86AudioNext`, `XF86AudioPrev` | `{ media = "play-pause" }`, the same, `{ media = "next" }`, `{ media = "previous" }` | `when-locked` |

None is an S1 default. Owner CMP.2 (actions, arms, the layer, `docs/IPC.md` rows so S1's name test
keeps passing, and the `--check-config` note below). The user's `"Super+Space" = { spawn = "rofi
-show drun" }` (`~/.config/skarn/config.toml:35`) overrides the launcher chord until they delete it
(DOC.1's migration section). `--check-config` notes every `[binds]` entry that overrides a chord of
this layer: the note is **CMP.2's**, one rule appended to CFG.4's `src/config/lint.rs` that reads
the same table `compile_binds` merges (one list, no copy in CFG). Overrides 04 D16, §1.5 and §3.7's
bind table.

**A6 — The wire is 01's.** `skarn-panel-proto` carries exactly 01 §4–§6 (envelopes `ToSkarn`,
`ToHelper`, `ToAuth`, `FromAuth`; `Snapshot`/`Upsert`/`Remove`/`Done`; `Req`/`Answer`/`Failure`;
`Event`; `Watch`; images as `Image(ImageDef)` + one memfd; `BuildId` of 16 bytes). 03 §7's payloads
and 04's `Ready` are superseded; the components read 01's types (mapping in §1.5). Additions:
* **Config structs** are 04 §1.8's names and the union of both drafts' fields, in
  `panel-proto/src/config.rs` (PROTO.2): `PanelHelperConfig { favourites_file, calculator:
  CalcMode, currency_rates, weather: Option<WeatherSettings>, notifications:
  Option<NotificationSettings>, clipboard: Option<ClipboardSettings { history_size, max_item_bytes,
  persist, record_sandboxed }>, wallpaper_folder, tray, gpu: GpuSource, sandbox, icon_theme,
  lock_on_sleep, lock_on_logind_request }` (no `terminal`: Skarn launches, A7; `ignore_apps` stays in
  Skarn, which filters before offering) and `AuthHelperConfig { pam_service, pam_config_dir,
  polkit_agent }`. They replace 01's `HelperConfig` and `AuthConfig`; CFG.3 builds them
  (`PanelConfig::{helper_config, auth_config}`), so the proto crate is not edited by CFG.
* **`--build-info`**: both helper binaries print `<name> <version> build=<hex> test-seams=<yes|no>`
  and exit (04 §2.2; 01 §3.4's check is unchanged). The build id is 01's (`BUILD_ID: [u8; 16]`
  from `panel-proto/build.rs`), not 04's 20-byte `PROTO_BUILD_ID`.
* **The wallpaper's fill mode** (A23): `Req::WallpaperDecode { path, width, height, blurred, fill:
  WallpaperFill }` with `enum WallpaperFill { Cover, Contain, Stretch }` in
  `panel-proto/src/panel.rs` (PROTO.2; its golden bytes include `fill`). CFG.1's own config enum
  `[panel.wallpaper] fill` maps to it through `From` in CFG.3 (`src/panel/config.rs`, which
  already builds the proto structs); CORE.3 sends it.
* **`ToHelper::Watch(WatchSet)`** (01) replaces 03's `ToHelper::Visible(PopupSet)`;
  `Event::NotificationArrived` (01) replaces `Event::Notified`; `Answer::Calc` replaces
  `Event::CalcResult`; `Answer::Menu(MenuTree)` replaces `Reply::Menu(MenuNode)`; 01's
  `Failure` replaces 03's `ReplyErr`; ids are 01's typed ids (`ItemId`, `NotifId`, `NodeId`,
  `DeviceId`, `PlayerId`, `ClipId`, `WallpaperId`), not `ObjId`.

**A7 — Skarn launches** (01 ARC-8): the catalogue carries expanded argv; `panel_launch(app, action)`
spawns through `Skarn::spawn_in` (`src/config/mod.rs:1407`) with a granted token
(`ActivationState::child_token`, `src/activation.rs:74`). 03's `Req::Launch` → `Reply::Spawn`
round trip does not exist; `DBusActivatable` entries go through `Req::DbusActivate` with the token
Skarn minted, and fall back to the entry's argv. `[panel.launcher] terminal` prefixes `Terminal=true`
entries.

**A8 — Images: the helper decodes, the kit stores, CORE glues.** Pixels travel as 01 §5.6 says:
**premultiplied ARGB8888** (bytes B, G, R, A), sRGB, in a memfd sealed with shrink, grow, write and
seal; 02 §5.4's straight-alpha RGBA and its per-row conversion are dropped (the kit's own format needs
none, `src/decor/image.rs:1-3`). **KIT.3 owns `ImageStore`** (in `Decorations`, 02 §5.2): validation,
the read-only mapping (no copy of the pixels on the main thread), GPU textures, the 96 MiB LRU with
wallpapers held apart, banded uploads of ≤ 4 MiB per frame, downscaling. Its entry point takes 01's
per-use limits: `define(key: ImageKey, fd, w, h, stride, limit: ImageLimit) -> Result<(),
ImageError>`, `ImageKey(u128) = u128::from_le_bytes(ImageId.0)`. **CORE.3** is the protocol side:
`ImageSizes` from the output scales, `held_images`, `ImageRelease` for `take_releases()`,
`ImageWanted`, and the per-output wallpaper handles. 01's `skarn-panel-img` thread stays only to
copy clipboard-restore memfds larger than 4 MiB into the `Arc<[u8]>` an `OwnedSelection` holds
(`src/selection.rs:115-120`). Overrides 01 §2.1 (`images.rs` in the store's role), §2.6
(`panel.images`), §2.7, §5.6 (import by copy), 02 §5.4 (format, limits), 03 §6.13.1 (upload of
"RGBA memfds").

**A9 — Markup is parsed only by the helper.** HLP.3's `markup.rs` turns notification markup into
01's `RichText { spans, links }` with the bounds of 01 §5.7; Skarn checks the bounds (PROTO.2's
`Validate`, a violation is a protocol error) and converts to the kit's `RichText` (KIT.2) without
parsing anything. 02's `parse_markup` is not in Skarn; its fuzz target moves to HLP.3. Overrides 02
§4.2 and §14 ("Skarn parses again"), KIT.2's scope.

**A10 — The native lock.** 03 §6.11 as written, with:
* **The whole lock UI is in the secure band** (02 §7.7, KIT.7), never captured (L3): the lock
  branch of the scene (`src/backend/render_elements.rs:700-716`) keeps drawing only the lock colour
  plus the overlays; the blurred wallpaper, the clock, the field and its dots are secure-band
  surfaces. 03 §6.11.1's "Render" split (UI in the lock branch, dots in the overlay path) is
  dropped; CMP.14 does not edit `render_elements.rs`. `lock_ready` (`src/lock.rs:269`) counts a
  presented frame as locked when it held the secure surface of this generation
  (`ShellHost::secure_drawn`, 02 §7.7).
* **The conversation is 01 §6.5's** (`UnlockTry { attempt, secret }`, `UnlockPrompt`, `UnlockInfo`,
  `UnlockResult`, `UnlockRespond`, `UnlockCancel`; `PolkitBegin`/`Start`/`Prompt`/`Info`/`Respond`/
  `Result`/`Cancel`/`Cancelled`), with 01's timeouts (an attempt gets 60 s; skarn-auth is killed at
  90 s). 03 §7.12 (`LockBegin`, `Respond`, `Done`, `conv`) is superseded; the field's placeholder
  is "Password" until PAM sends a second prompt.
* **PAM (U6):** `[lock] pam_service = "skarn-lock"`, `pam_config_dir` unset by default (then
  `pam_start` with the system's `/etc/pam.d`). DEL.1 ships `data/pam/skarn-lock`:
  `auth required pam_unix.so` and `account required pam_unix.so` — no `login`, no faillock — and
  `make install` puts it in `$(PAMDIR)` (`/etc/pam.d`). skarn-auth refuses a `pam_config_dir` (and
  a service file in it) not owned by root or the user or writable by group or others (04 §1.4).
  01's baked `SKARN_DATADIR` default is dropped.
* **An uninstalled build still locks** (AUTH.1): when `pam_config_dir` is unset and neither
  `/etc/pam.d/<service>` nor `/usr/lib/pam.d/<service>` exists, and skarn-auth itself runs from a
  cargo target directory (its canonical path is `<tree>/target/<profile>/skarn-auth` and
  `<tree>/Cargo.toml` exists: the `cargo run` layout of 04 §3.2, the helpers beside `skarn`), it uses
  `pam_start_confdir` on the tree's `<tree>/data/pam/` (DEL.1 ships `data/pam/skarn-lock`), after
  `pam_dir_safe` (a directory owned by the user is allowed, as for `pam_config_dir`). It logs one
  `info` line naming the file. An installed skarn-auth never falls back: a missing
  `/etc/pam.d/skarn-lock` there stays `Pam: Unavailable{NotInstalled}` and A11 applies.
  `--check-config` prints which PAM file will be used, the fallback included (CFG.4). No
  environment variable is added (01's `SKARN_AUTH_PAM_DIR` stays dropped).
* **The keyboard focus during the internal lock is `None`** (CMP.14). Secure-band surfaces open
  with `keyboard: KeyboardMode::None`; S1's `start_lock` already clears the focus and nothing sets
  it until the unlock; keys reach the lock UI only as `KeyAction::LockUi` from `press_locked`.
  CMP.14 makes `lock_focus_changed` and `lock_give_keyboard` (`src/lock.rs:413-421`, `:706`)
  treat `PhaseKind::Internal` as "no lock surface to give the keyboard to": a `None` focus is
  correct there and logs nothing, and any other focus is taken back to `None` (logged, as S1 does).
  The host's own "record and restore" never runs for secure surfaces; the unlock restores
  `lock.restore_focus` as S1 does.
* Idle timers come from `[idle]` (A3). `PowerCause::Idle` is new (`src/power.rs`, (A)).
Overrides 01 §8.2 (confdir default), 03 C2, §6.11.1 "Render", §7.12, 04 D6, §1.4 (`include login`),
§3.3's PAM file, §11 R7.

**A11 — Locking needs a working auth helper; a held lock never needs one.** A lock that is held
stays held whatever happens to skarn-auth (01 ARC-20, 03 C24, 04 D7 agree). **Starting** a native
lock (`Super+L`, the `lock` action, the idle lock, the sleep lock, logind's `Lock`) is refused, with
one log line and a notification "Locking is unavailable", when skarn-auth *cannot* unlock: its
binary is missing, its supervisor is `Failed`, or it reported `Pam: Unavailable` (04 D7). While
skarn-auth is merely starting or restarting (`Backoff`), locking proceeds and the field waits for it
(03 §6.11.6). The sleep lock refused means the machine sleeps unlocked, as with no locker in S1.
Overrides 01 ARC-20's "never depends on a helper to lock" for these three states.

**The sleep lock is split between CORE.5 and CMP.14** (the lock itself is CMP.14's, which CORE.5
precedes). CORE.5 turns the helper's `SleepImminent{cookie}` into `PanelEvent::SleepImminent
{cookie}` and provides `Skarn::panel_sleep_lock_ready(cookie)`: from that call on it answers
`ToHelper::SleepLockReady{cookie}` as soon as the session is not in S1's `Locking` phase: at once
when it is unlocked (a refused lock), else when `lock_ready` (`src/lock.rs:269`) holds for the
current generation (every output presented a locked frame or is off); and at the latest 4 s after the `SleepImminent` arrived, whether or not anyone called it (so
an unhandled event can never hold the inhibitor past logind's delay). CORE.5 proves this without
the native lock: with an S1 client locker (`ext-session-lock`) in the seat harness, and with a lock
phase set directly in a unit test. CMP.14 handles the event: when `panel_can_lock()` it calls
`lock_internal(LockReason::Sleep)` (a no-op when already locked by anyone) and then
`panel_sleep_lock_ready(cookie)`; when locking is refused (above) it calls
`panel_sleep_lock_ready(cookie)` at once and the unlocked session makes it answer at once, so the
machine sleeps unlocked without waiting 4 s. `LockRequested` (logind's `Lock`) is the same: CORE.5
emits the event, CMP.14 locks or refuses.

**A12 — The test harnesses.**
* **In process:** the whole-compositor seat harness `src/input/seat_tests.rs` (a real `Skarn`
  without GPU, `pub(crate) struct Harness`, `:140`) is the base of every panel test that routes
  input (02 §17.2). **TEST.4** adds `src/panel/testkit.rs`: `FakeHelper` and `FakeAuth` (04 §2.4)
  built on `skarn_panel_proto::testing::Peer` (PROTO.1) and attached with
  `PanelCore::attach_for_test(link_fd, auth_fd)` (CORE.2), and `PanelHarness` = that `Harness` with
  the panel on, a fake clock, `click_at(point, button)`, `hover_at(point, for)` and `key(chord)`.
  The anchor-based helpers `anchors()`, `click(anchor)` and `hover(anchor, for)` need KIT.13's
  `Panel::anchors`, which TEST.4 does not depend on: **CMP.1** appends them to
  `src/panel/testkit.rs` (A) and is their first user; every later CMP test has them.
  There is **no `PanelHost` trait** (04 [KIT-host], R4 resolved) and no `TestState`-based panel
  harness (03 §5.4's `src/panel/seat_tests.rs`; `src/ui/seat_tests.rs` stays for S1's dialogs).
* **Out of process:** one set of fakes, in the **`testkit/` crate (`skarn-testkit`, TKIT.1)**, used by
  the helpers' crate tests and by `e2e/`: `PrivateBus::{session, system}`, `PrivatePipeWire` (04
  §2.6.3's null sinks, virtual source and `default` metadata, and `TestStream`), `FakeLogind`,
  `FakePolkit` (01's `FakePolkitAuthority`), `FakeAgentHelper`, `FakeSniItem` (01's `FakeSni`),
  `FakeMpris`, `NotifyClient` (01's `FakeNotifier`), with 04 §2.6.1's surfaces and records. 04's
  `e2e/src/system.rs` and the fakes of TEST.3 are TKIT.1's; TEST.3 keeps the `e2e-probe` verbs and
  the fixtures.
* **Preview:** one fixture model, `src/panel/fixtures.rs` (CMP.1; 04's `src/panel/preview/fixture.rs`
  is it), one scene file `src/panel/preview.rs` (CMP.1 creates, each component appends its scene
  with the model and damage checks, 04 §2.5's scene names); TEST.5 adds the goldens, `--bless` and
  `SKARN_PREVIEW_STRICT` over all of them at the end (04's split .5a/.5b/.5c is dropped). KIT.14
  keeps the kit's and the host's own scenes (`src/panel/host/preview.rs`) with the test
  `ShellSource`.
* **The test `ShellSource`** (02 §17.2: a bar with three buttons, a popup with a text field, a
  two-level menu) is **KIT.7's**, in `src/panel/host/tests.rs` (new), with KIT.7's own host cases;
  KIT.8 (input and focus cases) and KIT.13 (anchors) append to it (A), and KIT.14's scenes use it.

**A13 — Test-socket verbs.** Three verbs, headless only:
* **`set-wall-clock`** (KIT.6): fields `unix_ms: i64` *or* `offset_ms: i64` (neither = back to the
  system clock), `utc_offset_s: i32 = 0`, `frozen: bool = false`; the scheduler re-arms at once;
  monotonic timers are untouched. Replaces 02's `{unix_ms, utc_offset_s}`, 03's `{unix_ms, tz}` and
  04's `{epoch_ms | offset_ms, frozen}` (panel sessions also run with `TZ=UTC`). Three owners, in
  wave order: **KIT.6** the parsing (the `TestRequest::SetWallClock` arm in
  `src/backend/testctl.rs`, parsed into A15's `WallClockOverride`) and the e2e client method
  `TestCtl::set_wall_clock` (`e2e/src/testctl.rs`); **KIT.7** the effect (the arm calls
  `self.panel.clock.set_override(..)`; KIT.6's arm answers `unsupported` until then, S1's IPC.2
  pattern), with an
  acceptance test in which the verb moves `panel.clock.now()` and re-arms the timer; **TEST.1**
  only the pass-through `Session::set_wall_clock` (`e2e/src/session.rs`).
* **`panel-layout {output}`** (TEST.2) — 04 §2.2: the bar rect, every anchor (`key`, `rect`,
  `label`, `state`), open popups and toasts, plus `lock: {phase, internal}`. TEST.2 fills `phase`
  from S1's `PhaseKind` and writes `internal: false`; **CMP.14**, which adds
  `PhaseKind::Internal`, fills `internal` (one line in `src/backend/testctl.rs`, (A)). The anchors come from
  KIT.13's `Panel::anchors(output)`, registered by each component with 04's keys (`launcher`,
  `pill:<n>`, `task:<app key>`, `tray:<item id>`, `notifications`, `mixer`, `control-centre`,
  `clock`, `tooltip`, `calendar:day:<date>`, `calendar:week:<n>`, `menu:item:<n>`, `toast:<id>`,
  `launcher:app:<desktop id>`, `launcher:result`, `launcher:web`, `polkit:field`, `lock:field`,
  `lock:error`, …; a password field's label is its dot count).
* **`panel-stats`** (TEST.2) — 04 §2.2.1, whose `helpers` object also carries 01's `PanelStatus`
  (process state, pid, restarts, per-service state, per-domain `synced`/`stale` and object counts).
01's `panel-status` and 03's `panel-state` are these two verbs. The verbs answer `no-panel` with the
panel off.

**A14 — One scenario catalogue.** The e2e scenarios are 04 §2.7's **PN-n** in `e2e/tests/panel.rs`
plus KIT's **K-1…K-5, K-7** in `e2e/tests/kit.rs`. 01's PH-n and 03's `panel_*` names are
these (§1.7 maps them); five new: **PN-51** a capture of a locked output (the e2e capture probe) is
the lock colour only (02's K-6, L3); **PN-52** a fake owns `org.freedesktop.Notifications` first →
`taken`; it exits → `owned` within 1 s (01's PH-3); **PN-53** `volume` with no PipeWire answers
`unsupported` `feature = "audio"` (03); **PN-54** a Background-layer client covers Skarn's
wallpaper (03 `panel_wallpaper_set_and_drawn`'s second half, L4); **PN-55** the helpers' environment
has no `WAYLAND_DISPLAY`, `DISPLAY` or `SKARN_SOCKET` (01's PH-12; PN-50 keeps the bus check). Owners:
TEST.1 PN-0, TEST.6 the cross-cutting ones, TEST.7 and TEST.8 the component ones (owed, as S1's
TEST.8), KIT.14 the K ones; the component packages prove themselves in process and in the preview.

**A15 — The wall clock ticks at the minute unless seconds are shown** (04 §1.2, §4.2): `WallClock`
(KIT.6) arms its timer at the next minute boundary, and at the next second only while something
visible shows seconds (a clock format with seconds, the clock tooltip, the doughnut ring, an age
under 60 s, the seek captions), and at any earlier instant a visible surface asks for (an age label
turning from `1m` to `2m`). An idle desktop therefore has **0 timer wake-ups** (PN-43). Local
offsets are computed on `skarn-ui-raster` (02 §10.4). Overrides 02 §10.4 and §16 ("1 timer wake per
second"), 03 C13 and §1.2. The interface (KIT.6 the clock, KIT.7 the host side):

```rust
// src/ui/kit/time.rs (KIT.6)
pub enum Resolution { Minute, Second }
pub struct WallClockOverride { pub base: OverrideBase, pub utc_offset_s: i32, pub frozen: bool }
pub enum OverrideBase { Absolute { unix_ms: i64 }, Offset { ms: i64 } }  // A13's two fields
impl WallClock {
    pub fn now(&self, mono: Duration) -> WallTime;
    pub fn set_resolution(&mut self, r: Resolution);        // re-arms when it changes
    pub fn want_at(&mut self, unix_ms: Option<i64>);         // one extra instant, re-arms
    pub fn set_override(&mut self, o: Option<WallClockOverride>, mono: Duration); // None: system
}
// src/panel/host.rs (KIT.7): on `ShellSource`, next to `next_change`
fn wall_wants(&self, id: ShellId, now: &WallTime) -> WallWants { WallWants::default() }
pub struct WallWants { pub seconds: bool, pub at_unix_ms: Option<i64> }
```

After each paint KIT.7's host takes, over the visible surfaces, the OR of `seconds` and the
earliest `at_unix_ms`, and calls `set_resolution` and `want_at` (the bar's source reports
`seconds` when `clock_format.resolution()` is `Second`). CMP.3 (tooltip), CMP.9 (ages: the earliest
`received + (⌊age / unit⌋ + 1) · unit` over the visible labels, so `1m` turns `2m` at 120 s, not at
the next minute boundary) and CMP.11 (ring, seek captions) implement `wall_wants`. Nothing visible
wants anything on an idle desktop, so the budget holds.

**The system clock is followed through suspend and time steps** (KIT.6). Without an override the
timer is a `timerfd` on `CLOCK_REALTIME` armed with `TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET`
for the next wall instant (rustix `time`, a calloop `Generic` source), not a monotonic calloop
`Timer`: an absolute realtime timer whose instant passed during suspend fires at resume, and a
clock step (an NTP step, `date -s`, resume) makes the read fail with `ECANCELED`, which ticks at once and
re-arms. Each tick re-reads the realtime clock and re-arms from it, so no drift accumulates. While
a `set-wall-clock` override is active the timer is a monotonic calloop `Timer` (the override's time
runs on the monotonic clock). The wake-ups stay one per minute. The bar clock and the lock screen
therefore show the right time at wake (P12, P15). Overrides 02 §10.4's "the first tick after resume
comes within one second" and 04 [KIT-clock]'s open "recomputing after clock jumps and resume".

**A16 — The startup gate waits for three things.** `StartupGate` (`src/portal/supervisor.rs:527`)
becomes `{ waiting, timer, open, pending: BTreeSet<GateWaiter> }` with `enum GateWaiter { Portal,
PanelNames, AuthAgent }` and `Skarn::startup_gate_ready(GateWaiter)`, still capped at 2 s
(`STARTUP_GATE_TIMEOUT`). **CORE.1** builds it (01's "set of conditions"); **CORE.2** registers and
clears `PanelNames` (a final `Status` of `Notifications` and `TrayWatcher`, or the helper failing
or missing); **CORE.5** `AuthAgent` (a final `Status` of `Polkit`). The helper claims its names
before any other work (HLP.1, 04 §3.5 step 3). 04's `DEL.2` and its `Ready` message are these.

**A17 — Files the panel keeps.** 01 §7.4's layout: state in `$XDG_STATE_HOME/skarn/panel/`
(`notifications.json`, `favourites.json` unless `favourites_file` names another, `prefs.json` with
DND, the wallpaper choice and the import marker, `weather-place.json`, `weather.json`, `rates.xml`,
`clipboard/`), cache in `$XDG_CACHE_HOME/skarn/panel/` and `$XDG_CACHE_HOME/thumbnails/`. The
**helper** persists the wallpaper choice (`Prefs.wallpaper`): 04's Skarn-written
`$XDG_STATE_HOME/skarn/wallpaper` is dropped (Skarn writes no file on its main thread). Landlock
(01 §9.3) also allows writes beneath the parent directory of `favourites_file`. The one-time import
of the port's state is **DEL.3's alone** (04 D15: only when exactly one Quickshell state directory
holds a file and Skarn has none); 01's per-service imports (HLP.2, HLP.11) are dropped. Overrides
04 §1.9.

**A18 — Toast timing.** Skarn owns every timer (01 ARC-19). Duration = 03 §6.6.4's reading-time
formula clamped to `[toast_min_seconds, toast_max_seconds]` (4, 20). The sender's `expire_timeout`
is ignored by default (`honour_app_timeout = false`, 01 D-R11, 04 R11, the port); with `true` it can
only lengthen a toast (03 C16). Critical notifications never time out, toast in DND
(`critical_in_dnd = true`) and are suppressed over fullscreen like the rest (P: "never").
`transient` notifications toast and never enter the history or the count; the helper removes them 60
s after arrival (01). Overrides 03 C16's default.

**A19 — Power actions are `interactive = false`** (03 C21, 04 PN-22, [HS §8]): a `Challenge`
capability disables its tile with the tooltip "Needs authentication"; `No`/`Na` disable it too.
Overrides 01 §6.3.11 and D-R10.

**A20 — Documents.** **DOC.1** writes `docs/PANEL.md` (the user guide, the helpers and protocol
overview, security, every key, the test hooks, coexistence, migration, troubleshooting),
`docs/S2-TTY-CHECKLIST.md` (§3.2), and the S2 sections of `README.md`, `docs/ARCHITECTURE.md`,
`docs/WORKSPACES.md`, and reviews `config.example.toml`. **KIT.15** writes `docs/UI-KIT.md` and the
`docs/HDR.md` note. `docs/IPC.md` rows are CMP.2's, `e2e/README.md` TEST.6's. 01's HDOC.1, 03's CMP.17
and 04's DEL.4 are DOC.1.

**A21 — The clipboard feed is CORE.4's.** 01 §6.3.9: the hook `on_clipboard_changed(owner)` (three
call sites), Skarn's filters (`ignore_apps`, `record_sandboxed`, the primary selection never), an
offer carrying `x-kde-passwordManagerHint` is **never offered at all** (03's "`sensitive: true` with
no mimes" dropped), the helper wants **at most one** mime (03's two dropped), pipes straight from
the source to the helper. CMP.12 is the manager only. 03 §6.10.1 is superseded.

**A22 — The exclusive zone is option A** (02 KR-7): the strip is subtracted in `Skarn::work_area`
(`src/layer.rs:74`); a layer-shell bar anchored to the bottom is drawn over the native bar and both
zones are taken from the windows' area. PN-40 asserts this (04 R5 resolved).

**A23 — The wallpaper protocol is 01's** (§6.3.10): Skarn asks `WallpaperDecode { path, width,
height, blurred }` per distinct output size (and the blurred variant for the lock screen), with the
`[panel.wallpaper] fill` mode added to the request (A6: `fill: WallpaperFill`); 03's
`ToHelper::Outputs` and pushed `Event::WallpaperImage` do not exist. The cross-fade is
`transition_ms` (400). **CORE.3 requests and holds both variants**: its per-output wallpaper
handles are `WallpaperImages { sharp: Option<ImageId>, blurred: Option<ImageId> }`; with the panel
on it sends both decodes whenever `Prefs.wallpaper` changes, an output is added or its physical
size changes — `sharp` at the output's physical size, `blurred` at one eighth of it in each
dimension (03 §6.13.1's size; the blur hides the upscale) — and releases the old ones after the
cross-fade. It exposes `Skarn::panel_wallpaper(output) -> WallpaperImages`. CMP.13 draws `sharp`
(the band, the cross-fade, the picker); CMP.14 draws `blurred` behind the lock UI (depending on
CORE.3), `panel_desktop` while it is missing.

**A24 — Hooks.** S2 adds three hooks to `src/hooks.rs` (S1's A11: append-only bodies):
`on_panel_config_changed(&PanelConfigDiff)` (CFG.3; its `enabled: Option<bool>` replaces 01's
`on_panel_enabled_changed`), `on_panel_service_changed(Service, &ServiceState)` (CORE.2) and
`on_clipboard_changed(&ClipboardOwner)` (CORE.4). The wall clock's `panel_wall_tick` (02 §10.4) is a
method of the panel called by its timer, not a hook. The bodies other areas add are in §1.6.

**A25 — Process.** The integration branch is **`panel`**, made from `main`; packages branch
`pkg/S2.<AREA>.<n>` from it and merge back with `--no-ff`; S2 merges into `main` at the exit. New
crates (`panel-proto`, `panel-helper`, `auth`, `testkit`) declare `edition = "2024"` and
`rust-version = "1.87"` (the portal's, `portal/Cargo.toml:5`: they use tokio and zbus). §0.5's
lessons are binding.

A26–A31 come from the adversarial review of this contract (conflict log #69–#92).

**A26 — Shell input ends a client's grabs first** (KIT.8). A press swallowed for a shell surface
never reaches Smithay, so a client's `xdg_popup` grab would outlive it (`PopupPointerGrab` ends
itself only inside `button`, `smithay:desktop/wayland/popup/grab.rs:581-611`), and while that grab
lives `PopupKeyboardGrab::set_focus` ignores every other focus (`grab.rs:456-476`). KIT.8 adds
`Skarn::end_client_grabs() -> Option<KeyboardFocusTarget>` in `src/panel/host/focus.rs`, the steps
S1 takes before its dialogs and the lock (`ui_focus_before`, `src/ui/mod.rs:2168-2185`;
`start_lock`, `src/lock.rs:443-484`), written once more rather than refactoring those S1 files:
when the keyboard focus is a `Popup`, dismiss every popup of its root (`PopupManager::
dismiss_popup`; children go with their parent); `keyboard.unset_grab`;
`pointer.unset_grab`; `self.interactive = None` (an interactive move or resize ends); return the
root's window or layer surface, never the dead popup.
* **A press** whose target is `Shell` runs it first when `pointer.is_grabbed() ||
  keyboard.is_grabbed()`, then the shell handling of 02 §9.4. S1's modal session and the lock are
  not "client grabs": they win in `pointer_target` and the key filter before the shell is asked.
* **A `keyboard: OnOpen` surface** (the launcher by click or `Super+Space`, the clipboard manager)
  runs it before `set_focus(Shell)` and records what it returns as the focus to restore.
* **Focus taken away closes the surface.** KIT.8 adds an `on_focus_changed` body (`src/hooks.rs`,
  (A)): when the focus moves from `Shell(id)` to anything the host did not set itself (a window
  mapping and `focus_window` taking the keyboard, a client's `xdg_activation`), the host closes that
  surface's chain without restoring the recorded focus (the new one stands) and reports it in
  `dismissed()`, as KDE's Kickoff closes on focus loss. The body only marks the chain closed and
  asks for a repaint: it never touches the keyboard (it runs inside Smithay's keyboard lock,
  `src/hooks.rs:140-145`).
* KIT.8's acceptance adds seat-harness cases: a client `xdg_popup` with a grab open → click the
  bar's button → the client gets `popup_done`, the test source's popup opens and typing reaches
  its field; a client popup open → `Super+Space` (the test source's `OnOpen` popup through a test
  bind) → typing reaches the field; an `OnOpen` popup open → a new window maps → the popup is
  dismissed and the window has the keyboard.
Overrides 02 §9.4 (the swallowed press "never saw either" is kept, the grab is ended first) and
§9.7.

**A27 — Secrets in memory: lock the pages that hold them, not the process** (PROTO.1, KIT.12,
AUTH.1). `mlockall(MCL_CURRENT | MCL_FUTURE)` does not fit this machine's `RLIMIT_MEMLOCK` of
8 MiB (soft and hard): every later mapping counts, so thread stacks, the allocator and PAM's
`dlopen` start failing, and skarn-auth would die or report `Pam: Unavailable` (then A11 refuses
locking). It is dropped. Instead one type holds every secret byte: `SecretPage`, one page-aligned
page (4 KiB) holding at most 1 KiB (01 §6.5's bound; longer is a protocol error), `mlock`ed and
`madvise(MADV_DONTDUMP)`ed at allocation (rustix `mm`; a failure is logged once at `debug` and is
not fatal), zeroed and `munlock`ed on drop, never reallocated. PROTO.1's `Secret` and its decode
buffer for the auth link use it; KIT.12's `SecretEdit` keeps its text in one and `take()` copies
into a `Secret` and zeroes itself; skarn-auth keeps `PR_SET_DUMPABLE 0`, `RLIMIT_CORE 0` and the
reduced environment, and zeroes the conversation copy it hands PAM (PAM frees it). At most a few
pages are locked per process. AUTH.1's acceptance adds: `VmLck` in `/proc/self/status` ≤ 64 KiB
after 100 attempts, and the 100th attempt still unlocks. Overrides 01 §8.4 and §9.2 ("mlock"), and
§1.2's "`mlockall`ed".

**A28 — The panel helper's sandbox comes before its first thread** (HLP.1). `no_new_privs` and a
Landlock domain apply to the calling thread and to the threads and children it creates afterwards
(`landlock_restrict_self(2)`), so 01 §9.3's order (after the buses and the `panel-pw` thread) would
leave `panel-pw`, which parses other clients' PipeWire properties, and any blocking-pool thread
already started, outside the sandbox. The order in `main` is: the entry checks of 01 §3.2; a
blocking, `poll`-bounded (5 s) read of Skarn's `Hello` from the link fd (Skarn writes it right after
the spawn, 01 §5.1) and its build check, the `Hello` carrying `sandbox` and `favourites_file` (the
other allowed directories come from the helper's environment); `PR_SET_NO_NEW_PRIVS`; `landlock_restrict_self` (when `sandbox`); only then the tokio
runtime, the `panel-pw` thread, the blocking pool, the bus connections (names first, A16) and the
answering `Hello`. The ruleset handles filesystem rights only (no ABI 6 scopes: an abstract D-Bus
address must still connect). Because the domain is fixed at start, CORE.2's
`on_panel_config_changed` body restarts the panel helper when `favourites_file`'s directory changes
with `sandbox = true` (like `sandbox` itself, it cannot be widened live). HLP.1's acceptance adds: a
write outside the allowed directories fails from a `spawn_blocking` task and from the `panel-pw`
thread, not only from the main thread, and every `/proc/self/task/*/status` shows `NoNewPrivs: 1`.
Overrides 01 §9.3's first bullet.

**A29 — A stream's pid comes from its client, and a pulse client's is `application.process.id`**
(HLP.6). For every client of `pipewire-pulse` (Firefox, Chromium and Helium, Spotify, Discord)
`pipewire.sec.pid` is the pid of the pipewire-pulse daemon, not the application's (checked with
`pw-dump` here: kded6 through libcanberra has `application.process.id` 1636731 and
`pipewire.sec.pid` 42082, the daemon). The helper resolves a stream node's pid through its
`client.id` to the Client object's properties: when the client's `client.api` is
`"pipewire-pulse"`, it uses `application.process.id`; for a native client it uses
`pipewire.sec.pid`, with `application.process.id` as the fallback when that is absent; the node's
own `application.process.id` is the last resort. Then the ancestors, as 01 specifies.
`StreamApp.binary` (`application.process.binary`) and `name` (`application.name`) stay the
fallbacks CMP.6 already applies (03 §6.4.5) when no pid matches. HLP.6 adds a unit case built from
captured properties of a pulse client and a native client; PN-19 plays its `TestStream` from a
child process of the fixture window's pid (or sets `application.process.id` to it) so the pid path
is the one exercised. Overrides 01 §6.3.5 (`StreamApp.pids`' comment) and §7.3.6's "before".

**A30 — `PanelStats` exists before its counters** (CFG.1). 04 §2.2.1 has each owning package add
its one-line increment, but the struct was TEST.2's (wave 8), after the packages that count. CFG.1
creates `src/panel/stats.rs` with the whole `PanelStats` (every counter of 04 §2.2.1, `Default`,
`Serialize`) and the `Panel.stats` field; **KIT.7** increments `timer_wakeups` (the wall clock's and
the host's timers), `layouts`, `rasters`, `frames` and `last_damage`; **CORE.2** `packets_in`,
`packets_out`, `max_apply_us`; `images` is read from KIT.3's store and `helpers` from
`panel_status()` when the verb answers. Each of them tests its own counter. TEST.2 owns only the
verbs and their parsing. Overrides 04 §2.2.1's "The struct `PanelStats` … are TEST.2's".

**A31 — Backward edges removed from the plan** (§2). The review found interfaces used before the
package that provides them merged; each is fixed by a stub in the earlier package that the later
one fills, by moving the interface, or by a dependency and a re-wave (conflict log #69–#92):
CMP.10 depends on CMP.2 (wave 10) and TEST.8 moves to lane `cmp-core` so the plan keeps thirteen
waves; the panel-chord note is CMP.2's (A5), which therefore depends on CFG.4; the sleep lock is split (A11); the anchor helpers are
CMP.1's (A12); the verb's effect is KIT.7's (A13); A15's interface; A30; KIT.5 appends the shadow
to KIT.7's host scene and KIT.7 defines `SurfaceSpec.shadow: Option<ShadowStyle>` (drawn as nothing
until KIT.5); the test `ShellSource` is KIT.7's (A12); the lock's `internal` flag is CMP.14's
(A13); the image sizes' hook body is CORE.3's (§1.6).

### 0.3 The drafts' open decisions, as decided

Every "decision the user might revisit" of 01 §16, 02 §20, 03 §14 and 04 §11 is **accepted as the
draft proposes** (L5), except the rows marked **changed**:

| Draft item | Decision |
|------------|----------|
| 01 D-R1 two helpers; D-R2 HTTP by `curl`; D-R4 wallpaper decoded by the helper; D-R5 calculator results with a decimal point; D-R8 `DoNotQueue`, no replacement; D-R12 notification history persisted (200, 7 days) | accepted |
| 01 D-R3 `[general] panel` | accepted (L1) |
| 01 D-R6 `pam_unix` only | accepted (U6), installed as `/etc/pam.d/skarn-lock` (A10) |
| 01 D-R7 clipboard history on disk, unencrypted, sandboxed apps recorded | accepted (U7) |
| 01 D-R9 titlebar defaults unchanged | **changed** (U5): they move to Breeze Dark (A4) |
| 01 D-R10 power actions `interactive = true` | **changed**: `false` (A19) |
| 01 D-R11 `expire_timeout` never used | accepted as the default; `honour_app_timeout = true` lengthens only (A18) |
| 02 Q1 toasts in captures and screen shares | accepted |
| 02 Q2 titlebar defaults and dialogs Breeze, focused border blue | accepted, with the separate `accent` key (A4) |
| 02 Q3 a layer-shell bottom bar overlaps the panel | accepted (A22); a vendored arrange is a follow-up (§0.4) |
| 02 Q4 a key-opened launcher over a fullscreen window | accepted |
| 02 Q5 locked captures show the lock colour only | accepted (L3) |
| 02 Q6–Q11 (release-activation, no smooth scrolling, shadows, dropdown menus, no compose in shell fields, no backdrop blur) | accepted; Q9's dropdown menu also replaces 03 §6.7.3's "expand in place" (02's widget decides) |
| 03 C4 `panel = false` default | accepted (L1) |
| 03 C6 titlebar defaults Breeze Dark | accepted (U5) |
| 03 C11 no `Super+A` | accepted (L2) |
| 03 §3 no volume OSD | accepted |
| 03 C14 indicator on the bottom edge, "New window" entry | accepted |
| 03 C16 toasts: `expire_timeout` lengthens; critical suppressed over fullscreen; toasts captured | **changed** for the first part: ignored by default (A18); the rest accepted |
| 03 C18 passive tray items shown, cascading submenus | accepted |
| 03 C19 volume max 100 % | accepted (`max_volume = 100`) |
| 03 C20 seek-slider times, new weather SVGs | accepted |
| 03 C22 plain calendar | accepted |
| 03 C24 logind `Unlock` ignored | accepted |
| 03 C26 polkit "agent taken" only logged | **changed**: logged, in `panel-stats`, and a line "Handled by another program" in the control centre when polkit is taken (04 PN-31) |
| 03 C27 layer-shell wallpapers draw over Skarn's | accepted (L4) |
| 03 C30 identical bars on every output | accepted; `[panel] outputs` (04) limits which outputs get one |
| 04 R1 default `false`; R2 `[general]` + `[panel]` | accepted (L1) |
| 04 R3 titlebars Breeze, `accent` replaces `active_border` as the dialogs' accent | accepted (U5, A4) |
| 04 R4 `font_size` in logical px | accepted |
| 04 R5 idle timers only with the panel on | accepted |
| 04 R6 locking refused when auth cannot unlock | accepted, limited to the states of A11 |
| 04 R7 `include login` (faillock) | **changed**: `pam_unix` only (U6) |
| 04 R8 default binds `Super+Space`, `Super+L`, `Super+V` | **changed**: L2's set (A5) |
| 04 R9 history sizes 200 / 7 days, clipboard 500 | accepted (clipboard ≤ 1000, A3) |
| 04 R10 IP geolocation on by default | accepted |
| 04 R11 `expire_timeout` ignored | accepted (A18) |
| 04 R12 no cliphist import; R13 automatic one-time port import | accepted |
| 04 R14 goldens in the repository | accepted |
| 04 R15 `max_volume = 100` | accepted |

### 0.4 Follow-ups (not in S2)

* A vendored layer-shell arrange so a client bar stacks above the native panel (02 Q3, [KR §3.2]).
* Panel positions other than `bottom` (`position` accepts only `"bottom"`).
* Backdrop blur of the panel and popups (02 Q11); smooth scrolling (02 Q7); compose and dead keys
  in shell text fields (02 Q10).
* A volume OSD (03 §3); `Super+A` as a default (03 C11); per-output task lists (03 C30).
* seccomp for the panel helper (01 §9.3); a cliphist import (04 R12).
* logind `Unlock` as a recovery path (03 C24).

### 0.5 Lessons from S1 for implementers (binding)

These come from building S1 (`docs/design/shell/00-contract.md` §0.6, §1.8) and hold for every S2
package:

1. **Never run `cargo fmt` or `cargo fmt --all` over the tree.** There is no `rustfmt.toml`; the
   code is formatted with `max_width = 120`, and a default run rewrites some 150 files. Format only
   the lines you touch, by hand, in the style around them. A **new** file may be formatted with
   `rustfmt --edition 2021 --config max_width=120 <file>` in the root crate and `rustfmt --edition
   2024 --config max_width=120 <file>` in the edition-2024 crates (`ipc/`, `e2e/`, `portal/` and
   S2's `panel-proto/`, `panel-helper/`, `auth/`, `testkit/`).
2. **Gate every merge on `cargo check`.** The lead runs `cargo check --workspace --all-targets` on
   the merge result before committing it (and the package's done checks, §1.8, after it); a merge
   that does not check is not committed. Lockfile conflicts: `git checkout --ours Cargo.lock`, then
   `cargo metadata`.
3. **e2e stays offline and isolated.** Every scenario runs one Skarn in private XDG directories with
   private session **and system** buses (A12, 04 D9), a private PipeWire where asked,
   `SKARN_PANEL_OFFLINE=1` and fixture URLs; no test uses the network, the user's buses, the
   user's `WAYLAND_DISPLAY`/`DISPLAY`, `~/.config/skarn`, `~/.config/quickshell` or a real
   password; power verbs reach only `FakeLogind`. Tests that need X run only against a private
   Xwayland or Xvfb, or are left to the TTY checklist (S1 L13).
4. **The suite is gated**: `cargo test --workspace` runs no session (S1 A32); packages that own
   scenarios run `make e2e`, which builds first, so the stale-binary guard fails only on a build
   that did not happen.
5. **Validation is real only in the binary.** GPU unit tests install no tracing subscriber; the
   validation check is `cargo run -- --test-renderer` and `--ui-preview <dir>` with S1 §1.7's
   variables and "enabling VK_LAYER_KHRONOS_validation" in the log.
6. **Smithay surprises are logged, not worked around silently**: S1 found `focus_changed` not called
   on a cleared focus (S1 L3) and an XWM that drops refused fds (S1 L14); a package that finds one
   reports it for §0.6.
7. **An interrupted package is committed as "WIP"** on its branch; the next agent resets it softly
   and finishes.

### 0.6 Implementation log (lead amendments made while building)

Deviations accepted from package reports; later packages follow these over the text above. The lead
appends one entry per accepted deviation, in the form of S1's log (`docs/design/shell/00-contract.md`
§0.6): `**Ln (wave w, PKG.n).** what changed, the names and signatures that differ, and what later
packages must do.`

* **L1 (wave 1, CFG.1).** `ClockFormat::resolution()` returns `Resolution { Minute, Second }` defined
  in `src/panel/config.rs` until KIT.6 (which moves or re-exports it). The path expander's `pieces`
  takes a `Variables` switch: the screenshot path keeps `$HOME`/`$XDG_PICTURES_DIR` only, panel
  `ConfigPath`s also accept `$XDG_STATE_HOME/DATA/CACHE`. Cross-key checks report the table's
  position. `Panel.enabled`/`config` are defaults until CFG.3/CORE.2 copy the loaded config. The
  dialogs' accent (window picker, IPC pick-window) now reads `[decorations] accent`; the file
  chooser's titlebar defaults moved to Breeze Dark with Skarn's. Panel default binds are not CFG.1's
  (A5/CMP.2).
* **L2 (wave 1, PROTO.1).** `postcard`/`zeroize` are the proto crate's dependencies only (the root
  crate adds the proto dependency in CFG.3). Until PROTO.2, `decode_to_skarn` decodes a stand-in
  envelope (`fuzzing::StandIn`). `WireMessage` (`fds()`, `kind()`) and `FdCount` live in `wire`;
  `Secret` lives in `secret.rs` (re-exported). Link buffers are zeroed after use; a `Secret` decodes
  into its own `SecretPage`; up to 4 dropped pages are pooled per thread (zeroed, unlocked,
  `MADV_DONTDUMP`). Features `panel` and `auth` exist (empty) for PROTO.2.
* **L3 (wave 1, CORE.1).** `HelperSpec { .., what }` names the helper in logs; `HelperSupervisor<X>`
  and `HelperProcess<X>` are generic over the owner's per-process data; `Verdict::Fail(Failure {
  NotInstalled, FatalExit(code), TooManyRestarts })`. The portal's `Supervisor` derefs to its
  `HelperSupervisor`. `StartupGate::wait_for(GateWaiter)`; `GateWaiter` and `StartupGate` stay in
  `src/portal/supervisor.rs` (import them from there). `spawn_helper` exists already for CORE.2.
* **L4 (wave 1, TKIT.1).** `FakeSniItem` is plain zbus (not ksni). The private PipeWire's sinks and
  test stream use `adapter.auto-port-config` (no session manager gives them ports); `TestStream` puts
  `application.name` and `application.process.id` on its client as well as its node (A29).
  `FakePolkit::reject_registration(bool)` is sticky. `PrivatePipeWire::start()` returns
  `Result<_, Skip>`; `start_in(dir, name)` exists for e2e sessions.
* **L5 (wave 2, CFG.2).** `[lock] pam_config_dir` is an `Option<ConfigPath>` (expands `~/`, `$HOME`,
  `$XDG_*`; must end absolute): CFG.3 passes `pam_config_dir.as_ref().map(ConfigPath::resolve)`.
  `PamService` also refuses "." and "..". `IdleConfig::{lock_timeout, screen_off_timeout}() ->
  Option<Duration>` (None = never); counting from the later of last activity and the apply time is
  CMP.14/CORE.5's. `pam_dir_safe(PamPathMeta, uid)` in `src/lock.rs` is AUTH.1's reference. An
  unsafe `pam_config_dir` is a `note:` in `--check-config`, not an error; the PAM-file annotation is
  CFG.4's.
* **L6 (wave 2, PROTO.2).** Edition 2024 reserves `gen`: every `gen` field of 01 is `generation`
  (same wire bytes). The auth Hello is `SkarnAuthHello { build, skarn_pid, config: AuthHelperConfig,
  locked }`; `ToAuth::Config(AuthHelperConfig)` re-sends config on reload. One `TemperatureUnits`
  enum. Extra bounds: paths and clipboard URLs 4 KiB (`bounds::PATH`), pid lists ≤ 9, artists ≤ 16,
  mime types ≤ 64. Weather `Current`/`Hour` and `GpuVendor { Nvidia, Amd }` are concrete. Replica
  size limits are `Object::max_count()` for CORE.2 to enforce. `MenuNode` refuses depth > 8 while
  decoding.
* **L7 (wave 2, KIT.1).** `LayoutCx<'a, 'm>` has two lifetimes. `Row::new(gap)` with
  `start/end(Item)` and `layout(area) -> Vec<Rect>`. Panel font family via
  `Decorations::{family_name, set_panel_font}` (whoever applies `[panel] font` calls it); the
  font-loaded ping comes from `Decorations::take_fonts_loaded()` (KIT.7 registers it).
  `TextMeasure::{provisional, estimating}` and `Painter::provisional()` mark text laid out before
  fonts loaded. `PainterSet::painter(scale, now)` (MAX 3, idle drop 10 s). `PaintCx.offset` shifts
  by whole physical pixels.
* **L8 (wave 3, CFG.3).** `PanelConfigDiff::between(&Config, &Config, &PathEnv)` with classes enabled,
  layout, clock, theme, launcher, components, idle, helper, auth (unlisted keys classed as in the
  commit: wallpaper `enable` → layout; `clipboard.ignore_apps`, toast/mixer/fill/transition keys →
  components; `sandbox`, `icon_theme`, lock_on_* → helper; `polkit_agent`, `[lock] pam_*` → auth).
  `PanelConfig::helper_config(&LockConfig, &DecorationsConfig, &PathEnv)` and `auth_config(&LockConfig,
  &PathEnv)`. `apply_panel_config` sets `Panel.enabled`/`config` itself before the hook, and runs only
  on reload: CORE.2's `start_panel` records them at startup (e.g. `apply_panel_config(&Config::default(),
  &self.config.clone())`). CORE.2 validates `helper_config()` before sending (paths > 4 KiB) and
  restarts the helper when `favourites_file.parent()` changes (A28).
* **L9 (wave 3, KIT.3).** Banded uploads need `ImageStore::begin_frame(renderer)` and
  `VulkanRenderer::submit_uploads()` (KIT.7's host calls them). `ImageError { NotSealed, WrongSize,
  TooLarge, Map }`; `ImageLimit { Icon, Picture, Wallpaper }` (CORE.3 maps each `ImageUse`). Bundled
  SVGs: `register(_, ImageSource::BundledSvg { name, bytes })`, `ImageKey::bundled(name)`. Downscales
  use a box filter. Icon lookups on the raster thread are one job per name; the next name in a chain is
  a later job. `request_local_offsets` drops a request while one is in flight (KIT.6 asks again).
  `state.enable_ui_raster()` in `finish_startup`.
* **L10 (wave 3, HLP.1).** Names whose service is not built yet are reported Ready (owned); final states
  are Ready, Taken, Disabled, Unavailable. Bus addresses are passed explicitly (`BusAddresses`). Every
  flush carrying statuses ends with `Done`. Logging starts after the sandbox (`SKARN_PANEL_HELPER_LOG`,
  `_STDERR`); errors before it go to stderr. Exits: bad/missing first Hello → 2, no Hello in 5 s → 1,
  Skarn closing first → 0. `SKARN_PANEL_QALC` adds its binary to Landlock's execute rules.
* **L11 (wave 3, AUTH.1).** A `pam_config_dir` without the service file gives `Pam: Unavailable
  { NotInstalled }` (no fall back to the system files). The auth Hello's `skarn_pid` must equal the link
  peer's pid (else exit 2). Logging to stderr filtered by `SKARN_AUTH_LOG`. `HelperHello.services` is
  `[Pam]` until AUTH.2 adds Polkit; `ToAuth::Polkit*` is ignored until then. Result mapping: auth
  errors → Wrong; other failures → Error(pam_strerror). Makefile install lines are DEL.1's.
* **L12 (wave 4, CFG.4).** The whole `--check-config` report is `config::lint::report(path, cfg, env,
  facts)` (main.rs only gathers `Facts` and prints); CMP.2 appends its chord rule to `lint::notes()`.
  Helper names and their override variables are constants in lint.rs (CORE.* may centralise them);
  lint's PAM lookup copies skarn-auth's order (a third copy: keep them in step).
* **L13 (wave 4, CORE.2).** skarn-auth is spawned, linked and tracked by CORE.5 (not CORE.2).
  `attach_for_test` is `#[cfg(test)]`. `PanelEvent` already carries `LockRequested` and
  `SleepImminent { cookie }`; CORE.5 adds the 4 s `SleepLockReady` logic. Image, ImageGone,
  ClipboardWant and clipboard memfds are validated and closed until CORE.3/CORE.4 handle them.
* **L14 (wave 4, helper services).** The helper registry (`panel-helper/src/services/mod.rs`
  `registry()`) holds apps, weather, audio, power, sleep lock, stats; each later service appends its
  spec. HLP.2: absolute `Icon=` paths are sent as `IconRef::None` until HLP.13's pipeline decodes them;
  DBusActivate patience 9 s. HLP.13: image cache 64 MiB, entries > 16 MiB not cached, a fuzz crate at
  `panel-helper/fuzz/`. HLP.8: offline blocks everything but `file://`; a fixture URL is the whole
  answer; `WeatherRefresh` answers Ok at once (the result comes as the Weather object). HLP.6:
  reconnect every 2 s, `CONNECT_PATIENCE` 5 s; card node volume from the active Route. HLP.7: an
  unreadable NVIDIA card is `GpuStats::Unsupported`; the first sample of each watch has
  `cpu_percent: None`. HLP.12: Power and SleepLock are two ServiceSpecs; caps are asked at start and
  on changes (no refresh-before-grid message); a Challenge/No/Na cap refuses with `Failure::Denied`.
* **L15 (wave 4, AUTH.2).** Polkit tests live in `testkit/tests/auth_polkit.rs`. Retries follow 01 (a
  new PolkitStart, up to 3 tries). Group identities and out-of-range indexes answer an Error without
  counting a try. Spawn fallback only on ENOENT/ECONNREFUSED. `polkit_agent` is read from the first
  Hello only (a change applies at the next start).
* **L16 (wave 4, KIT.2/KIT.6).** `Prim::Paragraph { .., link_color }`; `Prim::Dots` is one element;
  `TextMeasure::paragraph -> ParagraphMetrics { lines, height, width, links, truncated }`. The Nerd
  glyph font is the panel font only when installed and named "Nerd". `AnimState::value(key, target,
  motion, now)`; `WallTime.provisional`; `WallClock::{tick, attach, detach, attach_timer, armed}`;
  `Resolution` is re-exported from `src/ui/kit/time.rs`. Test socket `ErrorCode::Unsupported`.
* **L17 (wave 4, DEL.1/DEL.3).** The Makefile checks `test-seams=no` on `$(RELEASE)/skarn-auth` before
  installing; the PAM file is A10's two `pam_unix` lines. The Quickshell import is a module of the
  helper binary, runs before `serve()`, and is skipped when any Skarn target file already exists (A17
  layout: DND, wallpaper and the `imported` marker under the panel state dir).
* **L18 (wave 5, CORE.3).** Output mode/scale/transform changes have no hook, so `panel_refresh`
  starts with `panel_images_poll` while the panel is on. Wallpaper decodes use
  `ReplyTarget::Wallpaper { output, generation }` with a per-decode serial (CMP.13 must not use that
  target). `ProtocolError::Image(ImageError)`. Slot sizes (logical): tray 20, notification icon 32,
  notification image 48, menu icon 16, art 64, clipboard thumbnail 416, wallpaper thumbnail
  320×180. Replaced wallpapers are released after `transition_ms` + 1 s.
  `Skarn::panel_wallpaper(&Output) -> WallpaperImages { sharp, blurred }`.
* **L19 (wave 5, CORE.5/CORE.6).** Auth glue in `src/panel/core/auth.rs` (`PanelCore.auth: AuthState`);
  `AttemptId`, `UnlockEvent`, `PolkitEvent`; `panel_unlock_respond(AttemptId, Secret)`,
  `panel_unlock_cancel`, `panel_polkit_{start,respond,cancel}`. `PolkitOutcome::Authorised` ends a
  request; Failed/Error leave it open. A timed-out attempt is never reported again. Launching lives
  in `src/panel/core/launch.rs`; `panel_launch`, `panel_open_url`, `panel_web_search`,
  `panel_copy_text` return bool; `Skarn::panel_tray_menu_event(item, generation, node, kind)` mints a
  token for Clicked only. Every started launch sends `Req::Launched` once.
* **L20 (wave 5, helper services).** Prefs is one singleton written by notifications (dnd) and
  wallpapers, each read-modify-write (HLP.3 `PrefsStore`; HLP.11 writes prefs.json atomically).
  Notifications also emit `NotificationClosed` for non-user closes. Tray: the Watcher is served
  through `claim_served()`; menus cut at 1000 nodes / depth 8. MPRIS: art fetched for every player
  (≤ 32); a local zbus player in tests for position drift. Calculator: locale radix via
  `nl_langinfo_l`; `LC_ALL` removed for qalc; `calculator = "qalc"` means no fend fallback; fend only
  when qalc fails (not on timeout). Clipboard: images PNG/JPEG/WebP/BMP only; a restore moves the entry
  to the top under a new id; files restore answers uri-list and plain paths; thumbnails are raw
  premultiplied `.thumb` files. Wallpapers: Contain returns the full requested size (transparent
  margins); thumbnails default 320×180.
* **L21 (wave 5, KIT.4/KIT.7).** `SmallStops` holds up to 4 stops. `Place::Cover` exists (wallpaper,
  lock screen). `Panel.stand_in: Option<StandIn>` and `Panel::host_and_source()` (CMP.1 replaces the
  stand-in). The host draws the bar strip (panel_background + 1 px panel_border) and the
  panel_desktop backdrop itself. The rasters counter counts surfaces painted with a new layout or
  scale. KIT.14 owns the bar/popup/fullscreen/damage preview scenes (the fullscreen case has no test
  yet: KIT.14 or TEST.* must add it).
* **L22 (wave 6, CORE.4).** `ClipboardOwner::Client { source, client: Option<Client> }` (pid, app id,
  sandbox looked up in the body); `ClipboardOwner` lives in src/hooks.rs. selection.rs routes both
  data-control devices through a `DataControlSetter` dispatcher that records the requesting client
  (wl_data_device: the keyboard-focused client). `restore_owned_selection(OwnedSelection) -> u64`
  marks a restore `from_history`. The hook also fires from XWM `cleared_selection` and
  `clear_owned_selection`. An X11 owner's app id is the focused X11 window's class. A want for an
  unoffered type is dropped and the offer stays. `ProtocolError::Clipboard`, `panel_queue_with`.
* **L23 (wave 6, KIT.5).** `Painter::paint_under(under, frame, cx)` draws a surface's shadow behind it;
  `ColorManaged::inner()`, `ShadowElement::shadow()`; `render::shadow_coverage` (CPU model) is
  exported for KIT.14's checks. Blur is at least 0.5 physical px; a spread also grows corner radii;
  the shadow is not cut out under the card (a translucent card darkens it ~2%).
* **L24 (wave 6, KIT.8).** Press, drag and hover timing live in the host's `HostInput` (not in
  `WidgetState`). Tooltips: a hit opts in with `HitOpts.tooltip`; after 500 ms `ShellHost::tooltip()`
  names it and the owner draws it. Text fields are `Frame::text_stop`; `ShellKeys::Text` when one has
  focus; `ShellKeys::Secure` whenever a secure-band surface is open. Wallpaper-band presses are not
  swallowed (S1's desktop click path still runs). `Skarn::panel_ensure_layouts` lays out stale
  surfaces before pointer and key handling.
* **L25 (wave 6, KIT.9).** `BarZone` keeps a height per output name (the rect is computed on demand).
  `LastZone` holds the combined work area (layers plus strip), output-local. A refit republishes the
  IPC outputs topic. `panel_zone_sync()` is called from `panel_host_sync_surfaces` and the host's
  output handling.
* **L26 (wave 7, KIT.10).** `SliderSpec { .., knob_scale: Option<f32> }`, `SliderSpec::new(value)`; the
  owner tweens the knob with `knob_scale(&mut AnimState, ctx, id, now)` (widgets have no clock, and
  `WidgetState` has no `anim`). The slider's focus ring surrounds the whole slider (a moving ring
  damaged two places per drag step). `panel_button(frame, ctx, id, r, &ButtonContent, &PanelButton)`;
  `PanelButton { open, enabled, level, opts: HitOpts, highlight: 32, padding: 12 }`, `level` from
  `panel_button_anim` (`Motion::BUTTON`); `ButtonContent` labels carry their `Font`
  (`PanelTheme::font(PanelText::Glyph/Caption)`). `RowContent` adds `icon: Option<RowIcon>`,
  `icon_size`, `trailing_width` (owner-measured), `selected`, `enabled`, `focusable`.
  `tabs(labels, current)` / `tabs_fitted(.., measure, max_w)` return rects, ids from `tab_id(group, i)`.
  `badge_count` draws nothing at 0; the bell's count is `ButtonContent::GlyphCaption`, not a badge.
* **L27 (wave 7, KIT.11).** `MenuStack::open(host, model, place, output, parent: Option<ShellId>, now)`;
  `MenuKind::Submenu(Option<MenuModel>)` (None = pending "…"); `MenuOutcome::Opened(path)`;
  `MenuInput { Activation, Key, Dismissed }`; `set_model`, `owns/levels/root/size/layout/revision`
  for delegation. `menu(frame, ctx, measure, model, open)`. The root menu keeps the keyboard and
  `ShellHost::key_target` routes keys to the newest `OnOpen` child. Host change for every panel
  surface: an arrow key that moves no focus is also queued through `take_keys`.
  `tooltip_size(text, theme, measure, max_w)`, `tooltip(frame, ctx, Arc<RichText>)`; the owner (CMP.1)
  shows the tooltip surface. Menu cards have no border (the shadow draws the edge).
* **L28 (wave 7, KIT.12).** `WidgetState::selected: HashMap<WidgetId, usize>` and `Frame.virtuals`.
  Pastes are drained with `Skarn::take_pastes() -> Vec<(ShellId, String)>` beside `take_keys`;
  `read_selection_text` returns bool. `entry(frame, ctx, measure, id, r, edit, placeholder, focused)`
  and `secret_entry` take a `&mut TextMeasure`. `SecretEdit::take(&mut self) -> Result<Secret,
  SecretError>` (A27, via `Secret::from_page`). `TextEdit::field_key -> Option<FieldKey { Edit, Paste,
  Copy, Cut }>`, `EditKey::{Select(Motion), SelectAll}`. `VirtualList` is vertical only. The
  calendar is one focus stop (a 42-cell `VirtualArea`, `cell_id`, `cell_date`, `cell_index`) with
  English weekday headings.
* **L29 (wave 7, KIT.13).** Anchors come from `ShellSource::anchors(id) -> Vec<AnchorSpec>` (a widget or,
  with `widget: None`, the whole surface); the host ORs in its seat states. `Panel::anchors(&self,
  output)` reads the last layout; `Skarn::panel_anchors(&mut self, output)` lays out stale surfaces
  first and is what TEST.2 and CMP.1 call. `Anchor { key, rect, label, state }`, `AnchorState` a
  struct of bools with `names()`. The test source gains `TestSurface::Blank`.
* **L30 (wave 7, TEST.4).** The harness clock cannot drive Skarn's `Clock<Monotonic>`: it counts from
  the host's `hovered_since` and calls `hover_tick` at that instant plus the rest time (test-only
  `advance_clock`, `hovered_since`). `add_output_scaled(name, size, loc, scale)`, with `add_output`
  delegating at 1.0. `FakeHelper`: `remove(ObjectRef)`, `image(id, usage, w, h, rgba)`,
  `expect_hello()` / `hello(services)`, `ready(statuses)` sends `Status`es and a `Done` (L10). The
  module is `#![allow(dead_code)]` until the CMP tests use it.
* **L31 (wave 8, TEST.2).** `ErrorCode::NoPanel` (`no-panel`) for `panel-layout` and `panel-stats` with
  the panel off (`set-wall-clock` still answers `{}`). `panel-layout` also lists `toasts: [{kind,
  rect}]`; `bar` is null whenever the bar band does not show; popups, toasts and anchors only for
  bands that show; a popup's `kind` is the key of its first surface anchor (so every popup and toast
  must list one). `PanelHelperStats` gains `version` and `domains: BTreeMap<String, DomainStats
  {synced, stale, objects}>`, `AuthHelperStats` gains `version`. Service names: `pipewire`,
  `logind`, `status-notifier-watcher`, `polkit-agent`, `calculator`, `sleep-lock`, the rest
  kebab-case; values add `starting`, `taken:<pid>`/`taken:unknown`. e2e client:
  `TestCtl::{panel_layout, panel_stats}`, `PanelLayout::{anchor, popup}`, `Anchor::{is, centre}`
  (output-local), `PanelStats::frames_of`. Without a GPU `layouts` moves only via `panel-layout` or input.
* **L32 (wave 8, CMP.1).** `PanelUi` (src/panel/component.rs) is the one `ShellSource`; `Component`,
  `PanelPopup`, `PopupId`, `Cx { world, config, open }` (no `model`: components copy what they need in
  `Component::model_changed(&PanelModel, &World)`), `World`, `Intent { Helper, Action, Launch,
  TogglePopup, ClosePopup, Menu, Watch }` (no `Auth`/`Spawn`; CMP.14/15 add arms), `BarPaint`.
  Popups register via `Component::popup(&PopupId, &Cx)` and `button_of`; `PanelPopup::key` returns
  `(used, intents)` and an unused Esc closes. Menus: `Intent::Menu { owner, model, output, anchor }`,
  answered by `Component::menu_outcome`; menu levels have no anchors yet. `panel_apply` runs at every
  `panel_host_flush` (a no-op under a stand-in); `panel_ui_tick` from `panel_wall_tick` and
  `panel_set_wall_clock`; `pub fn ShellHost::wake()`. `panel_ui_refresh` does **not** take the core's
  transient events: the first consumer (CMP.9 or CMP.14) takes them and fixes the tests that read
  `panel_take_changes`. `DeskView` uses skarn_ipc's `Window`/`Workspace` (no caps_lock yet);
  `panel_desk_dirty` only flags and wakes. The workspace pills and clock are stand-ins in a marked
  section of bar.rs, for CMP.4 and CMP.3 to replace (keep the `clock` key and its `wall_wants`).
  `World::handled_elsewhere(Service)` feeds "Handled by another program". `PanelHarness::{anchors,
  anchor, anchor_point, click, hover}`. Preview scenes `panel-bar`, `panel-bar-hover` (hovers the
  launcher); src/ui/preview.rs's helpers are `pub(crate)`.
* **L33 (wave 9, TEST.1).** Panel sessions set `VK_DRIVER_FILES` (the machine's ICD manifests) and
  `XCURSOR_PATH`, since the private `XDG_DATA_DIRS` hides them; implicit Vulkan layers are not
  loaded there. One password for the lock and polkit: testkit's `TEST_PASSWORD`
  (`skarn_e2e::dirs::PANEL_PASSWORD`). No e2e/src/pipewire.rs (testkit's `PrivatePipeWire`).
  `SKARN_PANEL_PROC` and the fixture dirs are set only when TEST.3's fixtures exist. Overrides
  `SKARN_E2E_PANEL_HELPER`, `SKARN_E2E_AUTH`. Extras: `Session::{stop_skarn, leftover_processes}` and
  accessors for the fakes (`logind`, `polkit`, `agent_helper`, `pipewire`); `logs_contain` prefixes
  their records (`logind: `, `polkit: `, `agent-helper: <user> <cookie> <Verdict>`). skarn-auth is
  undumpable, so its environ cannot be read. `cargo test -p skarn-auth` rebuilds it without
  test-seams, so panel sessions need `make e2e-build` first. Fixed in skarn-auth: the runtime lacked
  `enable_time()`, so the polkit agent panicked at start while skarn-auth still showed as running.
* **L34 (wave 9, CMP.2).** `panel-toggle` for a popup no component provides answers `unsupported`
  (`feature = "panel-<popup>"`), `{output}` on success, `no-such-output` without a bar. Stand-in arms:
  `lock` → "lock" (CMP.14), `volume`/`toggle-mute` → "audio" (CMP.10), `media` → "media" (CMP.11,
  via `mpris_command`, stop → Pause); dialogs replace `Clipboard | Wallpaper | Power =>
  PanelToggle::NotYet` in `panel_toggle_action`. `volume`'s `change` is a string only. The panel
  layer's binds are `BindOrigin::Default`; `panel_default_bind_table()` feeds binds and lint.
  Super+Space is covered by a seat-harness test with a stub launcher (`StubLauncher`) until CMP.7.
* **L35 (wave 9, CMP.3).** Host change: `ShellHost::key` also queues Home, End, Page Up, Page Down when
  they move no focus. `bar::button` is `pub(super)`. The calendar popup keeps its highlighted date
  itself (a popup cannot write `WidgetState`). The grid's weekday headings stay the kit's English
  constants; `[panel] first_weekday` is not honoured (the kit grid is Monday-first). Extra anchors
  `calendar:{header, month, previous, next, today}`. A popup opened by a click takes the keyboard at
  the next host flush (tests: one `h.turn()`). `BarScene::{open_popup, open_tooltip, layer}` and a
  `Layers` painter in the preview; `clock::{iso_week, local_date}` for CMP.11.
* **L36 (wave 9, CMP.4).** A pill's hit and its `pill:<n>` anchor cover the 4 px gap after it (not
  the last). The slot is the settled total width; `draw_bar` shares it out by the tweens (the slot
  never resizes mid-switch). A gone pill's tween stays in the surface's `AnimState`.
* **L37 (wave 9, CMP.5).** `DeskView::icons: BTreeMap<String, IconSource>` (the titlebar's chain);
  no `application-x-executable` fallback (an empty cell); minimised-only apps get a 40 % veil of the
  bar colour. `capture_refresh` calls `panel_desk_dirty`. The component converts its bar-local rects to
  output coordinates for menus (a RefCell); CMP.8 also made `Intent::Menu` with an empty anchor open
  above the originating widget. The overflow popup snapshots its groups (no `desk_changed` on
  popups). Anchors `task:<key>`, `task-overflow`, `task-overflow-popup`. The fixture apps have
  desktop actions; `panel-bar` counts 1 + 4 + 4 + 1 + 1 hits (launcher, pills, apps, bell, clock).
* **L38 (wave 9, CMP.8).** `Intent::{TrayActivate, TrayMenuEvent, MenuModel, CloseMenu}`;
  `MenuStack::replace_model` (keeps levels whose paths survive; `set_model` closes all) and
  `MenuStack::anchors(id)` (`menu`, `menu:item:<node>`), which `PanelUi::anchors` returns for menu
  levels. `Component::helper_events(&[PanelEvent], &World) -> Vec<Intent>` runs every refresh; the
  tray filters with `tray::takes`. `Component::watch() -> WatchSet`, joined with the last
  `Intent::Watch` (`PanelUi.watch`) in `panel_apply`: prefer it. Menus open at once with the pending
  row; stale cells are drawn by the tray (50 % via a veil for theme icons); no access keys; Clicked
  then MenuClosed are separate requests. Not done: the "helper outdated" `!` cell, `card_active` on
  a cell whose menu is open, re-requesting evicted images.
* **L39 (wave 9, CMP.9; merge).** The UI takes **every** transient event in `panel_ui_refresh` and
  gives each to `Component::panel_event` / `PanelPopup::panel_event`, then to `helper_events`;
  tests read `Skarn::panel_take_heard` (cfg(test)). CMP.8's `Skarn::panel_take_events(filter)`
  stays in the core, unused. `World.changed: DomainSet`; `Intent::{NotifInvoke, OpenUrl}`;
  `UiSurface::Toast`. The toast line repaints per logical pixel; suppression hides toasts; restacks
  do not animate; the history has no Delete key; toasts are placed from `theme.bar_height`. Anchors
  `toast:<id>[:close|:action:<key>|:age]`, `notifications[:dnd|:clear]`,
  `notification:<id>[:age|:close|:action:<key>]`.
* **L40 (wave 10, KIT.14).** The host's own preview scenes (`host-bar`, `host-damage`, `host-popup`,
  `host-toasts`, `host-fullscreen`) use a stand-in source in src/panel/host/preview.rs (the test
  source is cfg(test)). e2e/tests/kit.rs holds K-1…K-5 and K-7 on `SessionBuilder::panel()`; K-7 skips
  without `SKARN_E2E_VALIDATION=1`. Opening a popup damages the whole output once (every element
  behind it changes z-index). `PreviewOutput::{output, model}` and `matches_pixel` are `pub(crate)`.
* **L41 (wave 10, TEST.3).** `SKARN_PANEL_PROC` points at a per-session copy (`PanelDirs::proc`) whose
  `stat` and `stat.next` swap after each read (an inotify thread), so CPU reads move; the first sample
  after a watch starts is None. Fixture apps: `fixture-app` (actions "New Window", "New Green Window"),
  `firefox`, `org.kde.konsole`. `clip-get` prints JSON `{mimes, mime, bytes, text}`; `bus-owners`
  writes `NAME none` atomically. The fixture loader test is panel-helper/tests/e2e_fixtures.rs.
* **L42 (wave 10, CMP.14).** The internal lock: `UiSurface::Lock(output)`, `PanelUi.lock: LockScreen`,
  `Panel.idle`; keys reach it as `KeyAction::LockUi` when the secure band is open (no `KeyFilter`
  field), with only BackSpace repeated by keycode, so no `UiKey` copies of secret text are kept. No
  `LockView.internal`. The field always shows dots. A PAM info line on an unlocking attempt becomes a
  notification after the unlock (PAM's text). The panel-off switch is deferred in
  `apply_panel_config` and re-applied in `finish_unlock` (`panel_lock_apply_deferred`). Caps Lock is
  read from the keyboard's modifier state (no `DeskView.caps_lock`). `LockScreen.deaf` (cfg(test))
  keeps core-only sleep-lock tests from locking. Idle polls every min(lock, screen-off), at least 1 s.
  `lock` answers ok when locked or already locked, `unsupported`/`auth` when refused. Anchors `lock`,
  `lock:{field, clock, error, caps}`; panel-layout reports `internal: true`.
* **L43 (wave 10, CMP.10; merge).** `Intent::{SetControl, ReleaseControl, Dropdown}` (the one control
  pair: CMP.6's `Intent::Control` was folded into `SetControl` at the merge);
  `Skarn::{panel_ui_set_control, panel_open_dropdown}` in mixer.rs; `World::controls` from
  `panel_controls_shown`; `PanelPopup::next_change` (popups animate). The bar always has the mixer
  button (panel-bar counts 1 + 4 + 4 + 1 + 1 + 1 hits; `panel-bar-hover` hovers it). Changing a
  volume unmutes. Fixture audio: sinks 40/41/43, source 42, streams 50 (Firefox, pid 1000)/51/52,
  cards 30–32. A focused slider cannot be stepped from the keyboard. Painter quirk: equal texts
  share a texture, so a label changing to another label's text damages both (**amended by L58**: it
  also left the old picture on screen; every texture primitive now has its own buffer).
* **L44 (wave 10, CMP.7).** The launcher keeps its own selection and grid scroll (the field is its
  only focus stop; Tab moves nothing, panes by Ctrl+Tab or click). `Intent::{CopyText, WebSearch}`,
  `PanelPopup::take_intents()`. `apply.rs`: an `OnOpen` popup focuses its first text field; Ctrl+V /
  Shift+Insert in a popup field reads the selection; a popup's own menus are placed in card
  coordinates. No calc debounce: one question out at a time, the newest asked next. The kit's
  `entry` composites over translucent tiles. Anchors: popup kind `launcher`, `launcher:search`,
  `launcher:app:<AppId>.desktop`, `launcher:result` (the copy text), `launcher:web`,
  `launcher:pane:<…>`, `launcher:empty`. The fixture has 40 apps; favourites dolphin, firefox, a
  missing id. The web row starts the real `xdg-open`: tests must not click it.
* **L45 (wave 10, CMP.13).** The wallpaper picker is a panel popup with `Place::Cover` and its own
  35 % scrim (not an S1 dialog), so it appears in captures. `PopupId::WallpaperPicker`,
  `PanelPopup::{place, opened}`; `Skarn::panel_wallpaper_poll` per turn from `panel_refresh` starts
  the band's fade. The picker keeps its selection itself and has no text stop (so no Ctrl+V). A card
  edge, not a shadow. Components should emit the same elements in every state (transparent when
  off): adding or removing elements damages the whole output. Anchors `wallpaper:<rel_path>`,
  `wallpaper-picker:{search, status}`.
* **L46 (wave 10, CMP.6).** `ShellSource::thumbnail(&self, key, &CaptureState)` and
  `ShellScene::with_thumbnails`; `PanelUi.task_preview` (a `ThumbSet` at 30 fps,
  `MAX_THUMBNAIL_FPS = 30`, `thumbs::PICKER_FPS`); `panel_task_preview_sync` at the end of
  `panel_apply`. Captures show the placeholder, so PN checks of thumbnails read the display.
  Matching (tasks/matching.rs): pid ancestry, Flatpak/desktop id, binary/name, media name.
  `fixtures::with_task_media`. Anchors `task-preview[:window|:volume|:mute|:player]:<id>`.
* **L47 (wave 11, KIT.15).** docs/UI-KIT.md (new, the kit and the panel host as built) and a
  "Translucent panels" bullet in docs/HDR.md (numbers from a PQ/gamma-2.2 model at 203 nits, not from
  a render). `ToastStack`'s `allow(dead_code)` is gone. Several kit modules still carry blanket
  `allow(dead_code)` whose reasons are gone (row, grid, list, layout, time, menu, host `NoContent`,
  place `SUBMENU_OVERLAP`): a clean-up. DOC.1's docs/PANEL.md should link to UI-KIT.md.
* **L48 (wave 11, CMP.11).** The control centre (clock card with the seconds ring, weather over ten
  bundled SVGs in data/weather compiled in with `include_bytes!`, media card, four dials) and the power
  grid (`PopupId::PowerGrid`, a `Place::Cover` popup with its own scrim, so it is captured and only the
  toggled output shows it). `Intent::Lock { then: Option<PowerAction> }`: Lock calls
  `lock_internal(LockReason::PowerGrid)`; Sleep/Hibernate call it with `LockReason::Sleep` and send
  `Power(Suspend)` at once (the sleep lock covers the gap); Refused sends nothing. Reboot needs two
  presses within 3 s; a Challenge tile shows "Needs authentication" as a caption (popups have no tooltip
  path). The arc and the needle come from one whole degree of the eased value. `media` acts on the
  first playing player, else the first (docs/IPC.md says "the last that played": DOC.1 fixes it); with
  no player it is ok and does nothing. The seek slider uses `SetControl(ControlKey::Seek)`.
  `fixtures::with_control_centre(model, mono)` (later Upserts). `World.wall.mono` is refreshed every
  `panel_apply`. The Nerd Font codepoints are from memory: check them with the font. Scenes
  `panel-control-centre` (800 px tall output) and `panel-power`; `panel-bar` counts 13 hits.
* **L49 (wave 11, CMP.12).** The clipboard manager is a popup at the pointer (`PopupId::Clipboard`,
  `Place::AtPoint`, `World.pointer`, output-local logical, set by `panel_toggle_popup` for
  keyboard-opened popups), so it is captured; a 1 px ring, no shadow. Up/Down/PgUp/PgDn move the
  selection, Tab reaches nothing (L44), Home/End edit the field. Thumbnails the LRU evicted are not
  re-requested (no intent for `panel_want_images`); a failed restore is only logged. The default bind is
  `Super+V` (04 D16; A5's text says `Super+C`). A tall card flips upward and pins to the top margin.
  Anchors `clipboard`, `clipboard:{search, wipe, status, hint}`, `clipboard:entry:<ClipId>`.
* **L50 (wave 11, CMP.15).** The polkit dialog is a modal-manager `Dialog` (`ModalOwner::Polkit`,
  `Outcome::Polkit`, `Panel.polkit: PolkitUi` with a cfg(test) `deaf` flag, `panel_polkit_drain` at the
  start of `ui_apply`; its request is `polkit::Model`), so it is not a panel-host surface and has no
  panel-layout anchors. It draws with S1's opaque theme (the manager's 0x80 scrim, not 03's 35 %). The
  field is drawn by hand (no caret, no paste, no BackSpace repeat) and takes physical keys directly, so
  no `UiKey` copies of secret text are kept. The identity dropdown is inline. Closing on Authorised or
  Closed removes the owner (no PolkitCancel); Esc, Cancel and a refusal cancel. skarn-auth ends a request
  after three failures. Not done: "polkit: Taken" in the control centre. TEST.8's scenario reads
  `h.state.panel.polkit.model()` in process or the overlay, with physical keys.
* **L51 (wave 12, TEST.5).** Goldens: `tests/golden/panel/<scene>-<scale>x.png` (63 PNGs = 21 scenes at
  1, 1.5, 2; SDR only, 8-bit RGB, ~2.75 MiB of the 3 MiB budget) and `manifest.json` (font digest over the
  faces the panel font, sans-serif, monospace and the Nerd symbols resolve to
  (`TextRenderer::font_digest`), the cosmic-text version from Cargo.lock, `FIXTURE_VERSION` in
  `src/panel/preview/golden.rs`). Each golden is cropped to the union of the scene's own prim rects plus a
  32 px margin; icon prims (grown by 1 px) are masked out. A channel step over 2 counts a pixel; a scene
  fails at over 0.2 % of pixels or any step over 48. A different font digest or cosmic-text skips the
  goldens with one line; `SKARN_PREVIEW_STRICT=1` makes that a failure. `--bless` and `--golden-dir` are
  parsed in `main.rs` (`preview_args`, `configure_goldens` through a `OnceLock`). A bless is its own
  commit with the PNGs looked at; bump `FIXTURE_VERSION` when the fixture changes wholesale.
  Goldens depend on this machine's fonts (JetBrainsMono Nerd Font); PQ is covered by the model checks.
* **L52 (wave 12, TEST.6).** PN-1…6, 33, 34, 34b, 38…50, 52, 55 in `mod test6` of e2e/tests/panel.rs;
  e2e/README.md has a "Panel sessions (S2)" section. PN-46 counts 8…12 packets in 5 s (a sample is an
  Upsert and its Done: two packets). PN-1 blends over Skarn's clear colour (26,26,31), since
  `panel_desktop` only shows behind a wallpaper picture. PN-39's gate part is DEL.2's. `SessionBuilder`
  gains `bus_service`, `skarn_env` and `without_helper_wait`.
* **L53 (wave 12, TEST.7).** PN-7…21, 23, 24, 53, 54 in `mod test7`. **Bug found and fixed:** the panel
  helper published `Prefs` as an upsert, so Skarn's Prefs replica was never `synced` and the chosen
  wallpaper never showed in a real session; `PrefsStore::publish` now sends a snapshot
  (panel-helper/src/services/prefs.rs). **Amendment to L49:** the clipboard default bind is `Super+C`
  (`PANEL_DEFAULT_BINDS`, config.example.toml, docs/IPC.md, 04 A14), not `Super+V`. PN-19 matches the
  stream by application name (a native client's pid is the test process's; `object.serial` is the
  panel's id, not `TestStream::node_id()`); a `TestStream` run from a child process of the window would
  exercise the pid path. `e2e-probe layer --background --fill`. Scenarios run at 1280×720, scale 1,
  wall clock frozen at 14:05:10.
* **L54 (wave 12, TEST.8).** PN-22, 25…32, 35…37, 51 in `mod test8` (13 scenarios, including
  `panel_idle_locks_and_blanks` and `panel_polkit_fake_authority`); the power tiles go to the fake
  logind only. **Harness bug fixed:** the panel session's lock PAM stack used `auth required pam_exec.so`,
  which answers a wrong password with PAM_SYSTEM_ERR ("System error"); it is now
  `auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet <script>`, `auth requisite
  pam_deny.so`, `auth required pam_permit.so`, then the account line (as auth/tests/pam.rs).
  e2e/src/quickshell.rs still has the old shape. `SessionBuilder::skarn_alone` runs a copy of Skarn's
  binary where no helper sits beside it (PN-36). PN-37's state string is `unavailable:not-installed`.
  Skarn's own "Locking is unavailable" notice goes through the portal's `skarn_notifier_v1`, so with
  `panel = true` and no portal it is dropped although the panel helper owns the notification name
  (follow-up: route to the panel's history). PN-29 cannot read the dialog's label (no anchors, no test
  socket hook); PN-31's "Handled by another program" line is not drawn. PN-32 scans the session's text
  files and skips the harness's `pam/check-password` and Skarn's debug echo of test-socket `type`
  requests; process memory is not scanned.
* **L55 (wave 13, FIX.1; unplanned).** The control centre's clock card draws "Polkit: Handled by another
  program" at its foot, left-aligned under the date block in caption style, and exposes the anchor
  `control-centre:polkit` only while `World::handled_elsewhere(Service::Polkit)` holds (the text element
  is always emitted, empty otherwise, L45); this closes L50's "Not done" and 03 §6.12's `[revisit]`. New
  test-socket verb `dialog` (error `no-dialog`), reply `{title, message, dots, line: null | {text,
  error}}`: the dot COUNT only, never text; e2e `TestCtl::dialog()` and `Session::dialog()`; PN-29
  asserts the message and "Authentication failed, try again" through it. e2e/src/quickshell.rs's
  `pam_config` has the corrected stack. **Not done:** routing Skarn's own notifications (refused lock,
  sleep-lock info) to the panel when no portal is bound: `Skarn::notify` only reaches the portal's
  `skarn_notifier_v1`, the helper owns `org.freedesktop.Notifications`, and `panel-proto`'s `Req` has no
  request to post one; it needs a `Req::Notify`, a helper handler and a fallback in `Skarn::notify`
  (a wire change: a package of its own). PN-36/PN-37 keep `.portal()`.
* **L56 (wave 13, DOC.1).** docs/PANEL.md, docs/S2-TTY-CHECKLIST.md (27 rows P1…P27; P12 and P15 are
  marked DESTRUCTIVE; Reboot and Shut down are pressed once and never confirmed), and updates to
  README, ARCHITECTURE (the panel section; thumbnails 15 fps for the picker, 30 for hover previews),
  WORKSPACES (the panel's key layer), IPC (`media` acts on the first playing player, else the first
  listed; Super+C), config.example.toml. WORKSPACES' caffeine example moved from Super+C to Super+I.
  Tests `every_s2_key_is_in_the_example_and_in_the_guide` and
  `the_guide_lists_no_panel_key_that_does_not_exist` (src/panel/config.rs) keep the key lists equal.
  PN-46's open-phase bound is 8…30 packets (was 8…12): with all 58 panel scenarios running at once other
  domains' first answers land in the window (14 and 22 were seen; alone it reads about 10); the strict half
  (no packet from 1.5 s after the control centre closed) is unchanged.
  Open clean-ups: the blanket `allow(dead_code)` of L47; the "no component provides a popup" note in
  IPC.md's `panel-toggle` row is unreachable now; `first_weekday` accepted but not honoured (L35).
* **L57 (fix wave, after the user's first real-hardware test 2026-09-30).** FIX.2 (icons cut off):
  `TextRenderer::render_inked` keeps a glyph's ink where it overhangs its advance box (the panel's Nerd
  Font glyphs were cut at the image edge: 318 of 448 test renders lost ink); `Painter::text` aligns the
  advance box and draws the texture hanging off it (`Texture.origin/advance`, `text_box`); `square()` no
  longer overhangs a clip by one physical pixel at fractional scales; a non-square icon is centred on a
  transparent square, not stretched (`squared()`). This amends 02's "physical length of the shorter side".
  The user's panel font is monospace (Noto Sans Mono) and no Symbols Nerd Font is installed, so glyphs fall
  back to JetBrainsMono Nerd Font (non-Mono, overflowing the advance); "Symbols Nerd Font Mono" would give
  the intended metrics. FIX.3 (tray): the helper already became a host of a foreign
  StatusNotifierWatcher (`Mode::Foreign`); the panel drew the "handled elsewhere" alert cell whenever the
  cells were empty and the watcher `Taken`: the cell, its glyph, anchor and tooltip are gone (an empty tray
  takes no room, no divider); PN-40 asserts it. **Amends L38.** FIX.4 (clock): the popup follows the
  Quickshell port's design: bold 28 px `HH:MM:SS` ticking each second while open, the full date, a
  year-progress block ("Day N of 365/366", `NN.N%`, a 6 px track), a divider, a month row with chevron
  buttons (the title returns to the current month), the grid with an accent `W` and week column (36 px, 6 px
  gap), 30 px cells, dimmed neighbour days and a rounded accent today cell; the card is 344 px wide; the
  Today button is gone (Home stays). **Amends L35:** anchors `calendar:{header, time, year, month,
  previous, next}`, no `calendar:today`; the kit calendar's week numbers are accent-coloured.
  FIX.5 (audio): **partly fixed.** `changed_volume(Lower)` counts down from the slider's top when the
  volume is above `max_volume` (130 % lowered gives 95 % at max 100, not 125 %; **amends L43**); a slider
  drag keeps its grab offset (no jump under the pointer); the scale is cubic end to end (already so).
  The user's "goes up to 130 %" is not confirmed as either; the likeliest cause is a sink left above 100 %
  by another tool. **The profile click has no found fault** (the compositor test passes from the tab click
  to `Req::SetProfile`; the pod is `Profile{index, save=true}`; no fake card with profiles exists in the
  private graph, so a real switch is untested); helper failures are dropped (`ReplyTarget::None`), so a
  real failure is invisible; debug lines `audio: card N to profile M` and SetVolume were added.
  Follow-ups: a testkit fake card device with profiles; surface helper `Failure`s for SetProfile,
  SetMute, SetDefault, SetVolume (a toast); `ECHO_WINDOW` (250 ms) may be short for hardware volumes.
  Goldens were re-blessed (tests/golden/panel, 2.94 MB of 3 MiB).
* **L58 (fix wave, S2.FIX.6: the mixer slider, from the user's real graph).** The slider's numbers were
  right; the popup's *pixels* were not. Root cause: the painter cached a texture by content and gave every
  primitive of that content the one buffer, so two elements of a frame had one id (the output's "100%" and
  the input's or a stream's "100%"; two "Off" dropdowns; one icon in two rows). The damage tracker follows
  an element by id and remembers one place per id: when one of the two changed, the old picture was not
  redrawn, and the "1" of "100%" stayed under "30%" ("130%", "190%") until the popup was drawn afresh. The
  user's real graph has a source at 100 %, so dragging the output through 100 % did it. Nothing caught it:
  the preview's pixel check models fills, not text, and the one damage check moved 45 % to 65 %.
  `Painter::buffer` gives each texture primitive a buffer of its own, kept while it is drawn from the same
  texture (`Painter.buffers`, swept with the rest); `Texture` holds the pixels (`Arc<Image>`) and a token.
  **Amends L43's quirk.** Preview checks (`panel-mixer-*`): a drag from 100 % to 50 % and a card's profile
  switched, each frame the tracker's incremental draw against a fresh full draw of the same elements (SDR
  within one level, HDR within 16 half-float steps); the first failed at all six outputs before the fix.
  The compositor tests at 2560 x 1440 (scales 1 to 2.5, top 100 and 150 %) show press, drag, release and the
  echo window are right: a press on the knob keeps the value, the label follows the pointer and never
  exceeds the top. Helper: `Volumes` no longer takes an empty `channelVolumes` array (the mono 1.0 beside
  it then read as 100 %), a `Route` event that leaves the volumes out keeps the route's (`keep_volumes_of`),
  and a route with none falls back to the node's `Props` (`preferred_volumes`); tested with pods shaped as
  the user's `pw-dump` (both `Props` objects in every order). `CardParams` (profiles, active, routes) is
  the pure part of a card; a profile PipeWire marks unavailable is refused with a reason (Off and the
  active one never are; the mixer does not list them either, 03 §6.7.3); after `SetProfile` the helper
  asks for the `Profile` param at once instead of only waiting for the subscription. Failures: the helper
  logs `audio: the <what> request failed` at info; Skarn warns for a reply that fails when nobody waits
  (`ReplyTarget::None`) and for a refused control value. **Not found:** why a real profile click showed
  nothing (the compositor test from click to echo to card row, dropdown and Mixer tab passes; the ghost
  of L58 could hide a label change but was not shown to for the log's clicks); a private PipeWire cannot
  make a card with profiles, so the real `Profile` echo stays untested.
* **L59 (fix wave, S2.FIX.7: the slider "goes back to 100 %" after a release).** Skarn's side is cleared by
  test: at 2560 x 1440 (scales 1, 1.5, 2) a drag from 100 % to 11 %, a 300 ms hold, the release and a hand
  wandering across the popup send nothing after the release but the last dragged value once, with the
  sink's echo immediate, 1, 3 and 20 frames late or swapped, with the release batched between motions of one
  frame and with a stream leaving the popup mid-drag; the model, label and button settle on the released
  value; the `volume` action after it steps from that value. The sends after a release in the user's log (a
  smooth climb of +0.03 per frame to the stale 100 %) can only come from pointer motion with the drag still
  active (`Controls` sends only what a `SetControl` put there, and only a drag, a wheel notch or the action
  make one), so that release never reached the host; the log cannot say why (a mouse or touchpad that held
  the button, a tap-and-drag lock), and the mixer now logs each drag's start and end at debug (`mixer: a drag
  of node N starts`, `... ended`) to settle it on the next recording. **Found and fixed:** (a) the helper
  preferred a card-backed node's route volumes over its own `Props` whatever arrived last, so when PipeWire
  echoed a write in the node's `Props` only, the model kept the route's old value for good and the slider
  snapped back to it when the echo window ended (`Volumes.heard`, `preferred_volumes`: the newer of the two
  wins; tested with seven echo orders of the real pods); (b) the mixer popup read a `DragMove` with no drag
  begun as the start of one (a stray motion after the release took the volume from the pointer) and dropped a
  `DragEnd` while the audio was stale, leaving the control held (its own value shown for good): only a press
  starts a drag and an end always lets go. Neither is proved to be the user's cause; (a) is the one that shows
  as "goes back to where it was".

---

## 1. Global rules

### 1.1 Threading: nothing blocks the compositor loop

S1 §1.1 holds unchanged: the main thread never waits for a client, a disk, a child, another thread,
the GPU or a helper. For S2 in particular:

* **The links** to both helpers are non-blocking `Generic` sources, level-triggered, with a read
  budget of 256 frames, 2 MiB and 16 image fds per dispatch (01 §4.3); decoding is bounded; batches
  apply only in `panel_refresh`.
* **No pixel of a foreign image is decoded or copied on the main thread** (A8): images are mapped
  and uploaded in bands of ≤ 4 MiB per frame.
* **Fonts**: the shell's paths never join the font loader (`src/decor/mod.rs:718-724`); they draw
  provisionally until it is ready (02 §4.1).
* **Local time offsets** and theme icons are computed on `skarn-ui-raster` (02 §5.3, §10.4).
* **Spawns** (launches, `xdg-open`) happen on the main thread like every spawn.

| Thread | Owner | Blocks on |
|--------|-------|-----------|
| `skarn-ui-raster` (lazy, nice +5) | KIT.3 | icon themes, bundled SVGs, CPU downscales, `/etc/localtime` |
| `skarn-panel-img` (lazy) | CORE.3 | `mmap` + copy of clipboard-restore memfds > 4 MiB into `Arc<[u8]>` |
| font loader (S1) | S1 | fontconfig; polled, never joined by the shell (KIT.1) |
| skarn-panel-helper: tokio current-thread, `panel-pw` (PipeWire), a blocking pool of 4 | HLP.1, HLP.6 | D-Bus, PipeWire, files, decoders, `qalc`, `curl` |
| skarn-auth: tokio current-thread, `skarn-auth-pam` | AUTH.1 | PAM (one attempt at a time), the polkit agent-helper |

**Per-turn work** gains one step (01 §2.4, CORE.2), after `idle_refresh` and before `ipc_refresh`
(`src/backend/mod.rs:363-366`):
`… → workspace_protocol_refresh → idle_refresh → panel_refresh → ipc_refresh → …`. It returns at
once when the panel is off or nothing is dirty; otherwise it applies staged `Done`s, expires
requests, rebuilds the `DeskView` if a hook marked it dirty, calls `panel_ui_refresh` once, sends
`Watch` and pending controls, and flushes both links.

### 1.2 Security

* **Untrusted data never reaches Skarn unparsed-by-the-helper**: images arrive decoded (A8),
  markup as spans (A9), menus as bounded trees, all validated against 01 §5.7; a violation is a
  protocol error that restarts the helper; Skarn never panics on helper input (PROTO.1's fuzz
  target).
* **Secrets** travel only Skarn → skarn-auth in `Secret` (zeroed, redacted `Debug`, 01 §6.5); the
  kit's `SecretEdit` never reallocates and never enters a cache (02 §4.5, §12.11); no secret in any
  log at any level (PN-32).
* **What captures show** (screenshots, screencasts, the picker's thumbnails):

| Surface | Band / host | Captured | Over fullscreen |
|---------|-------------|:--------:|:---------------:|
| Wallpaper | wallpaper band (below the background layer) | ✓ | – |
| Bar | bar band | ✓ | – |
| Toasts | toast band | ✓ | – |
| Popups, menus, tooltips, task previews | popup band | ✓ (a preview's thumbnail shows its placeholder) | ✓ while open |
| Clipboard manager, power grid, polkit dialog, wallpaper picker | S1 modal manager (overlay) | – | ✓ |
| Lock screen (all of it) | secure band (overlay) | – (a locked output captures as the lock colour, L3) | ✓ |

* **Input to the secure band, the polkit dialog and the power grid is physical only**: synthetic
  input (IPC actions, the virtual devices, the typist) never reaches them (02 KR-22, 03 §1.3,
  S1 §1.2's gate).
* **Only a PAM success unlocks** the native lock, for its generation (03 §6.11.1); there is no
  `unlock` action; a client locker cannot take over an internal lock unless skarn-auth has failed
  (A11, 03 §6.11.1).
* **D-Bus names** are claimed with `DoNotQueue`, never `ReplaceExisting` or `AllowReplacement`
  (01 ARC-12); no D-Bus activation file is installed for any Skarn name (04 D12).
* **The panel helper** runs under Landlock with `no_new_privs` (01 §9.3, plus A17's favourites
  directory), both applied on the main thread before any other thread exists (A28);
  **skarn-auth** is non-dumpable, with no core dumps, its secrets in locked, undumpable pages
  (A27; no `mlockall`), a reduced environment and no `no_new_privs` (`unix_chkpwd` is setuid, 01
  §8.4); its test seams exist only with the cargo feature `test-seams`, which `make install`
  refuses (04 D8).
* **Launching** is Skarn's, audited at `info` (A7); links and web searches open only `http`,
  `https` and `mailto` through `xdg-open` as an argv.
* **Activation tokens** are minted by Skarn only for a click or key on its own UI (01 ARC-9).

### 1.3 Configuration

S1 §1.3's conventions hold (`#[serde(default, deny_unknown_fields)]`, `Serialize` mirroring
`Deserialize`, line and column in every error, a bad value fails the file, one `Config` field and
one `--check-config` line per table, a commented section per table in `config.example.toml`). The
S2 tree (defaults; ranges and messages are 04 §1.2–§1.4's):

```toml
[general]
panel = false

[panel]
position = "bottom"                   # the only value in S2
height = 46                           # 32…96
font = "JetBrainsMono Nerd Font"
font_size = 13.0                      # logical px, 8…32
outputs = "all"                       # or ["DP-1", …]
workspace_pills = true
clock_format = "%H:%M"
clock_tooltip_format = "%H:%M:%S"
date_format = "%d/%m/%Y"
first_weekday = "monday"
polkit_agent = true
sandbox = true                        # Landlock for skarn-panel-helper

[panel.launcher]
search_url = "https://duckduckgo.com/?q=%s"
favourites_file = ""                  # "" = $XDG_STATE_HOME/skarn/panel/favourites.json
terminal = ""                         # "" = xdg-terminal-exec; shell words
calculator = "auto"                   # auto | qalc | builtin | off
currency_rates = true

[panel.weather]
enable = true
place = ""
# latitude = 59.33                    # both or neither
# longitude = 18.07
units = "celsius"
refresh_minutes = 15
ip_location = true

[panel.notifications]
enable = true
history_size = 200
history_days = 7
toast_min_seconds = 4.0
toast_max_seconds = 20.0
honour_app_timeout = false
critical_in_dnd = true

[panel.clipboard]
enable = true
persist = true                        # U7
history_size = 500                    # 1…1000
max_item_mib = 32
ignore_apps = ["org.keepassxc.KeePassXC"]
record_sandboxed = true

[panel.wallpaper]
enable = true
folder = "$XDG_PICTURES_DIR/Wallpapers"   # the user's config: "/mnt/HDD/Pictures/Wallpapers"
fill = "cover"                        # cover | contain | stretch
transition_ms = 400

[panel.mixer]
max_volume = 100
step = 5

[panel.tray]
enable = true

[panel.system_monitor]
gpu = "auto"                          # auto | nvidia | amd | none

[idle]                                # S1's table gains:
lock_after = 300                      # panel on only; 0 = never
screen_off_after = 600

[lock]                                # S1's table gains:
pam_service = "skarn-lock"
# pam_config_dir = "/path"            # unset: the system's PAM directory
lock_on_sleep = true
lock_on_logind_request = true

[decorations]                         # A4: accent, panel_*, and Breeze Dark titlebar defaults
```

* **Reload** follows 04 §1.6 through `apply_panel_config(&old, &new)` and the hook
  `on_panel_config_changed(&PanelConfigDiff)` (CFG.3); helper-facing keys are re-sent as
  `PanelHelperConfig`/`AuthHelperConfig`; `sandbox` and `polkit_agent` apply at the next helper
  start; a `favourites_file` moved to another directory restarts the panel helper when `sandbox`
  is on (A28). Turning the panel off while the native lock holds is deferred to the unlock.
* **`--check-config`** prints 04 §1.7's lines (with `sandbox=` on the `panel` line), the helper
  paths, the font, `qalc`, folder and PAM annotations (the PAM file that will be used, A10's
  development-tree fallback included), and the conflict notes (CFG.4), plus a note when a `[binds]`
  entry overrides one of the panel's default chords (CMP.2, A5).
* **Nothing writes the user's config.** The user's own values (for the TTY checklist) are in DOC.1's
  migration section: `[general] panel = true`, `[panel.wallpaper] folder =
  "/mnt/HDD/Pictures/Wallpapers"`, the rofi `Super+Space` bind removed.

### 1.4 Actions and binds

S1 §1.4's vocabulary gains A5's five actions:

| Action | Fields | Class | Semantics owner |
|--------|--------|-------|-----------------|
| `lock` | – | session | CMP.14 (the arm and `lock_internal`); refused per A11 |
| `panel-toggle` | **`popup`**, `output` = `"focused"` | window | CMP.2 (arm), each component (its popup); `input-blocked` while locked |
| `volume` | **`change`** (`"+N"`, `"-N"`, `"N"`), `target` = `"output"` | window | CMP.10 |
| `toggle-mute` | **`target`** = `"output"` | window | CMP.10 |
| `media` | **`command`** (`play-pause`, `next`, `previous`, `stop`) | window | CMP.11 (the preferred player, 03 §6.8.5) |

The panel's default layer is A5's table. `skarn msg panel-toggle launcher` works through S1's
parser. The actions are `bindable()`; none is pointer-only.

### 1.5 Naming

* **Packages** `S2.<AREA>.<n>` (A1); branches `pkg/S2.<AREA>.<n>` from `panel` (A25).
* **Wire types are 01 §6's** (A6). The components' working names map as follows:

| 03 §7 name | 01 / contract name |
|------------|--------------------|
| `AppEntry`, `desktop_id`, `ObjId` | `App`, `AppId`, typed ids |
| `Req::Launch` → `Reply::Spawn` / `Reply::Activated` | `Skarn::panel_launch` (A7); `Req::DbusActivate` |
| `Req::SetFavourite { desktop_id, on }` | `Req::SetFavourite { app, favourite }` |
| `Req::Calc { seq, query }` → `Event::CalcResult` | `Req::Calc { generation, query }` → `Answer::Calc(Option<CalcResult>)` |
| `TraySecondaryActivate`, `TrayContextMenu` | `TrayActivate { kind: Secondary \| ContextMenu }` |
| `MenuOpen` → `Reply::Menu(MenuNode)`; `MenuAboutToShow` | `MenuOpen` → `Answer::Menu(MenuTree)`; `MenuEvent { event: Opened }` → `Event::MenuChanged` |
| `mnemonic: Option<u16>` | `access_key: Option<char>` |
| `Event::Notified` | `Event::NotificationArrived` |
| `NotifSettings { dnd }` | `Prefs { dnd, wallpaper }` |
| `sender_pids` | `sender_pids`: PROTO.2 replaces 01's single `sender_pid` (below) |
| `AudioStatus` | `Service::Audio`'s `ServiceState` |
| `Player` fields `can_*`, `position_at_mono_ms` | `PlayerCaps` bitflags, `PositionSample.sampled_mono_us` |
| `Mpris { cmd: SetPosition }` | `MprisSetPosition { track, position_us }` |
| `Stats { gpu, vram_used, … }` | `Stats { gpu: GpuStats }` |
| `ClipPick` → `Reply::ClipData` | `ClipboardRestore` → `Answer::ClipboardContent` |
| `ClipDelete`, `ClipWipe` | `ClipboardDelete`, `ClipboardWipe` |
| `ToHelper::ClipboardOffer { sensitive }` | `ToHelper::ClipboardOffered` (never sent for a sensitive offer, A21) |
| `Req::Power(PowerVerb)` | `Req::Power { action: PowerAction }` |
| `Req::LockedForSleep`, `Req::SetLockedHint` | `ToHelper::SleepLockReady { cookie }`, `ToHelper::LockState { locked }` |
| `Event::PrepareForSleep`, `Event::LockRequested { reason }` | `Event::SleepImminent { cookie }`, `Event::LockRequested` |
| `ToHelper::Visible(PopupSet)` | `ToHelper::Watch(WatchSet)` |
| `ToHelper::Outputs`, `Event::WallpaperImage` | `Req::WallpaperDecode` (A23) |
| `ToAuth::LockBegin`/`Respond`/`Cancel`, `FromAuth::Prompt`/`Message`/`Done` | `ToAuth::UnlockTry`/`UnlockRespond`/`UnlockCancel`, `FromAuth::UnlockPrompt`/`UnlockInfo`/`UnlockResult` (A10) |
| `ToAuth::PolkitSelect`, `FromAuth::PolkitDone` | `ToAuth::PolkitStart { req, identity }`, `FromAuth::PolkitResult`/`PolkitCancelled` |
| `PanelActivation` | `ShellActivation` (02 §7.1; CMP re-exports it) |
| `PanelPopup` (03 §5.3) | CMP's trait; the host sees it through `ShellSource` (02 §7.1) |

  Where 03 §6 names a helper message, read the right-hand column.
* **The notification sender's pid.** 01's `Notification.sender_pid: Option<u32>` is one pid; 03's
  window matching needs the pid's ancestors. PROTO.2 adds `sender_pids: Vec<u32>` (the pid, then
  its ancestors up to 8, from the helper, as 01 §7.3.5 does for players) to `Notification`; the
  single field is dropped.
* **Strings** are British (S1 §1.5); every user-visible string of the panel is in
  `src/panel/strings.rs` (03 C29).
* **Test names**: scenarios `PN-n` and `K-n` (A14); preview scenes 04 §2.5's `panel-*` names.

### 1.6 Shared interfaces

Names and owners are binding; bodies follow the design doc.

**Hooks (`src/hooks.rs`, append-only bodies).**

| Hook | Created by | Called from | Bodies added by |
|------|-----------|-------------|-----------------|
| `on_output_added`, `on_output_removed` (exist, `:219`, `:230`) | S1 | unchanged | KIT.7 (bars, surfaces), CORE.3 (image sizes, the wallpaper decodes), CMP.1 (desk dirty) |
| `on_output_power_changed` (`:175`) | S1 | unchanged | KIT.7 (visibility), CORE.5 (the sleep lock's check), CMP.1 |
| `on_lock_changed` (`:186`) | S1 | unchanged | KIT.7 (close popups, the secure band), CORE.2 (`LockState` to both helpers), CMP.1 |
| `on_modal_changed` (`:197`) | S1 | unchanged | KIT.7 (close popup chains) |
| `on_window_opened`, `on_window_changed`, `on_window_closed`, `on_focus_changed`, `on_workspaces_changed`, `on_focused_output_changed` (exist) | S1 | unchanged | CMP.1 (`panel_desk_dirty`); `on_focus_changed` also KIT.8 (a keyboard-holding shell surface that lost the focus closes, A26) |
| `on_config_reloaded` (`:265`) | S1 | unchanged | none (CFG.3 calls `apply_panel_config` from `try_reload_config`) |
| `on_panel_config_changed(&PanelConfigDiff)` | CFG.3 | CFG.3 (`apply_panel_config`) | CORE.2 (helpers on and off, `Config` messages), KIT.7 (surfaces, theme, zone, the clock's resolution), CMP.1 (the bar's contents); the default-bind layer needs no body (`compile_binds` reads `Panel.enabled`) |
| `on_panel_service_changed(Service, &ServiceState)` | CORE.2 | CORE.2 (`panel_refresh`) | CMP.1 ("Handled by another program") |
| `on_clipboard_changed(&ClipboardOwner)` | CORE.4 | `SelectionHandler::new_selection` (`src/selection.rs:515`), `XwmHandler::new_selection` (`src/xwayland.rs`), `Skarn::set_owned_selection` (`src/selection.rs:480`) | CORE.4 |

**Functions other areas call.**

| Provider | Items | Consumers |
|----------|-------|-----------|
| CFG.1 | `Panel { enabled, config, stats }`, `PanelConfig` and its tables, `ConfigPath`, `ClockFormat::resolution()`, the `[decorations]` keys, `PanelStats` (A30) | every S2 area; KIT.7, CORE.2 (increments), TEST.2 (the verbs) |
| CFG.2 | `IdleConfig::{lock_after, screen_off_after}`, `LockConfig::{pam_service, pam_config_dir, lock_on_sleep, lock_on_logind_request}`, `pam_dir_safe` | CMP.14, CORE.5, AUTH.1 (the same check, its own copy) |
| CFG.3 | `apply_panel_config`, `PanelConfigDiff`, `PanelConfig::{helper_config, auth_config}`, `From<config::WallpaperFill> for proto::WallpaperFill` (A6) | CORE.2, CORE.3, KIT.7 |
| PROTO.1 | `wire`, `BuildId`/`BUILD_ID`, `Secret` on `SecretPage` (A27), `testing::Peer`, `AsyncLink` | CORE.2, HLP.1, AUTH.1, TEST.4, KIT.12 |
| PROTO.2 | the catalogue of 01 §5–§6 with A6's changes (`WallpaperFill` included), `Validate`, `fds()`, `PanelHelperConfig`, `AuthHelperConfig` | everyone on either side of a link |
| CORE.1 | `src/helpers::{HelperSupervisor, HelperSpec, RestartPolicy, find_binary}`, `GateWaiter`, `Skarn::startup_gate_ready` | the portal, CORE.2, CORE.5, CFG.4 |
| CORE.2 | `PanelCore` (`model`, `services`, `auth_state`), `Skarn::{panel_take_changes, panel_request, panel_set_control, panel_release_control, panel_set_watch, panel_status, set_panel_enabled}`, `PanelEvent`, `ReplyTarget`, `attach_for_test` | CMP.*, TEST.2, TEST.4 |
| CORE.3 | `Skarn::panel_want_images`, `ImageSizes`, `Skarn::panel_wallpaper(output) -> WallpaperImages { sharp, blurred }` (A23) | CMP.13, CMP.14, KIT.3 (releases) |
| CORE.4 | the feed; `Skarn::panel_clipboard_restore(ClipId)` | CMP.12 |
| CORE.5 | `Skarn::{panel_unlock, panel_unlock_respond, panel_unlock_cancel, panel_polkit_start, panel_polkit_respond, panel_polkit_cancel, panel_can_lock, panel_sleep_lock_ready}`, `PanelEvent::{Unlock, Polkit, LockRequested, SleepImminent}` (A11) | CMP.14, CMP.15 |
| CORE.6 | `Skarn::{panel_launch, panel_open_url, panel_web_search, panel_copy_text, panel_tray_activate, panel_notification_invoke}` | CMP.5, CMP.7, CMP.8, CMP.9 |
| KIT.1 | `Font { family }`, `FontFamily`, `Theme::panel`, `PanelTheme`, `LayoutCx`, `TextMeasure`, `Row`, `PaintCx`, `PainterSet` | KIT.*, CMP.* |
| KIT.2 | kit `RichText`/`Span`, `Prim::{Paragraph, Dots}`, `FontFamily::Glyphs` | CMP.9, CMP.14, CMP.15 |
| KIT.3 | `ImageStore::{define, forget, take_releases, get}`, `ImageKey`, `ImageLimit`, `ImageError`, `ImageSource::BundledSvg`, `Prim::Image`, async `Prim::Icon` | CORE.3, CMP.* |
| KIT.4 | `Shape`, `Paint`, `Caps`, `Prim::Shape` | CMP.11 |
| KIT.5 | `Prim::Shadow`, the shadow element of KIT.7's `SurfaceSpec.shadow` in the host scene (KIT.5 itself) | KIT.11, the host |
| KIT.6 | `Tween`, `Ease`, `AnimState`, `Quantised`, `Transition`, `WallClock::{now, set_resolution, want_at, set_override}`, `WallTime`, `Resolution`, `WallClockOverride` (A15), the `set-wall-clock` parsing and `TestCtl::set_wall_clock` (A13) | KIT.7, CMP.*, TEST.* |
| KIT.7 | `ShellHost`, `SurfaceSpec` (with `shadow: Option<ShadowStyle>`), `Band`, `Place`, `ShellSource` (with `wall_wants`, A15), `WallWants`, `ShellActivation`, `ToastStack`, `Visible`, `secure_drawn`, `Skarn::panel_wall_tick`, the effect of `set-wall-clock`, the test `ShellSource` (`src/panel/host/tests.rs`, A12) | KIT.5, KIT.8, KIT.13, KIT.14, CMP.* |
| KIT.8 | `PointerTarget::Shell`, `KeyboardFocusTarget::Shell`, `KeyAction::Shell`, the popup grab, `Skarn::end_client_grabs` (A26) | CMP.*, CMP.14 |
| KIT.9 | `BarZone`, `Skarn::work_area` with the strip, `refit_maximized` | S1 placement, the IPC |
| KIT.10–KIT.12 | the widgets of 02 §12, `MenuModel`/`MenuStack`, `SecretEdit::take` (on a `SecretPage`, A27), `Skarn::read_selection_text` | CMP.* |
| KIT.13 | `Panel::anchors(output) -> Vec<Anchor>`, `ShellHost::widget_rect`, anchors on KIT.7's test `ShellSource` | TEST.2, CMP.1 (the harness's anchor helpers), CMP.* |
| CMP.1 | `Component`/`PanelPopup`, `Intent`, `PopupId`, `Cx`, `DeskView`, `Skarn::{panel_apply, panel_ui_refresh, panel_desk_dirty}`, `src/panel/fixtures.rs`, `src/panel/preview.rs`, `PanelHarness::{anchors, click, hover}` (A12) | CMP.*, TEST.5 |
| CMP.2 | the five actions in `skarn_ipc::Action`, the panel default layer in `compile_binds`, the `--check-config` note over it (A5) | every component (arms): CMP.10, CMP.11 (through CMP.10), CMP.14 |
| CMP.14 | `LockPhase::Internal`, `Skarn::{lock_internal, unlock_internal}`, `KeyAction::LockUi`, `PowerCause::Idle`, the handling of `SleepImminent` and `LockRequested` (A11) | CMP.11, CMP.15 |
| TEST.2 | the verbs `panel-layout`, `panel-stats` (reading CFG.1's `PanelStats`, A30) | the harness |
| TEST.4 | `FakeHelper`, `FakeAuth`, `PanelHarness` with `click_at`, `hover_at`, `key` (A12) | CMP.* tests |
| TKIT.1 | `skarn-testkit`: buses, PipeWire, the fakes | HLP.*, AUTH.2, TEST.1, TEST.3 |
| TEST.1 | `SessionBuilder::{panel, pipewire, bus_services_dir, startup}`, `Session::{panel_layout, panel_stats, set_wall_clock, anchor, click_anchor, restart_skarn, helper_pid, logs_contain, system_bus_address}` (`set_wall_clock` passes through to KIT.6's `TestCtl::set_wall_clock`, A13) | KIT.14, TEST.6–TEST.8 |

### 1.7 Testing conventions

S1 §1.7 holds. For S2:

* **Layers** (04 §2.1): unit tests beside the code; the helpers' crate tests on private buses
  (`skarn-testkit`); the in-process `PanelHarness` (A12); `--ui-preview` scenes with the CPU model,
  the damage invariants and (TEST.5) goldens, under real Vulkan validation; the headless e2e
  (`make e2e`); the user's TTY checklist (§3.2) for real PAM, polkit, PipeWire devices, NVML, KMS,
  sleep and tray apps.
* **Every drawing package** runs `--test-renderer` and `--ui-preview` under the validation layer
  with S1 §1.7's variables: no `VUID-`, no hazard line.
* **Scenario map** (A14): 01's PH-1 = PN-3/PN-4, PH-2 = PN-14, PH-3 = PN-52, PH-4 = PN-33, PH-5 =
  PN-13, PH-6 = PN-20, PH-7 = PN-25 + PN-32, PH-8 = PN-29, PH-9 = PN-28, PH-10 = PN-23, PH-11 =
  PN-19, PH-12 = PN-50 + PN-55, PH-13 = PN-40. 03's names: `panel_bar_reserves_zone_and_draws` =
  PN-1, `panel_off_draws_nothing` = PN-3, `panel_state_verb` = TEST.2's acceptance,
  `panel_super_space_opens_launcher` = PN-9, `panel_volume_action_without_audio_is_unsupported` =
  PN-53, `panel_clock_shows_injected_time` = PN-7, `panel_workspace_pill_switches` = PN-12b,
  `panel_task_*` = PN-12, `panel_launcher_launches_entry` = PN-9, `panel_launcher_calc_copies` =
  PN-10, `panel_launcher_web_search` = PN-11, `panel_tray_activate_and_menu` = PN-13,
  `panel_toast_then_history` = PN-14 + PN-17, `panel_notification_action_invoked` = PN-14,
  `panel_no_toast_over_fullscreen` = PN-16, `panel_mixer_sets_stream_volume` = PN-19,
  `panel_control_centre_weather_from_fixture` = PN-21, `panel_media_play_pause` = PN-20,
  `panel_power_grid_reboot_needs_two_presses` = PN-22, `panel_clipboard_history_and_restore` =
  PN-23, `panel_wallpaper_set_and_drawn` = PN-24 + PN-54, `panel_lock_unlock_with_pam` = PN-25 +
  PN-32, `panel_idle_locks_and_blanks` = PN-26, `panel_polkit_fake_authority` = PN-29,
  `panel_idle_renders_nothing` = PN-43, `panel_fullscreen_hides_bar_and_toasts` = PN-5 + PN-16,
  `panel_helper_crash_keeps_panel` = PN-33. 02's K-6 = PN-51.
* **Owners:** TEST.1 PN-0; TEST.6 PN-1…PN-6, PN-33, PN-34, PN-34b, PN-38…PN-50, PN-52, PN-55;
  TEST.7 PN-7…PN-21, PN-23, PN-24, PN-53, PN-54; TEST.8 PN-22, PN-25…PN-32, PN-35…PN-37, PN-51;
  KIT.14 K-1…K-5, K-7. A failing owed scenario is reported to the lead, who opens a fix package in
  the owning area.
* **The e2e rules are §0.5 item 3.** `SKARN_E2E_VALIDATION=1` covers panel sessions.
* **Test seams** (read once at start; none grants what a same-uid process could not do already,
  01 §9.1; all documented in `docs/PANEL.md`):

| Variable | Read by | Effect |
|----------|---------|--------|
| `SKARN_PANEL_HELPER`, `SKARN_AUTH_HELPER` | Skarn (CORE.1) | binary paths, like `SKARN_PORTAL`; relative to Skarn's start directory, never `PATH` |
| `SKARN_PANEL_OFFLINE=1` | panel helper | no network request of any kind |
| `SKARN_PANEL_WEATHER_URL`, `SKARN_PANEL_GEO_URL`, `SKARN_PANEL_GEOCODE_URL`, `SKARN_PANEL_RATES_URL` | panel helper | fixture URLs; a URL set here may be `file://` or `http://127.0.0.1` (01's `SKARN_PANEL_TEST_URLS` is implied by setting one) |
| `SKARN_PANEL_GPU_STATS=<command>` | panel helper | run through `sh -c` per sample, printing `util,used_mib,total_mib` (S1's `QS_SKARN_GPU_STATS`, `e2e/src/quickshell.rs:57-58`) |
| `SKARN_PANEL_PROC=<dir>` | panel helper | `stat` and `meminfo` from this directory instead of `/proc` |
| `SKARN_PANEL_QALC=<path \| none>` | panel helper | the `qalc` binary, or none |
| `SKARN_AUTH_POLKIT_SOCKET`, `SKARN_AUTH_POLKIT_HELPER` | skarn-auth, **only built with `test-seams`** | a fake agent-helper socket or binary; ignored otherwise (04 D8). 01's `SKARN_AUTH_PAM_DIR` does not exist: tests use `[lock] pam_config_dir` |

### 1.8 Formatting, lanes, branches, commits, done

S1 §1.8 holds with §0.5's lessons and A25's branch. **Lanes** each have their own
`CARGO_TARGET_DIR=/mnt/HDD/Projects/Skarn/target/lanes/<lane>`, deleted when the lane's last
package merges. **Commits**: a short imperative subject, a prose body, and the `Co-Authored-By`
trailer the session's system reminder gives. **Done** (every package): its acceptance passes;
`cargo check --workspace --all-targets`, `cargo test --workspace` and `cargo clippy --workspace
--all-targets --all-features` are clean (the e2e suite is gated out of them); drawing packages keep
`--test-renderer` and `--ui-preview` green under validation; every key it adds is in
`config.example.toml` and `skarn --check-config config.example.toml` passes; a package that owns
scenarios runs `make e2e` and its scenarios and those already on `panel` pass. Skarn links against
libseat (package `seatd`): a missing `-lseat` is an environment problem, not the package's.

---

## 2. Work packages

### 2.0 Rules

* Ids are `S2.<AREA>.<n>` (A1; the prefix is left out below). The drafts' ids are kept where a
  package survives; §2.5 maps every draft id, including the ones merged away. "Depends on" forms a
  DAG; "(files)" marks an order imposed only by a shared file.
* **Parallel rule** (S1 §2.0): two packages may run at the same time only if they edit no common
  file, except a file that is append-only (A) for at least one of them. Two packages that both
  restructure a file never run together; they merge in the order the hot-file table lists them.
  Where a restructuring package and an (A) package share a wave, the restructuring one merges first
  and the (A) one rebases onto it. `[H]` marks hot files in the table; (A) marks an append-only edit
  (a `mod` line, a field and its constructor line, a hook body, a `run_action` arm, a
  `--check-config` line, a `config.example.toml` section, a dependency line, a slot in the bar, a
  scene in the preview file, a scenario in an e2e file).
* **Every merge is gated on `cargo check --workspace --all-targets`** (§0.5).
* Acceptance names the lowest layer that proves it (S1 §1.7). "Seat harness" means TEST.4's
  `PanelHarness` on `src/input/seat_tests.rs` (A12).

### 2.1 The package table

| Id | Package | Files | Depends on | Lane | Acceptance |
|----|---------|-------|------------|------|------------|
| CFG.1 | `[general] panel`; `src/panel/mod.rs` with `Panel { enabled, config }` and the `Skarn::panel` field (A2); `[panel]` and every sub-table (A3, 04 §1.2); `ConfigPath` (the `PathEnv` extension); the `[decorations]` keys and Breeze Dark defaults, `Theme::accent` from `accent` (A4); `--check-config` lines; example sections; `Serialize` derives; `src/panel/stats.rs` with the whole `PanelStats` and the `Panel.stats` field (A30) | `src/panel/{mod,config,stats}.rs` (new), `src/config/mod.rs` [H], `src/decor/mod.rs` [H], `src/ui/kit/mod.rs` (A: the accent line and the tests pinning the old defaults), `src/screenshot/config.rs` (A), `src/state.rs` (A), `src/main.rs` (A), `config.example.toml` (A) | — | `config` | 04 §2.3's config and decorations rows with A3's keys (every default, every bound and the next value refused with line and column, `position = "top"` refused, one of latitude/longitude refused, `search_url` rules, `ClockFormat`, `ConfigPath`, unknown keys in every sub-table); the A4 defaults; `Theme::new` takes `accent`; `skarn --check-config config.example.toml` passes and lists every key; the JSON round trip of the example passes; `PanelStats::default()` serialises to 04 §2.2.1's shape with every counter zero; `--ui-preview` passes under validation (the dialogs' new accent) |
| CFG.2 | `[idle] lock_after`, `screen_off_after`; `[lock] pam_service`, `pam_config_dir` with `pam_dir_safe`, `lock_on_sleep`, `lock_on_logind_request` (A3, A10) | `src/power.rs` [H], `src/lock.rs` [H], `config.example.toml` (A), `src/main.rs` (A) | CFG.1 (files) | `config` | 04 §2.3's `[idle]`/`[lock]` rows; `PamService` charset; the unsafe-directory cases (group-writable, another owner) |
| CFG.3 | Reload: `apply_panel_config(&old, &new)`, `PanelConfigDiff`, the hook `on_panel_config_changed`; `PanelConfig::{helper_config, auth_config}` building PROTO.2's structs, the `WallpaperFill` mapping (A6) | `src/panel/config.rs`, `src/config/mod.rs` (A: one call in `try_reload_config`), `src/hooks.rs` (A), `Cargo.toml` (A: the proto dependency), `Cargo.lock` (A) | CFG.2, PROTO.2 | `config` | diff unit tests (each key lands in 04 §1.6's class; equal configs give an empty diff); `helper_config()` of the example equals a hand-written value; postcard round trip of both structs; each `fill` value maps to its `WallpaperFill` |
| CFG.4 | The conflict lint and `--check-config`'s annotations (helpers found, font, `qalc`, wallpaper folder, the PAM file that will be used with A10's development-tree fallback); the panel-chord note is CMP.2's, appended to this file (A5) | `src/config/lint.rs` (new), `src/main.rs` (A) | CFG.3, CORE.1 | `config` | 04 §2.3's lint rows (`env FOO=1 qs -c skarn` matched, `sh -c 'waybar'` not; nothing with the panel off); the example's output has one line per table in 04 §1.7's order; the PAM annotation names `/etc/pam.d/skarn-lock`, a development tree's `data/pam/skarn-lock` (a temp tree laid out as `target/<profile>/`) or `missing` |
| PROTO.1 | `panel-proto/` (`skarn-panel-proto`, edition 2024): `wire` (framing, fds over rustix, reassembly, limits), `BuildId`/`BUILD_ID` build script, `common`, `Secret` on `SecretPage` (A27), `testing::Peer`, feature `tokio` (`AsyncLink`) (01 §3.4, §4, §6.1) | `panel-proto/**` (new), `Cargo.toml` (A: member, `postcard`, `zeroize`), `Cargo.lock` (A) | — | `proto` | 01 §14.2 PROTO.1: frames 0 B … 4 MiB with 0…4 fds over a real SEQPACKET pair; every violation an error, never a panic; `BuildId` changes with a file under `src/`; `Secret`'s `Debug` redacted and its buffer zero after drop; a `SecretPage` is page-aligned, `mlock`ed when the limit allows (a refusal is not an error) and holds at most 1 KiB (a longer secret is a protocol error); a `cargo fuzz` target `decode_to_skarn` |
| PROTO.2 | The catalogue (01 §5–§6) with A6's changes (`PanelHelperConfig`, `AuthHelperConfig`, `Notification.sender_pids`, `WallpaperDecode.fill: WallpaperFill`), `fds()` per message, `Validate` with 01 §5.7's bounds | `panel-proto/src/{panel,auth,common,config}.rs` | PROTO.1 | `proto` | every variant round-trips; golden bytes for one instance of each (a reorder fails); every bound of 01 §5.7 has a passing and a failing case |
| CORE.1 | Generic supervision extracted into `src/helpers/` (01 §3.1); the portal uses it; `StartupGate` with `GateWaiter { Portal, PanelNames, AuthAgent }` and `startup_gate_ready` (A16) | `src/helpers/{mod,policy,process}.rs` (new), `src/portal/supervisor.rs` [H], `src/portal/mod.rs` [H], `src/main.rs` (A) | — | `core` | every existing `supervisor.rs` test passes unchanged; `find_binary` looks in three places, never `PATH`; `after_exit` with `fatal = [2]` does not restart on 2 and restarts on 3; the gate opens when every registered waiter reported, a failed or disabled waiter counts as reported, it opens at 2 s regardless, commands run once, waiters after it opened are ignored |
| CORE.2 | The panel core: `PanelCore` (01's `PanelState`, A2), `set_panel_enabled`, `start_panel`/`stop_panel`, the link source, staging, `panel_refresh` and its per-turn line (§1.1), `Requests`, `Controls` (the one latest-wins coalescer), `panel_status()`, `attach_for_test`, the hook `on_panel_service_changed`, the bodies of 01 §2.5 and of `on_panel_config_changed` (helpers on/off, `Config`), `PanelNames` in the gate, `src/panel/apply.rs` with an empty `panel_ui_refresh`; the link's `PanelStats` counters (A30); the panel helper's restart when `favourites_file`'s directory changes with `sandbox` on (A28) | `src/panel/core/{mod,link,model,requests,tests}.rs` (new), `src/panel/apply.rs` (new), `src/panel/mod.rs` (A), `src/backend/mod.rs` (A: three lines), `src/hooks.rs` (A) | CORE.1, PROTO.2, CFG.3 | `core` | 01 §13.2's in-process scenarios except images, clipboard and auth (handshake and build mismatch, atomic `Done`, the replica property over 10 000 random operations, stale then replaced without an empty state, one `panel_ui_refresh` per turn for 100 000 upserts, every protocol error kills the link through the policy, latest-wins and echo suppression, timeouts and hang detection); with `panel = false` no source is registered and no hook body runs past its first test; `packets_in`, `packets_out` and `max_apply_us` move as 04 §2.2.1 says; a `favourites_file` in a new directory restarts the fake helper only with `sandbox = true` |
| CORE.3 | Image glue (A8): `Image`/`ImageGone` into KIT.3's store, `ImageSizes` from output scales, `held_images`, `ImageRelease`, `ImageWanted`, `panel_want_images`, the wallpaper handles per output with both variants and `panel_wallpaper` (A23), the `on_output_added`/`on_output_removed` bodies; the `skarn-panel-img` copy worker | `src/panel/core/images.rs` (new), `src/panel/core/mod.rs` (A), `src/hooks.rs` (A) | CORE.2, KIT.3 | `core` | unit: an invalid memfd is a protocol error; evictions send `ImageRelease`; `held_images` in the next `Hello`; sizes follow the largest scale; a 64 MiB copy runs on `skarn-panel-img` (thread-name assertion); a set `Prefs.wallpaper` sends two `WallpaperDecode` per output size (sharp, and blurred at one eighth) with `fill`, an output resize sends both again, and the old images are released after the cross-fade; a `--ui-preview` case imports a fixture memfd and draws it at 1, 1.5, 2 into sRGB and PQ under validation |
| CORE.4 | The clipboard feed and restore (A21, 01 §6.3.9): hook `on_clipboard_changed` and its three call sites, filters, offers, pipes, `panel_clipboard_restore` into the owned selection | `src/panel/core/clipboard.rs` (new), `src/panel/core/mod.rs` (A), `src/hooks.rs` (A), `src/selection.rs` (A: two calls), `src/xwayland.rs` (A: one call) | CORE.3 | `core` | 01 §14.2 CORE.4 in the selection and seat harnesses: a Wayland source's bytes reach the fake peer through the pipe and Skarn holds no fd afterwards; a password-hint offer is never offered; `ignore_apps` honoured; a stale serial is dropped; a restored entry is readable by a data-control client and is not fed back; `new_selection` fires for data-control sources (else the handlers get the call, 01 §18) |
| CORE.5 | Auth glue: the auth link, `AuthState` (attempts, the polkit queue of ≤ 8, waiting while locked), the unlock and polkit API, `panel_can_lock` (A11), `PanelEvent::SleepImminent` and `panel_sleep_lock_ready` (A11), `PanelEvent::LockRequested`, `LockState`, `AuthAgent` in the gate | `src/panel/core/auth.rs` (new), `src/panel/core/mod.rs` (A), `src/lock.rs` (A: `lock_ready` exposed), `src/hooks.rs` (A) | CORE.2, CFG.2 | `core-auth` | in process with `FakeAuth`: the attempt timeline (60 s, the 90 s kill, fake clock); polkit requests queue and wait for the unlock; secrets zeroed after the send and absent from tracing at `trace`; after `panel_sleep_lock_ready`, `SleepLockReady` only once every output presented a locked frame (an S1 client locker in the seat harness, and a lock phase set directly in a unit test), at once when the session is unlocked, and 4 s after `SleepImminent` when nobody called it; `panel_can_lock` false for a missing binary, `Failed`, `Pam: Unavailable`, true in `Backoff` |
| CORE.6 | Launching (A7): `panel_launch` (argv, terminal prefix, D-Bus with fallback), `panel_open_url`, `panel_web_search`, `panel_copy_text`, token minting for tray and notification requests | `src/panel/core/launch.rs` (new), `src/panel/core/mod.rs` (A) | CORE.2 | `core-launch` | 01 §14.2 CORE.6: the child has `XDG_ACTIVATION_TOKEN` (the spawn harness of `src/activation.rs`'s tests); terminal prefix; a D-Bus failure falls back to argv; scheme allow-list; `a b&c` → `a%20b%26c` |
| HLP.1 | `panel-helper/` skeleton: entry checks, `--build-info`, logging, runtime, `AsyncLink`, handshake, names claimed before anything else (A16), publisher, service registry and status, panic restart, persistence, Landlock (+ the favourites directory, A17) and `no_new_privs` applied before any thread exists (A28), the `SKARN_PANEL_*` seams (§1.7) | `panel-helper/{Cargo.toml, src/{main,lib,link,publisher,persist,sandbox,logging}.rs, src/services/mod.rs}` (new), `Cargo.toml` (A), `Cargo.lock` (A) | PROTO.2 | `helper` | 01 §14.2 HLP.1 with `testing::Peer`: build mismatch → exit 2; handshake; a service panicking 4 times → `Unavailable{Failed}`; 10 000 upserts of 10 objects → ≤ 10 per batch; nothing sent in 60 s idle (fake clock); a write outside the allowed dirs fails under Landlock from the main thread, a `spawn_blocking` task and a thread started like `panel-pw` (skip without Landlock); every `/proc/self/task/*/status` shows `NoNewPrivs: 1`; persistence survives a kill between write and rename; `--build-info` prints the build id |
| HLP.2 | Apps catalogue, the desktop-entry parser, field codes, favourites, D-Bus activation, inotify rescan (no port import, A17) | `panel-helper/src/services/{apps,desktop}.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.1, TKIT.1 | `helper` | 01 §14.2 HLP.2 (parser cases, a temp `XDG_DATA_DIRS` snapshot, favourites persist, `Activate` with the token recorded by a fake on the private bus) |
| HLP.13 | The image pipeline: decoders with limits, scaling, premultiplying to ARGB8888 (A8), memfd sealing, `ImageId`, the helper's LRU, the 64 px blurred cover | `panel-helper/src/images.rs` (new), `panel-helper/src/lib.rs` (A), `panel-helper/Cargo.toml` (A), `Cargo.lock` (A) | HLP.1 | `helper-img` | 01 §14.2 HLP.13: fixtures (PNG, JPEG with EXIF rotation, WebP, BMP, SVG, SNI pixmap, `image-data` 3 and 4 channels); oversize and malformed inputs refused without a panic (`cargo fuzz` target `decode`); seals verified; equal pixels → equal id; output premultiplied |
| HLP.3 | Notifications server (01 §7.3.3) with `markup.rs` (A9) and `sender_pids` | `panel-helper/src/services/{notifications,markup}.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.13, TKIT.1 | `helper` | 01 §14.2 HLP.3; markup fixtures and a fuzz target `markup` (never panics; output text a subsequence of the input's); transient entries removed after 60 s and never persisted (A18) |
| HLP.4 | Tray watcher, host, dbusmenu (01 §7.3.4) | `panel-helper/src/services/{tray,dbusmenu}.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.13, TKIT.1 | `helper-img` | 01 §14.2 HLP.4 with `FakeSniItem` |
| HLP.5 | MPRIS (01 §7.3.5) | `panel-helper/src/services/mpris.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.13, HLP.8, TKIT.1 | `helper-media` | 01 §14.2 HLP.5 with `FakeMpris` (art over `https` through HLP.8's `http.rs` with a fixture URL) |
| HLP.6 | PipeWire audio (01 §7.3.6), a stream's pid from its client (A29) | `panel-helper/src/services/audio/{mod,pods}.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A), `Cargo.lock` (A) | HLP.1, TKIT.1 | `helper-media` | 01 §14.2 HLP.6 against `PrivatePipeWire`; A29's unit case from captured properties of a pipewire-pulse client (the app's `application.process.id`, not the daemon's `pipewire.sec.pid`) and of a native one |
| HLP.7 | Stats (01 §7.3.11) with `SKARN_PANEL_GPU_STATS` and `SKARN_PANEL_PROC` | `panel-helper/src/services/stats.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A), `Cargo.lock` (A) | HLP.1 | `helper-files` | 01 §14.2 HLP.7; sampling only while `Watch.STATS` |
| HLP.8 | HTTP through `curl`, weather, geolocation, caches (01 §7.3.7) | `panel-helper/src/services/{http,weather}.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.1 | `helper-net` | 01 §14.2 HLP.8 (a fixture server and `e2e/fixtures/open-meteo.json`; offline mode; stale cache; `http://` refused without a test URL variable) |
| HLP.9 | Calculator (01 §7.3.8) | `panel-helper/src/services/calc.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A), `Cargo.lock` (A) | HLP.8 | `helper-net` | 01 §14.2 HLP.9 |
| HLP.10 | Clipboard store (01 §7.3.9), persisted by default (U7) | `panel-helper/src/services/clipboard.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.13 | `helper-files` | 01 §14.2 HLP.10; the history survives a helper restart with `persist = true` and is emptied at start with `false` |
| HLP.11 | Wallpapers (01 §7.3.10) with `fill` (A23), the choice in `Prefs.wallpaper` (A17) | `panel-helper/src/services/wallpapers.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.13 | `helper-sys` | 01 §14.2 HLP.11 without the port import; `cover`, `contain`, `stretch` on a fixture |
| HLP.12 | logind: power (`interactive = false`, A19), the sleep inhibitor, session signals (01 §7.3.12) | `panel-helper/src/services/power.rs` (new), `panel-helper/src/services/mod.rs` (A), `panel-helper/Cargo.toml` (A) | HLP.1, TKIT.1 | `helper-sys` | 01 §14.2 HLP.12 with `FakeLogind` (calls with `false`) |
| AUTH.1 | `auth/` (`skarn-auth`): entry checks, `--build-info`, hardening (A27: secrets in locked pages, no `mlockall`), the PAM thread and attempts, `pam_start_confdir`/`pam_start`, the development-tree fallback (A10), `pam_dir_safe`, feature `test-seams` (04 D8) | `auth/**` (new), `Cargo.toml` (A), `Cargo.lock` (A) | PROTO.2 | `auth` | 01 §14.2 AUTH.1 with a test confdir (`pam_permit`, `pam_deny`, `pam_exec` sentinel, a two-prompt stack); `NoNewPrivs: 0`, dumpable 0; `VmLck` ≤ 64 KiB after 100 attempts and the 100th attempt still unlocks; the fallback is taken from a temp tree laid out as `target/<profile>/skarn-auth` with `data/pam/`, and not from any other path; `cargo tree -p skarn-auth` has none of `image`, `resvg`, `pipewire`, `fend-core`, `nvml-wrapper`; without `test-seams` `SKARN_AUTH_POLKIT_SOCKET` is ignored |
| AUTH.2 | The polkit agent (01 §8.3) | `auth/src/polkit/**` (new), `auth/src/lib.rs` (A) | AUTH.1, TKIT.1 | `auth` | 01 §14.2 AUTH.2 with `FakePolkit` and `FakeAgentHelper` on the private system bus |
| TKIT.1 | `testkit/` (`skarn-testkit`, A12): `PrivateBus::{session, system}`, `PrivatePipeWire` + `TestStream`, `FakeLogind`, `FakePolkit`, `FakeAgentHelper`, `FakeSniItem`, `FakeMpris`, `NotifyClient` | `testkit/**` (new), `Cargo.toml` (A), `Cargo.lock` (A) | — | `testkit` | each fake's own tests against an in-process client on a private bus; the system-bus fake refuses to start when `DBUS_SYSTEM_BUS_ADDRESS` would be `/run/dbus/system_bus_socket`; `FakeAgentHelper` follows polkit's line protocol as [HS §6] reads it |
| KIT.0 | `build.rs` globs `shaders/*.glsl` (02 KR-20); the include-check test | `build.rs` [H], `src/render/pipeline.rs` (A: the test) | — | `kit-core` | 02 §18 KIT.0 |
| KIT.1 | Kit generalisation (02 §3): `FontFamily`, `Theme` tokens and `Theme::panel`, `PanelTheme` (A4's names), `TextMeasure`, `LayoutCx`, `Row`, `text_ready` and the loader ping, `PaintCx` with opacity and offset, `PainterSet` | `src/ui/kit/{mod,paint}.rs` [H], `src/ui/kit/{layout,measure}.rs` (new), `src/panel/theme.rs` (new), `src/panel/mod.rs` (A), `src/decor/mod.rs` [H], `src/decor/text.rs` [H] | CFG.1 | `kit-core` | 02 §17.1's `Row`, measure-guard and painter rows; S1's `--ui-preview` unchanged but for A4's colours |
| KIT.2 | Text: the kit's `RichText` (no parser, A9), `render_paragraph`, link boxes, `Prim::Paragraph`, `Prim::Dots`, the `Glyphs` family, `has_family` | `src/ui/kit/text.rs` (new), `src/ui/kit/{mod,paint}.rs` [H], `src/decor/text.rs` [H] | KIT.1 | `kit-core` | 02 §17.1's secret rows; a paragraph preview scene |
| KIT.3 | Images and icons (A8): `skarn-ui-raster`, `ImageStore` with `ImageLimit`, banded uploads, `create_memory_texture`, `Prim::Image`, async `Prim::Icon` for every painter | `src/ui/kit/{raster,image}.rs` (new), `src/ui/kit/{mod,paint}.rs` [H], `src/decor/mod.rs` [H], `src/decor/icons.rs`, `src/render/upload.rs`, `Cargo.toml` (A: rustix `mm`, `zeroize`), `Cargo.lock` (A) | KIT.1 | `kit-core` | 02 §17.1's store rows with premultiplied fixtures and 01's per-use limits; an image preview scene; a cold icon lookup arrives through the worker, never `load_named` on the calling thread |
| KIT.4 | Shapes and gradients | `src/ui/kit/shape.rs` (new), `src/ui/kit/{mod,paint}.rs` [H] | KIT.1 | `kit-core` | 02 §18 KIT.4 |
| KIT.5 | The drop shadow (02 §6.2), and its element for a surface whose `SurfaceSpec.shadow` is set (KIT.7 draws nothing for it until then, A31) | `shaders/shadow.frag`, `shaders/prebuilt/shadow.frag.spv` (new), `build.rs` [H], `src/render/{pipeline,frame,selftest}.rs` [H], `src/backend/render_elements.rs` [H], `src/ui/kit/{mod,paint}.rs` [H], `src/panel/host/scene.rs` (A) | KIT.0, KIT.1, KIT.7 | `kit-core` | `--test-renderer`'s shadow case and `--ui-preview` under validation; the push block still 240 bytes; the host scene of a popup with `shadow` holds a shadow element behind the card and a tooltip without one holds none (unit; 02 §18 KIT.7's shadow check) |
| KIT.6 | Time: `Tween`, `Ease`, `AnimState`, `Quantised`, `WallClock` with A15's interface (`set_resolution`, `want_at`, `set_override`) and offsets on the worker, the realtime `timerfd` with `TFD_TIMER_CANCEL_ON_SET` (A15), the `set-wall-clock` parsing and `TestCtl::set_wall_clock` (A13) | `src/ui/kit/time.rs` (new), `src/ui/kit/mod.rs` (A), `src/backend/testctl.rs` (A), `e2e/src/testctl.rs` (A), `Cargo.toml` (A: rustix `time`) | KIT.3 | `kit-host` | 02 §17.1's time rows; the timer is armed at the next minute with nothing showing seconds, at the next second with `Second`, and at a `want_at` instant earlier than either (fake clock); a clock step (an injected `ECANCELED`) ticks at once and re-arms; an override uses the monotonic timer and `None` returns to the `timerfd`; the verb's parsing (both fields refused together) |
| KIT.7 | The host and the scene (02 §7, §11): `ShellHost`, bands in both branches and captures, the secure band (A10), `ToastStack`, visibility, painter sets per output, frame wishes, hook bodies; `Panel.clock`, `panel_wall_tick`, `wall_wants` and the resolution taken after each paint (A15); the effect of `set-wall-clock` (A13); `SurfaceSpec.shadow: Option<ShadowStyle>` drawn as nothing until KIT.5; the test `ShellSource` (A12); the host's `PanelStats` counters (A30) | `src/panel/host.rs`, `src/panel/host/{place,scene,timers,tests}.rs` (new), `src/backend/render_elements.rs` [H], `src/backend/{overlay,surface}.rs` [H], `src/capture/scene.rs` [H], `src/state.rs` (A), `src/hooks.rs` (A), `src/panel/mod.rs` (A), `src/backend/testctl.rs` (A) | KIT.1, KIT.6 | `kit-host` | 02 §18 KIT.7 (the shadow check is KIT.5's); a capture of a locked output built by the scene has no secure-band element (unit, L3); `set-wall-clock` moves `panel.clock.now()` and re-arms the timer (unit); a visible test surface wanting seconds switches the clock to `Second` and closing it back to `Minute`; `timer_wakeups`, `layouts`, `rasters`, `frames` and `last_damage` move as 04 §2.2.1 says; S1's capture tests and `--ui-preview` unchanged with the panel off |
| KIT.8 | Input (02 §9): `PointerTarget::Shell`, the order in `pointer_target`, swallowed buttons, the popup grab, drags, wheel, hover timers, `KeyboardFocusTarget::Shell`, the key filter's shell branch, synthetic refusal for the secure band; A26: `end_client_grabs` before a shell press and an `OnOpen` focus, and the `on_focus_changed` body that closes a surface whose focus was taken | `src/panel/host/{input,focus}.rs` (new), `src/panel/host.rs` (A), `src/panel/host/tests.rs` (A), `src/hooks.rs` (A), `src/input.rs` [H], `src/decor/mod.rs` [H], `src/state.rs` [H], `src/ui/kit/nav.rs` [H] | KIT.7 | `kit-host` | 02 §17.2 on the whole-compositor harness; 02 §17.1's key-filter rows; A26's three seat-harness cases (a client popup grab and a bar click, a client popup and a key-opened `OnOpen` popup, a window mapping while an `OnOpen` popup holds the keyboard) |
| KIT.9 | The exclusive zone (A22): `BarZone`, `work_area`, `refit_maximized` | `src/panel/zone.rs` (new), `src/layer.rs` [H], `src/panel/mod.rs` (A) | KIT.7 | `kit-zone` | area maths with and without a client bar's zone; K-2 (in KIT.14) |
| KIT.10 | Widgets I: slider, tabs, progress line, rows and panel buttons, badge | `src/ui/kit/widgets/{slider,tabs,progress,row}.rs` (new), `src/ui/kit/widgets.rs` (A) | KIT.1, KIT.8 | `kit-zone` | `slider_value`, tab fitting; preview scenes |
| KIT.11 | Widgets II: menus and `MenuStack`, dropdown (a menu, 02 Q9), tooltip widget | `src/ui/kit/widgets/{menu,dropdown,tooltip}.rs` (new), `src/ui/kit/widgets.rs` (A), `src/panel/host.rs` (A) | KIT.2, KIT.7, KIT.8 | `kit-menus` | seat-harness menu cases (open, submenu after 200 ms, Left closes, Esc chain, outside click); a menu preview scene |
| KIT.12 | Widgets III: virtual list and grid, calendar grid, entry with selection and paste, `SecretEdit` on a `SecretPage` (A27), `read_selection_text` | `src/ui/kit/widgets/{list,grid,calendar,entry}.rs` (new), `src/ui/kit/widgets.rs` (A), `src/ui/kit/text_edit.rs`, `src/ui/kit/nav.rs` [H], `src/selection.rs` (A) | KIT.2, KIT.3, KIT.8, CFG.3, PROTO.1 | `kit-lists` | 02 §17.1's calendar and secret rows; grid navigation over 10 000 items; paste in the harness |
| KIT.13 | Anchors (A13): `Panel::anchors`, `widget_rect`, anchors on KIT.7's test `ShellSource`, the `ShellActivation` queue exercised | `src/panel/host/anchors.rs` (new), `src/panel/host.rs` (A), `src/panel/host/tests.rs` (A) | KIT.8 | `kit-host` | the test source drives §17.2's and §17.3's cases; anchors of the test bar are exact at 1, 1.5, 2 |
| KIT.14 | The kit's and host's preview scenes (02 §17.3) and K-1…K-5, K-7 | `src/panel/host/preview.rs` (new), `src/ui/preview.rs` (A), `e2e/tests/kit.rs` (new) | KIT.5, KIT.9, KIT.10, KIT.11, KIT.12, KIT.13, TEST.1 | `kit-host` | the scenes under validation; `make e2e` passes K-1…K-5, K-7 |
| KIT.15 | `docs/UI-KIT.md`, the `docs/HDR.md` note on translucent panels (A20) | `docs/UI-KIT.md` (new), `docs/HDR.md` | KIT.14 | `kit-host` | review |
| CMP.1 | The framework (03 §5): `Component`/`PanelPopup`, `Intent` (with 01's `Req`, `ToAuth`, A6), `PopupId`, `Cx`, `DeskView` and its hook lines, `panel_apply`/`panel_ui_refresh`, `strings.rs`, the bar (03 §6.1), tooltips, `fixtures.rs`, `preview.rs` with the `panel-bar` scenes, "Handled by another program"; the anchor helpers of `PanelHarness` (A12) | `src/panel/{component,desk,strings,bar,tooltip,fixtures,preview}.rs` (new), `src/panel/apply.rs` [H], `src/panel/mod.rs` (A), `src/hooks.rs` (A), `src/ui/preview.rs` (A), `src/panel/testkit.rs` (A) | KIT.9, KIT.10, KIT.13, CORE.2, TEST.4 | `cmp-core` | 03 §11.1 CMP.1's units (without the config ones, CFG.1's); `panel-bar` and `panel-bar-hover` scenes at 1, 1.5, 2 × SDR, PQ with the damage invariants under validation; anchors for every bar item, and `PanelHarness::click("launcher")` reaches the launcher button |
| CMP.2 | The actions and the panel's default layer (A5): `Action` variants, arms (`unsupported` until the owner fills them, S1's IPC.2 pattern), `panel-toggle` dispatch, `compile_binds`' layer, `docs/IPC.md` rows, the `--check-config` note for a `[binds]` entry over a chord of the layer (A5) | `ipc/src/action.rs` [H], `src/ipc/actions.rs` (A), `src/config/mod.rs` [H], `src/config/lint.rs` (A), `config.example.toml` (A: the `[binds]` paragraph), `docs/IPC.md` (A), `src/panel/apply.rs` (A) | CMP.1, CFG.4 | `cmp-core` | 03 §11.1 CMP.2's units with L2's chords; S1's `docs/IPC.md` name test passes; `panel-toggle` while locked → `input-blocked`; panel off → `unsupported` `feature = "panel"`; with `panel = true` a `"Super+Space" = { spawn = … }` entry gets the note and nothing is noted with `panel = false` (04 §2.3's `lint.rs` style) |
| CMP.3 | Clock and calendar (03 §6.9) on `WallClock`; `wall_wants` for the bar (a format with seconds) and the tooltip (A15) | `src/panel/{clock,calendar}.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A) | CMP.1, KIT.6, KIT.12 | `cmp-clock` | 03 §6.9's tests; `panel-tooltip`, `panel-calendar` scenes |
| CMP.4 | Workspace pills (03 §6.3) | `src/panel/workspaces.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A) | CMP.1 | `cmp-pills` | 03 §6.3's units |
| CMP.5 | Opened apps: grouping, cells, indicator, clicks, menu, overflow (03 §6.4.1–6.4.4) | `src/panel/tasks/{mod,menu}.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A) | CMP.1, KIT.11 | `cmp-tasks` | 03 §6.4's units for these parts; `panel-task-menu` scene |
| CMP.6 | Hover previews and stream/player matching (03 §6.4.3, §6.4.5); `MAX_THUMBNAIL_FPS` 30, the picker 15 | `src/panel/tasks/{preview,matching}.rs` (new), `src/panel/tasks/mod.rs` (A), `src/capture/views.rs` [H], `src/ui/thumbs.rs` (A), `src/panel/{strings,fixtures,preview}.rs` (A) | CMP.5, KIT.10 | `cmp-tasks` | 03 §6.4's matching and timing units; `thumbnail_cap_is_30_and_picker_keeps_15`; `panel-task-preview` scene |
| CMP.7 | The launcher (03 §6.2) with A7's launch and 01's `Calc` | `src/panel/launcher/{mod,search}.rs` (new), `src/panel/{strings,fixtures,preview,apply}.rs` (A) | CMP.2, KIT.11, KIT.12, CORE.6 | `cmp-tray` | 03 §6.2's units and seat-harness tests; `panel-launcher` scene |
| CMP.8 | The tray (03 §6.5) | `src/panel/tray/{mod,menu}.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A) | CMP.1, KIT.11, CORE.6 | `cmp-tray` | 03 §6.5's units; `panel-tray-menu` scene |
| CMP.9 | Notifications and toasts (03 §6.6, A18) | `src/panel/notifications/{mod,toasts,rules}.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A) | CMP.1, KIT.2, CORE.6 | `cmp-notif` | 03 §6.6's units with A18's defaults; `wall_wants.at_unix_ms` for the visible ages (A15): a notification received at :30 reads `2m` at an age of 120 s; `panel-notifications`, `panel-toasts` scenes |
| CMP.10 | The mixer (03 §6.7) through `panel_set_control`; the `volume` and `toggle-mute` arms | `src/panel/mixer.rs` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A), `src/ipc/actions.rs` (A) | CMP.1, CMP.2, KIT.10, KIT.11 | `cmp-audio` | 03 §6.7's units (the coalescer's are CORE.2's); `panel-mixer`, `panel-mixer-devices` scenes |
| CMP.11 | Control centre and power grid (03 §6.8, A19); the weather SVGs; the `media` arm (CMP.2's variant, through CMP.10); `wall_wants` for the ring and the seek captions (A15) | `src/panel/control_centre/{mod,clock_card,weather,media,monitor}.rs`, `src/panel/power_grid.rs`, `data/weather/*.svg` (new), `src/panel/{bar,strings,fixtures,preview}.rs` (A), `src/ipc/actions.rs` (A) | CMP.3, CMP.10, KIT.3, KIT.4 | `cmp-clock` | 03 §6.8's units; `panel-control-centre`, `panel-power` scenes |
| CMP.12 | The clipboard manager (03 §6.10.2) | `src/panel/clipboard.rs` (new), `src/panel/{strings,fixtures,preview}.rs` (A) | CMP.2, CORE.4, KIT.12 | `cmp-audio` | 03 §6.10's manager units; `panel-clipboard` scene |
| CMP.13 | Wallpaper band content (CORE.3's `sharp` image), cross-fade and picker (03 §6.13, A23) | `src/panel/wallpaper/{mod,picker}.rs` (new), `src/panel/{strings,fixtures,preview}.rs` (A) | CMP.2, CORE.3, KIT.12 | `cmp-pills` | 03 §6.13's units; `panel-wallpaper` scene; the band under validation |
| CMP.14 | The native lock and idle (03 §6.11 with A10, A11): `LockPhase::Internal`, routing, the keyboard focus `None` while locked (A10), the secure-band lock UI on CORE.3's `blurred` image (A23), the conversation, idle timers, `PowerCause::Idle`, `SleepImminent` and `LockRequested` through CORE.5 (A11), the `lock` arm, `panel-layout`'s `lock.internal` (A13) | `src/panel/{lock_screen,idle}.rs` (new), `src/lock.rs` [H], `src/input.rs` [H], `src/power.rs` (A), `src/lock/tests.rs` (A), `src/ipc/actions.rs` (A), `src/backend/testctl.rs` (A), `src/panel/{strings,fixtures,preview,apply}.rs` (A) | CMP.2, CORE.3, CORE.5, KIT.12, CFG.2 | `cmp-core` | 03 §6.11's units and seat-harness tests (`internal_lock_routes_physical_keys_only`, `unlock_restores_focus`, the secure surface absent from a capture's element list, no `error!` logged during an internal lock and unlock); refused locking per A11; `SleepImminent` → the internal lock and then `SleepLockReady`, refused → `SleepLockReady` at once; the lock background drawn from a fixture blurred image; `panel-layout` reports `lock.internal = true`; `panel-lock` scene |
| CMP.15 | The polkit dialog (03 §6.12 with 01's messages) | `src/panel/polkit.rs` (new), `src/panel/{strings,fixtures,preview}.rs` (A) | CMP.14 | `cmp-core` | 03 §6.12's tests; `panel-polkit` scene |
| TEST.1 | The e2e infrastructure: `SessionBuilder::{panel, pipewire, bus_services_dir, startup}` on `skarn-testkit`, `Session`'s additions (`set_wall_clock` a pass-through, A13), the stale-binary guard for the helpers and the `test-seams` check, `e2e/tests/panel.rs` with PN-0 | `e2e/src/{bus,dirs,session,lib}.rs` [H], `e2e/tests/panel.rs` (new), `e2e/Cargo.toml` (A), `Cargo.lock` (A) | TKIT.1, DEL.1, CORE.2, TEST.2, HLP.1, AUTH.1 | `harness` | harness unit tests; PN-0: a `panel()` session starts, `panel-stats` shows both helpers running, it stops with no stray process under its `XDG_RUNTIME_DIR` |
| TEST.2 | `panel-layout` and `panel-stats` (A13), reading CFG.1's `PanelStats` (A30) | `src/backend/testctl.rs` [H], `e2e/src/testctl.rs` [H] | KIT.6, KIT.7, KIT.13, CORE.2 | `harness` | verb parsing and `no-panel`; the replies have 04 §2.2's shape, `lock.internal` false until CMP.14; `panel-stats` returns the counters KIT.7 and CORE.2 moved (unit) |
| TEST.3 | `e2e-probe` verbs (04 §2.6.2) and the fixtures | `e2e/src/bin/e2e-probe.rs` [H], `e2e/fixtures/**` (new) | TEST.1 | `harness` | each verb's unit test; fixtures load |
| TEST.4 | `src/panel/testkit.rs` (A12): `FakeHelper`, `FakeAuth`, `PanelHarness` with `click_at`, `hover_at`, `key` (the anchor helpers are CMP.1's) | `src/panel/testkit.rs` (new), `src/panel/mod.rs` (A), `src/input/seat_tests.rs` (A: accessors) | CORE.2, KIT.8, PROTO.2 | `harness` | a snapshot/`Done` reaches the model; a malformed packet closes the link without a panic; the fake clock drives a hover delay |
| TEST.5 | Goldens over every panel scene, `--bless`, `--golden-dir`, `SKARN_PREVIEW_STRICT` (04 §2.5, A12) | `src/panel/preview.rs` [H], `src/main.rs` (A), `tests/golden/panel/**` (new) | KIT.14, CMP.3, CMP.4, CMP.6, CMP.7, CMP.8, CMP.9, CMP.10, CMP.11, CMP.12, CMP.13, CMP.14, CMP.15 | `preview` | strict: model, damage and goldens pass at 1, 1.5, 2, SDR and PQ, under validation; goldens < 3 MiB |
| TEST.6 | Cross-cutting scenarios (A14): PN-1…PN-6, PN-33, PN-34, PN-34b, PN-38…PN-50, PN-52, PN-55; `e2e/README.md` | `e2e/tests/panel.rs` (A), `e2e/README.md` | TEST.1, TEST.2, TEST.3, CMP.2, CMP.8, CMP.9, CMP.11, HLP.3, HLP.4, HLP.7, CORE.4 | `harness` | the scenarios pass with `SKARN_E2E_VALIDATION=1` |
| TEST.7 | Owed component scenarios: PN-7…PN-21, PN-23, PN-24, PN-53, PN-54 | `e2e/tests/panel.rs` (A) | TEST.3, CMP.3, CMP.4, CMP.6, CMP.7, CMP.8, CMP.9, CMP.10, CMP.11, CMP.12, CMP.13, HLP.2, HLP.3, HLP.4, HLP.5, HLP.6, HLP.7, HLP.8, HLP.9, HLP.10, HLP.11, DEL.3 | `cmp-notif` | the scenarios pass, or each failure has a fix package |
| TEST.8 | Owed lock, polkit, power and secret scenarios: PN-22, PN-25…PN-32, PN-35…PN-37, PN-51 | `e2e/tests/panel.rs` (A) | TEST.3, CMP.11, CMP.14, CMP.15, AUTH.2, HLP.12, CORE.5 | `cmp-core` | as TEST.7; PN-32 finds no secret anywhere |
| DEL.1 | Delivery: the runner builds both helpers (04 §3.2), the Makefile (`build`, `install`, `uninstall`, `e2e-build` with `test-seams`, `PAMDIR`, the `test-seams=no` check), `data/pam/skarn-lock` (A10), the `.cargo/config.toml` comment, the runner test | `tools/cargo-runner.sh`, `Makefile`, `data/pam/skarn-lock` (new), `.cargo/config.toml`, `e2e/tests/delivery.rs` (new) | HLP.1, AUTH.1 | `testkit` | the runner test (a fake `CARGO`: the build line names both helpers with the profile; `--check-config`, `--ui-preview`, `msg` build nothing); `make install DESTDIR=$(mktemp -d)` installs the helpers 0755 and `skarn-lock` 0644 with exactly the two `pam_unix` lines and passes the seams check; `make uninstall` leaves nothing |
| DEL.3 | The one-time port import (04 D15, A17) | `panel-helper/src/migrate.rs` (new), `panel-helper/src/main.rs` (A: one call) | HLP.1 | `migrate` | 04 §2.3's migration rows on fixture trees |
| DOC.1 | The documents of A20 | `docs/PANEL.md`, `docs/S2-TTY-CHECKLIST.md` (new), `README.md`, `docs/ARCHITECTURE.md`, `docs/WORKSPACES.md`, `config.example.toml` (A: review) | every other S2 package | `docs` | review; every S2 key appears in `docs/PANEL.md` and `config.example.toml` (a unit test compares the key lists); `skarn --check-config config.example.toml` passes |

### 2.2 Lanes

A lane is a sequence of packages one agent runs at a time, in its own worktree and
`CARGO_TARGET_DIR=/mnt/HDD/Projects/Skarn/target/lanes/<lane>`.

| Lane | Packages |
|------|----------|
| `config` | CFG.1 → CFG.2 → CFG.3 → CFG.4 |
| `proto` | PROTO.1 → PROTO.2 |
| `auth` | AUTH.1 → AUTH.2 |
| `core` | CORE.1 → CORE.2 → CORE.3 → CORE.4 |
| `core-auth` | CORE.5 |
| `core-launch` | CORE.6 |
| `helper` | HLP.1 → HLP.2 → HLP.3 |
| `helper-img` | HLP.13 → HLP.4 |
| `helper-net` | HLP.8 → HLP.9 |
| `helper-media` | HLP.6 → HLP.5 |
| `helper-files` | HLP.7 → HLP.10 |
| `helper-sys` | HLP.12 → HLP.11 |
| `testkit` | TKIT.1 → DEL.1 |
| `migrate` | DEL.3 |
| `kit-core` | KIT.0 → KIT.1 → KIT.3 → KIT.2 → KIT.4 → KIT.5 |
| `kit-host` | KIT.6 → KIT.7 → KIT.8 → KIT.13 → KIT.14 → KIT.15 |
| `kit-zone` | KIT.9 → KIT.10 |
| `kit-menus` | KIT.11 |
| `kit-lists` | KIT.12 |
| `harness` | TEST.4 → TEST.2 → TEST.1 → TEST.3 → TEST.6 |
| `cmp-core` | CMP.1 → CMP.2 → CMP.14 → CMP.15 → TEST.8 |
| `cmp-clock` | CMP.3 → CMP.11 |
| `cmp-pills` | CMP.4 → CMP.13 |
| `cmp-tasks` | CMP.5 → CMP.6 |
| `cmp-audio` | CMP.10 → CMP.12 |
| `cmp-tray` | CMP.8 → CMP.7 |
| `cmp-notif` | CMP.9 → TEST.7 |
| `preview` | TEST.5 |
| `docs` | DOC.1 |

### 2.3 Hot files

Packages that restructure a file are listed in merge order; append-only packages rebase onto them.

| File | Serialize (merge order) | Append-only (A) |
|------|-------------------------|-----------------|
| `src/panel/mod.rs` | CFG.1 (creates) | KIT.1, CORE.2, KIT.7, KIT.9, TEST.4, CMP.1 |
| `src/panel/config.rs` | CFG.1, CFG.3 | — |
| `src/config/mod.rs` | CFG.1, CMP.2 | CFG.3 |
| `src/config/lint.rs` | CFG.4 (creates) | CMP.2 |
| `src/decor/mod.rs` | CFG.1, KIT.1, KIT.3, KIT.8 | — |
| `src/ui/kit/mod.rs` | KIT.1, KIT.3, KIT.2, KIT.4, KIT.5 | CFG.1, KIT.6 |
| `src/ui/kit/paint.rs` | KIT.1, KIT.3, KIT.2, KIT.4, KIT.5 | — |
| `src/decor/text.rs` | KIT.1, KIT.2 | — |
| `build.rs` | KIT.0, KIT.5 | — |
| `src/render/pipeline.rs` | KIT.5 | KIT.0 |
| `src/backend/render_elements.rs` | KIT.7, KIT.5 | — |
| `src/backend/overlay.rs`, `src/backend/surface.rs`, `src/capture/scene.rs` | KIT.7 | — |
| `src/panel/host.rs` | KIT.7 (creates) | KIT.8, KIT.11, KIT.13 |
| `src/panel/host/scene.rs` | KIT.7 (creates) | KIT.5 |
| `src/panel/host/tests.rs` | KIT.7 (creates) | KIT.8, KIT.13 |
| `src/input.rs` | KIT.8, CMP.14 | — |
| `src/state.rs` | KIT.8 | CFG.1, KIT.7 |
| `src/ui/kit/nav.rs` | KIT.8, KIT.12 | — |
| `src/layer.rs` | KIT.9 | — |
| `src/ui/kit/widgets.rs` | — | KIT.10, KIT.11, KIT.12 |
| `src/power.rs` | CFG.2 | CMP.14 |
| `src/lock.rs` | CFG.2, CMP.14 | CORE.5 |
| `src/portal/supervisor.rs`, `src/portal/mod.rs` | CORE.1 | — |
| `src/panel/core/mod.rs` | CORE.2 (creates) | CORE.3, CORE.5, CORE.6, CORE.4 |
| `src/panel/apply.rs` | CORE.2 (creates the stub), CMP.1 | CMP.2, CMP.7, CMP.14 |
| `src/hooks.rs` | — | CFG.3, CORE.2, KIT.7, CORE.3, CORE.5, KIT.8, CORE.4, CMP.1 |
| `src/backend/mod.rs` | — | CORE.2 |
| `src/selection.rs` | — | CORE.4, KIT.12 |
| `src/xwayland.rs` | — | CORE.4 |
| `src/backend/testctl.rs` | TEST.2 | KIT.6, KIT.7, CMP.14 |
| `e2e/src/testctl.rs` | TEST.2 | KIT.6 |
| `src/main.rs` | — | CFG.1, CORE.1, CFG.2, CFG.4, TEST.5 |
| `config.example.toml` | — | CFG.1, CFG.2, CMP.2, DOC.1 |
| `Cargo.toml` | — | PROTO.1, TKIT.1, CFG.3, HLP.1, AUTH.1, KIT.3, KIT.6 |
| `Cargo.lock` | — | PROTO.1, TKIT.1, CFG.3, HLP.1, AUTH.1, KIT.3, HLP.13, HLP.6, HLP.7, HLP.9, TEST.1 |
| `panel-proto/**` | PROTO.1, PROTO.2 | — |
| `panel-helper/src/services/mod.rs` | HLP.1 (creates) | HLP.2, HLP.6, HLP.7, HLP.8, HLP.12, HLP.3, HLP.4, HLP.5, HLP.9, HLP.10, HLP.11 |
| `panel-helper/Cargo.toml` | HLP.1 (creates) | HLP.2, HLP.13, HLP.6, HLP.7, HLP.8, HLP.12, HLP.3, HLP.4, HLP.5, HLP.9, HLP.10, HLP.11 |
| `panel-helper/src/lib.rs` | HLP.1 (creates) | HLP.13 |
| `panel-helper/src/main.rs` | HLP.1 (creates) | DEL.3 |
| `auth/src/lib.rs` | AUTH.1 (creates) | AUTH.2 |
| `src/panel/preview.rs` | CMP.1 (creates), TEST.5 | CMP.3, CMP.4, CMP.5, CMP.8, CMP.9, CMP.10, CMP.6, CMP.7, CMP.11, CMP.12, CMP.13, CMP.14, CMP.15 |
| `src/panel/strings.rs`, `src/panel/fixtures.rs` | CMP.1 (creates) | CMP.3, CMP.4, CMP.5, CMP.8, CMP.9, CMP.10, CMP.6, CMP.7, CMP.11, CMP.12, CMP.13, CMP.14, CMP.15 |
| `src/panel/bar.rs` | CMP.1 (creates) | CMP.3, CMP.4, CMP.5, CMP.8, CMP.9, CMP.10, CMP.11 |
| `src/panel/tasks/mod.rs` | CMP.5 (creates) | CMP.6 |
| `src/capture/views.rs` | CMP.6 | — |
| `src/ui/thumbs.rs` | — | CMP.6 |
| `src/ui/preview.rs` | — | CMP.1, KIT.14 |
| `ipc/src/action.rs` | CMP.2 | — |
| `src/ipc/actions.rs` | — | CMP.2, CMP.10, CMP.11, CMP.14 |
| `docs/IPC.md` | — | CMP.2 |
| `src/lock/tests.rs` | — | CMP.14 |
| `src/screenshot/config.rs` | — | CFG.1 |
| `src/input/seat_tests.rs` | — | TEST.4 |
| `src/panel/testkit.rs` | TEST.4 (creates) | CMP.1 |
| `e2e/src/bus.rs`, `e2e/src/dirs.rs`, `e2e/src/session.rs`, `e2e/src/lib.rs` | TEST.1 | — |
| `e2e/tests/panel.rs` | TEST.1 (creates) | TEST.6, TEST.7, TEST.8 |
| `e2e/src/bin/e2e-probe.rs` | TEST.3 | — |
| `Makefile`, `tools/cargo-runner.sh` | DEL.1 | — |
| `docs/HDR.md` | KIT.15 | — |
| `README.md`, `docs/ARCHITECTURE.md`, `docs/WORKSPACES.md` | DOC.1 | — |

### 2.4 Implementation waves

The packages of one wave have all their dependencies merged in earlier waves and no two of them
restructure the same file, so they can run side by side; inside a wave a restructuring package
merges before the append-only ones on the same file. A package may start before its wave when its
dependencies are merged and no running package shares a restructured file with it; the waves are
the plan, the parallel rule is the law.

| Wave | Packages | Count |
|------|----------|------:|
| 1 | CFG.1, PROTO.1, CORE.1, TKIT.1, KIT.0 | 5 |
| 2 | CFG.2, PROTO.2, KIT.1 | 3 |
| 3 | CFG.3, KIT.3, HLP.1, AUTH.1 | 4 |
| 4 | CFG.4, CORE.2, HLP.2, HLP.13, HLP.8, HLP.6, HLP.7, HLP.12, AUTH.2, KIT.2, KIT.6, DEL.1, DEL.3 | 13 |
| 5 | CORE.3, CORE.5, CORE.6, HLP.3, HLP.4, HLP.5, HLP.9, HLP.10, HLP.11, KIT.4, KIT.7 | 11 |
| 6 | CORE.4, KIT.5, KIT.8, KIT.9 | 4 |
| 7 | KIT.10, KIT.11, KIT.12, KIT.13, TEST.4 | 5 |
| 8 | TEST.2, CMP.1 | 2 |
| 9 | TEST.1, CMP.2, CMP.3, CMP.4, CMP.5, CMP.8, CMP.9 | 7 |
| 10 | KIT.14, CMP.6, CMP.7, CMP.10, CMP.13, CMP.14, TEST.3 | 7 |
| 11 | KIT.15, CMP.11, CMP.12, CMP.15 | 4 |
| 12 | TEST.5, TEST.6, TEST.7, TEST.8 | 4 |
| 13 | DOC.1 | 1 |
| | **Total** | **70** |

Inside a wave the restructuring package merges first: in wave 4 KIT.2 before KIT.6
(`src/ui/kit/mod.rs`). Across waves the hot-file table's order holds; note that KIT.7 (wave 5)
restructures `src/backend/render_elements.rs` before KIT.5 (wave 6) adds the shadow variant to it,
the reverse of 02 §18.2's list, and KIT.5 then appends the shadow element to KIT.7's host scene
(A31). CMP.10 waits for CMP.2's actions (wave 10), which moves CMP.11 and CMP.12 to wave 11 and
TEST.6 and TEST.7 to wave 12; TEST.8 runs in lane `cmp-core` after CMP.15 (it depends on CMP.14 and
CMP.15 anyway), so it shares wave 12 and the plan keeps thirteen waves.

The longest dependency chain is thirteen packages: CFG.1 → KIT.1 → KIT.3 → KIT.6 → KIT.7 → KIT.8 →
KIT.13 → CMP.1 → CMP.2 → CMP.14 → CMP.15 → TEST.8 → DOC.1 (the kit's generalisation before its
images and time, those before the host, the host before input and anchors, the framework before
the actions, the actions before the lock, the lock before polkit and the owed security
scenarios); CFG.1 … CMP.1 → CMP.2 → CMP.10 → CMP.11 → TEST.6 → DOC.1 is as long since CMP.10
waits for CMP.2. The helper side is short (PROTO.1 → PROTO.2 → HLP.1 → HLP.13 → HLP.3, done by wave 5),
so the kit is the critical path, as 03 §13 foresaw; the first visible bar (KIT.7–KIT.9, KIT.13,
CMP.1) lands in wave 8.

**Checked mechanically.** `docs/design/panel/check-plan.py` reads §2.1's "Depends on", "Lane" and
"Files" columns, §2.2, §2.3 and this table, and checks: every dependency exists and there is no
cycle; every package is in one wave, after all its dependencies; no two packages of a wave
restructure one file; each file's restructuring packages are listed in wave order; every package is
in one lane, lanes run in increasing waves; every package §2.3 names for a file lists the file in
its Files column; a file two packages list is in §2.3 with both of them; every package that edits
a file another one "(creates)" depends on the creator; the counts add up. It prints the merge orders above. Run it after any amendment
to §2 (`python3 docs/design/panel/check-plan.py`).

### 2.5 From the drafts' ids to the contract's

| Draft id | Contract id | Change |
|----------|-------------|--------|
| 01 CORE.1 | CORE.1 | the gate's waiters are an enum of three (A16) |
| 01 CORE.2 | CORE.2 | `PanelState` → `PanelCore` under `src/panel/core/` (A2); `[general] panel`, `[panel]`, `--check-config`, `config.example.toml` move to CFG.1; the `panel-status` verb to TEST.2 (A13); creates the `apply.rs` stub |
| 01 CORE.3 | CORE.3 | the store is KIT.3's; CORE.3 is the glue and the copy worker (A8); both wallpaper variants and the output hooks' image-size bodies (A23, §1.6) |
| 01 CORE.4 | CORE.4 | also the feed of 03 §6.10.1 (A21) |
| 01 CORE.5 | CORE.5 | `panel_can_lock` and `panel_sleep_lock_ready`, the lock itself left to CMP.14 (A11); `AuthAgent` (A16) |
| 01 CORE.6 | CORE.6 | also `panel_copy_text` |
| 01 PROTO.1, PROTO.2 | PROTO.1, PROTO.2 | PROTO.1's `Secret` on a `SecretPage` (A27); PROTO.2 adds the config structs, `sender_pids` and `WallpaperFill` (A6, §1.5) |
| 01 HLP.1–HLP.13 | HLP.1–HLP.13 | HLP.1 takes the seams and `--build-info`; HLP.2 and HLP.11 lose the port import (DEL.3); HLP.3 owns the markup fuzz target (A9); HLP.5 depends on HLP.8 (its art fetch uses `http.rs`); HLP.12 `interactive = false` (A19); HLP.1 sandboxes before any thread (A28); HLP.6 resolves pids through the client (A29) |
| 01 AUTH.1, AUTH.2 | AUTH.1, AUTH.2 | AUTH.1 gets `test-seams`, `--build-info`, `pam_dir_safe`, the development-tree fallback (A10) and locked secret pages instead of `mlockall` (A27); the PAM file moves to DEL.1 (A10) |
| 01 TKIT.1 | TKIT.1 | takes 04's fakes (A12) |
| 01 TKIT.2 | — | its PH scenarios are PN scenarios of TEST.6–TEST.8 (A14) |
| 01 HDOC.1 | DOC.1 | A20 |
| 02 KIT.0–KIT.14 | KIT.0–KIT.14 | KIT.1 loses the keys and titlebar defaults to CFG.1 and depends on it; KIT.2 loses `parse_markup` (A9); KIT.3's format and limits (A8); KIT.6's resolution and verb fields (A13, A15); KIT.13 provides `Panel::anchors` for `panel-layout`; KIT.14 loses K-6 (PN-51) and depends on TEST.1; KIT.5 appends the shadow to KIT.7's host scene and depends on KIT.7; KIT.7 takes `panel_wall_tick`, the verb's effect, the test `ShellSource` and the host counters; KIT.8 takes A26; KIT.12 depends on PROTO.1 and CFG.3 (A27) |
| 02 KIT.15 | KIT.15 | `docs/UI-KIT.md` and the HDR note only; ARCHITECTURE is DOC.1's |
| 03 CMP.1 | CMP.1 | loses `config.rs`, the `[decorations]` keys, `[general] panel` (CFG.1), the `panel-state` verb (TEST.2), the per-turn step (CORE.2), `seat_tests.rs` (TEST.4), the e2e scaffold (TEST.1) |
| 03 CMP.2 | CMP.2 | arms answer `unsupported` until their owner fills them |
| 03 CMP.3–CMP.15 | CMP.3–CMP.15 | CMP.6 no longer depends on CMP.10 (no `coalesce.rs`, A2); CMP.10 and CMP.11 fill their arms; CMP.12 is the manager only (A21); CMP.13 on 01's wallpaper messages (A23); CMP.14 draws the lock in the secure band and no longer edits `render_elements.rs` or `overlay.rs` (A10); CMP.10 depends on CMP.2 (A31); CMP.14 depends on CORE.3 (A23) |
| 03 CMP.16 | TEST.6, TEST.7, TEST.8 | its scenarios are PN scenarios (A14); its TTY items are §3.2 |
| 03 CMP.17 | DOC.1 | A20 |
| 04 CFG.1 | CFG.1 | also creates `src/panel/mod.rs` and the `Skarn` field (A2) and `PanelStats` (A30); the panel's default binds go to CMP.2 (they need CMP.2's actions); A4's key names |
| 04 CFG.2 | CFG.2 | A10's PAM defaults |
| 04 CFG.3 | CFG.3 | builds PROTO.2's structs instead of adding them to the proto crate |
| 04 CFG.4 | CFG.4 | also the PAM file annotation with A10's fallback; the note for a `[binds]` entry over a panel default is CMP.2's (A5) |
| 04 TEST.1 | TEST.1 | on `skarn-testkit`; creates `e2e/tests/panel.rs` with PN-0 |
| 04 TEST.2 | TEST.2 | `set-wall-clock` is KIT.6's and KIT.7's; `panel-stats` absorbs 01's `panel-status` (A13); `PanelStats` is CFG.1's (A30) |
| 04 TEST.3 | TEST.3 | probes and fixtures only; the fakes are TKIT.1's |
| 04 TEST.4 | TEST.4 | on the whole-compositor harness, no `PanelHost`; point-based helpers, the anchor-based ones are CMP.1's (A12) |
| 04 TEST.5 (.5a, .5b, .5c) | TEST.5 | one package at the end; the scenes are the components' (A12) |
| 04 TEST.6, TEST.7 | TEST.6, TEST.7, TEST.8 | A14's split |
| 04 DEL.1 | DEL.1 | also `data/pam/skarn-lock` with U6's stack |
| 04 DEL.2 | CORE.1, CORE.2, CORE.5, TEST.6 | the gate (A16); PN-38, PN-39 are TEST.6's |
| 04 DEL.3 | DEL.3 | the only import (A17) |
| 04 DEL.4 | DOC.1 | A20 |

---

## 3. S2 exit criteria

S2 is done when all of the following hold on the integration branch `panel`, which then merges into
`main`.

### 3.1 Automated

1. All 70 packages of §2 are merged, each with its acceptance, every merge gated on `cargo check`
   (§0.5).
2. `cargo test --workspace` and `cargo clippy --workspace --all-targets --all-features` are clean;
   `cargo test --workspace -- --ignored` (the GPU tests) passes on this machine.
3. Under the validation layer (S1 §1.7): `skarn --test-renderer` (the shadow case included) and
   `skarn --ui-preview <dir>` with `SKARN_PREVIEW_STRICT=1` pass — every panel scene of 04 §2.5 and
   every kit and host scene of 02 §17.3, at 1, 1.5 and 2 in SDR and PQ, model, damage and goldens —
   with no `VUID-` and no hazard line.
4. `skarn --check-config config.example.toml` passes and lists every S2 key; with `panel = true` it
   prints the helper paths as found.
5. `SKARN_E2E_VALIDATION=1 make e2e` passes: every S1 scenario, PN-0…PN-55 and K-1…K-5, K-7. Skips
   only for tools not installed here, and none for a PN scenario (`dbus-daemon`, `pipewire`,
   `pam_exec.so`, `qalc`, `curl` are installed).
6. `make install DESTDIR=<tmp>` installs both helpers and `/etc/pam.d/skarn-lock` with exactly
   U6's two `pam_unix` lines and passes the `test-seams=no` check; the runner test proves `cargo
   run [--release]` builds both helpers.
7. The idle budget holds (PN-43): no frame, no timer wake-up and no helper packet over 5 s of an
   idle desktop.
8. The documents of A20 exist and agree with the code: `docs/PANEL.md`, `docs/S2-TTY-CHECKLIST.md`,
   `docs/UI-KIT.md`, `docs/HDR.md`, `docs/IPC.md` (its name test passes), `e2e/README.md`,
   `README.md`, `docs/ARCHITECTURE.md`, `docs/WORKSPACES.md`.
9. `python3 docs/design/panel/check-plan.py` passes on the final contract (§0.6's amendments
   included).

### 3.2 The TTY checklist (the user, on the real machine)

Run from a TTY with `[general] panel = true`, `[panel.wallpaper] folder =
"/mnt/HDD/Pictures/Wallpapers"`, the rofi `Super+Space` bind removed, the port **not** in
`startup`, and `sudo make install` done (for `/etc/pam.d/skarn-lock`). DP-1 is 3840×2160 at scale
1.5 with `hdr = "on"`. Everything here is what the headless harness cannot show. DOC.1 copies this
table into `docs/S2-TTY-CHECKLIST.md`.

| # | Check | How | Expected |
|---|-------|-----|----------|
| P1 | The bar | start Skarn | one full-width bar along the bottom of DP-1, 69 physical px, crisp JetBrains Mono Nerd Font, Breeze Dark; order: launcher, pills, divider, apps … tray, divider, bell, volume, control centre, clock at the far right; maximised windows stop above it |
| P2 | Fullscreen | mpv fullscreen; `RUST_LOG=skarn=debug` | no bar; zero-copy for the video as in S1 T1; no toast over it |
| P3 | Idle cost | the desktop idle at 240 Hz for a minute; `top -p $(pgrep -d, -x skarn),$(pgrep -d, skarn-panel)` | Skarn and the helpers near 0 % CPU; the clock changes at the minute |
| P4 | Launcher | `Super+Space`; favourites (add Dolphin, restart Skarn); categories; `dol` Enter; `1 + 5` Enter, paste; `10 eur to sek` Enter, paste; `wayland protocols` on the web row; right-click an app; with a Firefox context menu open, click the launcher button, then again with `Super+Space` | opens **above its button**, not centred; Favourites first and kept; every XDG category; Dolphin starts focused; `6` and the SEK amount pasted; the browser searches; the menu offers Favourites and the app's desktop actions; the Firefox menu closes and typing reaches the launcher's field both times (A26) |
| P5 | Tasks | hover Firefox playing audio, a minimised window, one on another workspace; right-click; middle click | live previews with HDR-correct colours; the volume slider and mute change only Firefox (a pipewire-pulse client, A29); MPRIS back, play/pause, forward; the menu shows the desktop actions and Close; middle click closes |
| P6 | Workspaces | the pills; `Super+1…9`; the wheel over the pills | pills beside the launcher follow |
| P7 | Clock | hover; click; next/previous month; wheel | an `HH:MM:SS` tooltip ticking; a calendar with ISO week numbers (27 September 2026 is in week 39), Monday first |
| P8 | Mixer | the button's wheel and middle click; the Mixer tab with Firefox and Helium playing; the Devices tab: switch a card's profile, set one Off | master and per-app sliders move the real volumes, each with its output's name; Off hides that card's devices from the Mixer tab and switching back restores them |
| P9 | Tray | apps with tray icons (`arch-update --tray`, Steam, Discord, nm-applet if installed) | left click activates (the window comes forward); right click shows the D-Bus menu with submenus and checkmarks; tooltips |
| P10 | Notifications | `notify-send hi`; one with two actions; one with a single unlabelled default action; a critical one; DND; a fullscreen game | toasts bottom right above the bar with a shrinking line, gone after the reading time, paused while hovered; actions work, the single unlabelled one by clicking anywhere; ages 1s … 1m … 1h in the history, each with the app's window icon; DND silences all but critical; none over the game |
| P11 | Control centre | open it; Spotify and Firefox playing; a GPU load | the doughnut filling with the seconds, `HH:MM` and `dd/MM/yyyy` in the hole, "27th September 2026" beside it; the weather for your place with its SVG, high, low, humidity, hourly; the playing player first with its blurred oversized cover, shuffle, loop, seek; CPU, RAM, GPU and VRAM dials (NVML on the RTX 5090) move |
| P12 | Power grid | the power button; Esc; Sleep; Log out twice | the grid fills DP-1; Esc closes; Sleep locks, then suspends, and the machine wakes to the lock screen; Log out ends Skarn after the second press |
| P13 | Clipboard | copy in Helium, Dolphin (files), kitty, an X11 app, a screenshot; a KeePassXC password; `Super+C`; close the source app and paste; restart Skarn and `Super+C` again | text, images as images, files and folders with their icons; the KeePassXC entry absent; the manager at the pointer; content survives the source closing; the history survives the restart (U7) |
| P14 | Lock | `Super+L`; three wrong passwords, then the right one; 5 min idle; 10 min idle; a key; a video for 6 min | real PAM; "Wrong password" each time and **no lockout after the typos** (U6); auto-lock at 5 min, screens off at 10 and back on at the key, still locked; no lock while the video plays |
| P15 | Lock safety and sleep | while locked: `Ctrl+Alt+F2` and back; `pkill -9 skarn-auth`; `systemctl suspend` unlocked, wait two minutes, wake | still locked; unlocking works after skarn-auth restarts; the lock screen is presented before the machine sleeps and shows at wake with the current time, not the time of the suspend (A15) |
| P16 | Locked captures | a screencast of DP-1 running (OBS or a browser share), then `Super+L`; after unlocking, stop it | the recording shows only the lock colour while locked, never the lock screen, clock or dots (L3) |
| P17 | Polkit | `pkexec true`; wrong then right password; Cancel; `pkexec true` while locked | the dialog on DP-1; retry works; Cancel ends pkexec with an error; while locked it waits until unlock |
| P18 | Wallpaper | `Super+W`, choose with the keyboard; restart Skarn; HDR on; start `swaybg -c '#ff0000'` | the picker lists `/mnt/HDD/Pictures/Wallpapers` recursively, thumbnails arriving progressively; the cross-fade; kept after the restart; colours right in HDR; `swaybg` covers Skarn's wallpaper (L4); the lock screen shows it blurred |
| P19 | Helper crash | `pkill -9 skarn-panel-hel` (`comm` is 15 characters) | the bar stays; the tray dims and comes back within about a second; the history kept; a new `notify-send` works |
| P20 | Names and activation | `startup = ["gdbus wait --session --timeout 30 org.freedesktop.Notifications && notify-send started"]`; `pgrep plasma_waitforname` | the toast appears at login; no `plasma_waitforname` runs |
| P21 | Coexistence | add `qs -c skarn` back to `startup`, restart | the native panel keeps notifications, tray and polkit; the port's bar is drawn over the native one (A22); `--check-config` notes it. Remove it again |
| P22 | Reload | change `[decorations] accent`, `[panel] height = 50`, `font_size = 14`; `panel = false`, then `true` | restyled at once; the bar resizes and windows follow; off removes the bar and stops the helpers (`pgrep skarn-panel`), on brings them back |
| P23 | Titlebars | delete the explicit `[decorations]` colour lines | Breeze Dark titlebars and dialogs with the blue accent (U5) |
| P24 | Delivery | `cargo run --release` from the tree before `sudo make install` and `Super+L`; then `sudo make install` (or a `DESTDIR` staging) | the helpers beside `target/release/skarn`; before the install the lock works through the tree's `data/pam/skarn-lock` (A10; `--check-config` names it); installed under `/usr/lib/skarn` with `/etc/pam.d/skarn-lock` |
| P25 | First start | with the port's state still in `~/.local/state/quickshell/by-shell/…` and none of Skarn's | the port's favourites, DND, wallpaper and weather place are there at the first start (DEL.3), once |
| P26 | Media keys | volume up/down held, mute, play/pause/next/previous, also while locked | volume repeats while held; all work while locked (A5) |
| P27 | Multi-monitor (if available) | a second monitor | a bar per monitor; popups on the clicked monitor, key-opened ones on the focused one; toasts on the focused one; the lock on both |

---

## 4. Conflict log

Every disagreement between the four drafts, or between a draft and the user's decisions or the
code, with its resolution.

| # | Topic | What the drafts said | Resolution |
|---|-------|----------------------|------------|
| 1 | Area numbering | 03 calls the kit area "01" and the protocol "02"; 02's file is `02` | files 01–04 as named; areas CFG, TEST, DEL, PROTO, CORE, HLP, AUTH, TKIT, KIT, CMP, DOC (A1) |
| 2 | Placeholders for other areas' packages | 01 `S2.KIT.*`, `S2.UI.*`, `S2.LOCK.*`; 03 KIT K.n, PROTO.n, HELP.n; 04 [HELP-*], [KIT-*], [UI-*] | mapped to real ids (A1) |
| 3 | Who owns `Skarn::panel` and `src/panel/mod.rs` | 01 `PanelState` in `src/panel/mod.rs` (CORE.2); 02 `Panel { host, theme, zone, clock }` (KIT.7); 03 "KIT creates mod.rs"; 04 CFG.1 "creates it if KIT has not" | one `Panel`, created by CFG.1; 01's core under `src/panel/core/` as `PanelCore` (A2) |
| 4 | The `[panel]` keys | 01 flat keys (`wallpaper_folder`, `weather_*`, `clipboard_*`, …); 03 and 04 sub-tables with different names | 04's sub-tables with 01's extra keys, renamed (A3) |
| 5 | Idle timeouts | 03 `[panel.idle]`; 04 `[idle]` | `[idle]` (A3) |
| 6 | PAM service and stack | 01 `skarn-lock`, `pam_unix` only, in a baked data dir; 03 `[panel.lock] pam_service = "skarn"`; 04 `skarn-lock` with `include login` (faillock) in `/etc/pam.d` | `[lock] pam_service = "skarn-lock"`, `pam_unix` only (U6), installed in `/etc/pam.d`, `pam_config_dir` unset (A10) |
| 7 | Colour key names | 01 unprefixed (`card`, `accent`, `red`, …); 02, 03 fifteen `panel_*` incl. `panel_accent`; 04 `accent`, `negative`, `neutral`, `positive`, `popup_background`, `panel_text_dim`, `panel_hover`, `panel_selected`, `desktop_background` | `accent` + fourteen `panel_*` with 03's names (U5, A4) |
| 8 | Titlebar defaults | 01 unchanged; 02, 03, 04 Breeze Dark | Breeze Dark (U5, A4) |
| 9 | The dialogs' accent | 02: `active_border` stays the accent, so the focused border turns blue; 04: a new `accent` replaces it | `Theme::accent` from `accent` (A4) |
| 10 | `inactive_border` default | 02, 03 `#202428`; 04 `#292c30` | `#202428` (A4) |
| 11 | `Theme::danger` | 04 from a new `negative`; others unchanged | unchanged (`close_hover`); the panel's is `panel_negative` (A4) |
| 12 | Default binds with the panel | 03 Space, C, L, W and media keys; 04 Space, L, **V**, no media keys | L2: 03's set (A5) |
| 13 | Action names | 04 provisional `panel-toggle`, `lock`; 03 the five actions | 03's (A5) |
| 14 | Locking when auth cannot unlock | 01 ARC-20 the lock never depends on a helper to lock; 03 locks and fails closed; 04 D7 refuses | refuse only when skarn-auth is missing, `Failed` or reports PAM unavailable; a held lock always stays (A11) |
| 15 | Lock screen in captures | 02 never (secure band); 03 the UI yes, the dots no | never (L3, A10) |
| 16 | Where the lock UI is drawn | 02 the secure band in the overlays; 03 the lock branch of the scene plus dots in the overlay path | the secure band; CMP.14 does not edit `render_elements.rs` (A10) |
| 17 | The auth conversation | 01 `UnlockTry`/`UnlockPrompt`/`UnlockResult` with attempts; 03 `LockBegin`/`Prompt`/`Respond`/`Done` with conversations | 01's (A10) |
| 18 | Attempt timeout | 01 60 s, kill at 90 s; 03 30 s | 01's (A10) |
| 19 | The wire's payloads | 03 §7 its own names; 01 the catalogue | 01's; §1.5 maps (A6) |
| 20 | Helper config structs | 01 `HelperConfig`/`AuthConfig` in PROTO; 04 `PanelHelperConfig`/`AuthHelperConfig` added to the proto crate by CFG.3 | 04's names, union of fields, in PROTO.2; CFG.3 builds them (A6) |
| 21 | Readiness message | 04 `Ready { services }`; 01 `Hello` then per-service `Status` | 01's `Status`; the gate reads it (A6, A16) |
| 22 | Build id | 01 16 bytes, `SKARN_PANEL_BUILD_ID`; 04 20 bytes, `PROTO_BUILD_ID` | 01's (A6) |
| 23 | Launching | 01 Skarn spawns from the catalogue; 03 `Req::Launch` → `Reply::Spawn` | Skarn (A7) |
| 24 | `terminal` | 01 `["xdg-terminal-exec"]`; 03 `"${TERMINAL:-kitty} -e"`; 04 `""` = `$TERMINAL` else kitty | shell words, `""` = `xdg-terminal-exec` (A3) |
| 25 | `calculator` | 01 `auto \| qalc \| builtin \| off`; 04 a command, `""` = built-in | 01's (A3) |
| 26 | Image format | 01 premultiplied ARGB8888; 02 straight RGBA converted on upload | 01's (A8) |
| 27 | Who owns the image store | 01 `ImageStore` in `src/panel/images.rs` (CORE.3) with a copy worker; 02 `ImageStore` in the kit with mapping and banded uploads | the kit's (KIT.3); CORE.3 is the glue; the worker only for clipboard copies (A8) |
| 28 | Image limits | 01 per use (256 px icons … 8192 px wallpapers); 02 8192² / 256 MiB for all | 01's per use through `ImageLimit` (A8) |
| 29 | Markup | 01 the helper parses; 02 Skarn parses again | the helper only (U8, A9) |
| 30 | Clipboard feed owner | 01 CORE.4; 03 CMP.12's `feed.rs` | CORE.4 (A21) |
| 31 | Clipboard wants per offer | 01 one; 03 up to two | one (A21) |
| 32 | Password-manager offers | 01 never offered; 03 offered as `sensitive` without mimes | never offered (A21) |
| 33 | `ignore_apps` default | 01 KeePassXC; 03, 04 empty | KeePassXC (A3) |
| 34 | Clipboard history size | 03, 04 up to 5000; 01's wire bound 1000 | 1…1000 (A3) |
| 35 | Volume coalescer | 01 `Controls` in CORE.2; 03 `src/panel/coalesce.rs` in CMP.10 | `Controls`; no `coalesce.rs`; CMP.6 no longer waits for CMP.10 (A2) |
| 36 | Visibility to the helper | 01 `Watch(WatchSet)`; 03 `Visible(PopupSet)` | `Watch` (A6) |
| 37 | Wallpaper protocol | 01 Skarn requests decodes per size; 03 Skarn sends `Outputs`, the helper pushes images | 01's, with `fill` (A23) |
| 38 | Who persists the wallpaper choice | 01 the helper in `prefs.json`; 04 Skarn writes `$XDG_STATE_HOME/skarn/wallpaper` | the helper (A17) |
| 39 | State directory | 01 `$XDG_STATE_HOME/skarn/panel/`; 04 `$XDG_STATE_HOME/skarn/` with separate `dnd`, `wallpaper` files | 01's (A17) |
| 40 | Port import | 01 per service (favourites, wallpaper; hash unverified); 04 DEL.3, only with exactly one state dir | DEL.3 (A17) |
| 41 | `expire_timeout` | 01 never; 03 lengthens; 04 ignored by default, a key to honour it | ignored by default, `honour_app_timeout = true` lengthens (A18) |
| 42 | Transient notifications | 01 toasted, removed after 60 s; 03 toast only, removed after 30 s | toast only, never in the history, removed after 60 s (A18) |
| 43 | Power actions | 01 `interactive = true`; 03, 04 `false` | `false`; a `Challenge` tile is disabled (A19) |
| 44 | Clock resolution | 02, 03 a tick every second; 04 the minute unless seconds are shown | 04's; idle = 0 wake-ups (A15) |
| 45 | `set-wall-clock` fields | 02 `{unix_ms, utc_offset_s}`; 03 `{unix_ms, tz}`; 04 `{epoch_ms \| offset_ms, frozen}` | `{unix_ms \| offset_ms, utc_offset_s, frozen}`, owner KIT.6 (A13) |
| 46 | Introspection verbs | 01 `panel-status`; 03 `panel-state`; 04 `panel-layout` + `panel-stats` | `panel-layout` + `panel-stats` (TEST.2), the others folded in (A13) |
| 47 | The in-process harness | 02 the whole-compositor `src/input/seat_tests.rs`; 03 a `TestState` (`src/ui/seat_tests.rs`) with fake peers; 04 `PanelHarness` over a KIT `PanelHost` trait | the whole-compositor harness; TEST.4's fakes; no `PanelHost` (A12) |
| 48 | Out-of-process fakes | 01 `testkit/` crate (TKIT.1); 04 `e2e/src/{services,system}.rs` (TEST.3) | one set in `testkit/` (A12) |
| 49 | Fake names | 01 `FakePolkitAuthority`, `FakeSni`, `FakeNotifier`; 04 `FakePolkit`, `FakeSniItem`, `notify(..)` | 04's names, `NotifyClient` (A12) |
| 50 | Test seams | 01 runtime `SKARN_AUTH_*` and `SKARN_PANEL_TEST_URLS`, fixed GPU numbers, `SKARN_PANEL_PROC_ROOT`; 04 auth seams only with `test-seams`, a GPU command, `SKARN_PANEL_PROC` | 04's for auth and GPU/proc; 01's URL variables and `SKARN_PANEL_QALC` kept (§1.7) |
| 51 | Preview files | 02 `src/panel/host/preview.rs`; 03 `preview_scenes.rs`, `fixtures.rs`; 04 `src/panel/preview.rs`, `preview/fixture.rs`, TEST.5 split in three | host scenes in KIT.14; `src/panel/{preview,fixtures}.rs` from CMP.1; goldens in one TEST.5 (A12) |
| 52 | e2e scenarios | 01 PH-1…13; 02 K-1…7; 03 `panel_*` names; 04 PN-1…50 | PN-n (+ PN-51…55) and K-1…5, K-7; owners TEST.6–TEST.8, KIT.14 (A14, §1.7) |
| 53 | Startup gate | 01 `PanelNames` in CORE; 04 waiters `{Portal, PanelHelper, Auth}` in DEL.2 | `{Portal, PanelNames, AuthAgent}` in CORE.1/CORE.2/CORE.5 (A16) |
| 54 | Hooks for the switch | 01 `on_panel_enabled_changed`; 04 `on_panel_config_changed(&PanelConfigDiff)` | the latter with `enabled` in the diff (A24) |
| 55 | Documentation packages | 01 HDOC.1, 02 KIT.15, 03 CMP.17, 04 DEL.4 all write `docs/PANEL.md`, README, ARCHITECTURE | DOC.1; KIT.15 `docs/UI-KIT.md` and the HDR note (A20) |
| 56 | The zone option | 02 A (work area only); 04 left A or B open (R5) | A; PN-40 asserts it (A22) |
| 57 | `height` out of range | 03 clamps 30…96; 04 an error outside 32…96 | 04's (A3) |
| 58 | Clock format | 03 `"24h"` reserved; 04 strftime | strftime (A3) |
| 59 | The panel's default binds' owner | 04 CFG.1; 03 CMP.2 | CMP.2 (the actions must exist first) |
| 60 | Wallpaper folder | the prompt `/mnt/STORAGE/Pictures/Wallpapers/` (does not exist) | `$XDG_PICTURES_DIR/Wallpapers` by default; the user's config `/mnt/HDD/Pictures/Wallpapers` (L4) |
| 61 | Notification sender pids | 01 one `sender_pid`; 03 `sender_pids` with ancestors | `sender_pids` (§1.5) |
| 62 | Polkit "taken" | 03 only logged; 04 PN-31 a line in the control centre | both (§0.3) |
| 63 | Dropdowns | 02 a popup menu; 03 expand in place | a menu (02 Q9, §0.3) |
| 64 | HLP.5's `http.rs` (mechanical check) | 01 HLP.5 fetched art over `https` through HLP.8's module without depending on it | HLP.5 depends on HLP.8 |
| 65 | The kit's keys (mechanical check) | 02 KIT.1 added the `[decorations]` keys, 04 CFG.1 too | CFG.1 alone; KIT.1 depends on it |
| 66 | Action arms before their owners (mechanical check) | 03 CMP.2 implemented `volume`, `media`, `lock` before CMP.10, CMP.11, CMP.14 existed | CMP.2's arms answer `unsupported` until the owners fill them |
| 67 | Scenarios before the harness (mechanical check) | 03's CMP packages owned e2e scenarios needing the helpers' services | owed to TEST.7/TEST.8, which depend on the services (A14) |
| 68 | KIT.14's session (mechanical check) | 02 KIT.14 ran headless panel sessions without depending on the harness | KIT.14 depends on TEST.1 |
| 69 | CMP.10's arms before CMP.2's actions (review: consistency, blocker) | CMP.10 wrote the `volume` and `toggle-mute` arms in wave 9 beside CMP.2, which adds the variants, without depending on it | CMP.10 depends on CMP.2 and moves to wave 10; CMP.11's `media` arm follows through CMP.10; TEST.8 moves to lane `cmp-core`, so the plan keeps thirteen waves (A31, §2.4) |
| 70 | The panel-chord note (review: consistency) | CFG.4 (wave 4) was to note `[binds]` entries over CMP.2's chords (wave 9) | the note is CMP.2's, one rule appended to CFG.4's `src/config/lint.rs` reading `compile_binds`' table; CFG.4 no longer mentions it (A5) |
| 71 | The sleep lock (review: consistency) | CORE.5 (wave 5) answered `SleepLockReady` "after a locked frame", which needs CMP.14's `lock_internal` (wave 10); the refused-lock path had no owner | CORE.5 emits `PanelEvent::SleepImminent` and provides `panel_sleep_lock_ready` with the 4 s cap, proved with a client locker; CMP.14 locks or, when refused, answers at once (A11) |
| 72 | The harness's anchor helpers (review: consistency) | TEST.4 (wave 7) offered `click(anchor)` built on KIT.13 (wave 7) without depending on it | TEST.4 ships `click_at`, `hover_at`, `key`; CMP.1 appends `anchors`, `click`, `hover` to `src/panel/testkit.rs` (A12) |
| 73 | `set-wall-clock` before `Panel.clock` (review: consistency) | KIT.6 (wave 4) owned the verb and `panel_wall_tick`; `Panel.clock` is KIT.7's (wave 5); TEST.1 also claimed `set_wall_clock` | KIT.6 parses and owns `TestCtl::set_wall_clock`; KIT.7 applies it and owns `panel_wall_tick`, with a test; TEST.1 only passes it through (A13) |
| 74 | Reporting "seconds visible" (review: consistency) | A15 armed the second only while something showed seconds, with no interface for it; 02 had `set_active` and a three-field override | `WallClock::{set_resolution, want_at, set_override}`, `WallClockOverride`, `ShellSource::wall_wants`; KIT.7 ORs over visible surfaces after each paint (A15) |
| 75 | `PanelStats` after its counters (review: consistency) | the struct was TEST.2's (wave 8); KIT.6, KIT.7 and CORE.2 were to add increments before it existed | CFG.1 creates the whole struct; KIT.7 and CORE.2 increment and test their counters; TEST.2 keeps the verbs (A30) |
| 76 | The shadow and the test source (review: consistency) | KIT.7 consumed KIT.5's `Prim::Shadow` though KIT.5 now follows it, and no one made the host draw shadows; KIT.7 and KIT.8 needed KIT.13's test `ShellSource` | KIT.7 defines `SurfaceSpec.shadow` (nothing drawn); KIT.5 appends the element to the host scene and depends on KIT.7; the test `ShellSource` is KIT.7's `src/panel/host/tests.rs`, extended by KIT.8 and KIT.13 (A12, A31) |
| 77 | The wallpaper fill on the wire (review: consistency) | A23 added `fill` to `WallpaperDecode` but PROTO.2 and A6 did not | `WallpaperDecode.fill: WallpaperFill { Cover, Contain, Stretch }` in PROTO.2, mapped from the config by CFG.3 (A6) |
| 78 | `panel-layout`'s `lock.internal` (review: consistency) | TEST.2 (wave 8) was to report `LockPhase::Internal`, which CMP.14 adds in wave 10 | TEST.2 writes `internal: false`; CMP.14 fills it in `src/backend/testctl.rs` (A13) |
| 79 | Renamed keys in the PN catalogue (review: consistency) | PN-10 set `calculator = ""` (refused by A3); PN-1 read `desktop_background` (A4's `panel_desktop`); 04's "clock" used `epoch` | 04 §2.7's Contract note: PN-10 uses `calculator = "builtin"`, PN-1 reads `panel_desktop`, the clock is set with `unix_ms`; 04 §1.4's `desktop_background` likewise |
| 80 | The image sizes' hook body (review: consistency) | the hooks table gave CORE.2 the image-size body of `on_output_added`/`on_output_removed`, but `ImageSizes` is CORE.3's | CORE.3 writes those bodies (`src/hooks.rs` (A)), with the wallpaper decodes (§1.6, A23) |
| 81 | Shell input under a client's grab (review: feasibility) | 02 §9.4 swallowed shell presses and §9.7 set `Shell` focus with a client `xdg_popup` grab still live, so the client's menu kept the keyboard | `end_client_grabs` before a shell press and an `OnOpen` focus, as S1 does before its dialogs and the lock; three seat-harness cases (A26) |
| 82 | `mlockall` in skarn-auth (review: feasibility) | 01 §8.4 `mlockall(MCL_CURRENT \| MCL_FUTURE)`; `RLIMIT_MEMLOCK` is 8 MiB here, so threads and allocations fail after it | only the secret pages are locked (`SecretPage`, `MADV_DONTDUMP`); `VmLck` checked after 100 attempts (A27) |
| 83 | Landlock is per thread (review: feasibility) | 01 §9.3 sandboxed after the buses and the `panel-pw` thread started | NNP and Landlock first in `main`, after reading Skarn's `Hello`, before any thread; per-thread acceptance (A28) |
| 84 | Pids of pipewire-pulse streams (review: feasibility) | 01 preferred `pipewire.sec.pid`, which is the pulse daemon's for every pulse client | the pid comes from the stream's client: `application.process.id` for `client.api = "pipewire-pulse"`, `pipewire.sec.pid` for native clients; binary and name stay the fallbacks (A29) |
| 85 | The clock after suspend and time steps (review: feasibility) | A15's minute timer was monotonic, so a woken machine showed the pre-sleep time for up to a minute | a `CLOCK_REALTIME` `timerfd` with `TFD_TIMER_ABSTIME \| TFD_TIMER_CANCEL_ON_SET`; `ECANCELED` ticks at once; the monotonic timer only under an override (A15) |
| 86 | The keyboard focus of the internal lock (review: feasibility) | unspecified; an `OnOpen` secure surface would trip S1's `lock_focus_changed` error and refocus | focus `None` for the whole internal lock, keys through `KeyAction::LockUi`; `lock_focus_changed` and `lock_give_keyboard` know `PhaseKind::Internal` (A10) |
| 87 | A keyboard-holding popup losing the focus (review: feasibility) | nothing closed the launcher when a mapping window took the keyboard | KIT.8's `on_focus_changed` body closes the surface without restoring its recorded focus (A26) |
| 88 | Age labels between minute ticks (review: requirements) | with minute ticks, `1m` could show until an age of 2 min 59 s | `ShellSource::wall_wants` returns the next label change; CMP.9 tests `2m` at 120 s (A15) |
| 89 | The lock screen's blurred wallpaper (review: requirements) | CMP.13 and CMP.14 ran side by side and neither requested the blurred variant | CORE.3 requests and holds both variants and exposes `panel_wallpaper`; CMP.14 depends on CORE.3 (A23) |
| 90 | Locking from an uninstalled tree (review: requirements) | A10 dropped 01's shipped confdir, so `cargo run` without `sudo make install` refused every lock and idle lock | skarn-auth running from a cargo target directory falls back to the tree's `data/pam/` when the system has no service file; an installed one never does (A10) |
| 91 | `panel-helper/Cargo.toml` (mechanical check) | HLP.13 appended to it without being in its hot-file row; the checker did not compare Files columns with each other | HLP.13 added to the row; check-plan.py now requires every file two packages list to be a hot file naming both |
| 92 | CMP.2's rule in `src/config/lint.rs` (mechanical check) | #70 gave CMP.2 an edit of the file CFG.4 creates, and nothing on CMP.2's path depended on CFG.4 | CMP.2 depends on CFG.4 (wave 4, no re-wave); check-plan.py now requires every editor of a created file to depend on its creator |
