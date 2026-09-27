# 02 — Skarn shell, milestone S2, area KIT: the UI kit, the renderer and where the panel lives

> **Contract.** This draft is amended by `00-contract.md`, whose §0 wins over it. Sections that 00
> overrides start with a **Contract** note naming the amendment; everything else stands as
> written. Package ids, dependencies, lanes, hot files and waves are 00 §2's; decisions to revisit
> are settled in 00 §0.3.

> **Status.** Design for milestone S2, area **KIT**. The S2 contract (`00-contract.md`, written from
> this and the sibling area documents) will be authoritative; where it and this document disagree
> the contract wins. The components document (`03-components.md`, area **CMP**) calls this area
> "01"; the file is `02` by the name the lead gave it, and the contract renumbers. Nothing in the
> repository, the user's files or the session was changed to write this; Skarn and `qs` were not
> started.

This document says how Skarn draws a native, always-present, KDE-like panel with its popups,
menus, tooltips, toasts and secure overlays: what the widget kit (`src/ui/kit`) gains, what the
Vulkan renderer gains, where every piece of shell UI sits in the scene, how it gets pointer and
keyboard input without being a Wayland client, how time and animation work without costing an
idle desktop anything, and how it is tested without a live session. It does not specify what the
components show (CMP), the helper protocol (PROTO), the helpers (HELP, AUTH) or the lock state
machine (CMP.14 / AUTH); it specifies what they stand on and names every interface between them.

**Conventions**

* Paths are relative to `/mnt/HDD/Projects/Skarn`, branch `main` at `91738dd`. Every `file:line`
  was checked at that commit. `smithay:` is
  `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`; `cosmic-text:`,
  `chrono:` the same registry at the versions `Cargo.lock` pins (cosmic-text 0.15.0, chrono
  0.4.45, tiny-skia 0.12.0 through resvg 0.47).
* Research reports cited (all in `target/shell-reports/s2/`): **[KR]** `kit-renderer.md`, **[AP]**
  `architecture-protocol.md`, **[HS]** `helper-services.md`, **[UX]** `ux-spec.md`. The sibling
  design **[CMP]** `design/03-components.md`. S1: **[S1]** `docs/design/shell/00-contract.md`.
* Sizes are logical pixels at scale 1 unless they say "px physical". The user's only output is
  DP-1, 3840×2160 at scale 1.5 = 2560×1440 logical (`~/.config/skarn/config.toml:25-27`).
* Kinds of decisions: **U** the user's (binding), **N** a new rule this design sets, **R** a rule
  reconciled with the existing code or a sibling document, **Q** a choice the user may want to
  revisit (implemented with the default given; §20 lists them).
* "Shell surface" means a rectangle of kit-drawn UI that Skarn places in one of its bands (the bar,
  a popup, a menu, a tooltip, a toast, a secure overlay). It is **not** a Wayland surface.

**What I verified and what I did not.** Every statement about Skarn's or Smithay's code comes
from reading it at the commits above. I measured nothing at runtime: every timing below is a
budget or an estimate and says so. I did not start Skarn, did not connect to the session, and
wrote only this file.

---

## 0. Summary

1. **The kit is extended, not replaced.** Its model stays: a pure layout into a retained display
   list with stable ids, painted into render elements that damage nothing when idle
   (`src/ui/kit/mod.rs:1-30`, `src/ui/kit/paint.rs:10-20`). It gains font families, a
   translucent `PanelTheme`, text **measurement at layout time**, **wrapped paragraphs** with
   spans, **images** of any size (`Prim::Image`), CPU-rasterised **shapes** (arcs, rings, needles,
   gradients), a GPU **drop shadow**, group opacity and offset for animation, and the widgets the
   panel needs (slider, tabs, menus with cascading submenus, tooltips, virtualised lists and grids,
   calendar grid, progress line, dropdown, secret text entry).
2. **A non-modal host** (`src/panel/host.rs`, `ShellHost`) sits beside the S1 modal manager
   (`src/ui/mod.rs:17-35`, which stays for system-modal dialogs). It owns placement, painting,
   hit testing, hover timing, the light popup grab, keyboard focus, and repaint scheduling of
   every shell surface, on every output.
3. **Bands.** Front to back on an output that shows no fullscreen window: pointer → overlays
   (modal dialogs, **secure band**: the lock UI) → **popup band** → overlay layer → **toast
   band** → top layer → **bar band** → windows → bottom and background layers → **wallpaper
   band**. A fullscreen window hides the bar and toasts (and keeps direct scanout); an open
   popup is drawn over it. The lock shows only the secure band. Captures include the wallpaper,
   bar, toast and popup bands and never the overlays (§11).
4. **Input without a Wayland client.** `PointerTarget::Shell` and `KeyboardFocusTarget::Shell`
   are new variants; the bar and popups get left, middle, right, wheel (both axes), drags,
   hover enter/leave and keys, turned into `ShellActivation`s for CMP. No Smithay grab is used:
   a click outside an open popup closes it and is consumed, as an `xdg_popup` grab would; a
   drag captures the pointer until release (§9).
5. **Time.** Animations run on the display's own frame loop and stop by themselves; quantised
   progress (a toast's shrinking line, a slowly moving ring) asks for a frame only when a
   physical pixel changes. The wall clock ticks once a second, aligned to the second, and a tick
   that changes nothing visible lays out and renders nothing; outputs that are off, locked or
   covered by fullscreen are never repainted for it (§10).
6. **GPU vs CPU.** The existing hybrid stays: fills with SDF corners on the GPU; text, icons,
   SVG, shapes and gradients rasterised on the CPU at the output's exact scale and cached as
   textures. One new pipeline: an analytic **drop shadow** reusing the 240-byte push block
   (§6). No backdrop blur in S2: the only blurred picture is the album cover, blurred by the
   helper (U, R with [CMP] C20).
7. **Nothing blocks the compositor.** Theme icons, bundled SVGs, large downscales and local time
   offsets are computed on a new worker thread, `skarn-ui-raster`; untrusted images arrive decoded
   from the helper in sealed memfds; fonts load on their thread and the panel draws provisionally
   until they are ready (the S1 code joins that thread on first use, `src/decor/mod.rs:718-724`,
   which S2 stops doing on the render path); big uploads are split into bands (§5).
8. **Exclusive zone.** The bar's height is taken off every output's work area in
   `Skarn::work_area` (`src/layer.rs:74-77`), the one choke point every placement and the IPC use.
   Layer-shell clients keep Smithay's arrangement (Smithay cannot reserve a compositor strip,
   `smithay:desktop/mod.rs:56-68`, `desktop/wayland/layer.rs:248-431`); a bottom-anchored client
   bar would overlap the panel (§8.3, Q).
9. **Damage.** Smithay damages every element whose index from the front changes
   (`smithay:backend/renderer/damage/mod.rs:626-657`), so the element count of a band is kept
   constant while anything animates, and opening or closing a surface costs one full-output
   redraw, once (§11.4).
10. **Tests** without a live session: unit tests of every pure part (placement, measurement
    guards, calendar, easing, wall clock, key filter), the whole-compositor seat harness
    (`src/input/seat_tests.rs`) for routing and focus, `--ui-preview` scenes at 1, 1.5 and 2 in
    SDR and PQ with pixel and damage checks under real Vulkan validation, and headless e2e
    readbacks with an injectable wall clock (§17).
11. **Sixteen packages** `S2.KIT.0` … `S2.KIT.15` in five lanes (§18). The first visible bar needs
    KIT.0, 1, 6, 7, 8, 9 and CMP's bar.

---

## 1. Decisions

> **Contract (00):** KR-5a is confirmed (L3). KR-13's one-second tick is A15's minute-or-second
> resolution. KR-15: the accent is `[decorations] accent`, not `panel_accent`, and `Theme::accent`
> reads it (A4); the keys are CFG.1's.

| Id | Kind | Decision | Source / reason |
|---|---|---|---|
| KR-1 | U | Skarn holds all panel state and draws every pixel with its own kit and renderer; helpers only do blocking and untrusted work. | brief; [AP] §1 |
| KR-2 | N | **Module placement.** Primitives, widgets, text, images, shapes, time: `src/ui/kit/`. The non-modal host, bands, placement, input routing, zone and `PanelTheme`: `src/panel/{mod,host,theme,zone}.rs` and `src/panel/host/*`. The raster worker: `src/ui/kit/raster.rs`. The shadow pipeline: `shaders/shadow.frag`, `src/render/{pipeline,frame}.rs`. Components are CMP's (`src/panel/*`, [CMP] §4). | [CMP] §4 names `src/panel/{mod,host,theme}.rs` as KIT's |
| KR-3 | N | **Bands**, front to back: pointer, overlays (debug strip, sharing indicator, modal dialogs and scrim, **secure band**), **popup band**, overlay layer, **toast band**, top layer, **bar band**, windows, bottom layer, background layer, **wallpaper band**. | brief; [KR] §3.1 |
| KR-4 | N | **Fullscreen.** The fullscreen branch draws the popup band when a popup is open on that output, else nothing new: bar, toasts and wallpaper stay hidden and an untouched fullscreen output keeps direct scanout. | [UX] §1.6; [CMP] C2 |
| KR-5 | N | **Secure band** (overlay path, never captured, in front of fullscreen windows): the native lock screen's UI. The clipboard manager, power grid, polkit dialog and wallpaper picker are S1 modal `Dialog`s, also overlays ([CMP] C2). | brief ("never captured"); see KR-5a |
| KR-5a | N | While the session is locked a capture of an output shows the lock colour only (the scene's lock branch, `src/backend/render_elements.rs:700-716`, keeps returning early); the native lock UI is never in a capture. This differs from [CMP] C2 ("lock UI yes"), which the contract must settle; this document's reason is the brief's rule and that a lock screen shows the user name and the time. | brief; S1 01 W35 concerned client lockers |
| KR-6 | N | **Captures** include the wallpaper, bar, toast and popup bands (KDE does; the screenshot tool's frozen stills show an open menu). A hover preview's live picture shows its placeholder in captures (no thumbnail inside a capture). Toasts in screen shares: **Q**. | [KR] §3.1; §11.3 |
| KR-7 | N, Q | **Exclusive zone**: the bar's strip is subtracted in `Skarn::work_area`; layer-shell clients keep Smithay's `LayerMap::arrange`. A client bar anchored to the bottom is drawn over the panel. | [KR] §3.2 option A; Smithay's `layer` module is `pub(crate)` (`smithay:desktop/mod.rs:64`) |
| KR-8 | N | **Pointer**: `PointerTarget::Shell(ShellHit)`; every button and the wheel reach shell surfaces; clicks on them never focus or raise a window; no Smithay pointer grab is used (the modal manager's grabs defer their work because of the seat lock, `src/ui/mod.rs:56-64`); outside click with a popup open closes it and is **consumed** (press and release); drags capture the pointer until release. | [KR] §3.6; [UX] §1.4 |
| KR-9 | N | **Keyboard**: `KeyboardFocusTarget::Shell(ShellFocus)`, no Wayland surface. The key filter (`src/input.rs:258-312`) sends non-bind keys to the focused shell surface; binds still win, except a key that types text without Ctrl, Alt or Super while a text field has the focus. Focus returns to what had it when the surface closes. | [KR] §3.6 |
| KR-10 | N | **GPU**: fills with SDF corners (existing), **drop shadow** (new pipeline). **CPU, cached as textures at the exact output scale**: text, paragraphs, icons, SVG, shapes, gradients. No mipmaps: images are downscaled on the CPU to the slot's pixel size. No backdrop blur in S2. | [KR] §4 |
| KR-11 | U, R | The album cover is the only blurred picture; the **helper** sends a 64 px box-blurred copy and Skarn scales it up bilinearly under a scrim, clipped to the card. | brief; [CMP] C20 |
| KR-12 | N | **Images**: pixels from outside (tray pixmaps, notification images, album art, clipboard images, wallpapers and thumbnails) are decoded by the helper and arrive as sealed RGBA memfds; Skarn only validates, maps and uploads. Skarn itself rasterises only theme icons and bundled SVGs, on `skarn-ui-raster`, never on the main thread. | [AP] §4.5; brief |
| KR-13 | N | **Time**: frame-driven animation (no timer per frame); quantised wakes; the wall clock ticks once a second aligned to the second ([CMP] C13), local time offsets computed off the main thread. | [KR] §3.7; brief |
| KR-14 | N | **Text**: measurement at layout time (cached), wrapped paragraphs with spans and a line limit, an explicit Nerd-glyph family, secret text never stored as plain text in any cache. | [KR] §1.3 |
| KR-15 | U, R | **Colours** in `[decorations]` as fifteen `panel_*` keys with Breeze Dark defaults, key names as [CMP] §1.4; the panel keeps each colour's alpha. The titlebar defaults move to Breeze Dark too (**Q**, agreeing with [CMP] C6), which also makes S1's dialogs Breeze (their accent is `active_border`, `src/ui/kit/mod.rs:144`). | brief; §13 |
| KR-16 | U | JetBrainsMono Nerd Font at 13 px (10 pt), bar 46 px, from `[panel] font`, `font_size`, `height` ([CMP] §2.2). | brief |
| KR-17 | N | **Multi-output**: a bar per output with its own painters; popups on the output of the button, or the focused output for key-opened ones; toasts on the focused output; secure lock UI on every output; the modal manager keeps its own host choice (`src/ui/mod.rs:28-33`). | [UX] §1.5; [CMP] C30 |
| KR-18 | R | **HDR**: every shell element is tagged sRGB SDR and converted by the shaders (`src/ui/kit/paint.rs:178-180`); translucent fills blend in the output's encoding (PQ on HDR, `docs/HDR.md` "Blending"). | [KR] §3.4 |
| KR-19 | N | **Damage rule**: a band's element count is constant while anything in it animates; counts change only when a surface opens or closes or a list changes length. | §11.4 |
| KR-20 | N | `build.rs` recompiles when any `shaders/*.glsl` changes (the include list is globbed), fixing the missing `rounded.glsl` (`build.rs:16`). | [KR] §1.5 |
| KR-21 | N | Popups and menus close when the session locks, when a modal dialog opens, when their output goes away, and when `panel` is turned off; toasts hide while locked. | [UX] §1.4 |
| KR-22 | N, R | **Synthetic input** (IPC pointer and key actions, the typist) reaches the bar, popups and toasts; it never reaches the secure band (the S1 gate already closes for modal dialogs and the lock, [S1] §1.2). | [CMP] §1.3 |

---

## 2. Architecture

### 2.1 Modules

> **Contract (00):** A2: `src/panel/mod.rs` is created by CFG.1; KIT appends `host`, `theme`,
> `zone` and the clock. A9: `src/ui/kit/text.rs` has no markup parser. The `[decorations]` keys
> and titlebar defaults are CFG.1's. `docs/ARCHITECTURE.md` is DOC.1's (A20).

| Path | New / changed | Contents | Package |
|---|---|---|---|
| `build.rs` | changed | `INCLUDES` replaced by every `shaders/*.glsl`; `SHADERS` gains `shadow.frag` | KIT.0, KIT.5 |
| `src/ui/kit/mod.rs` | changed | `Font { family }`, `FontFamily`, `Prim` variants (§3.3), `Theme` tokens (§3.2), `Frame` additions | KIT.1–KIT.5 (serialize) |
| `src/ui/kit/layout.rs` | new | `Row` (flex row), `Stack`, `LayoutCx`, `measure`-driven helpers | KIT.1 |
| `src/ui/kit/measure.rs` | new | `TextMeasure`, `MeasureCache`, provisional estimates | KIT.1 |
| `src/ui/kit/text.rs` | new | `RichText`, `Span`, the markup subset parser, paragraph metrics and link rectangles | KIT.2 |
| `src/ui/kit/image.rs` | new | `ImageStore`, `ImageKey`, `ImageSource`, `Fit`, memfd validation, upload bands | KIT.3 |
| `src/ui/kit/raster.rs` | new | the `skarn-ui-raster` worker: icon lookups, SVG, resize, local time offsets | KIT.3 |
| `src/ui/kit/shape.rs` | new | `Shape`, `Paint`, tiny-skia rasterisation and its cache key | KIT.4 |
| `src/ui/kit/time.rs` | new | `Tween`, `Ease`, `Quantised`, `WallClock`, `WallTime` | KIT.6 |
| `src/ui/kit/paint.rs` | changed | `PaintCx`, family in `TextKey`, paragraphs, images, shapes, shadows, opacity and offset, pending icons | KIT.1–KIT.5 (serialize) |
| `src/ui/kit/nav.rs` | changed | buttons, drags, horizontal scroll, virtual lists' index navigation | KIT.8, KIT.12 |
| `src/ui/kit/text_edit.rs` | changed | selection, paste, secret mode | KIT.12 |
| `src/ui/kit/widgets.rs` | changed (A) | `pub mod` lines for the new widget files | KIT.10–KIT.12 |
| `src/ui/kit/widgets/{slider,tabs,progress,row,dropdown,menu,tooltip,list,grid,calendar,entry}.rs` | new | §12 | KIT.10–KIT.12 |
| `src/panel/mod.rs` | new | `Panel` (the `Skarn` field: host, theme, zone; CMP appends its fields, (A)) | KIT.7 |
| `src/panel/theme.rs` | new | `PanelTheme` from `[decorations] panel_*` and `[panel]` | KIT.1 |
| `src/panel/host.rs`, `src/panel/host/{place,scene,input,focus,timers,tests}.rs` | new | `ShellHost` and everything in §7, §9, §10, §11 | KIT.7, KIT.8 |
| `src/panel/zone.rs` | new | the bar's exclusive strip, refit of maximised windows | KIT.9 |
| `src/backend/render_elements.rs` | changed | `SkarnRenderElement::Shadow`, bands in `output_elements_except` | KIT.5, KIT.7 (serialize) |
| `src/backend/overlay.rs` | changed | secure band | KIT.7 |
| `src/backend/surface.rs` | changed | `RenderContext` gains the panel; frame requests in the idle branch | KIT.7 |
| `src/capture/scene.rs` | changed | captures pass the panel to the scene | KIT.7 |
| `src/decor/mod.rs` | changed | `panel_*` keys (A), `text_renderer_ready`, the non-blocking text path, raster and image handles, `PointerTarget::Shell`, `pointer_target` order | KIT.1, KIT.3, KIT.8 |
| `src/decor/text.rs` | changed | `measure`, `render_paragraph`, `has_family` | KIT.1, KIT.2 |
| `src/input.rs` | changed | routing (§9) | KIT.8 (serialize) |
| `src/state.rs` | changed | `KeyboardFocusTarget::Shell`, `Skarn::panel` field (A), cursor precedence | KIT.7 (A), KIT.8 |
| `src/layer.rs` | changed | `work_area` subtracts the strip | KIT.9 |
| `src/render/{pipeline,frame,upload}.rs`, `shaders/shadow.frag`, `shaders/prebuilt/shadow.frag.spv` | new / changed | the shadow pipeline, `create_memory_texture` | KIT.5, KIT.3 |
| `src/backend/testctl.rs`, `e2e/src/testctl.rs` | changed (A) | `set-wall-clock` verb | KIT.6 |
| `src/ui/preview.rs`, `src/panel/host/preview.rs` | changed (A), new | kit and host preview scenes | KIT.14 |
| `e2e/tests/kit.rs` | new | §17.4 | KIT.14 |
| `docs/UI-KIT.md` | new | the kit and host for implementers | KIT.15 |

### 2.2 What runs where

| Thread | What | Blocks on | Talks to the main thread |
|---|---|---|---|
| main (calloop) | layout, painting, hit testing, input routing, timers, element assembly, uploads into the renderer's batch | nothing (S1 §1.1); bounded CPU work only, budgets in §16 | — |
| `skarn-ui-raster` (new, lazy, nice +5) | theme icon lookup and decode, SVG rasterisation at any size, CPU downscale of big images, local-time offsets | the file system (icon themes, `/etc/localtime`) | commands: non-blocking `mpsc`; results: `calloop::channel` |
| font loader (S1) | `TextRenderer::new` (`src/decor/text.rs:84-104`) | fontconfig | the main thread polls `JoinHandle::is_finished` and a ping source wakes it (§4.1) |
| `skarn-icons` (S1) | the desktop index; IPC icon PNGs (`src/ipc/icons.rs:1-27`) | unchanged | unchanged; its index is shared with the raster worker as an `Arc` |
| helpers (PROTO/HELP/AUTH) | image decoding, D-Bus, PipeWire, PAM | their own work | SEQPACKET link; images as memfds (§5.4) |

### 2.3 Life of a frame

1. Input, a helper `Done`, a wall-clock tick, a raster result or a timer changes something. The
   owner (CMP) bumps the revision of the affected surface; the host marks it stale and asks for a
   repaint of the outputs where it is **visible** (§7.8).
2. `render_surface` (`src/backend/surface.rs:894`) builds the display list. Inside
   `output_elements_except` (`src/backend/render_elements.rs:687`) each band asks the host for the
   output's elements: the host re-lays out stale surfaces through CMP's `ShellSource::layout`
   (§7.1), then paints each with the painter set of that output and scale.
3. The painter reuses every element whose content is unchanged (same id, same commit), so the
   damage tracker damages only what changed.
4. After the frame: if a visible surface is animating, the vblank's own re-render (surface.rs,
   `frame_finish` schedules a render after every presented frame) draws the next step; if a frame
   produced no damage but an animation still runs, the idle branch asks for the next frame at the
   animation's next step (§10.2).

### 2.4 State on `Skarn`

> **Contract (00):** A2: `Panel` also holds `enabled`, `config` (CFG.1), `core` (CORE.2), `stats`
> (TEST.2) and `ui` (CMP.1).

```rust
// src/state.rs (A): one field, one constructor line.
pub panel: crate::panel::Panel,

// src/panel/mod.rs
pub struct Panel {
    /// The non-modal host: surfaces, bands, input state, painters, timers.
    pub host: ShellHost,
    /// Built from [decorations] panel_* and [panel]; rebuilt when either changes.
    pub theme: PanelTheme,
    /// The bar's strip per output, for the work area (§8.3).
    pub zone: BarZone,
    /// The wall clock (§10.4).
    pub clock: WallClock,
    // CMP appends: components, the PanelModel replica, the DeskView, the helper links (A).
}
```

`Panel` exists whether or not `[general] panel` is on: with it off the host has no surfaces, no
timer is armed, and `zone` is empty, so the S1 behaviour is byte for byte what it was.

---

## 3. The kit model

### 3.1 Fonts

```rust
/// A font: size (logical px), weight and family.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub size: f32,
    pub bold: bool,
    pub family: FontFamily,
}

/// Which configured family a font uses. Copy, so `Font` stays Copy and `Prim` stays cheap to
/// compare; the names come from the config at paint time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontFamily {
    /// `[decorations] font` (the S1 dialogs; "" = fontconfig sans-serif).
    Ui,
    /// `[panel] font` ("JetBrainsMono Nerd Font").
    Panel,
    /// Nerd glyphs: the panel font if it has them, else the first installed of
    /// "Symbols Nerd Font Mono", "Symbols Nerd Font" (§4.4).
    Glyphs,
}
```

* Every existing `Font { size, bold }` literal gains `family: FontFamily::Ui`; `Theme::font`
  (`src/ui/kit/mod.rs:164-185`) fills it from the theme's family, so S1 dialogs are unchanged.
* The painter's `TextKey` (`src/ui/kit/paint.rs:111`) gains the family; the decorations
  generation already covers a renamed family.

### 3.2 Themes

> **Contract (00):** A4: `PanelTheme::accent` reads `[decorations] accent`; the other tokens the
> `panel_*` keys.

`Theme` (`src/ui/kit/mod.rs:108-139`) gains the tokens the panel needs and a family; the widgets
keep taking `Ctx { theme, state }`, so every S1 widget draws with either palette.

```rust
pub struct Theme {
    // S1 fields unchanged: card, tile, text, text_dim, accent, on_accent, hover, danger,
    // outline, scrim, radius, font_size, bold, generation.
    pub family: FontFamily,          // Ui for Theme::new, Panel for Theme::panel
    pub active: Rgba,                // selection / open button / current tab
    pub divider: Rgba,
    pub warning: Rgba,
    pub positive: Rgba,
    pub shadow: Rgba,                // drop shadow colour (fixed: black at 40 %)
    pub control_radius: i32,         // buttons and cells (4 for the panel, `radius` for dialogs)
}

impl Theme {
    /// S1: unchanged, the new tokens derived (active = accent at 25 %, divider = outline,
    /// warning = #f67400, positive = #27ae60, shadow = black 40 %, control_radius = radius).
    pub fn new(config: &DecorationsConfig, generation: u64) -> Theme;
    /// The panel's palette: alphas kept (no `.with_alpha(255)`), radius 6, control radius 4.
    pub fn panel(theme: &PanelTheme, generation: u64) -> Theme;
}
```

`PanelTheme` (`src/panel/theme.rs`) holds the fifteen colours of [CMP] §1.4 by those names, the
family name, size, bar height, and the type scale of [CMP] C7:

```rust
pub struct PanelTheme {
    pub bar: Rgba, pub popup: Rgba, pub card: Rgba, pub card_hover: Rgba, pub card_active: Rgba,
    pub border: Rgba, pub divider: Rgba, pub text: Rgba, pub subtext: Rgba, pub accent: Rgba,
    pub on_accent: Rgba, pub negative: Rgba, pub neutral: Rgba, pub positive: Rgba,
    pub desktop: Rgba,
    pub font_family: String,         // [panel] font
    pub font_size: f32,              // [panel] font_size, 13.0
    pub bar_height: i32,             // [panel] height, 46
    pub generation: u64,             // bumped on any change
}
impl PanelTheme {
    pub fn from_config(decorations: &DecorationsConfig, panel: &PanelConfig, generation: u64) -> Self;
    /// caption 11, body 13, title 16, glyph 16, glyph_small 14 at font_size 13, scaled with it
    /// (round(font_size * k), k = 11/13, 1, 16/13, 16/13, 14/13).
    pub fn font(&self, style: PanelText) -> Font;
    pub fn line(&self, style: PanelText) -> i32;   // ceil(size * 1.25), as the kit's Theme::line
    pub fn kit(&self) -> Theme;                    // Theme::panel(self, self.generation)
}
pub enum PanelText { Caption, Body, Strong, Title, Glyph, GlyphSmall, Display(u16) }
```

### 3.3 Primitives

The five S1 variants keep their fields (so the S1 painter code and tests change only where a
field was added); five variants are new. Every variant keeps `key` and `clip`.

```rust
pub enum Prim {
    Fill { key, rect, color, radii, clip },                          // S1
    Text { key, rect, text: String, font, color, align, clip },      // S1; font has a family now
    Icon { key, rect, source: IconSource, clip },                    // S1; now asynchronous (§5.3)
    Glyph { key, rect, glyph: Glyph, color, clip },                  // S1
    Thumb { key, rect, source: ThumbKey, radii, placeholder, color, clip }, // S1
    /// Wrapped text: at most `max_lines` lines of `width = rect.w`, the last one ellipsised,
    /// top-aligned in `rect` (§4.2).
    Paragraph { key: PrimKey, rect: Rect, text: Arc<RichText>, font: Font, color: Rgba,
                max_lines: u16, align: Align, clip: Option<Rect> },
    /// A picture: `fit` into `rect`, rounded with `radii`, then cut to `round` (another
    /// rounded rectangle, for a picture larger than its card) and to `clip`.
    Image { key: PrimKey, rect: Rect, image: ImageKey, fit: Fit, radii: [f32; 4],
            round: Option<RoundClip>, opacity: u8, placeholder: Option<Rgba>, clip: Option<Rect> },
    /// A vector shape rasterised on the CPU at the output's scale (§6.1).
    Shape { key: PrimKey, rect: Rect, shape: Shape, clip: Option<Rect> },
    /// A soft shadow of the rounded box `rect` (§6.2), drawn by the GPU.
    Shadow { key: PrimKey, rect: Rect, radii: [f32; 4], blur: f32, spread: i32,
             offset: (i32, i32), color: Rgba, clip: Option<Rect> },
    /// A secret: `len` dots, never the text (§4.5).
    Dots { key: PrimKey, rect: Rect, len: u16, font: Font, color: Rgba, align: Align,
           clip: Option<Rect> },
}

pub struct RoundClip { pub rect: Rect, pub radii: [f32; 4] }
pub enum Fit { Cover, Contain, Stretch }
```

`Frame` gains builder methods for each (`paragraph`, `image`, `shape`, `shadow`, `dots`), with
the S1 rule that an empty rectangle adds nothing and a transparent one keeps its place
(`src/ui/kit/mod.rs:438-452`). Two more `Frame` additions:

* `pub drags: Vec<DragArea>` — widgets that capture the pointer while pressed
  (`DragArea { id, rect, axis: Axis }`), filled by the slider.
* `ScrollArea` gains `axis: Axis` (`Vertical` as S1, or `Horizontal`) and `content_width`, and
  `WidgetState::scroll` keeps one offset per id whatever the axis.

### 3.4 Layout and measurement

S1 lays out by rectangle arithmetic without measuring (`src/ui/kit/mod.rs:9-11`). Shell surfaces
size themselves to text (tray, chips, menus, tooltips, the clock), so layout gets a context:

```rust
pub struct LayoutCx<'a> {
    pub theme: &'a Theme,
    pub state: &'a WidgetState,
    pub measure: &'a mut TextMeasure<'a>,
    /// The monotonic time of this layout (animations, §10.1).
    pub now: Duration,
    /// The host output's logical size and scale (scale only for pixel-exact choices, §10.3).
    pub host: Size<i32, Logical>,
    pub scale: f64,
}

pub struct TextMeasure<'a> { /* the text renderer if ready, the cache, the family names */ }
impl TextMeasure<'_> {
    /// Width of one line in logical px: ceil(advance) + 1 (§4.3 guard). Cached.
    pub fn width(&mut self, text: &str, font: Font) -> i32;
    /// Lines, height and link rectangles of a paragraph at `width`, at most `max_lines`.
    pub fn paragraph(&mut self, text: &RichText, font: Font, width: i32, max_lines: u16) -> ParagraphMetrics;
    /// False while the fonts load: widths are estimates (0.6 × size per char) and the frame is
    /// marked provisional, to be laid out again when the fonts arrive.
    pub fn ready(&self) -> bool;
}
```

`Row` is a one-pass flex row: children with `Fixed(w)`, `Content` (measured) or `Flex(weight)`
widths, a gap, cross-axis centring, start/end groups (the bar's left and right halves). It is a
pure function returning rectangles; tests cover overflow (flex children shrink to zero first,
then content children are ellipsised from the one marked `shrink_first`).

### 3.5 Widget state

`WidgetState` (`src/ui/kit/mod.rs:241-254`) gains, all `Default`:

```rust
pub pressed_button: Option<MouseButton>,   // Left | Middle | Right
pub drag: Option<WidgetId>,                // the widget capturing the pointer
pub hover_since: Option<Duration>,         // when `hover` last changed (tooltip, preview delays)
pub open: Option<WidgetId>,                // the widget whose popup or submenu is open
pub selected: Option<WidgetId>,            // a list's or menu's current row (keyboard)
pub anim: AnimState,                       // per-widget tweens (§10.1), compared by value
```

It stays `PartialEq`, so the host's frame cache (like `Ui::ensure_layout`, `src/ui/mod.rs:808`)
re-lays out exactly when something a layout reads changed.

### 3.6 The painter

`Painter::elements` (`src/ui/kit/paint.rs:165-174`) keeps its signature for S1 callers and gains a
sibling taking a context, which the S1 one calls:

```rust
pub struct PaintCx<'a> {
    pub origin: Point<i32, Logical>,        // the surface's top-left, output-local
    pub offset: Point<f64, Logical>,        // animated slide (added to origin, rounded to px)
    pub opacity: f32,                       // group opacity 0..=1 (fades)
    pub scale: Scale<f64>,
    pub renderer: &'a mut VulkanRenderer,
    pub deco: &'a mut Decorations,          // fonts, icons, the raster worker, the image store
    pub thumbs: &'a dyn ThumbSource,
    pub output_color: &'a OutputColorState,
}
pub fn paint(&mut self, frame: &Frame, cx: &mut PaintCx<'_>) -> Vec<SkarnRenderElement>;
```

* **Group opacity** multiplies a fill's colour alpha (a new commit only when the product
  changes) and a texture element's `alpha` (`MemoryRenderBufferRenderElement::from_buffer` takes
  one, `smithay:backend/renderer/element/memory.rs:481-489`; S1 passes `None`,
  `src/ui/kit/paint.rs:553`). The texture shader already multiplies by it (`shaders/texture.frag`,
  `pc.uv_off.z`).
* **Offset** moves every element; the damage tracker damages the old and new geometry only.
* **Painter sets.** A surface is painted per (output, scale): `PainterSet` keeps one `Painter`
  per `round(scale × 1000)`, at most three, dropping one unused for 10 s. The display paints at
  the output's scale; a capture at another scale (a thumbnail of the output, a scaled
  screencast) gets its own painter instead of making the display's re-rasterise every frame
  (the S1 sweep drops whatever one paint did not use, `src/ui/kit/paint.rs:392-398`).
* **Pending textures.** An icon or image not ready yet draws its placeholder (nothing, or
  `placeholder` colour as a fill with the image's radii) and is looked up again on the next
  paint; the cache entry is never "missing forever" (S1 caches misses, `paint.rs:365-371`,
  which stays for real misses: a lookup that finished without a result).

---

## 4. Text

### 4.1 Fonts that are not ready

`Decorations::text_renderer` joins the loader thread on first use (`src/decor/mod.rs:718-724`), a
wait of up to seconds on a cold fontconfig cache ([S1] §1.1 forbids it). S2 adds
`Decorations::text_ready(&mut self) -> bool`, which moves the handle into `Ready` only when
`JoinHandle::is_finished()`, and a ping the loader thread sends when it returns (a
`calloop::ping`, registered in `Decorations::new`). The shell's measure and paint paths call
`text_ready` and never `text_renderer` while it is false: text prims are skipped, frames are
marked provisional, and the ping repaints every output with a shell surface. The S1 titlebar
path keeps its behaviour (out of scope; the risk is noted in §19).

### 4.2 Paragraphs and spans

> **Contract (00):** A9: Skarn does not parse markup; `parse_markup` and its fuzz target move to
> the helper (HLP.3). The kit's `RichText` is built from the helper's spans after PROTO.2's bounds
> check.

```rust
pub struct RichText { pub spans: Vec<Span> }            // Arc'd in Prim::Paragraph
pub struct Span { pub text: String, pub bold: bool, pub italic: bool, pub underline: bool,
                  pub link: Option<u16> }               // index into the owner's link list

/// The notification markup subset: <b>, <i>, <u>, <a href>, &amp; &lt; &gt; &quot; &apos;,
/// <br/> and '\n'. Everything else (tags, <img>) is dropped with its tags, keeping its text.
/// Returns the spans and the link targets. Pure; fuzzed (§17.1).
pub fn parse_markup(input: &str, max_bytes: usize) -> (RichText, Vec<String>);
```

* The helper already sanitises markup ([HS] §3); Skarn parses again because it must never trust
  it, and the parser is total (never panics, bounded by `max_bytes`, 8 KiB for notification
  bodies).
* `TextRenderer::render_paragraph(text, spec, width_px, max_lines, color) -> Option<(Image,
  Vec<LinkBox>)>` uses cosmic-text's `set_rich_text` (`cosmic-text:buffer.rs:738`) with
  `Wrap::WordOrGlyph`, and ellipsises the last kept line by the S1 binary search
  (`src/decor/text.rs:17-20`). Links are underlined in the accent colour; their boxes (physical)
  go back to layout through `TextMeasure::paragraph`, which returns them in logical px so the
  owner can add hits.
* Cost: a 4-line notification body ≈ one S1 title per line (estimate, unmeasured); cached by
  (text hash, font, colour, width, scale, max_lines).

### 4.3 Measurement guard

Layout measures at scale 1 and the painter rasterises at the output's scale into the rectangle's
physical width (`paint.rs:225-236`). Advances scale linearly (cosmic-text positions glyphs from
unhinted shaping), but rounding could make a raster a pixel wider than `round(w × s)` and ellipsise
a label that fits. `TextMeasure::width` therefore returns `ceil(w) + 1`. A unit test renders a
corpus (every panel string, digits, a tray title, Swedish å ä ö) at 1, 1.25, 1.5, 1.75 and 2 and
asserts the raster never needs an ellipsis in the measured width.

### 4.4 Nerd glyphs

cosmic-text falls back per script and, last, over every face (`cosmic-text:font/fallback/mod.rs:
461-476`), so a Private Use Area code point renders from *some* Nerd face (Mono or Propo, by sort
order) and a missing glyph walks all 180+ Nerd faces the first time ([KR] §1.3: `fc-list | grep
-ci nerd` = 180). Rules:

* Icon glyphs are always drawn with `FontFamily::Glyphs`, whose name resolves once per theme
  generation: the panel font if `TextRenderer::has_family` finds it, else "Symbols Nerd Font
  Mono", else "Symbols Nerd Font", else the panel font anyway (tofu, and a warning once).
* Untrusted strings (tray titles, notification text, window titles in menus) are drawn with the
  panel font; their PUA characters fall back as cosmic-text decides. No filtering.
* Digits of the clock and ages are stable because the panel font is monospaced (no tabular
  feature needed).

### 4.5 Secret text

A password must never become a `String` in a cache key. The painter's text cache keys on the
string (`paint.rs:111`), so a secret field draws `Prim::Dots { len }` only: one "●" texture per
(font, colour, scale) repeated `len` times (a row of identical elements with keys `(id, part+i)`,
up to 64; longer inputs show 64). The secret buffer itself is `SecretEdit` (§12.11): a
`zeroize::Zeroizing<String>` with a fixed capacity reserved up front (1024 bytes) and input beyond
it refused, so it never reallocates and leaves no copy behind; `Debug` prints `SecretEdit(n
chars)`. `zeroize` (1.8, MIT/Apache-2.0) is a new dependency.

---

## 5. Images and icons

### 5.1 Identity and sources

```rust
/// A picture's identity: content-addressed (the helper's ImageId, 16 bytes of SHA-256 over
/// width, height and pixels, [AP] §4.5) or derived from what Skarn rasterises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey(pub u128);

pub enum ImageSource {
    /// Decoded by the helper; defined through ImageStore::define (§5.4).
    Helper,
    /// A bundled SVG (include_bytes!), rasterised at the slot's pixel size with `fit`.
    BundledSvg { name: &'static str, bytes: &'static [u8] },
    /// Pixels made in-process (tests, previews, the modal dialogs' stand-ins).
    Memory(Arc<Image>),
}
```

`ImageKey` for a bundled SVG is `hash(name)`; the store keys rasterisations by `(ImageKey,
physical size, fit)`.

### 5.2 The store

> **Contract (00):** A8: the pixels arrive premultiplied ARGB8888 (01 §5.6); limits are per use
> (`ImageLimit`, 01's table); wallpapers are held apart from the LRU with the handles CORE.3
> keeps.

`ImageStore` lives in `Decorations` (every painter already gets `&mut Decorations`,
`paint.rs:171`), with the raster worker's handle:

* **Helper images** are kept as their sealed read-only mapping (§5.4) plus, per renderer
  context, a GPU texture uploaded on first use. They are drawn as texture elements (the S1
  `Thumbnail` variant, `ColorManaged<TextureRenderElement<VulkanTexture>>`,
  `src/backend/render_elements.rs:232-233`), scaled by the GPU from a size the helper already
  chose for the use ([AP] §4.5: tray 2× 22 px, notification image ≤ 256 px, album art ≤ 512 px,
  wallpaper = largest output mode).
* **Skarn-rasterised images** (icons, SVGs) are `Image`s drawn 1:1 through `MemoryRenderBuffer`
  as S1 does.
* **Budget**: helper images ≤ 96 MiB CPU+GPU (LRU; wallpapers counted separately, ≤ 2 × the
  output count); rasterised icons and SVGs ≤ 32 MiB. Eviction of a helper image sends
  `ImageRelease` (PROTO); a surface naming an evicted or unknown key draws its placeholder,
  never an error ([AP] §4.5).
* **Large uploads.** `import_memory` copies all rows into a staging buffer on the main thread
  (`src/render/upload.rs:426-456`). An image over 4 MiB (wallpapers: 33 MB at 4K) is created
  empty with a new `VulkanRenderer::create_memory_texture(format, size)` and filled with
  `update_memory` in bands of at most 4 MiB, one band per rendered frame; it is drawn only when
  complete (the previous wallpaper stays meanwhile). Budget: ≤ 4 MiB of staging copies per frame.
* **Downscale.** Without mipmaps (`src/render/offscreen.rs:37`) a texture more than 2× larger
  than its slot aliases. A helper image drawn at less than half its size in both axes is
  downscaled on the raster worker (box filter) to the slot's pixel size, cached under
  `(key, px)`; until then the full-size texture is drawn.

### 5.3 Theme icons off the main thread

S1 looks up and decodes theme icons on the main thread on first use
(`Decorations::icon`, `src/decor/mod.rs:786-801`, `IconLoader::load_named`). S2:

* `Decorations::icon_async(source, px) -> IconLookup { Ready(Arc<Image>) | Pending | Missing }`
  answers from the loader's cache; on a miss it sends `RasterJob::Icon` with the source's facts,
  the theme, the desktop index `Arc` and `px`, and records the request (deduplicated by
  `(icon_hash, px, generation)`).
* The worker runs the S1 chain (`icons::chain`, `theme_lookup`, `load_file`,
  `src/decor/icons.rs:151-240, 631`) and additionally **downscales** PNGs larger than 1.5× `px`
  on the CPU (tiny-skia's bilinear pipeline in two halving steps, as the thumbnails do), so the
  GPU always samples about 1:1.
* The result goes into the loader's cache on the main thread (`on_raster_done`), which repaints
  the outputs that drew the icon pending (the host knows which surfaces asked; the modal manager
  and the titlebars get `schedule_repaint_all`).
* **Every** painter's `Prim::Icon` uses it: S1 dialogs, the host, and (**N**) titlebars, whose
  icon appears a frame later on a cold cache. Without a running worker (previews, unit tests) the
  S1 synchronous path stays, so those stay deterministic.
* Cold launcher: 200 icons at 48 px × 1.5 = 72 px arrive in visible-first order (the host sends
  jobs for visible rows first, §12.8); budget: first grid frame ≤ 2 ms CPU on the main thread,
  icons in ≤ 150 ms on a warm disk (estimate).

### 5.4 Helper images (the PROTO boundary)

> **Contract (00):** A8: `define` takes `limit: ImageLimit`; the pixels are premultiplied
> ARGB8888, so no conversion is done on upload; `ImageKey = u128::from_le_bytes(ImageId.0)`;
> CORE.3 calls it.

The PROTO link delivers `ImageDefine { id, w, h, stride }` with one fd ([AP] §4.4). KIT provides
the Skarn-side validation and import, which PROTO calls:

```rust
impl ImageStore {
    /// Validates and adopts a helper image. Errors are protocol errors (PROTO kills the helper).
    pub fn define(&mut self, id: ImageKey, fd: OwnedFd, w: u32, h: u32, stride: u32)
        -> Result<(), ImageError>;
    pub fn forget(&mut self, id: ImageKey);
    pub fn take_releases(&mut self) -> Vec<ImageKey>;   // evicted; PROTO sends ImageRelease
}
pub enum ImageError { NotSealed, WrongSize, TooLarge, Map(Errno) }
```

* Checks, in order: `fcntl(F_GET_SEALS)` includes `SEAL_SHRINK | SEAL_GROW | SEAL_WRITE |
  SEAL_SEAL`; `1 ≤ w, h ≤ 8192`; `stride ≥ 4w`, `stride % 4 == 0`; `fstat` size = `stride × h`;
  `stride × h ≤ 256 MiB`. Then `mmap(PROT_READ, MAP_SHARED)`. A sealed memfd cannot shrink, so the
  mapping can never SIGBUS the compositor ([AP] §4.5).
* Pixels are straight-alpha RGBA8 sRGB ([AP] §4.5); the upload converts to the premultiplied
  `Argb8888` the kit uses (`src/decor/image.rs`) row by row inside the banded copy, so no second
  full-size buffer exists.
* rustix gains the `mm` feature (`Cargo.toml:24`, (A)).

---

## 6. Shapes, shadows and the renderer

### 6.1 Shapes and gradients (CPU)

```rust
pub enum Shape {
    /// An arc of a circle centred in rect, from `start` clockwise over `sweep` (degrees, 0 = 12
    /// o'clock), stroke `width`, round or butt caps; sweep 360 = a ring.
    Arc { start: f32, sweep: f32, width: f32, caps: Caps, paint: Paint },
    /// A line from `a` to `b` in rect-local logical px (the dial needle; rotation is the
    /// caller's trigonometry), stroke `width`, round caps.
    Line { a: (f32, f32), b: (f32, f32), width: f32, paint: Paint },
    /// A filled circle (the needle's hub, the calendar's today dot).
    Disc { paint: Paint },
    /// A rounded-rectangle outline (a 1 px card edge without nested fills).
    Stroke { radii: [f32; 4], width: f32, paint: Paint },
    /// A filled rounded rectangle with a gradient (fills of one colour are Prim::Fill).
    Gradient { radii: [f32; 4], paint: Paint },
}
pub enum Paint { Solid(Rgba), Linear { from: (f32, f32), to: (f32, f32), stops: SmallStops } }
pub enum Caps { Round, Butt }
```

* Rasterised with tiny-skia (already linked through resvg, used by the screenshot annotations,
  `src/screenshot/annotate.rs:11`) at `physical_rect(rect)` size, anti-aliased, premultiplied, on
  the **main thread** (small and cached: a 136 px ring at 1.5 is 204² px, estimated ≤ 0.3 ms).
* Cache key: the shape with every float quantised to 1/64 and the physical size. An animated
  shape (the dials' 300 ms easing, the doughnut's second hand) produces one texture per distinct
  quantised value; §10.3 limits how often that is.
* Gradients are CPU on purpose: a GPU gradient in `solid.frag` would have to be expressed in the
  frame's physical space (the damage tracker splits draws, `shaders/rounded.glsl:5-8`), which
  needs push-constant room the block does not have (`src/render/pipeline.rs:21-37`: 240 of 256
  bytes, "no spare slot").

### 6.2 The drop shadow (GPU)

KDE draws soft shadows under popups, menus and toasts. A CPU shadow of a 560×712 popup at 1.5
would be a ~1 M px texture per size; the analytic shadow is exact at every scale and costs no
memory.

* **Shader** `shaders/shadow.frag`: coverage of a rounded box convolved with a Gaussian, using
  the closed-form approximation for rounded rectangles (the error function along the nearer
  axis, integrated per row — the method of Evan Wallace's "fast rounded rectangle shadows").
  Inputs reuse the push block: `color` = premultiplied shadow colour; `corner_rect` = the box
  (physical); `corner_radii` = its radii; `uv_off.x` = sigma (physical px); `uv_off.y` = 0
  (reserved). `uv_off` is texture-only today (`push_constants.glsl`), and `quad.vert` only turns
  it into `v_uv`, which `shadow.frag` ignores. The block stays 240 bytes.
* The colour conversion is `color.glsl`'s, like the solid shader, so HDR outputs convert it.
* **Pipeline**: `Pipelines` (`src/render/pipeline.rs:203-214`) gains `shadow_blend`; the cache
  loads `shadow.frag.spv`; `build.rs` compiles it and commits the prebuilt SPIR-V
  (`shaders/prebuilt/`).
* **Frame API**: `VulkanFrame::draw_shadow(&mut self, dst: Rectangle<i32, Physical>, damage:
  &[Rectangle<i32, Physical>], shadow: &ShadowParams)`, recorded like `draw_solid_internal`
  (`src/render/frame.rs:476`), one quad per damage rectangle.
* **Element**: `ShadowElement { id, commit, geometry, params }`, geometry = box grown by
  `ceil(3σ) + spread` and moved by `offset`, no opaque region; a new variant
  `SkarnRenderElement::Shadow(ColorManaged<ShadowElement>)` in `render_elements!`
  (`src/backend/render_elements.rs:221-236`). Its commit moves only when the params change.
* Default: menus and popups σ = 12, offset (0, 4), black 40 %; toasts σ = 8. Not the bar.
* Validation: `--test-renderer` gains a shadow case (a model of the Gaussian's centre and its
  far tail) under the S1 validation layers ([S1] §1.7).

### 6.3 `build.rs`

`INCLUDES` (`build.rs:16`) lists `push_constants.glsl` and `color.glsl` but not `rounded.glsl`,
which `solid.frag` and `texture.frag` include, so editing it rebuilds nothing. KIT.0 replaces the
constant with a directory walk: every `shaders/*.glsl` gets a `rerun-if-changed` line; a unit test
in `build.rs`'s own module is not possible, so the check is a `#[test]` in `src/render/pipeline.rs`
that reads `shaders/` and asserts every `#include "x"` names an existing file (catches typos the
glob cannot).

---

## 7. The host: shell surfaces and bands

### 7.1 Surfaces and their source

> **Contract (00):** A15: `ShellSource` gains `wall_wants(id, now) -> WallWants { seconds,
> at_unix_ms }`, OR-ed by the host after each paint into `WallClock::{set_resolution, want_at}`.
> A31: `ShadowStyle` is KIT.7's type and `SurfaceSpec.shadow` draws nothing until KIT.5 appends the
> shadow element to the host scene.

The host does not call into components through `&mut Skarn`. It keeps each surface's geometry
and input state, and asks a **source** (CMP's `Panel` components) for frames lazily, when it
paints or hit-tests a stale surface — the S1 modal manager's `ensure_layout` pattern
(`src/ui/mod.rs:808`).

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShellId(pub u64);                       // allocated by the host

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Band { Wallpaper, Bar, Toast, Popup, Secure }

pub struct SurfaceSpec {
    pub band: Band,
    pub output: String,                            // host output name
    pub place: Place,                              // §7.3
    pub keyboard: KeyboardMode,                    // None | OnOpen (takes focus) | OnClick
    pub dismiss: Dismiss,                          // how the popup grab treats it (§9.4)
    pub input: bool,                               // false: pointer passes through (tooltips)
    pub shadow: Option<ShadowStyle>,
    pub parent: Option<ShellId>,                   // submenu chains, tooltips of a surface
    pub animation: Option<Transition>,             // open: fade/slide (§10.1)
}

/// Implemented by CMP (one impl for the whole panel; it dispatches on the id).
pub trait ShellSource {
    /// Card size for the host output (the host clamps to the output's work area − margins).
    fn size(&self, id: ShellId, cx: &mut LayoutCx<'_>) -> Size<i32, Logical>;
    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_>) -> Frame;
    /// Bumped by the owner whenever layout's inputs other than the WidgetState changed.
    fn revision(&self, id: ShellId) -> u64;
    /// The picture of a Prim::Thumb (hover previews), None in captures.
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>> { None }
    /// The next monotonic time this surface's content changes by itself (a toast line step, an
    /// age label, a ring), or None. Asked after every paint (§10.3).
    fn next_change(&self, id: ShellId, now: Duration, scale: f64) -> Option<Duration> { None }
}

impl ShellHost {
    pub fn open(&mut self, spec: SurfaceSpec, now: Duration) -> ShellId;
    pub fn close(&mut self, id: ShellId);                    // and its children
    pub fn update(&mut self, id: ShellId, f: impl FnOnce(&mut SurfaceSpec));
    pub fn invalidate(&mut self, id: ShellId);               // relayout at next use
    pub fn state(&self, id: ShellId) -> Option<&WidgetState>;
    pub fn state_mut(&mut self, id: ShellId) -> Option<&mut WidgetState>; // owner-driven focus, scroll
    pub fn rect(&self, id: ShellId) -> Option<Rect>;         // output-local logical, last placement
    pub fn widget_rect(&self, id: ShellId, w: WidgetId) -> Option<Rect>; // anchors, test verb
    pub fn take_events(&mut self) -> Vec<(ShellId, WidgetId, ShellActivation)>;
    pub fn take_keys(&mut self) -> Vec<(ShellId, UiKey)>;    // keys the kit's nav did not use
    pub fn dismissed(&mut self) -> Vec<ShellId>;             // closed by the grab, output loss, lock
    pub fn is_open(&self, band: Band, output: Option<&str>) -> bool;
}
```

`ShellActivation` is exactly what [CMP] §5.3 calls `PanelActivation` (CMP re-exports it):

```rust
pub enum ShellActivation {
    Click { button: MouseButton, double: bool },        // on release over the pressed widget
    Key(Activation),                                     // Enter | Space on the focused widget
    Wheel { dx: f64, dy: f64, v120: Option<i32> },
    DragStart { x: f64, y: f64 }, DragMove { x: f64, y: f64 }, DragEnd, // widget-local logical
    HoverEnter, HoverLeave,                              // after the widget's hover delay (§9.3)
}
pub enum MouseButton { Left, Middle, Right }
```

`Skarn::panel_apply` (CMP) drains `take_events`, `take_keys` and `dismissed` after every input
event (the place S1 runs `ui_apply`, `src/input.rs` `finish_seat_input`) and in `panel_refresh`.

### 7.2 Bands on an output

The host keeps, per output, the open surfaces of each band in stacking order (bar: one; popups:
open order, a submenu above its parent, tooltips last; toasts: the stack; secure: one per
output). A band's elements are painted front to back into one `Vec` per call, so the list's shape
only changes when a surface opens or closes (KR-19).

### 7.3 Placement

Pure functions in `src/panel/host/place.rs`, unit-tested exhaustively (§17.1).

```rust
pub enum Place {
    /// The bar: the output's bottom strip, full width.
    BarStrip,
    /// Anchored to a rectangle (output-local logical; a button's rect in the bar, a menu row).
    Anchored { anchor: Rect, edge: Edge, gap: i32, align: CrossAlign },
    /// At a point with an offset (the clipboard manager's rule, [UX] §9), flipping at edges.
    AtPoint { point: Point<i32, Logical>, offset: (i32, i32) },
    /// Centred in the work area.
    Centred,
    /// Computed by the owner (toasts, via ToastStack, §7.6).
    Fixed(Point<i32, Logical>),
}
pub enum Edge { Above, Below, Right, Left }
pub enum CrossAlign { Centre, Start, End }

/// Where a card of `size` goes. `bounds` = the output's logical rect (output-local), `bar` =
/// the bar's strip if shown. Margin 8 from the edges ([UX] §1.4).
pub fn place(place: &Place, size: Size<i32, Logical>, bounds: Rect, bar: Option<Rect>) -> Rect;
```

Rules:

* **Above** (bar popups): bottom edge `gap` (5) above the anchor's top; centred on the anchor;
  slid horizontally into `[8, W − 8 − w]`. The launcher's anchor is its button, so it lands 8 px
  from the left edge (Kickoff, U). If the card is taller than the space above, its height is
  clamped to `anchor.top − gap − 8` and the content scrolls (the source's `size` sees the clamp
  through `LayoutCx::host`).
* **Right** (submenus): left edge at the anchor row's right edge − 4 (overlap), top at the row's
  top − the menu's padding; flips to **Left** when it would cross the right margin; slid
  vertically into the bounds minus the bar.
* **AtPoint**: `point + offset`; mirrored to the other side of the point on the axis that would
  cross the far edge, then clamped.
* A surface never overlaps the bar unless it is the bar or placed `Fixed`.
* Re-placement happens on every layout (a popup follows its button when the task list reflows),
  on output mode or scale changes, and when the work area changes.

### 7.4 Popups and chains

* A **popup chain** is a root popup and its descendants (submenus, a dropdown's list, a tooltip
  over a popup). At most one chain per output is open; the host does not enforce CMP's "one bar
  popup at a time" (C10) beyond closing chains on outside clicks: opening a new root popup is
  CMP's `close` then `open`.
* Closing a surface closes its descendants first, in reverse order, each reported in
  `dismissed()`.

### 7.5 Menus

Menus are kit surfaces built from a model; CMP's task menu, tray menu (DBusMenu, cascading,
[CMP] C18) and the launcher's context menu use it.

```rust
pub struct MenuModel { pub items: Vec<MenuItem>, pub min_width: i32 }   // 240 tasks, 260 tray
pub struct MenuItem {
    pub id: u32, pub label: String,      // mnemonic underscores already stripped by the owner
    pub icon: Option<MenuIcon>,          // theme name or ImageKey
    pub kind: MenuKind,                  // Normal | Check(bool) | Radio(bool) | Separator | Submenu(MenuModel)
    pub enabled: bool, pub danger: bool, pub shortcut: Option<String>,
}
pub struct MenuStack { /* open levels, each a ShellId with its model and selected row */ }
impl MenuStack {
    pub fn open(host: &mut ShellHost, model: MenuModel, anchor: Place, output: &str, now) -> MenuStack;
    pub fn event(&mut self, host: &mut ShellHost, ev: MenuInput, now) -> Option<MenuOutcome>;
}
pub enum MenuOutcome { Activated(Vec<u32> /* path of ids */), Closed }
```

* Rows 30 px, separators 9 px, icons 16 px, check and radio marks, disabled at 50 %, shortcut text
  right-aligned in `subtext` ([UX] §5), width = max(min_width, widest row measured) clamped to
  480.
* Submenus open after 200 ms of hover or with Right/Enter; they stay while the pointer moves
  into them; hovering another row closes an open submenu after 200 ms unless the pointer is in it.
  Left or Esc closes one level; Esc on the root closes the menu.
* Up/Down/Home/End move, skipping separators and disabled rows; typing a letter selects the next
  row starting with it.
* A submenu whose model is not there yet (DBusMenu `AboutToShow` pending, [AP] §4.6) shows one
  disabled row "…" and is replaced when the owner calls `MenuStack::set_submenu(path, model)`.

### 7.6 Tooltips and toasts

* **Tooltip**: `Band::Popup`, `input: false`, placed `Above` its widget with gap 5 (a bar item: 5
  px above the bar, [CMP] §1.5), max width 360, wrapped `body` text, radius 4, padding 6×4, no
  shadow. Shown `HoverEnter` + 500 ms after the pointer settles on a widget with a tooltip
  (`Frame::tooltip(id, RichText)` registers it), hidden on press, leave, or when its owner's
  popup opens. The host owns tooltips entirely: CMP only registers texts.
* **Toasts**: `ToastStack` (pure) computes each toast's `Fixed` origin: bottom-right of the
  focused output, 10 px from the right edge, 5 px above the bar, newest nearest the bar, 8 px
  apart, oldest dropped from the stack when it would cover 75 % of the height ([UX] §6.3). A
  change of order animates positions over 150 ms; entering toasts slide in from the right edge
  and fade (150 ms). CMP owns timers, content and suppression ([CMP] C16).

### 7.7 The secure band

`Band::Secure` surfaces are drawn by `overlay_elements` (`src/backend/overlay.rs:72-98`) after the
modal manager's elements (so a modal dialog stays in front), in front of fullscreen windows and
never in a capture. S2 puts only the native lock screen there (CMP.14 opens one per output while
locked). The host routes input to it only while the session is locked, and never synthetic input
(KR-22). The overlay list is kept while locked (`output_elements_except` keeps `custom` in the
lock branch, `src/backend/render_elements.rs:698-716`), so the lock UI shows over the lock colour.
`ShellHost::secure_drawn(output) -> bool` tells the lock code whether an output's last frame held
its lock surface (the "locked when every output presented a locked frame" guarantee, CMP.14).

### 7.8 Visibility

```rust
pub struct Visible { pub wallpaper: bool, pub bar: bool, pub toast: bool, pub popup: bool, pub secure: bool }
fn visible(output) -> Visible
```

| Output state | wallpaper | bar | toast | popup | secure |
|---|---|---|---|---|---|
| normal | ✓ | ✓ | ✓ | ✓ | – |
| fullscreen window shown (`crate::shell::fullscreen_window`, `src/backend/render_elements.rs:718`) | – | – | – | ✓ | – |
| locked | – | – | – | – (closed) | ✓ |
| off (DPMS) | – | – | – | – | – |

The host requests repaints only of outputs where the changed surface is visible
(`schedule_repaint_output` already does nothing for an output that is off,
`src/backend/surface.rs:440-450`). A surface that changed while hidden is re-laid out when it next
shows (its revision is compared then).

---

## 8. Where the panel lives

### 8.1 Switch and lifecycle

> **Contract (00):** A24: the switch reaches KIT through the body of
> `on_panel_config_changed(&PanelConfigDiff)`.

`[general] panel` (default `false`, [CMP] C4) is consumed here. Turning it on creates a bar
surface (`Band::Bar`, `Place::BarStrip`, `keyboard: None`) per output and the wallpaper surfaces
(CMP.13 fills them); turning it off closes every shell surface, empties the zone (refitting
maximised windows, §8.3) and disarms the wall clock. Output added: a bar is opened for it; output
removed: its surfaces close (reported in `dismissed()`), popups that were keyboard-opened there
are not moved (CMP reopens on the focused output if it wants). Hooks: one line each in
`on_output_added`, `on_output_removed`, `on_output_power_changed`, `on_lock_changed`,
`on_modal_changed`, `on_config_reloaded` (`src/hooks.rs:175-274`, (A)).

### 8.2 The bar surface

The bar's frame is CMP's (`src/panel/bar.rs`, [CMP] §4: item order, widths, dividers, overflow).
KIT provides the strip, its background and its top edge line as part of the host's `BarStrip`
placement (so the zone and the drawn strip can never disagree), the `Row` layout the bar uses, and
`widget_rect` so popups anchor to items. Order (U, [CMP] C9): launcher, workspace pills, divider,
opened apps | tray, divider, notifications, mixer, control centre, clock.

### 8.3 The exclusive zone

* `BarZone` holds the strip per output: `Rect { x: 0, y: H − h, w: W, h }` (output-local
  logical), empty when `panel` is off.
* `Skarn::work_area` (`src/layer.rs:74-77`) becomes the intersection of S1's result with the
  output's rectangle minus the strip. Everything that places or fits windows already goes through
  it (`src/shell.rs:726, 767, 925, 1126, 1413, 1500-1519`, `src/workspace/actions.rs:307`,
  `src/workspace/shell.rs:549`), and so does the IPC's `work_area` (`src/ipc/host.rs:557`).
* The refit of maximised windows now in `arrange_layers` (`src/layer.rs:107-137`) moves into
  `Skarn::refit_maximized(output)`, called from there and when the strip changes (panel toggled,
  height changed, output resized). `LastZone` compares the combined area.
* Layer-shell clients are arranged by Smithay from the whole output (`smithay:desktop/wayland/
  layer.rs:253-267`), and Skarn cannot change that without a fork (`layer` is `pub(crate)`,
  `smithay:desktop/mod.rs:64`; positions live in the private `LayerState`,
  `desktop/wayland/layer.rs:459-469`). So a Waybar anchored to the bottom sits on the panel's
  strip, drawn in front of it (top layer before the bar band), and both zones are subtracted from
  the windows' area. Documented; a vendored arrange is the follow-up (§20 Q3).
* Fullscreen windows ignore the work area as today.

### 8.4 Per output

Each output's bar has its own `PainterSet`, so text and icons are rasterised at that output's
scale (the indicator's precedent, `src/ui/indicator.rs:28-33`). Popups are placed in their host
output's coordinates and never span outputs; a popup whose output changes scale is re-laid out
and re-rasterised on its next paint.

---

## 9. Input

### 9.1 Pointer target

`PointerTarget` (`src/decor/mod.rs:469-472`) gains `Shell(ShellHit)`:

```rust
pub struct ShellHit {
    pub id: ShellId, pub band: Band, pub output: String,
    pub local: Point<f64, Logical>,      // surface-local
    pub widget: Option<WidgetId>,        // the front-most hit, if any
    pub cursor: CursorIcon,
}
```

`Skarn::pointer_target` (`src/decor/mod.rs:1091-1140`) becomes, front to back (mirroring §11):

1. lock (S1, unchanged; while locked the host answers for the secure band first);
2. **popup band** of the output under the pointer (surfaces with `input: true`);
3. overlay layer (S1);
4. **toast band**, unless that output shows a fullscreen window;
5. fullscreen window and its dialogs (S1);
6. top layer (S1);
7. **bar band**;
8. windows, bottom and background layers (S1);
9. **wallpaper band** (so a click on the bare desktop is a click on the wallpaper, which CMP may
   use to close popups: it is outside every popup anyway).

`Skarn::surface_under` (`src/state.rs:669-675`) maps `Shell` to `None`, as it does for decorations,
so the client under a shell surface gets `leave`.

### 9.2 Motion, cursor, hover

* `move_pointer_to` (`src/input.rs:942-961`) calls `panel_pointer_moved(location, &target)`
  after `update_decoration_hover`: the host updates `hover`/`hover_since` of the surface under
  the pointer and clears it on the previous one, and starts hover timers (§9.3).
* The cursor: a new `Skarn::shell_cursor: Option<CursorIcon>`, taking precedence over
  `decoration_cursor` and below `ui_cursor` in `refresh_cursor_status` (`src/state.rs:679-688`).
* While a drag is captured (§9.5) motion goes to the host and `pointer.motion` is called with no
  focus, so no client sees it.

### 9.3 Hover timing

The host keeps a single calloop `Timer` armed for the earliest of: tooltip due (500 ms), a
widget's `HoverEnter` delay (per hit: 0 by default; 300 ms for a task button's preview, [UX]
§3.3), a `HoverLeave` grace (250 ms for the preview), a submenu open or close (200 ms). Times are
monotonic `Duration`s as S1's (`src/ui/mod.rs:66-78`), so tests drive a made-up clock. The hit
gains `hover_delay` and `leave_grace` fields (`Frame::hit_with(id, rect, cursor, HitOpts)`).

### 9.4 Buttons and the light popup grab

> **Contract (00):** A26: before a press on a `Shell` target, when the pointer or keyboard is
> grabbed, `Skarn::end_client_grabs()` dismisses a client's popup chain and unsets both grabs (a
> client `xdg_popup` grab would otherwise outlive the swallowed press); an interactive move or
> resize ends too.

`deliver_button` (`src/input.rs:1109-1149`) gains, before its S1 body:

```text
press:
  if a drag is captured                      → ignore the press (swallow its release)
  target = pointer_target(location)
  if a popup chain is open on any output
     and target is not Shell(popup or bar band of that chain's output, or secure)
                                             → host.dismiss_chains(); swallow press+release; return
  if target is Shell(hit) and the surface takes input
                                             → host.press(hit, button, now); swallow; return
                                               (no update_keyboard_focus, no raise, no client)
release:
  if the button was swallowed                → host.release(location, button, now) if it was a
                                               shell press; return
```

* "Swallow" = neither `pointer.button` nor the decoration path runs for that press and its
  release; a `swallowed_buttons: SmallVec<u32>` on `Skarn` remembers them, so Smithay's button
  state stays consistent (it never saw either).
* Clicks on the bar with a popup open reach the bar (switching popups is one click, [UX] §1.3).
* A press on a surface's widget sets `pressed` + `pressed_button`; the release over the same
  widget produces `Click { button, double }` (double within S1's `DOUBLE_CLICK`, 400 ms,
  `src/ui/mod.rs:153`); a release elsewhere produces nothing. Right and middle clicks activate on
  release too (KDE menus open on release; the pointer can still cancel by moving off).
* A press on a surface with `keyboard: OnClick` gives it the keyboard focus (§9.6).
* Pointer bindings (`Super`+drag, `src/input.rs:1101-1104`) still run first, as today.

### 9.5 Drags

A press on a `DragArea` (§3.3) captures the pointer: `DragStart { x, y }` (widget-local), then
`DragMove` on every motion wherever the pointer is (clamped to the layout), then `DragEnd` on the
release of the same button. Capture ends early if the surface closes, the session locks or a modal
dialog opens (then `DragEnd` is still sent). The slider (§12.1) is the only S2 user.

### 9.6 Wheel

`pointer_axis` (`src/input.rs:1260-1269`) routes a frame to the host when the pointer is over a
shell surface: the host scrolls the innermost `ScrollArea` of the matching axis under the pointer
by `amount` (smooth: logical px as given; wheel: 3 rows or 48 px per notch, `v120`-aware), and
otherwise emits `Wheel { dx, dy, v120 }` to the hit widget (the mixer's ±5 %, the tray's
`Scroll`). The client under the surface gets nothing (it has no pointer focus there anyway).

### 9.7 Keyboard focus

> **Contract (00):** A26: an `OnOpen` surface runs `end_client_grabs()` before `set_focus(Shell)`
> (a live `PopupKeyboardGrab` ignores other focus) and records the popup's root window or layer,
> never the dead popup; KIT.8's `on_focus_changed` body closes a surface whose focus another path
> took, without restoring. A10: secure-band surfaces use `keyboard: None`; the internal lock keeps
> the focus `None`.

```rust
// src/state.rs
pub enum KeyboardFocusTarget { Window(..), Popup(..), Layer(..), Lock(..), Shell(ShellFocus) }
#[derive(Clone, Debug)]
pub struct ShellFocus { pub id: ShellId, alive: Arc<AtomicBool> }
impl PartialEq for ShellFocus { /* by id */ }
```

* `IsAlive` reads the flag (cleared by `close`); `WaylandFocus::wl_surface` is `None`;
  `KeyboardTarget` is all no-ops (keys never reach it: the filter intercepts them), `surface()` is
  `None` (`src/state.rs:128-140`).
* Opening a surface with `keyboard: OnOpen` records the current focus and sets
  `KeyboardFocusTarget::Shell`; closing it restores the recorded focus if it is still alive and
  shown, else runs the S1 focus refresh — the `exclusive` layer surface precedent
  (`src/layer.rs:21-26`).
* The lock wins: popups are closed when the session locks before the lock takes the keyboard
  (`lock_keeps_keyboard`, S1). A modal dialog closes popup chains first (KR-21), so its session
  records the restored window as the focus to return to.
* The key filter: `KeyFilter` (`src/input.rs:258-274`) gains `shell: ShellKeys` (`None`, `Nav`,
  `Text`, `Secure`) computed from the focus. In `press` (`src/input.rs:288-312`), after the lock
  and modal checks:

```text
if shell != None:
    typing = key.text.is_some() && !mods.ctrl && !mods.alt && !mods.logo
    if shell == Text && typing          → suppressed.push(key); return KeyAction::Shell(key)
    if let Some(bind) = action          → as today (binds win: Super+Space toggles the launcher)
    if runtime bind / global shortcut   → as today, with the same typing exception
    if is_modifier(key)                 → None (forwarded; the Shell target ignores it)
    suppressed.push(key); return KeyAction::Shell(key)
```

* `KeyAction::Shell(key)` → `Skarn::panel_key(key)`: the host first applies kit navigation
  (Tab, arrows, Home, End, PgUp, PgDn, Enter, Space; `src/ui/kit/nav.rs:165`) to the focused
  surface; what it does not use is queued for the owner (`take_keys`) — text for a field, Esc,
  Delete, Ctrl+Tab.
* Key repeat: the S1 repeat machinery for dialogs (`RepeatInfo`, `src/ui/mod.rs:658`) is reused
  for shell keys (arrows and Backspace repeat at the keyboard's rate).
* **Synthetic** key presses with `shell == Secure` are dropped like modal ones
  (`src/input.rs:594-597`); pointer input from synthetic sources is dropped by the host for
  secure surfaces.
* Dead keys and compose do not work in shell text fields, as in S1 dialogs (`src/ui/mod.rs:
  414-424`); documented.

---

## 10. Time and animation

### 10.1 Tweens

```rust
pub enum Ease { Linear, OutCubic, InOutCubic }
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween { pub from: f32, pub to: f32, pub start: Duration, pub duration: Duration, pub ease: Ease }
impl Tween {
    pub fn value(&self, now: Duration) -> f32;
    pub fn done(&self, now: Duration) -> bool;
    pub fn retarget(&mut self, to: f32, now: Duration);    // from the current value, no jump
}
pub struct Transition { pub fade_ms: u16, pub slide: (i32, i32), pub ease: Ease } // open only
```

* Open transitions: popups fade 110 ms and rise 6 px; toasts slide in from the right and fade
  150 ms; closing is immediate ([UX] §1.4, §15). The host applies them as `PaintCx::opacity` and
  `offset`, so they need no relayout.
* Widget tweens (button colour 120 ms, task indicator width 150 ms, slider knob 100 ms, dial
  value 300 ms OutCubic) live in `WidgetState::anim` keyed by widget id and part; a layout reads
  `cx.now` through `AnimState::value(key, target, now)`, which starts or retargets the tween when
  the target changes. A surface with a running tween is re-laid out every frame; one without is
  not.

### 10.2 Frames without timers

* A render builds the scene; the host notes each output's earliest "wants a frame at" among its
  visible surfaces (running tweens: the next frame; `next_change` of the source: a time).
* After a **rendered** frame the vblank handler already schedules the next render
  (`src/backend/surface.rs` `frame_finish` → `schedule_render_after`, line 1278), which
  paints the next animation step.
* After a frame with **no damage**, the idle branch (`src/backend/surface.rs:988-1010`) folds the
  host's wish into its `delay` next to the cursor animation, clamped to one frame duration there
  (`delay.clamp(frame_duration / 4, frame_duration)`); a wish further away than one frame arms
  the host's own timer instead, which calls `schedule_repaint_output`.
* When nothing animates the output renders nothing, and outputs that are off never render
  (`src/backend/surface.rs:905-907`).

### 10.3 Quantised progress

A value that moves slowly across pixels asks for a frame only when a **physical** pixel changes.
`Quantised::next_change(value(t), px_per_unit, now)` gives the time the drawn result next differs:

* a toast's 2 px line over 380 px at 1.5 = 570 px for ≥ 4 s: ≤ 143 frames a second for the
  shortest toast, 28 for a 20 s one, instead of every refresh;
* the doughnut ring (136 px, 12 px stroke, [UX] §8.3): about 10 changes a second at 1.5;
* the seek slider: one per second while playing ([UX] §8.5).

CMP returns these through `ShellSource::next_change`, using `Quantised`.

### 10.4 The wall clock

> **Contract (00):** A15: the timer is armed at the next minute, at the next second only while
> something visible shows seconds, and at any earlier instant a visible surface wants (idle: no
> wake-up). The API is `set_resolution`, `want_at` and `set_override(Option<WallClockOverride>,
> mono)`, not `set_active`. Without an override the timer is a `CLOCK_REALTIME` `timerfd` with
> `TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET`, so a suspend or a clock step re-ticks at once (the
> "within one second after resume" below no longer applies). A13: `set-wall-clock` takes `unix_ms`
> or `offset_ms`, `utc_offset_s = 0`, `frozen = false`; KIT.6 parses it, KIT.7 applies it and owns
> `panel_wall_tick`, TEST.1 owns `Session::set_wall_clock`.

```rust
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WallTime {
    pub mono: Duration,            // the monotonic now it was read at
    pub unix_ms: i64,
    pub utc_offset_s: i32,         // local offset valid at unix_ms
}
impl WallTime { pub fn local(&self) -> chrono::NaiveDateTime; }

pub struct WallClock { /* timer token, consumers, offset cache, override */ }
impl WallClock {
    pub fn now(&self, mono: Duration) -> WallTime;
    /// Tick once a second, at the next second boundary, while `active` (panel on and some output
    /// lit); ticks call Skarn::panel_wall_tick.
    pub fn set_active(&mut self, active: bool, handle: &LoopHandle<'static, Skarn>);
    /// Test hook: from now on unix time is `unix_ms + (mono − mono_at_set)` and the offset fixed.
    pub fn set_override(&mut self, unix_ms: i64, utc_offset_s: i32, mono: Duration);
}
```

* The tick is a calloop `Timer` re-armed each time for `1000 − (unix_ms mod 1000)` ms + 1 ms,
  so it stays aligned to the second even as it drifts; a wall-clock jump (NTP, resume, a manual
  change) is seen at the next tick. A monotonic timer does not run while suspended, so the first
  tick after resume comes within one second ([CMP] C13 accepts this).
* **Local offset** off the main thread: chrono's `Local` stats `/etc/localtime` at most once a
  second and re-parses it when it changed (`chrono:offset/local/unix.rs:106-150`), which is disk
  I/O. The raster worker computes `Local` offsets for the current and the next minute once a
  minute (at second 50) and whenever asked; the clock uses the cached offset for each minute.
  Offsets change only on minute boundaries in every time zone, so this is exact. Until the first
  answer (a few ms after start) the clock uses UTC and marks the time provisional (the bar shows
  nothing in the clock slot rather than a wrong time).
* **Tick cost**: `panel_wall_tick` asks every visible surface's source whether what it shows at
  this second differs (CMP compares strings: `HH:MM`, ages, `HH:MM:SS` when a tooltip shows)
  and invalidates only those; budget < 20 µs when nothing changed ([CMP] §1.2).
* **Test verb** `set-wall-clock {"unix_ms": i64, "utc_offset_s": i32}` on the headless test socket
  (`src/backend/testctl.rs`, one `TestRequest` arm, (A); `e2e/src/testctl.rs` gains
  `Session::set_wall_clock`). [CMP] §5.1 names the field `tz`; this document fixes it as a
  numeric offset because parsing IANA names needs the zone database on the main thread.

---

## 11. Scene integration

### 11.1 The scene function

`output_elements_except` (`src/backend/render_elements.rs:687-793`) gains one argument, `shell:
Option<&mut ShellScene<'_>>` (the host, CMP's source, the capture flag), `None` in the S1 tests
that call it (`src/lock/tests.rs:745-795`). Its callers: `output_elements` (display,
`render_elements.rs:636-646`, from `render_frame`, `src/backend/surface.rs:671-672`, whose
`RenderContext` gains `panel: &mut Panel`) and `output_scene` (captures, `src/capture/scene.rs:176-
177`).

```text
lock branch (render_elements.rs:703):      unchanged (custom already holds the secure band)
fullscreen branch (render_elements.rs:718): custom, [popup band if open on this output],
                                            overlay layer, dialogs, window
normal branch (render_elements.rs:767):    custom, popup band, overlay layer, toast band,
                                            top layer, bar band, windows, bottom and background
                                            layers, wallpaper band
```

`layer_elements(&map, &ABOVE, ..)` (`render_elements.rs:772`) is split into its two layers so the
toast band can sit between them. The wallpaper band is appended after `below` (last = back).

### 11.2 Overlays

`overlay_elements` (`src/backend/overlay.rs:72-98`) keeps its order (debug strip, indicator, modal
card and scrim) and appends the secure band last among overlays (behind the modal card and its
scrim, in front of everything in the scene).

### 11.3 Captures and thumbnails

* Captures of an output (screenshots, screencasts, the output thumbnails of the screencast
  picker) build the same list at their own scale and `OutputColorState::SDR`
  (`src/capture/scene.rs:141-185`), so they contain the bands of §11.1 painted by a painter of
  that scale (§3.6), with `ShellSource::thumbnail` answering `None` (a hover preview's slot shows
  its placeholder).
* Window thumbnails (`window_scene`, `src/capture/scene.rs:193`) contain no band.
* A popup must never show a thumbnail of an **output**: it would contain itself one frame late.
  The host asserts this in debug builds (`Prim::Thumb` keys of output sources are refused in
  popups).

### 11.4 Damage and caching

* Smithay damages an element whose index **from the front** changed
  (`smithay:backend/renderer/damage/mod.rs:626-657`, `z_index` from `render_elements.iter().
  enumerate()`), plus old and new geometry for moves and alpha changes. S1 already designs widgets
  around it (`src/ui/kit/widgets.rs:19-23`).
* Consequences, and the rules (KR-19):
  * opening or closing any shell surface in front of the windows shifts every element behind it:
    one full-output redraw per open or close (at 4K, one ordinary composite; budget ≤ 2 ms GPU,
    estimate);
  * a tooltip appearing is the same event;
  * animations never add or remove elements while they run (a fading popup keeps its elements at
    alpha 0 until closed; a tween never makes a fill empty: an indicator shrinking to 0 keeps a
    1 px transparent fill);
  * a list that changes length (tasks, tray, toasts) damages from its first changed element back;
    for the bar that is at most the bar plus what lies behind it.
* **Idle** = no damage: the painter's content keys (`paint.rs:10-20`) make an unchanged layout
  produce identical elements.
* **Clock**: a changed `HH:MM` is a new text texture (a new element id) at the same index: the
  damage is the clock's rectangle only. The preview asserts it (§17.3).

### 11.5 HDR and scale

* Everything shell-drawn is tagged `ImageDescription::SDR_SRGB` (`paint.rs:178-180`) and converted
  by the shaders; helper images are sRGB. On an HDR output SDR white is `sdr_white` (203 cd/m² by
  default, `docs/HDR.md`), and translucent fills blend in PQ, so the bar's 94 % background looks
  marginally different from SDR ([KR] §3.4); accepted.
* At 1.5 the 46 px bar is exactly 69 px; its origin `H − 46` is a whole physical pixel whenever
  `H − 46` is even (1394 on DP-1). Otherwise `physical_rect` (`src/decor/mod.rs:452-465`) rounds
  both corners, as for every S1 element, so the strip meets the output edge without a seam. Text
  and icons are rasterised at 1.5 and drawn 1:1 (`paint.rs:22-28`); icons are rasterised to the
  exact pixel size (SVG) or downscaled on the CPU (§5.3), never GPU-minified by more than 1.5×.

### 11.6 Direct scanout

A fullscreen output with no open popup builds S1's list (`render_elements.rs:718-765`), so direct
scanout is unaffected. With a popup open it composites, as S1 does for a fullscreen window's
dialogs.

---

## 12. Widgets

Every widget follows the S1 rules (`src/ui/kit/widgets.rs:1-23`): a function appending to a
`Frame`, fixed part numbers, the same primitives in every state (transparent when off), a hit and
a focus stop when interactive, disabled at 40 %. New files under `src/ui/kit/widgets/`, declared
from `widgets.rs`. Sizes are [UX]'s; each widget takes them as arguments with those defaults.

### 12.1 Slider (`slider.rs`)

```rust
pub struct SliderSpec { pub value: f32, pub enabled: bool, pub step: f32 /* keys, wheel: 0.05 */,
                        pub track: i32 /* 6 */, pub knob: i32 /* 14 */ }
pub fn slider(frame: &mut Frame, ctx: &Ctx, id: WidgetId, r: Rect, spec: &SliderSpec);
pub fn slider_value(r: Rect, spec: &SliderSpec, x: f64) -> f32;   // from a DragStart/DragMove x
```

Track (`divider`), fill (`accent`), knob (text colour, scaled 0.8 → 1 on hover over 100 ms). A
`DragArea` over the whole rectangle (the knob is easy to miss). Left/Right and wheel move by
`step`; Home/End to 0/1. The owner keeps the displayed value while dragging and ignores echoes
([AP] §4.6); the widget only draws what it is given.

### 12.2 Tabs (`tabs.rs`)

A segmented control, 32 px, equal halves ([UX] §7.2): one pill per tab, the current one
`card_active`; Left/Right in the group, Ctrl+Tab from anywhere in the surface (the owner maps it).
Player tabs ([UX] §8.5, ≤ 110 px each, ellipsised) use `tabs_fitted`, which measures labels.

### 12.3 Progress line (`progress.rs`)

`progress(frame, ctx, id, r, fraction, colour)`: a track and a fill of whole logical pixels; the
fraction is quantised to the output's physical pixels by the owner (§10.3), so the fill's commit
moves only when a pixel changes.

### 12.4 Rows and buttons (`row.rs`)

* `panel_button(frame, ctx, id, r, content, state)` — the bar's 46 px hit with a 32 px highlight,
  radius 4, states normal → hover → pressed → open ([CMP] §1.5), content = glyph, glyph + caption,
  icon, or text.
* `list_row(frame, ctx, id, r, RowContent { icon, title, subtitle, trailing })` — a 30–64 px row
  with hover and selection; used by menus, the history, the mixer, the clipboard manager.
* `badge_count(frame, ctx, id, r, n, colour)` — the bell's count.

### 12.5 Dropdown (`dropdown.rs`)

A button showing the current choice and a chevron; activation opens a **menu** (§7.5) anchored
below or above it with the choices as radio rows. [UX] §7.2 has it expand in place (the port);
KDE opens a popup list, which is what this does (§20 Q9).

### 12.6 Menus (`menu.rs`)

The layout of one menu level for §7.5's `MenuStack`: `menu_size(model, measure) -> Size`,
`menu(frame, ctx, model, selected, open_submenu)`.

### 12.7 Tooltip (`tooltip.rs`)

`tooltip_size(text, measure, max_width)`, `tooltip(frame, ctx, text)`; the host shows it (§7.6).

### 12.8 Lists and grids, virtualised (`list.rs`, `grid.rs`)

```rust
pub struct VirtualList { pub id: WidgetId, pub count: usize, pub row: i32, pub gap: i32 }
pub struct VirtualGrid { pub id: WidgetId, pub count: usize, pub cell: Size<i32, Logical>, pub gap: i32 }
impl VirtualGrid {
    pub fn columns(&self, width: i32) -> i32;                       // kit::columns
    /// Lays out only rows intersecting the viewport ± one row; `item(frame, index, rect)` draws.
    pub fn layout(&self, frame: &mut Frame, ctx: &Ctx, viewport: Rect,
                  item: &mut dyn FnMut(&mut Frame, usize, Rect));
    pub fn visible(&self, viewport: Rect, offset: i32) -> Range<usize>;
    /// Keyboard: the index `key` moves `selected` to, and the offset that shows it.
    pub fn navigate(&self, selected: usize, key: NavKey, width: i32, viewport_h: i32, offset: i32)
        -> (usize, i32);
}
```

* The whole list is **one** focus stop; arrows move `WidgetState::selected` by index (so rows
  not laid out are reachable), and the host scrolls to keep it visible. S1 nav walks focus stops
  (`src/ui/kit/nav.rs:74-135`), which needs every item laid out; virtual lists opt out of it.
* Horizontal lists (the weather's hourly chips, [UX] §8.4) use `ScrollArea { axis: Horizontal }`.
* Icons are requested for visible rows first; rows scrolled past cancel nothing (the worker is
  fast) but are last in its queue.
* Smooth scrolling is not in S2: wheel steps are immediate (S1 behaviour).

### 12.9 Calendar grid (`calendar.rs`)

```rust
pub struct Month { pub year: i32, pub month: u32 }                    // 1..=12
pub struct DayCell { pub date: NaiveDate, pub in_month: bool, pub today: bool, pub selected: bool }
/// Six rows of seven days, Monday first ([UX] §4.1), and the ISO week number of each row.
pub fn month_grid(month: Month, today: NaiveDate) -> ([[DayCell; 7]; 6], [u32; 6]);
pub fn calendar(frame: &mut Frame, ctx: &Ctx, id: WidgetId, r: Rect,
                grid: &([[DayCell; 7]; 6], [u32; 6]), focus: Option<NaiveDate>);
```

Week column 36 px with a `W` header in `accent`, cells ~32×28, today filled `accent` with
`on_accent` bold text, days outside the month `subtext` at 50 %. `chrono::NaiveDate::iso_week`
gives the numbers (chrono is already a dependency, `Cargo.toml:47`). The popup around it is
CMP's.

### 12.10 Text entry (`entry.rs`, `text_edit.rs`)

* `entry(frame, ctx, id, r, edit: &TextEdit, placeholder, focused)` — a 36 px field with the
  caret (a 1 px fill after the measured prefix) and the placeholder in `subtext`.
* `TextEdit` (`src/ui/kit/text_edit.rs:16-55`) gains a selection (`anchor`), Shift+movement,
  Ctrl+A, and `insert_str` for paste. Paste reads the clipboard's `text/plain;charset=utf-8`
  through a new non-blocking `Skarn::read_selection_text(limit: 64 KiB, timeout: 2 s, then:
  ShellId)` (a pipe from the selection's source read by a calloop `Generic`, `src/selection.rs`,
  (A)); the text arrives as an owner key event `Paste(String)`. Only the first line is kept for
  single-line fields.
* Caret movement stays by `char`, not grapheme (`text_edit.rs:5-7`); documented.

### 12.11 Secret entry (`entry.rs`)

> **Contract (00):** A27: the text lives in a `SecretPage` (locked, `MADV_DONTDUMP`, never
> reallocated); `take` copies it into PROTO.1's `Secret` and zeroes the page.

`SecretEdit` (§4.5): insert, Backspace, Ctrl+Backspace (clear), Ctrl+U (clear), Enter; no
selection, copy, cut, paste or drag; draws `Prim::Dots`; `take(self) -> Zeroizing<String>` moves
the secret out for AUTH; dropping it zeroes it. The owner clears it on submit, cancel, hide, and
after 30 s without a key ([AP] §4.6).

### 12.12 Toggle, switch, chips

S1's `switch`, `chip`, `icon_button`, `button` (`widgets.rs:192-480`) draw with the panel theme
unchanged; the toggle KDE uses in the control centre is S1's `switch`.

---

## 13. Configuration

> **Contract (00):** A3, A4: the keys are CFG.1's; `panel_accent` is `accent`; `height` is 32…96
> and an error outside.

### 13.1 `[decorations]` additions

Fifteen keys, all `Rgba` (`#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`), `serde(default)`, names as
[CMP] §1.4, values from `/usr/share/color-schemes/BreezeDark.colors` (read: `[Colors:Window]
BackgroundNormal=32,35,38`, `[Colors:Selection] BackgroundNormal=61,174,233`, `[Colors:Window]
ForegroundNormal=252,252,252`, `ForegroundInactive=161,169,177`, `ForegroundNegative=218,68,83`,
`ForegroundNeutral=246,116,0`, `ForegroundPositive=39,174,96`) with the port's alphas ([UX] §14):

| Key | Default | Alpha meaning |
|---|---|---|
| `panel_background` | `#202326f0` | 94 % |
| `panel_popup_background` | `#202326f5` | 96 % |
| `panel_card` | `#ffffff0d` | white 5 % |
| `panel_card_hover` | `#ffffff1a` | white 10 % |
| `panel_card_active` | `#3daee940` | accent 25 % |
| `panel_border` | `#ffffff14` | white 8 % |
| `panel_divider` | `#ffffff1a` | white 10 % |
| `panel_text` | `#fcfcfc` | |
| `panel_subtext` | `#a1a9b1` | |
| `panel_accent` | `#3daee9` | |
| `panel_on_accent` | `#1b1e20` | |
| `panel_negative` | `#da4453` | |
| `panel_neutral` | `#f67400` | |
| `panel_positive` | `#27ae60` | |
| `panel_desktop` | `#1b1e20` | behind the wallpaper, lock background |

* Unlike `Theme::new` (which forces opaque cards, `src/ui/kit/mod.rs:146-147`) the panel keeps the
  alpha, except `panel_popup_background` and `panel_desktop` whose alpha is clamped to ≥ 90 % and
  100 %: a popup must stay legible and the desktop colour is the back of the scene.
* Sanitising follows `DecorationsConfig::sanitised` (`src/decor/mod.rs:161-172`).
* **Titlebar defaults** (KR-15, Q, as [CMP] C6): `active_background = "#272c31"`,
  `inactive_background = "#202428"` (`[WM] activeBackground=39,44,49`, `inactiveBackground=
  32,36,40`), `active_text = "#fcfcfc"`, `inactive_text = "#a1a9b1"`, `active_border =
  "#3daee9"`, `inactive_border = "#202428"`, `close_hover = "#da4453"`, `button_hover` unchanged.
  Consequences: S1's dialogs become Breeze (their `Theme` comes from these keys; the accent is
  `active_border`, `src/ui/kit/mod.rs:144`), and the default 4 px border of a focused window
  becomes Breeze blue (Breeze draws no coloured border; `active_border` doubles as the dialogs'
  accent, so it cannot simply match the titlebar). The user's file sets every titlebar key
  (`~/.config/skarn/config.toml` `[decorations]`), so none of this changes their session. The S1
  tests that pin the old defaults (`src/ui/kit/mod.rs:725-763, 796-801`, the default-config test)
  are updated with the new values and keep their contrast assertions.

### 13.2 Consumed from CMP

`[general] panel` (bool, default false), `[panel] height` (46, 30..=96), `font` ("JetBrainsMono
Nerd Font"), `font_size` (13.0, 8.0..=32.0) — [CMP] §2.1, §2.2. `PanelTheme::from_config` reads
them; a change bumps the theme generation, and the zone follows `height`.

### 13.3 No KIT-only keys

Shadow strength, animation durations and hover delays are constants (the port's and KDE's), not
config, in S2.

---

## 14. Security

> **Contract (00):** A9: markup is parsed by the helper only.

* **No foreign pixels are parsed in Skarn** (KR-12): PNG/JPEG/WebP/SVG from applications and the
  network are the helper's; Skarn validates sealed memfds (§5.4). The only formats Skarn decodes
  are the user's icon themes and its own bundled SVGs, off the main thread; a malformed theme
  icon is a lookup miss (S1 behaviour, `src/decor/icons.rs:240-297` returns errors).
* **Markup** from notifications is parsed by a total, bounded parser (§4.2), fuzzed. Links are
  opened only by CMP's intent through Skarn's spawn with an `https`/`http`/`mailto` allow-list
  (CMP's rule; KIT only reports which link was clicked).
* **Secrets** never enter a text cache, a `Debug` output, a `String` that reallocates, or a log
  line (§4.5, §12.11). A test types a sentinel into a `SecretEdit`, paints it, and asserts the
  painter's caches and the frame's `Debug` do not contain it.
* **Capture privacy**: the secure band and every modal dialog are overlays, never captured
  (`src/backend/overlay.rs:1-15`); captures of a locked output show the lock colour (KR-5a).
  Toasts are captured (Q).
* **Input integrity**: shell clicks never reach clients and clients cannot draw over the popup
  band except via the overlay layer's own position (popups are in front of it, KR-3); synthetic
  input never reaches the secure band (KR-22); an outside click that closes a popup is consumed,
  so a user dismissing a menu over a window cannot click a button in that window by accident.
* **Denial of service from the helper**: image budgets and the 8192² / 256 MiB caps (§5.2, §5.4);
  a flood of `Done`s produces at most one relayout per surface per loop turn and one repaint per
  output per frame (the host coalesces invalidations).
* **Spoofing**: shell surfaces are drawn by Skarn in bands no client can occupy; a client's
  layer-shell bar can overlap the panel (KR-7) but cannot receive clicks meant for a popup, which
  is in front of every layer except the overlay layer.

---

## 15. Errors

| Situation | Behaviour |
|---|---|
| Fonts still loading | text prims skipped, frames provisional, relayout on the loader's ping (§4.1) |
| Panel font missing | `Glyphs` falls back to the Symbols Nerd fonts, then tofu; one warning naming the family; `skarn --check-config` prints a note (A) |
| Theme icon missing | S1 fallback chain; nothing drawn in the slot (not an error) |
| Raster worker cannot start or dies | warning; icons and SVGs fall back to the S1 synchronous path for the session (as S1 does without `skarn-icons`, `src/ipc/icons.rs:903-906`), local time falls back to UTC with a warning |
| Helper image invalid (seals, size, caps) | `ImageError` → PROTO treats it as a protocol error (kills and restarts the helper, [AP] §4.3) |
| Helper image unknown or evicted | placeholder |
| Upload fails (`VulkanError`) | the element is skipped for that frame with a `warn!` once per key (S1 pattern, `paint.rs:234`) |
| Shadow pipeline cannot be created | shadows skipped, `warn!` once; everything else draws |
| Output removed with open surfaces | closed and reported (`dismissed`) |
| A surface larger than its output | clamped by `place`; content scrolls |
| Push-constant limit < 240 bytes | unchanged S1 start-up check (`src/render/mod.rs:283`) |
| Wall-clock override on a non-headless Skarn | the verb exists only on the test socket (S1: `--test-socket` only with `--headless`) |

---

## 16. Performance budgets

> **Contract (00):** A15: an idle desktop has no timer wake-up at all.

Budgets are CPU on the main thread unless marked; measured by the preview's timings (§17.3) on the
user's machine at 1.5 (the unmeasured estimates of this document become the numbers to check).

| Situation | Budget |
|---|---|
| Idle desktop, panel on | 0 renders; 1 timer wake per second (< 20 µs when nothing changed) |
| Wall tick that changes `HH:MM` | relayout of the bar ≤ 0.2 ms, one text raster ≤ 0.2 ms, damage = the clock's rectangle only |
| Hover change on the bar | ≤ 0.1 ms; damage = two widgets |
| Element assembly per render (bar + one popup) | ≤ 50 µs when nothing changed (every pointer motion repaints all outputs, `src/input.rs:959`, so this runs often) |
| Popup open | first layout + paint ≤ 2 ms (launcher with 200 apps, icons pending); one full-output redraw |
| Animation frame | ≤ 0.5 ms per animating surface (layout + paint), shapes ≤ 0.3 ms |
| Uploads | ≤ 4 MiB of staging copies per frame |
| Icons | a cold launcher's visible icons within 150 ms (worker) |
| Memory | helper images ≤ 96 MiB + wallpapers; rasterised icons/SVG ≤ 32 MiB; measure cache ≤ 4096 entries; painter sets ≤ 3 per output |
| Toast line | ≤ one frame per physical pixel of progress (§10.3) |
| Fullscreen output | no panel work at all, direct scanout kept unless a popup is open |

---

## 17. Tests

All run without a live session ([S1] §1.7). GPU and preview packages run under real Vulkan
validation with the S1 variables and require no `VUID-` and no hazard line.

### 17.1 Unit (`cargo test -p skarn`)

* `place`: every edge, flips at each output edge, slides, clamps, the launcher at the left edge,
  submenus flipping left, a 3-level chain on a 1280×720 output, scale-independence.
* `Row`: fixed/content/flex mixes, overflow order, rounding never loses a pixel.
* `TextMeasure` guard corpus at 1, 1.25, 1.5, 1.75, 2 (needs fonts: skipped with a message when
  the font database is empty, as S1's text tests do).
* `parse_markup`: the subset, entities, nesting, unclosed and unknown tags, 8 KiB bound; a
  proptest that it never panics and its output text is a subsequence of the input's text.
* `month_grid`: ISO weeks at year boundaries (2020-12-28 is week 53, 2021-01-04 week 1, 2026-12-28
  week 53), leap years, Monday first, today marking.
* `Tween`, `Ease`, `Quantised::next_change` (a 570 px line over 4 s gives 570 changes).
* `WallClock`: second alignment after drift, override arithmetic, offset cache at minute
  boundaries (fake offsets: a DST change at 02:00 local), provisional before the first offset.
* `ImageStore::define`: unsealed, missing seals, wrong size, stride too small, 8193 px, a valid
  memfd round-trips pixels (creates memfds in the test, no helper).
* Key filter (`src/input.rs` tests beside `KeyFilter`): with `shell = Text`, `q` goes to the shell
  even with a `q` bind; `Super+Space` still runs its bind; modifiers forwarded; synthetic presses
  refused with `Secure`.
* Painter: a secret never appears in caches or `Debug`; opacity multiplies without new commits
  when unchanged; a pending icon is retried and not cached as a miss; painter sets keep display
  and capture scales apart.
* Shaders: every `#include` names an existing file (§6.3).

### 17.2 In-process seat harness (`src/input/seat_tests.rs` pattern, new `src/panel/host/tests.rs`)

> **Contract (00):** A12: `src/panel/host/tests.rs` and its test `ShellSource` are KIT.7's; KIT.8
> and KIT.13 append their cases. A26 adds the client-grab and focus-loss cases to KIT.8.

A real `Skarn` without GPU (the harness's own words, `src/input/seat_tests.rs:1-20`) with a test
`ShellSource` (a bar with three buttons, a popup with a text field, a two-level menu) and
wayland-client clients:

* a click on the bar reaches no client, raises no window and changes no keyboard focus;
* with a popup open, a click on a client window closes the popup and the client receives neither
  the press nor the release; the next click reaches it;
* a click on the bar with a popup open switches popups (the bar gets it);
* `OnOpen` popup takes the keyboard: the client gets `leave`, typed keys land in the field, Esc
  closes, the client gets `enter` back with the right modifiers;
* a bind still fires with the popup open; a plain letter goes to the field;
* hover delays on the made-up clock: tooltip at 500 ms, `HoverEnter` at the widget's delay, the
  250 ms grace;
* drag: `DragStart`/`Move`/`End` while the pointer leaves the surface; a client under the pointer
  receives no motion during the drag;
* lock: popups close and the lock surface gets the keyboard; a modal dialog: popups close and the
  dialog's session restores the window (not the popup) afterwards;
* wheel on a scroll view scrolls it, on a widget becomes `Wheel`, and the client under it gets
  nothing;
* output removal closes that output's surfaces and reports them.

### 17.3 `--ui-preview` (real Vulkan, validation)

New scenes in `src/panel/host/preview.rs`, called from `src/ui/preview.rs` (A), rendered as S1's
are (`src/ui/preview.rs:1-50`) at 1, 1.5 and 2 into sRGB and FP16 PQ targets, written as PNGs:

* **bar**: a stand-in desktop with a window, the bar with the test source's items; pixel model for
  fills (the translucent bar over the desktop, blended in the target's encoding); the strip is
  exactly `round(46 × s)` px tall at the bottom with no seam at 1.5;
* **damage**: an idle second paint damages nothing; a hover damages two widgets; a wall-clock
  change of the minute (override) damages only the clock's rectangle; a quantised line step
  damages only the line;
* **popup with shadow**: pixel checks of the card and of the shadow's model at its centre-edge and
  3σ out; opening it damages the whole output once, an idle repaint then nothing;
* **menu with a submenu**, **tooltip**, **toast stack**;
* **images**: a `Memory` image in `Cover` and `Contain`, rounded; a 64 px "blurred" fixture
  scaled up under a 45 % scrim clipped to a card (the album card's recipe);
* **shapes**: a 240° dial arc with round caps and a needle, a ring at 3/4;
* **secret field**: dots only;
* **fullscreen**: with a fullscreen stand-in window the bar is absent; with a popup open it is
  drawn over the window;
* timings of layout and paint per scene are printed (the numbers §16 asks for).

`skarn --test-renderer` gains the shadow case (§6.2).

### 17.4 Headless e2e (`make e2e`, `e2e/tests/kit.rs`)

> **Contract (00):** A13: `panel-state` is TEST.2's `panel-layout`. A14: K-6 is PN-51 (TEST.8,
> with the native lock); KIT.14 owns K-1…K-5, K-7 and depends on TEST.1.

Headless Skarn with `[general] panel = true` and no helpers required (a missing helper leaves the
world data empty; the bar still draws: CMP's empty states). Waits on state, never sleeps:

* **K-1** readback of a 2560×1440 @1.5 output shows the bar: the bottom 69 px rows are the
  panel colour blended over the clear colour within tolerance; the rows above are not.
* **K-2** the IPC's `outputs` reports `work_area` 46 px shorter; a maximised test window's
  height changes by 46 when `panel` is toggled by a config reload.
* **K-3** a fullscreen test window: readback shows no bar; `frame-counters` do not advance over
  3 s of wall ticks (no repaint of a fullscreen output for the clock).
* **K-4** `set-wall-clock` to 12:34:59 then +1 s: the clock region changes and nothing else (two
  readbacks compared outside the clock's rect, from the `panel-state` verb [CMP] §5.4).
* **K-5** a test client under an open popup: a click outside closes the popup and the client's
  recorded events show no button; the next click is received.
* **K-6** locked session (`lock` action): an `ext-image-copy-capture` of the output by the e2e
  capture probe (`e2e/src/probes.rs`, allowed by `[capture] clients`) is the lock colour only
  (S1 refuses IPC screenshots while locked, [S1] §1.2).
* **K-7** `SKARN_E2E_VALIDATION=1` run of K-1…K-6 with no `VUID-` line.

---

## 18. Work packages

> **Contract (00):** 00 §2 is the plan (§2.5 lists each change: KIT.1 depends on CFG.1 and loses
> the keys; KIT.2 loses `parse_markup`; KIT.13 provides `Panel::anchors`; KIT.15 writes only
> `docs/UI-KIT.md` and the HDR note; KIT.5 appends the shadow to KIT.7's host scene and owns the
> shadow check; KIT.7 owns `panel_wall_tick`, the verb's effect and the test `ShellSource`).

Ids are `S2.KIT.<n>` (the `S2.` prefix is left out below). Rules, lanes and hot files follow
[S1] §2.0: (A) = append-only edit; "serialize" = packages restructuring the same file never run
together and merge in the listed order.

| Id | Package | Files | Depends on | Acceptance |
|---|---|---|---|---|
| KIT.0 | `build.rs` globs `shaders/*.glsl` for `rerun-if-changed` (KR-20); include-check test | `build.rs`, `src/render/pipeline.rs` (test) | — | touching `shaders/rounded.glsl` rebuilds the SPIR-V (`cargo build -vv` shows the build script rerun); §17.1 include test |
| KIT.1 | Kit generalisation: `FontFamily`, `Font.family`, `Theme` tokens + `Theme::panel`, `PanelTheme` + the fifteen `panel_*` keys and the titlebar defaults (KR-15), `TextMeasure`/`MeasureCache`, `LayoutCx`, `Row`, `text_ready` + loader ping, `TextKey` family, `PaintCx` with opacity/offset, `PainterSet` | `src/ui/kit/{mod,layout (new),measure (new),paint}.rs` [H], `src/panel/theme.rs` (new), `src/decor/{mod,text}.rs`, `config.example.toml` (A), `src/config/mod.rs` (test values) | — | §17.1 Row, measure guard, painter opacity/sets rows; S1 `--ui-preview` unchanged except the new default colours; `--check-config config.example.toml` passes |
| KIT.2 | Text: `RichText`, `parse_markup` (+ fuzz target), `render_paragraph`, link boxes, `Prim::Paragraph`, `Prim::Dots`, `Glyphs` family resolution, `has_family` | `src/ui/kit/{text (new),mod,paint}.rs` [H], `src/decor/text.rs`, `fuzz/` target (new) | KIT.1 | §17.1 markup and secret rows; preview paragraph scene |
| KIT.3 | Images and icons: `skarn-ui-raster` worker (icons with CPU downscale, bundled SVG any size with fit, image downscale, local offsets), `ImageStore` (define/forget/releases, budgets, banded uploads), `create_memory_texture`, `Prim::Image`, async `Prim::Icon` for every painter incl. titlebars, `zeroize` and rustix `mm` in `Cargo.toml` | `src/ui/kit/{raster,image}.rs` (new), `src/ui/kit/{mod,paint}.rs` [H], `src/decor/{mod,icons}.rs`, `src/render/upload.rs`, `Cargo.toml` (A) | KIT.1 | §17.1 store rows; preview image scene; a cold icon lookup in a unit test with a temp icon theme arrives through the worker, never via `load_named` on the calling thread (asserted by thread name) |
| KIT.4 | Shapes and gradients: `Shape`, `Paint`, tiny-skia raster, quantised cache keys, `Prim::Shape` | `src/ui/kit/{shape (new),mod,paint}.rs` [H] | KIT.1 | preview shapes scene; cache-key quantisation unit test |
| KIT.5 | Drop shadow: `shadow.frag` (+ prebuilt SPIR-V), `Pipelines::shadow_blend`, `VulkanFrame::draw_shadow`, `ShadowElement`, `SkarnRenderElement::Shadow`, `Prim::Shadow` | `shaders/shadow.frag`, `shaders/prebuilt/shadow.frag.spv`, `build.rs`, `src/render/{pipeline,frame,selftest}.rs`, `src/backend/render_elements.rs` [H], `src/ui/kit/{mod,paint}.rs` [H] | KIT.0, KIT.1 | `--test-renderer` shadow case and `--ui-preview` under validation, no `VUID-`; push block still 240 bytes (S1 size test) |
| KIT.6 | Time: `Tween`, `Ease`, `AnimState`, `Quantised`, `WallClock` (+ offsets via the worker), `set-wall-clock` verb and `Session::set_wall_clock` | `src/ui/kit/time.rs` (new), `src/backend/testctl.rs` (A), `e2e/src/testctl.rs` (A) | KIT.3 (offsets) | §17.1 time rows; the verb answers on a headless Skarn (e2e smoke in KIT.14) |
| KIT.7 | The host and the scene: `Panel`, `ShellHost` (surfaces, bands, `ShellSource`, placement, chains, tooltips, `ToastStack`, visibility, painter sets per output, frame wishes), scene integration of all bands in both branches and captures, secure band in overlays, idle-branch frame requests, `RenderContext.panel`, hooks | `src/panel/{mod,host}.rs`, `src/panel/host/{place,scene,timers}.rs` (new), `src/backend/render_elements.rs` [H], `src/backend/{overlay,surface}.rs` [H], `src/capture/scene.rs` [H], `src/state.rs` (A), `src/hooks.rs` (A), `src/main.rs` (A) | KIT.1, KIT.6 | §17.1 place rows; preview bar, popup, fullscreen, damage scenes (with KIT.5 for the shadow check); S1 capture tests and `--ui-preview` unchanged with the panel off |
| KIT.8 | Input: `PointerTarget::Shell`, order in `pointer_target`, `surface_under`, `shell_cursor`, button routing with swallowing, the popup grab, drags, wheel on both axes, hover timers, `KeyboardFocusTarget::Shell` + focus restore, `KeyFilter` shell branch and `KeyAction::Shell`, key repeat, synthetic refusal for secure | `src/panel/host/{input,focus}.rs` (new), `src/input.rs` [H], `src/decor/mod.rs` [H] (`pointer_target`), `src/state.rs` [H] (focus target impls), `src/ui/kit/nav.rs` | KIT.7 | §17.2 all; §17.1 key-filter rows |
| KIT.9 | Exclusive zone: `BarZone`, `work_area` subtraction, `refit_maximized`, `LastZone` | `src/panel/zone.rs` (new), `src/layer.rs` [H] | KIT.7 | unit tests of the area maths (with and without a client bar's zone); e2e K-2 (in KIT.14) |
| KIT.10 | Widgets I: slider, tabs, progress line, rows and panel buttons, badge count | `src/ui/kit/widgets.rs` (A), `src/ui/kit/widgets/{slider,tabs,progress,row}.rs` (new) | KIT.1, KIT.8 (drag areas) | unit tests of `slider_value`, tab fitting; preview scenes |
| KIT.11 | Widgets II: menus + `MenuStack` (cascading, delays, keys, pending submenus), dropdown, tooltip widget | `src/ui/kit/widgets/{menu,dropdown,tooltip}.rs` (new), `src/panel/host.rs` (A: `MenuStack` glue) | KIT.2, KIT.7, KIT.8 | seat-harness menu scenarios (open, submenu on hover after 200 ms, Left closes, Esc chain, outside click); preview menu scene |
| KIT.12 | Widgets III: virtual list and grid (both axes), calendar grid, entry with selection and paste, `SecretEdit`, `read_selection_text` | `src/ui/kit/widgets/{list,grid,calendar,entry}.rs` (new), `src/ui/kit/text_edit.rs`, `src/selection.rs` (A) | KIT.2, KIT.3, KIT.8 | §17.1 calendar, secret rows; grid navigation unit tests over 10 000 items; paste through the seat harness with a client offering text |
| KIT.13 | CMP's first consumer path: the `ShellActivation` queue documented and exercised by the test source; `widget_rect` and the data for CMP's `panel-state` verb | `src/panel/host.rs` | KIT.8 | the test source used by §17.2 and §17.3 passes; CMP.1 builds on it |
| KIT.14 | Preview and e2e: all §17.3 scenes and timings, `e2e/tests/kit.rs` K-1…K-7 | `src/panel/host/preview.rs` (new), `src/ui/preview.rs` (A), `e2e/tests/kit.rs` (new) | KIT.5, KIT.9, KIT.10–KIT.13 | `make e2e` passes the K scenarios and the existing ones; preview under validation clean |
| KIT.15 | Docs: `docs/UI-KIT.md` (the kit and the host for implementers), `docs/ARCHITECTURE.md` sections "Shell surfaces and bands", "Colour pipeline" (shadow), `docs/HDR.md` note on translucent panels | `docs/*` | KIT.14 | review |

### 18.1 Lanes

| Lane | Packages |
|---|---|
| `kit-core` | KIT.0 → KIT.1 → KIT.2 → KIT.4 → KIT.5 |
| `kit-images` | KIT.3 → KIT.6 (after KIT.1 merges) |
| `kit-host` | KIT.7 → KIT.8 → KIT.9 → KIT.13 |
| `kit-widgets` | KIT.10 → KIT.11 → KIT.12 |
| `kit-test` | KIT.14 → KIT.15 |

### 18.2 Hot files

| File | Packages (merge order) | Kind |
|---|---|---|
| `src/ui/kit/mod.rs`, `src/ui/kit/paint.rs` | KIT.1, KIT.2, KIT.3, KIT.4, KIT.5 | serialize |
| `src/backend/render_elements.rs` | KIT.5, KIT.7 | serialize |
| `src/input.rs` | KIT.8 | serialize (CMP's action arms after it) |
| `src/decor/mod.rs` | KIT.1 (keys, A), KIT.3 (icon path), KIT.8 (`pointer_target`) | mixed |
| `src/state.rs` | KIT.7 (A: field), KIT.8 (focus target) | mixed |
| `src/backend/surface.rs`, `src/backend/overlay.rs`, `src/capture/scene.rs` | KIT.7 | serialize |
| `src/layer.rs` | KIT.9 | serialize |
| `Cargo.toml`, `Cargo.lock` | KIT.3 (A) | (A) |
| `config.example.toml` | KIT.1 (A) | (A) |
| `src/backend/testctl.rs`, `e2e/src/testctl.rs` | KIT.6 (A) | (A) |

### 18.3 Waves

1. KIT.0, KIT.1.
2. KIT.2, KIT.3 (both after KIT.1; different files except the serialized kit files, where KIT.2
   merges first).
3. KIT.4, KIT.5, KIT.6.
4. KIT.7.
5. KIT.8.
6. KIT.9, KIT.13, and the `kit-widgets` lane KIT.10 → KIT.11 → KIT.12. CMP.1 can start on
   KIT.13's merge (the first visible bar: KIT.0, 1, 6, 7, 8, 9 plus CMP's bar).
7. KIT.14, then KIT.15.

---

## 19. Risks

| Risk | Effect | Mitigation |
|---|---|---|
| Full-output redraws on every open/close/tooltip (§11.4) cost more than estimated at 4K HDR | a frame's GPU time on popup open | measure in the preview; if needed, move the popup band **behind** the overlays' constant-length part so its count changes shift fewer elements, or render a band into one offscreen texture (no per-element damage inside) |
| cosmic-text walks every face for a missing PUA glyph | a first-time stall of tens of ms on the main thread (estimate) | `Glyphs` family; the preview measures a missing glyph's cost; if too slow, pre-warm the Glyphs family on the font thread |
| Titlebar icon arriving a frame late looks like flicker | cosmetic | only on a cold cache; the worker answers in ms |
| Swallowing buttons desynchronises Smithay if a press is swallowed and the release is not (e.g. a popup closes between) | stuck button in a client | the swallowed set is keyed by button code and consulted on release regardless of surface state; seat-harness test |
| Layer-shell bar overlapping the panel (KR-7) | visual overlap for users running both | documented; §20 Q3 follow-up with a vendored arrange (~180 lines, [KR] §3.2) |
| Paste of a huge clipboard | memory | 64 KiB limit, 2 s timeout, first line only |
| A misbehaving `ShellSource` lays out slowly | frame time | budgets per surface in the preview; debug builds warn above 2 ms per layout |
| Timer drift at the second boundary | a clock one second late | re-arm from `SystemTime` each tick (§10.4) |
| Secure band and the modal manager both want the keyboard while locked | wrong focus | modal dialogs are suspended while locked (S1, `src/lock.rs:8-9`); the host routes only to the lock UI then |

---

## 20. Decisions the user might revisit

> **Contract (00):** Settled in 00 §0.3: all accepted; Q2 with the separate `accent` key.

| # | Decision (default implemented) | Alternative |
|---|---|---|
| Q1 | Toasts appear in screenshots and screen shares (KDE) | leave the toast band out of captures (one flag in the capture path), or suppress toasts while any screencast runs (Plasma's "Do not disturb while sharing") |
| Q2 | The titlebar defaults move to Breeze Dark and S1's dialogs follow (KR-15, with [CMP] C6); the default focused-window border becomes Breeze blue | keep the S1 titlebar defaults; or add a separate `dialog_accent` so `active_border` can match the titlebar |
| Q3 | A layer-shell bar at the bottom overlaps the panel (KR-7) | vendor Smithay's arrange so the panel's zone is reserved first ([AP] §8) |
| Q4 | A keyboard-opened launcher shows over a fullscreen window, costing direct scanout while open (KR-4) | leave fullscreen first, or refuse while fullscreen |
| Q5 | Captures of a locked output show only the lock colour (KR-5a) | show the lock screen in captures (as S1 did for client lockers; [CMP] C2) |
| Q6 | Right and middle clicks activate on release (KDE) | on press (faster menus) |
| Q7 | Wheel steps are immediate, no smooth scrolling | animated scrolling (a tween per scroll view) |
| Q8 | Shadows under popups, menus and toasts (σ 12/8, black 40 %), none under the bar | none, or configurable strength |
| Q9 | Dropdowns open a menu below/above them (KDE) | expand in place ([UX] §7.2, the port) |
| Q10 | Dead keys and compose do not work in shell text fields (S1 dialogs' behaviour) | an xkb compose state for shell fields |
| Q11 | No backdrop blur behind the panel in S2 | a wallpaper-only "xray" blur ([KR] §4, phase 2) |

---

## 21. Interfaces

### 21.1 Provided

| Interface | To | Where |
|---|---|---|
| `Font`, `FontFamily`, `Theme::panel`, `PanelTheme` (tokens of [CMP] §1.4, type scale of C7) | CMP | §3.1–§3.2 |
| `Prim::{Paragraph, Image, Shape, Shadow, Dots}`, `Frame` builders, `RoundClip`, `Fit` | CMP | §3.3 |
| `LayoutCx`, `TextMeasure`, `Row` | CMP | §3.4 |
| `RichText`, `parse_markup` | CMP (notifications) | §4.2 |
| `ImageStore::{define, forget, take_releases}`, `ImageKey`, `ImageError` | PROTO | §5.4 |
| `ImageSource::BundledSvg` | CMP (weather) | §5.1 |
| `Shape`, `Paint`, `Caps` | CMP (dials, ring, needle) | §6.1 |
| `ShellHost` API, `SurfaceSpec`, `Band`, `Place`, `ShellSource`, `ShellActivation` (= CMP's `PanelActivation`), `MouseButton`, `take_events/keys/dismissed`, `widget_rect` | CMP | §7.1 |
| `MenuModel`, `MenuStack`, `MenuOutcome`, `set_submenu` | CMP (tasks, tray, launcher) | §7.5 |
| `ToastStack` | CMP (notifications) | §7.6 |
| `Band::Secure`, `ShellHost::secure_drawn` | CMP.14 (lock) | §7.7 |
| `Visible` per output, `is_open` | CMP | §7.8 |
| `BarZone`, `Skarn::work_area` with the strip, `refit_maximized` | WM behaviour, IPC | §8.3 |
| `PointerTarget::Shell`, `KeyboardFocusTarget::Shell`, `KeyAction::Shell` | S1 code paths | §9 |
| `Tween`, `Ease`, `AnimState`, `Quantised`, `Transition` | CMP | §10.1, §10.3 |
| `WallClock`, `WallTime`, `panel_wall_tick` hook, `set-wall-clock` verb | CMP, TEST | §10.4 |
| widgets of §12 incl. `SecretEdit::take` | CMP, AUTH (via CMP) | §12 |
| `Skarn::read_selection_text` | CMP (launcher, clipboard search) | §12.10 |
| preview harness entry `panel::host::preview::scene(...)` and the test `ShellSource` | CMP (its scenes), TEST | §17.3 |

### 21.2 Consumed

| Interface | From | Used for |
|---|---|---|
| `[general] panel`, `[panel] height/font/font_size` | CMP §2 | switch, theme, zone |
| `ShellSource` impl for the panel's components; `panel_apply`; `panel_refresh` step | CMP §5 | layouts and effects |
| `panel-state` test verb (bar item rects) | CMP §5.4 | e2e K-4 |
| `ImageDefine`/`ImageRelease` messages, the helper's per-use image sizes, the pre-blurred cover | PROTO, HELP ([AP] §4.5, [CMP] C20) | helper images |
| The native lock's phase and which outputs need a lock surface | CMP.14 / AUTH | secure band |
| S1 modal manager (`Ui`, `Dialog`) for polkit, power grid, clipboard manager, wallpaper picker | S1 (`src/ui/mod.rs`) | overlays |
| S1 thumbnails (`thumbnail_create`, `ThumbSet`) | S1 capture | hover previews via `ShellSource::thumbnail` |
| `Skarn::focused_output`, `crate::shell::fullscreen_window`, `is_locked`, output power | S1 | placement and visibility |
| The `skarn-icons` desktop index | S1 IPC.13 | icon lookups on the raster worker |

### 21.3 For the contract to reconcile

> **Contract (00):** All five settled: numbering (A1), locked captures (L3), `set-wall-clock`
> (A13), the tick (A15), the harness (A12).

* Area numbering (this area is "01" in [CMP], file `02` here).
* KR-5a vs [CMP] C2 (lock UI in captures).
* [CMP] §5.1's `set-wall-clock {unix_ms, tz}` vs this document's `{unix_ms, utc_offset_s}`.
* [CMP] C13 ticks "always while the panel is on and some output is lit"; this document agrees and
  adds that a tick invalidates only surfaces whose shown value changed.
* [CMP] §5.4's seat harness uses `TestState` (`src/ui/seat_tests.rs`); routing tests need the
  whole-compositor harness (`src/input/seat_tests.rs`), which §17.2 uses.
