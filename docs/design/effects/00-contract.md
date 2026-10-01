# 00 — Skarn milestone EFX: window, layer and panel rules for opacity and blur, the authoritative contract

This is the one document every EFX implementer follows. It is the design of milestone EFX: rules
written in `config.toml` that give windows, layer-shell surfaces and Skarn's own panel an opacity
and a blurred background, blur that clients ask for themselves (`ext-background-effect-v1`, KDE's
`org_kde_kwin_blur`), and everything that makes that cheap, HDR-correct and idle-safe at 4K.

**Precedence.** This document wins over everything below it in the tree; the S1 contract
(`docs/design/shell/00-contract.md`, cited [S1]), the S2 contract (`docs/design/panel/00-contract.md`,
cited [S2]) and the portal contract stay in force for everything EFX does not change.
`docs/HDR.md`, `docs/UI-KIT.md`, `docs/PANEL.md` and `docs/IPC.md` are amended by DOC package
EFX.16 (§11) and by the packages that own the behaviour.

**References.** `file:line` references are to the Skarn tree at `5002522` (branch `panel`, head of
S2 wave FIX.7) and were checked by reading the code for this contract. `smithay:` is
`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`.

**Contents.** What you will get · §0 decisions, lessons, what is out of scope · §1 the existing
state (evidence) · §2 the rule engine and the configuration · §3 opacity · §4 blur: the render
design · §5 damage, caches and idle · §6 layer-shell, the panel, the lock screen · §7 protocols and
security · §8 IPC, `--check-config`, documents · §9 performance and observability · §10 testing ·
§11 packages, lanes, hot files, waves, sequencing behind DMG.1 · §12 exit criteria and the TTY
checklist · §13 risks and the questions for the user.

---

## What you will get (in your terms)

* **Rules in `config.toml`.** `[[window_rule]]` blocks (match a window by app id, title, X11 class,
  program, focus, fullscreen, workspace, output, tag …), `[[layer_rule]]` blocks (match a
  layer-shell client such as rofi or Quickshell by namespace and layer) and `[[panel_rule]]` blocks
  plus `[panel.effects.<kind>]` tables (the bar, the launcher, other popups, menus, tooltips,
  toasts and the lock screen, each addressable on its own). Every rule gives effects: `opacity`
  (with separate `opacity_inactive` and `opacity_fullscreen`) and `blur` (with a per-rule size,
  passes, noise, brightness, contrast, vibrancy). Later rules override earlier ones per field, and
  `unset = [...]` takes an effect back. `skarn --check-config` reads them, points at the line of a
  mistake and prints what each rule will do; a reload applies them at once.
* **Blur like Hyprland's, cheaper.** `[blur]` holds the global look: `size`, `passes`, `noise`,
  `brightness`, `contrast`, `vibrancy`, `vibrancy_darkness`, `xray`. It is a dual-Kawase blur done in
  linear light on an FP16 copy of what is behind the window, so it is correct on your PQ output as
  well as on SDR, is expected to cost about a tenth of a millisecond of GPU time for a maximised window at 3840x2160,
  and re-runs only when something *behind* the blurred surface changes. A terminal can blur lightly
  (`blur_size = 6`) while the panel blurs heavily (`blur_size = 30`).
* **Clients can ask.** Apps that speak `ext-background-effect-v1` (or KDE's blur protocol) get their
  requested region blurred, always subject to you: a rule can allow (`blur = "client"`), deny
  (`blur = false`) or override (`blur = true`, `blur_size = ...`) it, and `[blur] client_requests = false`
  turns it off for everyone.
* **The panel included.** Set `[panel.effects.bar] blur = true` (and give `panel_background` some
  transparency in `[decorations]`) and the bar blurs the wallpaper cached and free of cost while nothing
  behind it changes; popups and toasts can blur the windows they float over.
* **Idle stays idle.** No timer, no animation and no frame comes from blur or opacity. Typing in a
  blurred terminal repaints the text, not the blur; moving the pointer over a blurred window does
  nothing to it; a video playing behind a blurred window re-blurs exactly the part it touches.
* **Runtime control.** `skarn msg set-window-opacity 0.8`, `skarn msg set-window-blur toggle`,
  bindable like any action; the window list shows each window's effective opacity, blur and which
  rules matched, and a `window-changed` event says when they change.
* **Left out on purpose.** Blur and opacity on Skarn's own titlebars and borders (the design keeps
  the door open: §2.9), on Skarn's modal dialogs, and on the lock screen (nothing is ever blurred
  behind a locked session: §6.4).

---

## 0. Decisions, lessons, scope

### 0.1 The user's decisions (final) and the lead's

| # | Decision | Where it is built |
|---|----------|-------------------|
| U1 | Rules are TOML tables in `config.toml`: `[[window_rule]]` and `[[layer_rule]]` with match fields and effect fields; lintable by `skarn --check-config`; reloadable. | §2, EFX.1, EFX.4 |
| U2 | Blur controls: global `[blur]` (`size`, `passes`, a cheap dual-Kawase default at 4K, `noise`, `brightness`, `contrast`, `vibrancy`); **per-rule strength overrides**; **client-requested blur** through `ext-background-effect-v1` (staging) and, if feasible, `org_kde_kwin_blur`, always subject to rules (allow, deny, override). | §2.4, §4, §7, EFX.2, EFX.5, EFX.6, EFX.8 |
| U3 | Targets: the native panel and its popups (bar, popups, toasts, launcher, lock screen separately addressable) via `[panel]` settings and rules; regular windows matched by app id, title, XWayland class; layer-shell clients matched by namespace. | §2, §6, EFX.4, EFX.9, EFX.10 |
| U4 | Not asked for: blur/opacity of Skarn's titlebars and borders. Out of scope; designed so they could be added (§2.9). | §2.9 |
| U5 | The user's machine is the design point: RTX 5090, DP-1 3840x2160 at scale 1.5, HDR on (PQ, `sdr_white` 203, colour-managed pipeline), VRR auto. Smooth and cheap at 4K; idle stays idle. | §4, §5, §9 |
| L1 | **One rule engine** (`src/effects/rules.rs`) generic over three subjects (window, layer surface, panel surface) so later effects (float, size, position, workspace, pin, …) are new fields, not a new mechanism. Only opacity and blur effects exist now. | §2 |
| L2 | **The blurred background is a cache of its own, never a read of the framebuffer.** Each blurred surface owns a private FP16 copy of the scene beneath it and its blur chain; the main frame only draws a texture. This is what makes damage, buffer age and per-rect scissors trivially correct. | §4.2, §5 |
| L3 | **Blur is computed in linear light** (a working colour state tagged extended-linear, 1.0 = SDR white), for SDR and PQ outputs alike. Opacity keeps blending in the framebuffer's encoding like every other translucent element today (`docs/HDR.md`); linear-light compositing stays the roadmap item. | §3.4, §4.4 |
| L4 | **Window rule opacity multiplies the client's own alpha** (its buffer's alpha and `wp_alpha_modifier_v1`, which Smithay multiplies into the element already). It applies to the surface tree of the toplevel and its subsurfaces; **popups do not inherit it**; Skarn's decorations are unchanged. | §3 |
| L5 | **Captures show what the display shows**: an output capture (screenshot of a screen, screencast, thumbnails of outputs) contains opacity and blur; a window capture shows the client's own pixels without rules. | §3.5, §5.7, EFX.11 |
| L6 | **A locked session blurs nothing**: no backdrop is ever built in the lock branch, and the lock screen kind supports opacity only. | §6.4 |
| L7 | **Match patterns are regular expressions matched against the whole value** (`app_id = "kitty"` is `^(?:kitty)$`), lists mean any-of, an `exclude` table negates. `regex` is added with `default-features = false`. | §2.3 |
| L8 | New actions `set-window-opacity` and `set-window-blur`, the window object's `effects`, and the `effects` entry of `changed`: warranted, small, additive. | §8.1, EFX.12 |
| L9 | Everything else: the recommendations below. Real open decisions are in §13.2. | |

### 0.2 Lessons reused from S1 and S2 (binding on every EFX package)

These are [S2] §0.5–§0.6 and [S1] §1.8 applied to EFX; where a rule is not repeated here it holds
unchanged.

1. **Never run `cargo fmt` over the tree.** Format only the lines you touch, by hand, in the
   surrounding style (`max_width = 120`). A new file in the root crate may be formatted with
   `rustfmt --edition 2021 --config max_width=120 <file>`; a new file in an edition-2024 crate
   (`ipc/`, `e2e/`) with `--edition 2024`.
2. **Every merge is gated on `cargo check --workspace --all-targets`**, run by the lead on the merge
   result; a merge that does not check is not committed. Lockfile conflicts: `git checkout --ours
   Cargo.lock`, then `cargo metadata`.
3. **Branches and lanes.** One branch per package, `pkg/EFX.<id>`, from the integration branch
   `panel`; one lane per agent, `CARGO_TARGET_DIR=/mnt/HDD/Projects/Skarn/target/lanes/<lane>`,
   deleted when the lane's last package merges (§11.2). Commits: a short imperative subject, a prose
   body, the `Co-Authored-By` trailer the session's system reminder gives. An interrupted package is
   committed as "WIP" and the next agent finishes it.
4. **Parallel rule.** Two packages of one wave may run at once only if they edit no common file,
   except a file that is append-only (A) for at least one of them (a `mod` line, a field with its
   constructor line, a hook body, a `--check-config` line, a `config.example.toml` section, a
   dependency line). Restructuring packages merge in the order §11.3 lists.
5. **The verification suite** (what "done" means for every package): its acceptance passes;
   `cargo check --workspace --all-targets`, `cargo test --workspace`, `cargo clippy --workspace
   --all-targets --all-features` are clean; a drawing package keeps `cargo run -- --test-renderer`
   and `cargo run -- --ui-preview <dir>` green under Vulkan validation (S1 §1.7's variables, the log
   says "enabling VK_LAYER_KHRONOS_validation", no `VUID-`, no hazard line: GPU unit tests install no
   subscriber, so validation is real only in the binary); `SKARN_PREVIEW_STRICT=1` makes goldens strict;
   a package that owns scenarios runs `make e2e` (which builds first) and every scenario already on
   `panel` passes; every key it adds is in `config.example.toml` and `skarn --check-config
   config.example.toml` passes. Skarn links against libseat: a missing `-lseat` is an environment
   problem.
6. **e2e stays offline and isolated** ([S2] §0.5.3): private XDG directories and buses, no user
   session, no `~/.config/skarn`, no `~/.config/quickshell`, no real PipeWire; a test that needs X uses
   only a private Xwayland.
7. **Smithay surprises are logged, not worked around silently**, and reported for the log.
8. **New dependencies** use `default-features = false` and an explicit feature list (the user's
   standing rule).
9. **Goldens** ([S2] L51): `--bless` is its own commit with the PNGs looked at. EFX's effect scenes contain
   only rectangles and gradients (no text, no icons), so the font digest that gates the panel's goldens
   does not apply to them and they are strict everywhere; the panel scenes that carry labels keep
   [S2]'s rule (masked icons, digest-gated, `SKARN_PREVIEW_STRICT=1` fails instead of skipping).

### 0.3 Out of scope

Blur or opacity of Skarn's titlebars, borders, shadows; of the S1 modal dialogs (`src/ui`, polkit
dialog, screenshot editor); animations of opacity or blur (a change is immediate); rule effects other
than opacity and blur; `wp_alpha_modifier_v1` as a global (not advertised today: `grep` finds none;
Smithay would multiply it into the same alpha if it were, so it composes when someone adds it);
per-output blur switches; group (offscreen) opacity for overlapping subsurfaces; linear-light
compositing of opacity (§3.4); blur of subsurfaces' client requests (§7.1).

---

## 1. The existing state (evidence)

This answers design question (a) and locates every place EFX plugs in.

**1.1 There is no window-rule machinery.** S1 deferred it explicitly ([S1] U7, §0.5: "pinned or
sticky windows and window rules (`app_id` → workspace, opacity)"; [S1] A10). What exists is
`[workspaces.rules]` (`src/workspace/config.rs:131-160`), a map keyed by *workspace* (name, output,
persistent), which is not a matcher and stays as it is. `src/config/mod.rs:50-79` is the `Config`
struct (`#[serde(default, deny_unknown_fields)]`, one field per table, one line each in
`--check-config`), parsed by `parse` (`:736`) with line and column errors from the `toml` span and
reloaded by `try_reload_config` (`:1636`), which keeps the old config when the file fails.

**1.2 What a rule can match on, today.**

| Subject | Data and where it is read |
|---------|--------------------------|
| Window (`smithay::desktop::Window`, Wayland or X11) | `win::app_id` (`src/window.rs:145`: the X11 class, else instance, for X windows), `win::title` (`:129`), X11 `class`/`instance`/`window_type` (`ipc/src/model.rs:129-138`, built by `x11_info`, `src/ipc/host.rs:884`), pid, `pid_source`, `/proc/<pid>/comm` as `program` and the sandbox names (`ipc_window_process`, `src/ipc/host.rs:365`, called from `ipc_window_of`, `:291`), `xwayland`, `is_fullscreen` / `is_maximized` (`src/window.rs:210,221`), minimized, urgent (`win::is_urgent`), the focus (`self.ipc.active`, `KeyboardFocusTarget`), workspace and output (`self.workspaces.set.workspace_of`), `tags` (`tag-window`, `ipc/src/action.rs:1056`), transient/modal (`win::transient_parent`), server- or client-side decorations (`win::wants_decorations`). `floating` is always true (`ipc/src/model.rs:111`). `WindowFacts` (`src/window.rs:423-480`) is the per-window user-data precedent. |
| Layer surface (`smithay::desktop::LayerSurface`) | `namespace()`, `layer()`, its output (`layer_for_surface`, `src/layer.rs:88`), the client's pid/program through its `wl_client`; `LayerSurface::user_data()` exists (`smithay:desktop/wayland/layer.rs:714`). |
| Panel surface (`src/panel/host.rs`) | `SurfaceSpec` (`:187`: `band`, `output`, `place`, `keyboard`, `shadow`, `parent`, `animation`) has **no kind**; the component's `PopupId` (`src/panel/component.rs:66-83`: Launcher, Calendar, Notifications, Mixer, ControlCentre, TaskPreview, TaskMenu, TrayMenu, TaskOverflow, WallpaperPicker, PowerGrid, Clipboard) is known where a popup opens (`src/panel/apply.rs:583`) but never reaches the host. `SurfaceSpec::is_tooltip` (`host.rs:273`) tells a tooltip from its shape. |

**1.3 When facts change** — the hooks a rule is re-evaluated from already exist: `on_window_changed`
(`src/hooks.rs:156`) with `WindowChange::{TITLE, APP_ID, STATE, GEOMETRY, WORKSPACE, OUTPUTS, URGENT,
PARENT, ICON}` (`:37-56`), fed by `title_changed` and `app_id_changed` (`src/shell.rs:1878,1924`), the
map path `map_window` (`:803`), `on_focus_changed` (`src/hooks.rs:183`), `new_layer_surface`
(`src/layer.rs:405`), the layer commit handler (`handle_commit`, `:466`; `set_layer` arrives with a
commit), `tag_window_action` (`src/ipc/actions.rs:901`) and `on_config_reloaded` (`src/hooks.rs:324`).

**1.4 How an element list is built.** `output_elements_except` (`src/backend/render_elements.rs:788`)
returns a **front-to-back** `Vec<SkarnRenderElement>`: custom (pointer, overlays) → [popup band] →
overlay layer → [toast band] → top layer → [bar band] → each window front to back
(`framed_window_elements`, `:929`: surfaces and popups, then decorations) → bottom/background layers →
[wallpaper band]. A fullscreen window returns an early, short list; a locked session returns the lock
branch before anything else. Every window and layer surface tree is built with alpha `1.0` (the literal arguments in
`layer_elements` `:683`, the fullscreen branch `:872` and `framed_window_elements` `:968`), which is the one
number opacity replaces. Elements are wrapped in
`ColorManaged` (`:83-247`), which tags their `ImageDescription`, decides passthrough (and so scanout
eligibility) and applies a `CornerClip` (rounded corners; `src/render/frame.rs:193`).

**1.5 How a frame is drawn and where damage lives.** `render_frame` (`src/backend/surface.rs:615`)
builds the list, calls `surface.sink.render_frame(renderer, &elements, clear, flags)` (`:692`), which
is `DrmOutput::render_frame` on KMS (`src/backend/sink.rs:61`) or `OutputDamageTracker::render_output`
with age 0/1 on the headless sink (`sink.rs:296`). Both are Smithay damage trackers: per element they
call `damage_since`, `geometry`, `opaque_regions`, `alpha`, `current_commit` and draw only the damaged
parts (per-rect scissor in `VulkanFrame::render_texture_from_to`); a frame with no damage queues
nothing and the output goes idle. Smithay compares `(src, geometry, transform, alpha, z-index)` per
element between frames (`smithay:backend/renderer/damage/mod.rs:126-172`), so an alpha change damages
the element by itself. The cursor plane is used for `Kind::Cursor` elements; the pointer element is
always in front of every window, layer and band.

**1.6 The renderer.** `VulkanRenderer` has a ring of frame slots that **grows from 3 to 16 rather than
blocking the CPU** (`src/render/mod.rs:109,115`, module docs); `Offscreen<VulkanTexture>` and
`Bind<VulkanTexture>` (`src/render/offscreen.rs:109,151`) make device-local render targets that rest in
`SHADER_READ_ONLY_OPTIMAL` and are ordered by submission; FP16 offscreen targets already back the
screenshot editor's frozen picture ([HDR.md] "HDR content on SDR targets"). Every draw pushes a 240-byte
block (`src/render/pipeline.rs:42-58`, 256 available, "no spare field") carrying the colour
`Conversion`, the source and the rounded-corner clip; `set_output_color` tells the renderer how targets
are encoded; a source tagged `ExtLinear` decodes with `TfId::Linear` and lands as
`value * sdr_white` cd/m² (`src/color/math.rs:352-400`), and an output description with
`transfer = ExtLinear` encodes as linear scaled by `1 / sdr_white`, so a linear FP16 working state
already exists as a colour state without new shader code.

**1.7 Captures** build their own lists at their own scale and in `OutputColorState::SDR`
(`src/capture/scene.rs:146-200`), draw them through `ScenePipeline` (`src/capture/pipeline.rs:316`), a
probe/painter pair of `OutputDamageTracker`s: the probe computes damage without drawing
(`damage_output`), the painter draws what changed since its own last frame. Window captures build
their surfaces with alpha `1.0` through `window_elements` (`:398`) and `framed_window_scene` (`:343`).

**1.8 The panel** draws kit `Prim`s per surface through a `Painter` into a flat element list per surface
(`ShellScene::paint`, `src/panel/host/scene.rs:220`); `PaintCx::opacity` already multiplies every
primitive's alpha (the open transition); a surface's shadow is `ShadowElement` and "the last of the
surface's elements" (scene.rs docs); the bar band, popup band, toast band, wallpaper band and the secure
band are asked for by `output_elements_except` (`Band`, `src/panel/host.rs:121`). Panel colours are
translucent by default (`panel_background = #202326f0`, [S2] A4) and blend in the framebuffer's
encoding ([HDR.md] "Translucent panels").

**1.9 Smithay does not implement `ext-background-effect-v1`** (`grep` finds nothing in
`smithay-0.7.0`), but the generated server bindings are in the tree: `wayland-protocols 0.32.13`
(Cargo.lock) has the staging module `ext::background_effect::v1`, which Smithay re-exports as
`smithay::reexports::wayland_protocols::ext::background_effect::v1::server` because Smithay enables
`staging` and `server` (`smithay/Cargo.toml`, `[dependencies.wayland-protocols]`), exactly how
`src/color/protocol/mod.rs` reaches `wp_color_management_v1`. KDE's `org_kde_kwin_blur` is in
`wayland-protocols-plasma 0.3.12`, which is in Cargo.lock already (`blur` module, `server` feature).
Skarn's hand-written protocols (`src/color/protocol/`, `src/foreign.rs`) are the pattern; Smithay's
cached surface state (`with_states(..).cached_state`) is the double-buffering pattern (the colour
management surface description, [HDR.md] "wp_color_management_v1").

---

## 2. The rule engine and the configuration

### 2.1 Shape

```toml
[blur]                                   # the global look (§2.4)
enabled = true
size = 12.0                              # blur radius, logical px
passes = 3                               # at most this many down/up levels
noise = 0.0117
brightness = 0.8172
contrast = 0.8916
vibrancy = 0.1696
vibrancy_darkness = 0.0
xray = false                             # blur only what is below the windows
client_requests = true                   # honour ext-background-effect / KDE blur

[[window_rule]]                          # evaluated in file order (§2.5)
app_id = "kitty"                         # match fields: any-of regex lists, all must hold
opacity = 0.92                           # effect fields
opacity_inactive = 0.85
blur = true
blur_size = 6.0

[[window_rule]]
app_id = ["firefox", "org\\.mozilla\\..*"]
exclude = { title = "Picture-in-Picture" }
opacity_fullscreen = 1.0
blur = false                             # deny client blur for these

[[layer_rule]]
namespace = "rofi"
layer = "overlay"
blur = true
blur_size = 20.0
opacity = 0.95

[[layer_rule]]
namespace = "quickshell.*"
blur = "client"                          # only where the client asks

[panel.effects.bar]                      # the simple per-kind layer (§2.7)
blur = true
blur_size = 30.0
[panel.effects.popups]
blur = true

[[panel_rule]]                           # the rule layer above it
kind = ["toast", "tooltip"]
output = "DP-1"
opacity = 0.9
```

### 2.2 Files and types (owner EFX.1 unless noted)

| File | Contents |
|------|----------|
| `src/effects/mod.rs` (new) | The module docs; `pub struct Effects` (the state, filled by EFX.4); `ClientBlur` (§7.1's data type, filled by EFX.5); re-exports. |
| `src/effects/config.rs` (new) | The serde types: `BlurConfig` (`[blur]`), `EffectFields` (every effect field, all `Option`), `WindowRule`, `LayerRule`, `PanelRule`, `PanelEffects` (`[panel.effects]`), `BlurSetting` (`bool` or `"client"` / `"on"` / `"off"`), `EffectName` (the names `unset` takes), `LayerName`, `PanelKind`, `PanelKindSet`. Bounds by a `bounded!` macro copied from `src/panel/config.rs:33-47` (same message: `size 400 is outside 1 ..= 128`). |
| `src/effects/pattern.rs` (new) | `Pattern` (a compiled `regex::Regex` anchored as `^(?:…)$`, its source string for `Serialize` and messages), `PatternList` (any-of), limits (512 bytes per pattern, `size_limit` 64 KiB, at most 16 patterns per field). A `Deserialize` that reports the regex error at the value's span. |
| `src/effects/rules.rs` (new) | `Subject` trait and the three subject structs' *fields* (`WindowSubject`, `LayerSubject`, `PanelSubject`, plain data), `Matcher` (compiled match fields), `EffectSet` (the resolved fields), `Resolved` (what the renderer reads), `resolve_window/resolve_layer/resolve_panel(&Rules, &Subject, …) -> Resolution { effects, matched: Vec<u32> }`, `Rules::describe()` for `--check-config`, the uses-bits (`uses_title`, `uses_focus`, `uses_urgent`, `uses_workspace`, `uses_tag`) that keep evaluation cheap (§2.6). Pure functions: no Smithay, no `Skarn`. |
| `src/config/mod.rs` | `Config` gains `blur`, `window_rule`, `layer_rule`, `panel_rule` (one field each, a `--check-config` line each); `panel.effects` is EFX.9's field in `src/panel/config.rs`. |

**Serde note.** `#[serde(flatten)]` cannot be combined with `deny_unknown_fields`, so each rule struct
lists every field explicitly (a `rule_fields!` macro in `config.rs` generates the effect fields once
for the three structs). An unknown key is then an ordinary error with line, column and serde's list of
the accepted keys: `line 42, column 1: unknown field \`opacty\`, expected one of \`app_id\`, …`. A
key that exists only in another rule kind (`opacity_inactive` in `[[layer_rule]]`) is an unknown field
there, which is the right message.

### 2.3 Match fields

All optional; **all present fields must match** (AND); a list matches when **any** element does (OR);
no match field at all matches everything (a catch-all such as `opacity_inactive = 0.92` at the top of
the file replaces a global default); `exclude = { … }` takes the same match fields and a rule matches
only if `exclude` does **not** (a subject matching all of `exclude`'s present fields is excluded).
String fields are `Pattern`s (regex, whole-value, case-sensitive, `(?i)` allowed); booleans compare
exactly. Every list-valued field also accepts a single value (`layer = "overlay"`, `app_id = "kitty"`).

| Rule | Field | Type | Matches |
|------|-------|------|---------|
| window | `app_id` | patterns | `win::app_id` (the X11 class for X windows) |
| window | `title` | patterns | `win::title` (current) |
| window | `x11_class`, `x11_instance` | patterns | `WM_CLASS`; never match a Wayland window |
| window | `x11_type` | patterns | `_NET_WM_WINDOW_TYPE` words (`normal`, `dialog`, `dropdown_menu`, `tooltip`, …) |
| window | `program` | patterns | `/proc/<pid>/comm` |
| window | `sandbox_app_id` | patterns | the Flatpak app id of a security-context client |
| window | `xwayland`, `focused`, `fullscreen`, `maximized`, `minimized`, `urgent`, `floating`, `modal`, `dialog` (has a transient parent), `server_decorated` | bool | the live state; `floating` is always true (accepted for portability) |
| window | `workspace` | patterns | `"3"`, `"special:magic"` (the IPC's workspace reference) |
| window | `output` | patterns | the output of the window's workspace |
| window | `tag` | patterns | any of the window's `tag-window` tags |
| layer | `namespace` | patterns | `LayerSurface::namespace()` |
| layer | `layer` | list of `"background" \| "bottom" \| "top" \| "overlay"` | the current layer |
| layer | `output` | patterns | the output it is on |
| layer | `program` | patterns | `comm` of the client's process |
| panel | `kind` | list of `PanelKind` or a group | §2.7 |
| panel | `output` | patterns | the output the surface is on |

`focused`, `urgent`, `workspace`, `fullscreen`, `maximized` are **state** fields; a rule that uses
one makes the window's resolution depend on it and the engine re-runs it when that state changes
(§2.6). Opacity's own active/inactive/fullscreen variants (§3.2) are **not** a reason to re-run: the
renderer picks the variant.

### 2.4 Effect fields and ranges

`EffectFields` (all `Option`; an unset field means "no opinion", which is what makes rules cumulative):

| Field | Type, range | Meaning | Kinds that accept it |
|-------|-------------|---------|----------------------|
| `opacity` | f32, `0.1 ..= 1.0` | multiplies the surface's alpha | window, layer, panel |
| `opacity_inactive` | same | used instead of `opacity` while the window has no focus | window |
| `opacity_fullscreen` | same | used instead of both while it is fullscreen | window |
| `blur` | `true`/`"on"`, `false`/`"off"`, `"client"` | `on`: blur the whole surface (its geometry), whatever the client asks; `off`: never, also denying the client; `client`: only where and if the client asks, even when `[blur] client_requests` is false. Unset: the client's request applies if `[blur] client_requests` | all (panel: no `client`; lock: no `on`, §6.4) |
| `blur_size` | f32, `1.0 ..= 128.0` | blur radius, logical px (§4.3) | all |
| `blur_passes` | u32, `1 ..= 6` | most levels (§4.3) | all |
| `blur_noise` | f32, `0.0 ..= 0.2` | grain amplitude | all |
| `blur_brightness` | f32, `0.0 ..= 2.0` | multiplier on the blurred colour | all |
| `blur_contrast` | f32, `0.0 ..= 2.0` | about mid-grey, applied to the SDR-range part | all |
| `blur_vibrancy` | f32, `0.0 ..= 1.0` | saturation boost | all |
| `blur_xray` | bool | blur only what is below the windows (§4.6) | all |
| `blur_radius` | f32, `0.0 ..= 64.0` | corner radius of the blurred shape, logical px (windows and layers; a panel surface takes its card's radius) | window, layer |
| `unset` | list of `EffectName` | give earlier rules' values back: `"opacity"` clears the three opacity fields, `"blur"` clears `blur` and every `blur_*`, any single field name clears that field | all |

Out of range is an error, not a clamp (the panel's rule: [S2] A3 "an error outside"), with the
`bounded!` message. `opacity` is bounded below by 0.1 so that a typo cannot make a window invisible
(a window can still be hidden by minimising it). Two more checks that need the whole file are notes in
`--check-config`, not errors (§8.2).

**`[blur]`** (`BlurConfig`, defaults in the example above; ranges: `size` 1 ..= 128, `passes` 1 ..= 6,
`noise` 0 ..= 0.2, `brightness` 0 ..= 2, `contrast` 0 ..= 2, `vibrancy` 0 ..= 1, `vibrancy_darkness`
0 ..= 1). `enabled = false` is the master switch: no backdrop is built for any surface and the
`ext-background-effect` capability is withdrawn (§7.1); opacity is not affected. A per-rule `blur_*`
field overrides the global one for the surfaces it matches, field by field. The defaults are
Hyprland's numbers (`noise 0.0117`, `contrast 0.8916`, `brightness 0.8172`, `vibrancy 0.1696`,
`vibrancy_darkness 0`): a frosted, slightly darkened glass; pure blur is `brightness = 1.0`,
`contrast = 1.0`, `vibrancy = 0.0`, `noise = 0.0` (question Q1, §13.2).

### 2.5 Evaluation

* **Order and combination.** The rules of one table are evaluated in file order; every rule that
  matches contributes its set fields; **a later rule's field overrides an earlier rule's, per
  field** (last writer wins; cumulative, not first-match). `unset` removes what was accumulated so far
  (and a later rule can set it again). There is no `stop`; a later `RuleControl` field (next to the match and effect
  fields) could add it without touching anything above (extension point).
* **Layers of precedence** (weakest first). Windows: built-in defaults (no opacity change, client
  blur per `[blur] client_requests`) → `[[window_rule]]` → the window's IPC override (§8.1). Layer
  surfaces: defaults → `[[layer_rule]]`. Panel surfaces: defaults (the bar's `blur_xray = true`,
  §2.7) → `[panel.effects.all]` → the group → the kind → `[[panel_rule]]`. For every blur *parameter*
  the value is: the resolved rule field, else `[blur]`'s.
* **Result.** `Resolution { effects: EffectSet, matched: Vec<u32> }`: the 1-based indexes (file order)
  of the rules that matched, which the IPC and `--check-config` show. `Resolved` is the small `Copy`
  struct the renderer reads: opacity by variant, `BlurMode` (`Off | On | Client | Default`), the blur
  overrides.

### 2.6 When a rule is evaluated and where the result lives

The engine never runs at render time. Its result is stored, and a change of the result repaints.

| Subject | Evaluated at | Stored in | Repaint on change |
|---------|--------------|-----------|-------------------|
| Window | map (`map_window`, `src/shell.rs:803`); `on_window_changed` with `TITLE` (only when a rule `uses_title`), `APP_ID`, `STATE` (when a rule uses `fullscreen`/`maximized`/`minimized`/`focused`), `WORKSPACE`/`OUTPUTS` (when a rule uses them), `URGENT` (when used), `PARENT` (when `dialog`/`modal` used); `on_focus_changed` for the old and the new focus (when `uses_focus`); a tag change; a config reload (all windows) | `WindowEffects` in `window.user_data()` next to `WindowFacts`: `{ resolution, override: EffectOverride, subject_hash }` | `schedule_repaint_for_surface` and IPC `window-changed` `["effects"]`; Smithay damages the alpha change itself (§1.5) |
| Layer surface | `new_layer_surface` (`src/layer.rs:405`), a commit that changed its layer (`handle_commit`), an output move, a config reload | `LayerSurface::user_data()` | `schedule_repaint_output` |
| Panel surface | `ShellHost::open` (the kind is in the spec), and lazily when `Effects::generation` (bumped by each config apply) differs from the surface's *(superseded by L4: the compositor pushes a `PanelRules` snapshot at every config apply and surfaces re-resolve at `open`, `update` and on it)* | the host's `Surface` | the host's own invalidation (the surface repaints) |

Each evaluation is skipped when the subject's `subject_hash` (over exactly the fields the rule set
uses, from the `uses_*` bits) is unchanged; a terminal that retitles itself ten times a second costs
nothing when no rule matches on `title`. An evaluation is a handful of regex matches on short strings,
bounded by the regex crate's linear-time guarantee, the 512-byte pattern limit and a 256-rule limit
(`window_rule` + `layer_rule` + `panel_rule` together; more is an error).

### 2.7 The panel: kinds, `[panel.effects]`, `[[panel_rule]]`

`PanelKind` (snake_case in TOML): `bar`, `launcher`, `calendar`, `notifications`, `mixer`,
`control_centre`, `task_preview`, `task_overflow`, `clipboard`, `wallpaper_picker`, `power_grid`,
`task_menu`, `tray_menu`, `tooltip`, `toast`, `lock`. Groups usable wherever a kind is: `popups`
(launcher, calendar, notifications, mixer, control_centre, task_preview, task_overflow, clipboard),
`menus` (task_menu, tray_menu), `covers` (wallpaper_picker, power_grid: the surfaces that cover the
whole output), `all`.

* `SurfaceSpec` gains `kind: PanelKind` and `corner_radii: [f32; 4]` (EFX.9). `PanelKind` has one
  more variant than the list above, `Popup`, a catch-all for a popup-band surface nothing names (it
  is a member of the group `popups` and of `all`, and cannot be written as a kind in TOML).
  `SurfaceSpec::new` derives the kind from the band (`Bar` → `bar`, `Toast` → `toast`, `Secure` →
  `lock`, `Popup` → `Popup`), `SurfaceSpec::menu` sets `task_menu` or `tray_menu` from its opener,
  `SurfaceSpec::tooltip` sets `tooltip`, and the popup open path in `src/panel/apply.rs` (`:583`)
  refines the kind from the `PopupId` (a function `PopupId::kind()` in `src/panel/component.rs`).
  The radii come from the shadow style's `radii` (`[8.0; 4]` for popups) or 0 (the bar, covers).
* `[panel.effects.<kind|group>]` tables hold `EffectFields` (the panel-valid subset: no `client`,
  no inactive/fullscreen variants). Resolution for one surface: built-in kind defaults (only the bar's
  `blur_xray = true`), then `all`, then its group, then its kind, then every matching `[[panel_rule]]`
  in file order, each later value overriding.
* The wallpaper band (`Band::Wallpaper`) has no kind: nothing is behind it. The S1 modal dialogs are
  not host surfaces and have no kind.

### 2.8 Serialisation and `config-get`

Every type derives `Serialize` mirroring `Deserialize` ([S1] §1.3), so `config-get window_rule` and the
effective-config dump read back as the file would write them: a `Pattern` serialises as its source
string (without the anchoring), a bool `blur` as `true`/`false`, the word forms as words.

### 2.9 Decorations later (design-in, not built)

`EffectSubject` in `rules.rs` is an enum with the three subjects; a `Decoration` subject (fields:
the window's subject plus `part = "titlebar" | "border"`) and a `[[decoration_rule]]` table are new
variants and one new resolver, not a new engine. The renderer side needs nothing new: a decoration
element is an element in the list, so a backdrop can be inserted behind it by the same
`Backdrop` request (§4.7) and its alpha is one more argument of `Decorations::window_elements`
(`src/decor/mod.rs`). Nothing in EFX may make either harder: no rule field or backdrop function may
assume its subject is a `Window`.

---

## 3. Opacity

### 3.1 Semantics

`opacity` is a multiplier on the surface tree's alpha. The element alpha Smithay draws with is
`rule_alpha × wp_alpha_modifier multiplier` (Smithay multiplies the latter into the same number,
`smithay:backend/renderer/element/surface.rs:208-218`) and the shader multiplies it into the buffer's
premultiplied pixels: the client's own alpha is preserved, so a terminal with `background_opacity 0.8` under
`opacity = 0.9` shows 0.72. The result of a rule is never a replacement of the client's alpha.

### 3.2 Variants

`opacity_for(focused, fullscreen)`: fullscreen and `opacity_fullscreen` set → that; else not focused
and `opacity_inactive` set → that; else `opacity`; else 1.0. Fullscreen beats inactive. The renderer
calls it while building the list (focus and fullscreen are known there: `self.ipc.active`/
`keyboard_focus`, `win::is_fullscreen`; *superseded by L3: focus is the window's pending Activated state*), so a focus change needs no re-evaluation, only the repaint
the focus change already asks for; `opacity` on a *layer* or *panel* surface has one value.

### 3.3 What it applies to

* **The toplevel's surface tree** (surface and subsurfaces): every element gets the alpha.
  Overlapping subsurfaces blend one by one (no group compositing; documented, and the same as
  `wp_alpha_modifier_v1`).
* **Popups do not inherit it.** `Window::render_elements` passes one alpha to popups and toplevel
  alike (`smithay:desktop/space/wayland/window.rs:95-137`); `framed_window_elements` therefore builds
  the toplevel tree and each popup tree itself (`PopupManager::popups_for_surface`, the same offset
  math) with alpha `rule` and `1.0`. A menu of a 0.85 terminal is a readable, opaque menu. (Question Q3.)
  X11 windows: override-redirect menus are windows of their own and match rules of their own.
* **Decorations** (titlebar, border, buttons, their shadow): unchanged, alpha 1.0.
* **Rounded corners** (`CornerClip`) keep applying; **shadows**: none exist for client windows.
* **Layer surfaces**: the surface tree with alpha; **panel surfaces**: `PaintCx::opacity` is multiplied
  by the resolved opacity (the open transition's factor times the rule's), so the whole card, its
  shadow and its text fade together.

### 3.4 Composition rules

* **Opaque regions.** Smithay's surface element returns no opaque regions when `alpha < 1`
  (`smithay:…/surface.rs:346`), so everything beneath is drawn and damaged correctly.
* **Direct scanout.** An element with effective opacity below 1, and any element that has a backdrop,
  is never put on a plane: `ColorManaged::underlying_storage` returns `None` for it (the existing
  corner-clip rule, `render_elements.rs:222-229`, gains one condition), so a translucent window is
  composited and the plane assignment of everything else is unchanged. A fullscreen window with
  `opacity_fullscreen` unset stays scanout-capable.
* **HDR.** Opacity blends in the framebuffer's encoding, PQ on your output, like every other
  translucent element today (`docs/HDR.md` "Blending" and "Translucent panels"): a 0.85 dark window
  over a bright desktop looks a little darker than it would in SDR. EFX does not change that (L3) and
  documents the number in `docs/HDR.md`. Linear-light compositing of opacity would need an intermediate
  target for the whole scene: the roadmap item, question Q2. The **blurred backdrop is opaque and
  linear-correct**, so the one place where blur and opacity meet (`opacity 0.85` window over its
  own blur) blends the window over an already-correct opaque background.
* **XWayland.** Identical path; matching by `x11_class` and friends.
* **Colour management.** Alpha multiplies after the source's conversion to the output's encoding
  (`ColorManaged` sets the source before drawing; the alpha is the element's), so an HDR PQ client
  under opacity blends its converted colours.

### 3.5 Captures

Output captures (screenshots of screens and regions, screencasts, output thumbnails, the frozen editor
picture) build their lists with `output_elements_at`/`_except` and so contain opacity and blur exactly
as the display does (L5); they render in SDR, so the blend is in sRGB encoding. **Window captures**
(`window_scene`, `framed_window_scene`, thumbnails of windows, the portal's window source) draw the
client's own pixels: `framed_window_elements` takes an `EffectsMode { Display, Raw }` argument (EFX.7)
and `capture::scene` passes `Raw`. The screenshot tool's "hide caller" (`hidden`) leaves hidden windows
out of every list, and therefore out of every backdrop.

---

## 4. Blur: the render design

### 4.1 The idea in one paragraph

A blurred surface gets a **backdrop**: an element placed directly behind the surface's own elements in
the list. Before the frame is drawn, Skarn renders *the elements that are behind the backdrop* into a
private FP16 texture (`S`, the "scene beneath"), runs a dual-Kawase down/up chain on it, and keeps the
half-resolution result (`B`). While the frame is drawn the backdrop is a plain textured quad of `B`
(with brightness, contrast, vibrancy and noise applied on the way), so it is drawn through Smithay's
damage tracker like any other element: per damage rect, with buffer age, with opaque-region culling,
and without ever reading the framebuffer it is being drawn into.

```
list, front to back:  cursor · overlays · … · [window W surfaces] [W decoration] [BACKDROP(W)] · window V … · below layers · wallpaper
                                                                     │  beneath(W) = everything after the backdrop
                                                                     ▼
 before render_frame:   track()   CPU  beneath damage  ─▶ backdrop damage (expanded by the reach) and a pending dirty rect
                        execute() GPU  S ← beneath elements in the dirty rect;  B ← down/up chain over S   (own frames, own slots)
 render_frame:          BackdropElement::draw = one textured quad of B, damage-scissored, ColorManaged from the linear working state
```

### 4.2 Why not blur the framebuffer

Because the framebuffer is the wrong input. With buffer age the target holds an *older composite that
already contains the blurred window and everything above it*; the pixels outside this frame's damage
would be blurred into the result as if they were background. Every compositor that reads its
framebuffer for blur has to redraw the whole surrounding region every time to make that true. A
private copy of what is beneath has none of that: its contents are a function of the beneath elements
only. It costs memory (§4.8) and buys the properties the design needs: typing in a blurred terminal
re-blurs nothing; damage expansion has one simple rule (§5.3); stacked blurs, xray and captures fall
out of the same mechanism; DMG.1's per-rect scissors and buffer age cannot break it.

### 4.3 The kernel, its plan and its reach (`src/render/blur/plan.rs`, EFX.2)

Dual Kawase (Bjørge): `P` down passes, each halving the image with the 5-tap kernel
`(4·T(c) + Σ T(c + (±o, ±o))) / 8` (the block centre `c` and four bilinear diagonal taps at ±`o` source
texels), then `P − 1` up passes with the 8-tap kernel `(Σ T(c ± (o, 0)) + Σ T(c ± (0, o)) +
2·Σ T(c + (±o/2, ±o/2))) / 12` (four axis taps of weight 1, four diagonal taps of weight 2) — exactly
the taps of `reference.rs` — from level `P` back up to level 1, which is kept: **`B` is level 1, half
the resolution of `S`**, and the composite samples it bilinearly. Skipping the full-resolution up pass
is the most expensive pass saved and costs nothing visible under a blur. `P = 1` is a single down
pass. Level `i` is a `2^-i` copy of `S`.

**Reach.** With `o` the offset in texels of the pass's input, one down pass at level `i` reads
`(o + 0.5)` input texels away, one up pass into level `i − 1` reads `(o + 0.5)` texels of level `i`, and
the composite's bilinear tap adds one pixel:

`R(P, o) = (o + 0.5) · (3·2^P − 5) + 1` physical pixels (P=1: `o + 1.5`; P=2: `7(o+0.5)+1`; P=3: `19(o+0.5)+1`).

The reach is the *support radius*: no pixel of `B` depends on a pixel of `S` farther away. EFX.2's test
proves it on the reference (§10.2, item 2) and every damage expansion in §5 uses it; if the measured
support exceeds the formula (block alignment can add a pixel), EFX.2 corrects the constant in
`BlurPlan::reach`, reports it, and the tests pin the corrected number.

**The plan.** `BlurPlan::new(size_logical, passes_max, scale) -> BlurPlan { levels, offset, reach,
target }` is a pure function: `target = size_logical · scale` physical pixels (the requested radius);
`levels` = the largest `p ≤ passes_max` with `R(p, 0.5) ≤ target` (at least 1: the *passes are a
maximum*, so a light blur is automatically cheap); `offset = clamp((target − 1) / (3·2^levels − 5) −
0.5, 0.5, 4.0)`; `reach = ceil(R(levels, offset))`. The user-facing meaning: `size` is the radius in
logical pixels and is scale-independent; `passes` is the quality/cost ceiling. Examples at scale 1.5
(your 4K): `size 12` → target 18 px → 2 levels, o = 1.93, reach 18; `size 24, passes 3` → 3 levels,
o = 1.34, reach 36; `size 48, passes 4` → 4 levels, o = 1.15, reach 72. *(Superseded by L2: `reach` is the exact support and the three plans reach 20, 39 and 73.)* A size the passes cannot
reach (`size 200`) saturates at `o = 4`; `--check-config` notes it (§8.2). `BlurLook` (noise,
brightness, contrast, vibrancy, vibrancy_darkness) is not part of the plan: it changes the composite
only, never `B`.

**Cost** at 3840x2160 for a region covering the screen, `levels = 3` (estimates to be measured by
EFX.13 with the timing switch of §9): writes 2.07 + 0.52 + 0.13 Mpx (down) + 0.52 + 2.07 Mpx (up) =
5.3 Mpx of FP16, ≈ 30 M taps: about 0.1 ms on the RTX 5090; a bar-sized region (3840x69) about 3 µs.
`levels = 2` (the default at your scale) is under 0.05 ms. The composite of a fully damaged
full-screen backdrop is one bilinear quad (8.3 Mpx).

### 4.4 Linear light, HDR and SDR

* **The working state.** `working_state(&OutputColorState) -> OutputColorState` (EFX.2): description
  `ExtLinear` with the *output's primaries* (BT.2020 on your PQ output, sRGB on an SDR one),
  luminance `{ min 0, max = sdr_white, reference_white = sdr_white }`, the output's `sdr_white` and
  `sdr_transfer`, `hdr_to_sdr = Clip`. 1.0 in the working state is **SDR white**, values above 1.0 are
  HDR highlights (FP16 holds them; nothing clamps). `S` is an FP16 texture (`Abgr16161616f`, present in
  `offscreen_formats`, the format the screenshot editor's HDR freeze already uses) that the renderer
  draws into with `set_output_color(working_state)`.
* **One line in `src/color/math.rs`** (EFX.6): with an `ExtLinear` output description, `conversion`'s
  `dst_scale` is `1 / sdr_white` for *every* source, not `1 / sdr_peak` (which is the source's own
  reference white for PQ and HLG sources: right for an SDR *display* target, wrong for a working space
  that has to be undone). With it, `convert(source → working)` then `convert(working → output)` equals
  `convert(source → output)` for sRGB, gamma-2.2, PQ, HLG and extended sources on SDR and PQ outputs;
  the CPU reference (`math::convert_pixel`) and a unit test pin it. The shaders need no change: the
  scale is already a push constant.
* **The composite** is a draw of `B` tagged with the working description (`ColorManaged::new(backdrop,
  working_description, &output)`): the existing conversion turns linear light into the output's
  encoding (PQ, or gamma-2.2/sRGB), so blur is done in linear on both, and the blend of the (opaque)
  backdrop with what is beneath is exact.
* **Look, in the composite shader** (`shaders/backdrop.frag`), on the linear colour `c` from `B`:
  `v = c · brightness`; the SDR-range part `u = min(v, 1)` goes to a display-referred signal
  `e = u^(1/2.2)`, contrast `e' = (e − 0.5)·contrast + 0.5`, vibrancy `k = vibrancy ·
  (1 − (1 − vibrancy_darkness)(1 − luma(e')))`, `e'' = luma + (e' − luma)(1 + k)`, back with `^2.2`;
  the part above 1.0 (`v − u`) is added back unchanged, so HDR highlights are only scaled by
  `brightness`; noise is a hash of the *output-space pixel position* (the frame position the
  fragment shader already has), `±noise/2` in the encoded signal, static, so a still screen and a
  moving window never shimmer. `backdrop::look_reference(rgb, &BlurLook, pixel)` mirrors it on the CPU.
* **Values.** Working colours are premultiplied with alpha 1 (the scene beneath is opaque: it is
  drawn over the output's clear colour); the composite writes alpha `element alpha` so a fading popup
  fades its backdrop with it.
* **Known limit.** On an SDR display, HDR content beneath a blurred surface is not clipped at white
  before it is blurred (the working target has no clip), so a bright HDR highlight can bleed. `hdr =
  "auto"` puts an output into HDR mode while HDR content is visible, so this is a transient at most;
  it is documented, not fixed.

### 4.5 Edges and shape

* **Input region.** `Rs` = the blurred region's bounding box grown by `reach` on every side and
  clipped to the output's rectangle (in element space, i.e. before the output transform). `S`, and
  every level, is allocated at `Rs` rounded up to a multiple of `2^levels`; the shaders clamp every
  tap to the level's *valid rectangle* (`ceil(Rs / 2^i)` texels), so a tap outside `Rs` repeats the
  edge texel: **never black, never a halo**. Inside the output the kernel sees real neighbours, because
  `Rs` includes the reach margin; at the output's own edge it sees the edge colour repeated. EFX.2 and
  EFX.6 test both (a constant scene stays constant to 1e-3 at every position including corners).
* **Output shape** = the surface's geometry ∩ the client's region (§7.1) ∩ the rule: a rule with
  `blur = true` uses the whole geometry (`window.geometry()`, the client area without client-side
  shadow; `layer_geometry` for a layer); `blur = "client"` and an unset `blur` with client requests use
  the client's rectangles; both are clipped to the element's geometry. The shape is a list of at most 16
  physical rectangles (larger regions are merged into their bounding box: bounded work). A single
  rectangle equal to the geometry can be **rounded**: `blur_radius` (rules), the decoration's client
  radii (`FrameLayout::client_radii`) for a server-decorated window, the card's radii for a panel
  surface; the composite reuses `CornerClip` (`ColorManaged::with_corner`). A client region with several
  rectangles is drawn as given.
* **Visibility.** No backdrop is built when it cannot show: the element's alpha is 1 and its opaque
  regions cover the shape (a `blur = true` rule on an opaque Firefox costs nothing; debug log "blur
  rule on an opaque surface"), when the shape is empty or off the output, or when the output shows a
  fullscreen window (the early list has nothing behind it) or the lock.

### 4.6 Stacking and xray

* **Stacked blurs.** Backdrops are executed back to front (descending list index). The beneath list of
  an upper backdrop contains the lower window's backdrop element, drawn from its already computed
  `B`: a blurred window over another blurred window sees the blurred one beneath, and its damage (the
  lower backdrop's expanded damage) triggers the upper job in the same turn.
* **xray.** With `blur_xray` (default false; the bar's default true) a backdrop's beneath list is not
  the whole tail of the list but `elements[content.xray_start..]`: the bottom and background layers and
  the wallpaper band, i.e. what is below all windows (`output_elements_except` records the index where
  the `below` layers are appended). Such backdrops **share one slot per output and plan**: one `S`
  covering the bounding box of their regions (grown with hysteresis), one chain, and each backdrop's
  composite samples the shared `B` at its own position. Windows moving, videos, popups: none of it
  touches an xray slot, whose beneath list only changes when a wallpaper or bottom-layer client draws.
  That is why the bar defaults to it.

### 4.7 The backdrop in the list (`src/effects/backdrop.rs`, EFX.8; the variant in `render_elements.rs`)

```rust
pub struct BackdropRequest {        // what a list builder asks for
    pub owner: Id,                  // stable per surface: Id::from_wayland_resource, or the panel surface's key
    pub shape: Vec<Rectangle<i32, Physical>>,   // ≤ 16, output space, already clipped
    pub corner: Option<CornerClip>,
    pub params: BlurParams,         // resolved: rule field else [blur]; size, passes, look, xray
    pub alpha: f32,
}
pub struct BackdropElement { id: Id, geometry: Rectangle<i32, Physical>, shape: …, corner: …, alpha: f32,
                             state: Rc<RefCell<BackdropState>> }   // texture handle, DamageBag, commit
```

`SkarnRenderElement` gains `Backdrop(ColorManaged<BackdropElement>)`. Its `Element` impl: `id` stable
per `(owner, context)`; `geometry` = the shape's bounding box; `current_commit`/`damage_since` from the
state's `DamageBag<i32, Physical>` (limit 16, deeper than any swapchain age); `opaque_regions` = the
shape minus the rounded corner squares **while `alpha == 1`** (so the tracker skips whatever is under a
blurred region: beneath elements are then drawn only outside it, and the shadow of a panel card is
covered by its own backdrop for free); `alpha()` = the element alpha (a fading popup); `kind`
unspecified; `underlying_storage` `None`. `RenderElement::draw` calls `VulkanFrame::draw_backdrop`
(§4.8) once per rectangle of the shape intersected with the damage it is handed.

**Insertion points** *(Superseded by L4 and L5: a window's backdrop is the last element of its group, after the decoration elements; a layer surface's goes after its surface elements; a panel card's goes behind its shadow)* (front to back, so *after* the surface's own elements): `framed_window_elements`
(after the decoration elements, so the beneath list excludes the window's own titlebar, border and
frame and the client area blurs what is behind the whole window); `layer_elements` (after each layer
surface's elements); `ShellScene::paint` (after the frame's primitives and **before** the shadow
element, so the card's backdrop covers its own shadow: EFX.10); the popups of a window or layer surface
(stretch, §13.1). Nothing is inserted in the lock branch or the fullscreen branch.

### 4.8 The renderer side (`src/render/blur/`, EFX.6)

```rust
pub struct BlurImages { /* levels[0] = S … levels[P]; FP16 offscreen textures at Rs rounded up */ }
impl VulkanRenderer {
    pub fn blur_images(&mut self, size: Size<i32, Physical>, levels: u32) -> Result<BlurImages, VulkanError>;
    /// Records and submits one command buffer that runs the whole chain over S: down 1..P, up P-1..1.
    /// `valid`: the level-0 rectangle the taps clamp to. No CPU wait; ordered after S's render by submission.
    pub fn blur_chain(&mut self, images: &BlurImages, plan: &BlurPlan, valid: Size<i32, Physical>) -> Result<(), VulkanError>;
}
impl VulkanFrame<'_, '_> {
    pub fn draw_backdrop(&mut self, b: &VulkanTexture, src: Rectangle<f64, BufferCoords>, dst: Rectangle<i32, Physical>,
                         damage: &[Rectangle<i32, Physical>], look: &BlurLook, alpha: f32);
}
```

* **Textures**: `Offscreen<VulkanTexture>` FP16 per level (`Fourcc::Abgr16161616f`), no mip chain (each
  level a texture of its own: the existing offscreen machinery, lifetimes and deferred destruction,
  apply unchanged). `S` = level 0 is drawn into by an ordinary Smithay pass (§5.2); levels
  `1..P` are written by `blur_chain`; `B` = level 1 is sampled by the display frame. All rest in
  `SHADER_READ_ONLY_OPTIMAL` between uses ([offscreen.rs] convention); `blur_chain` transitions each
  level to colour attachment and back with `synchronization2` barriers between passes, one command
  buffer from the frame ring (which grows instead of blocking, `render/mod.rs:109-115`), submitted
  before the display frame, so the display frame's sample of `B` is ordered by submission and the
  release barrier at the end of the chain.
* **Passes**: `shaders/blur_down.frag` and `shaders/blur_up.frag` with their own small push blocks
  (source and destination texel sizes, offset, valid rectangle), the existing `quad.vert`;
  `shaders/backdrop.frag` for the composite. The composite **reads the 240-byte block differently**, as
  `shadow.frag` does (`shaders/shadow.frag` header): `color` = (brightness, contrast, vibrancy,
  vibrancy_darkness), `uv_off`/`uv_mat` the texture mapping, `corner_*` the rounded clip, the source
  colour conversion as always, and the noise amplitude in a slot the composite does not otherwise use
  (the block has no spare field: if EFX.6 finds it does not fit, the fallback is a 16-byte second push
  range, which the 256-byte device limit allows; the choice is EFX.6's and is reported).
  New pipelines are keyed by target format like the rest (`PipelineCache::get`);
  `build.rs`'s `SHADERS` gains the three files and `shaders/prebuilt/` their SPIR-V.
* **Memory** (FP16, 8 B/px), per backdrop, for a region of `W x H` plus the reach margin:
  `S` = 8·W·H, levels 1..P add a third of that. A maximised region at 3840x2160 is 66 + 22 = **88 MB**;
  a bar 3840x69 with reach 40 is ≈ 2.7 MB. A pool (`src/effects/context.rs`) reuses images by size
  bucket (each dimension rounded up to 128 px, so an interactive resize does not allocate per pixel;
  shrinks only below 60 % or after 5 s unused), frees after 5 s without a use, and refuses new
  backdrops beyond `MAX_BLUR_BYTES = 768 MiB` per renderer (*L4: per output's `BlurContext`*; the surface is then drawn without blur and
  `warn!` says so once). 32 GB of VRAM makes this generous; the cap is for a misbehaving client.
* **Formats other than FP16** (an RGB10A2 or 8-bit linear copy) are rejected: linear light in 8 bits
  bands visibly, and the saving is not needed on the target machine. A device without FP16 render
  targets disables blur with one `warn!` and the capability (§7.1).
* **`--test-renderer`** (`src/render/selftest.rs`, EFX.6) adds: chain vs `reference.rs` on five
  images, composite vs `look_reference`, the working-state round trip, the no-stall check with eight
  jobs in one turn (the ring may grow to `MAX_FRAME_SLOTS`, no CPU fence wait: the existing counter
  `selftest.rs:2007-2083` pattern), and validation-clean runs.

---

## 5. Damage, caches and idle

### 5.1 The rule

The backdrop element's damage is *the damage of everything beneath it, grown by the reach, clipped to
its shape*. Nothing else about the frame changes: Smithay unions it with the other elements' damage and
redraws every element inside it, and the backdrop draws `B` in exactly those rectangles.

### 5.2 Two phases per list, on two trackers

Reused from captures: **`ScenePipeline`** (`src/capture/pipeline.rs:316`), a probe/painter pair of
`OutputDamageTracker`s, one pair per backdrop (per xray slot), in a static mode of `Rs`'s size at the
list's scale, fed the beneath elements *relocated by `−Rs.loc`* (`RelocateRenderElement`) so `S` is
drawn at its own origin. The probe computes damage without drawing (age 1, Smithay leaves its state
untouched when nothing changed), the painter draws what changed since *its* last frame into `S`,
so a phase skipped for a turn is caught up by the union.

* **`BlurContext::track(&mut self, elements, xray_start, scale, size)`** — CPU only, called for every
  list built (display, captures). For each backdrop element from the back of the list to the front:
  probe its beneath list (the tail after its index, or after `xray_start`); if the plan, the shape, the
  scale, the working state or the renderer generation changed the answer is "all"; add the result to
  the backdrop's `pending` dirty region; **bump the element's commit and add the expanded damage to its
  `DamageBag`** (§5.3). Costs one `damage_output` per backdrop over the elements that overlap it.
* **`BlurContext::execute(&mut self, renderer, …)`** — GPU, called by the display path right after
  `track` and before `sink.render_frame`, by a capture only when its probe found new content (§5.7).
  For each backdrop with a `pending` region and within the per-turn budget (`MAX_JOBS_PER_TURN = 6`,
  the rest wait one turn, their `B` stays valid but a frame stale): set the working state, paint the
  beneath list into `S` over the dirty region (`ScenePipeline::paint` clears it to the output's
  clear colour first: a cleared, drawn `S` is opaque), call `blur_chain` over the *whole* of `S`
  (whole-chain recompute: deterministic, 0.1 ms at 4K, and it avoids keeping separate down and up
  levels; only `S` is updated partially), restore the display's colour state, clear `pending`.
  Because `pending` accumulates until executed, a phase-1 damage that reaches the tracker before its
  phase 2 ran cannot be lost.

### 5.3 Expansion

Let `D` be the beneath damage in output space (from the probe) and `R` the plan's reach. The backdrop's
damage is `damage(D) = (D ⊕ R) ∩ shape`, `⊕` = each rectangle grown by `R` on every side, results
merged into at most 16 rectangles (more are replaced by their bounding box). It is correct because a
pixel of `B` depends only on `S` within `R` (§4.3) and outside `D` `S` is unchanged. The GPU work is
independent of `D`'s size after the `S` update (whole chain), but the *frame damage* (and so the
redraw and the panel/DMG.1 counters) is exactly `damage(D)`.

Consequences, each a test (§10.1): a video changing a 200x100 rectangle under a blurred window
damages that rectangle plus 2·R on each axis, clipped to the window; the window's own repaint (a
keystroke) damages the text rectangle and **nothing of the backdrop**; a window that only moves
re-blurs (its beneath is different: the relocated list moved) and damages its whole shape.

### 5.4 The cache, its key, and what invalidates what

`BackdropKey = (owner, Rs, scale, plan, working state, renderer generation)`; xray: `(Rs, scale, plan,
working state, generation)`. A job runs when: the backdrop is new; the key changed (`Rs` moved or
resized, the scale changed, the plan changed, the output's colour state changed: an HDR toggle or an
`sdr_white` change; the renderer generation changed after a session resume or a device reset); or the
probe found beneath damage. Anything else costs nothing.

| Change | Recompute | Damage |
|--------|-----------|--------|
| Beneath elements change | `S` in the dirty rectangle + chain | `damage(D)` |
| Backdrop moves or resizes | full `S` + chain | the whole shape, old and new (Smithay's geometry rule) |
| `[blur] size`/`passes`, a rule's `blur_size`/`passes` | full `S` + chain, only for the surfaces whose plan changed | the whole shape of those surfaces |
| `noise`/`brightness`/`contrast`/`vibrancy*` | none | the whole shape (`look` is in the composite) |
| `[blur] enabled = false` | none; the backdrops leave the list, textures freed | Smithay damages each removed element's geometry |
| A rule change that leaves a window's `Resolved` equal | none | none (the hash skip of §2.6) |
| A config reload that changes nothing | none | none |

**A change of the blur settings damages the blurred surfaces only** (their backdrops' commits change,
nothing else's does).

### 5.5 The cursor, hover, animation

* The pointer, a drag icon and the overlays are in front of every backdrop in the list, hence in no
  beneath list: moving the pointer over a blurred window changes no `S`, damages no backdrop and starts
  no job. On KMS the pointer is on the cursor plane and touches no frame at all; composited, it damages
  its own rectangle only. The software-cursor/HDR conversion path (`render_elements.rs`
  `pointer_elements`) is unchanged.
* Hover, focus rings, text, an animation *inside* a blurred panel surface are elements in front of its
  backdrop: they damage their own rectangles and the backdrop draws `B` under them there.
* An opening popup (`Transition::POPUP`) animates opacity: the backdrop's `alpha` changes each frame,
  which Smithay treats as an element change (frames are being drawn for the animation anyway); its `B`
  is computed once at the first frame.

### 5.6 Idle

Nothing in this design owns a timer, an animation or a wake-up. `track` and `execute` run only inside
`render_frame`, which runs only when something asked for a repaint; a backdrop whose beneath did not
change costs neither GPU nor CPU. The static noise is a function of position, not time. An idle desktop
with three blurred windows keeps the DMG.1 idle budget: no frame, no job (§10.5 EF-9).

### 5.7 Captures

Each capture pipeline owns a `BlurContext` of its own (`ContextKey::Capture(session)`; *superseded by L5: one context per captured output, shared by its sessions and mirror*), because its
scale and colour state (SDR) differ from the display's. `capture::scene::output_scene` builds a list
with backdrop requests like the display's; the capture pass runs `track` before its probe (so the probe
sees backdrop damage) and `execute` only when the probe found new content and the frame will be drawn.
A one-shot screenshot has a cold context and blurs once. Window scenes (`window_scene`,
`framed_window_scene`) pass `EffectsMode::Raw`: no rules, no backdrops (§3.5). Output thumbnails and the
all-outputs mirrors are output scenes and go through the same path (EFX.11).

### 5.8 What DMG.1 must keep true (the compatibility contract)

1. Every draw in the display frame honours the `damage` slice it is handed (per-rect scissor):
   `draw_backdrop` does, and no EFX draw assumes a full-element redraw.
2. No EFX code depends on the framebuffer's previous contents (buffer age): all blur input is private.
3. Elements report `damage_since`, `current_commit`, `geometry`, `opaque_regions`, `alpha` truthfully,
   which Smithay's trackers (and DMG.1's changes on top) already rely on.
4. `track`/`execute` run before `sink.render_frame` and touch no `DrmCompositor` state; if DMG.1 moves
   the render call or splits render from queue, `track`/`execute` move with the *list build*, not with
   the sink.
5. A frame that ends with no damage runs `track` (cheap) and no job unless something beneath changed.
6. DMG.1's `damage-stats` verb and `skarn::damage` log are extended additively by EFX.13 (§9).
   §11.5 says which files each side owns and in which order they merge.

---

## 6. Layer-shell, the panel, the lock screen

### 6.1 Layer surfaces

`[[layer_rule]]` matches `namespace` (rofi, `quickshell.*`, a wallpaper client, a bar), `layer`,
`output` and `program` (§2.3). Effects: opacity (alpha of the surface tree in `layer_elements`,
`render_elements.rs:657`), and blur: `on` blurs the surface's `layer_geometry`, `client` the client's
region, both rounded by `blur_radius`. Bottom and background layer surfaces sit below the windows: a
backdrop on one has the wallpaper band (and lower layers) beneath it, which is what `xray` means for
everything, and `xray` on a bar in the top layer blurs only the wallpaper and bottom layers. Overlay and
top surfaces have the windows beneath. A `set_layer` from the client re-resolves at its commit. Popups of
layer surfaces (Quickshell menus) are built by Smithay's popup path (`new_popup`, `layer.rs`), get alpha
1.0 and, as stretch, their client-requested blur (§13.1; *not built, L4*).

### 6.2 The bar and popups: matching by kind

§2.7. Named popups (`launcher`, `calendar`, …), menus, tooltips and toasts are separately addressable;
`[panel.effects.popups]` and `[panel.effects.menus]` set them together; the S1 modal dialogs are not
host surfaces and have no kind (out of scope).

### 6.3 How a panel surface gets its effects (EFX.9, EFX.10)

`ShellScene::paint` (`src/panel/host/scene.rs:220`) resolves the surface's kind and output through
`Effects::resolve_panel` (cached in the host's `Surface`, re-resolved when `Effects::generation`
moves). Opacity: `PaintCx::opacity = transition opacity × resolved opacity`. Blur: a `BackdropRequest`
for the card rectangle (`laid.frame.bounds()` placed at `rect.loc`, in physical pixels by
`crate::decor::physical_rect`, radii × scale, alpha = the transition's opacity), inserted before the
shadow element, `xray` from the resolved fields (the bar's default true). The theme's translucent
colours (`panel_background`, `panel_popup_background`, [S2] A4) are drawn *over* the backdrop: a
`panel_background` of `#202326f0` (94 %) barely shows a blur; the example config's blurred-bar block
sets `#202326b8`. The theme clamps `panel_popup_background` to ≥ 90 % opacity (`PanelTheme::from_config`)
for the HDR blending reason in `docs/HDR.md`; with blur on that clamp is lifted to ≥ 40 %
(`PanelTheme::from_config`, `src/panel/theme.rs:98`, reads `PanelConfig::effects`: any popup, menu or toast table with
`blur = true` lifts it; a `[[panel_rule]]` does not, it lives outside `PanelConfig`), since the backdrop,
not the desktop, is what shows through. Damage: the surface's own elements damage as before; a hover in a blurred bar damages the
hovered rectangle and the backdrop redraws `B` there (§5.5); `panel-stats`' `last_damage` includes
backdrop damage (they are `Drawn` elements like the rest).

### 6.4 The lock screen and locked sessions (L6)

* `output_elements_except`'s lock branch (`render_elements.rs:812`) returns before any list builder
  that could produce a backdrop; a test asserts no `Backdrop` element and no pixel of a window in a
  locked capture.
* The secure band is asked for by the overlays, not by `output_elements`; kind `lock` accepts `opacity`
  and **rejects `blur = true`/`"on"` at parse time** with "nothing is drawn behind the lock screen: a
  locked session shows no windows, so there is nothing to blur"; groups and `all` skip `lock` when
  they carry blur (a `note:` in `--check-config`).
* The lock surface of an `ext-session-lock` client is `lock_surface_elements`: no rules, no client
  blur.
* A blurred window that is on screen when the session locks stops being drawn with everything else;
  when it unlocks, its `S` is stale and the first list's `track` finds the beneath changed: a job,
  never a stale blur (the lock generation is part of the beneath list's identity through the elements).

---

## 7. Protocols and security

### 7.1 `ext-background-effect-v1` (EFX.5)

Implemented by hand on the bindings Smithay re-exports (§1.9), in `src/effects/protocol/{mod,ext}.rs`,
delegated in `src/state.rs`.

* **Global.** `ext_background_effect_manager_v1`, version 1, created at startup; `can_view` shows it to
  `ClientRole::Regular` and `ClientRole::Sandboxed` clients only (not the typist, not the portal's
  dialog clients; XWayland is not a Wayland client of it).
* **Capabilities.** Sent on bind and again to every bound manager when the policy changes (reload):
  `blur` iff `[blur] enabled && client_requests` (the device also supports FP16 targets, §4.8; *superseded by L3: the flag is not gated on FP16 support*). "When the
  capability goes away, the effect is no longer applied": requests are kept but ignored while it is
  off, and applied again when it returns. Per-output capabilities do not exist in the protocol and the
  renderer is the same on every output, so one value serves all.
* **`get_background_effect(id, surface)`**: `background_effect_exists` if the surface already has one
  (tracked in the surface's data map).
* **`set_blur_region(region | null)`**: the region is *copied at the request* (`get_region_attributes`),
  converted (`ClientBlur::from_region`: adds and subtracts resolved into disjoint rectangles with
  `Rectangle::subtract_rects_many`, at most 64, more are their bounding box) and stored as **pending**
  state in a Smithay cached surface state (`BackgroundEffectSurfaceState`, `Cacheable`), applied when the
  commit's transaction applies, like the colour description; a `null` region removes the effect at the
  next commit; the initial value is empty (no blur). `destroy`: the pending region becomes none, applied
  at the next commit. A request on an object whose surface is destroyed raises `surface_destroyed`.
* **Coordinates.** The region is in the surface's local coordinates, exactly the space of the opaque and
  input regions: independent of `wl_surface.set_buffer_scale`, buffer transform and viewport (a viewport
  destination is the surface size). It is clipped to the surface size when used, converted to physical
  pixels with the same rounding as the surface's element (`to_physical_precise_round`), and drawn by the
  output's transform like every element (the list is in upright space; `DrmCompositor` applies the
  output transform).
* **Which surfaces.** The roots of toplevel windows, layer surfaces and (stretch) popups. A request on a
  subsurface is stored and ignored in v1 (logged at debug); an X11 window cannot ask.
* **Policy.** Always subject to §2.4: a matching rule with `blur = false` denies, `= true` overrides the
  region with the whole geometry (and the strength with its own fields), `= "client"` allows even when
  `client_requests` is false. There is no way to tell the client it was denied (the protocol has none).

### 7.2 KDE `org_kde_kwin_blur` (EFX.5, small)

`org_kde_kwin_blur_manager` version 1 from `wayland-protocols-plasma 0.3.12` (already in Cargo.lock;
added to Skarn with `default-features = false, features = ["server"]`; the XML is the crate's, LGPL, not
vendored): `create(id, surface)` makes the object; `set_region(region | null)` stages a region (`null`
means the whole surface, KDE's meaning); `commit` makes it pending for the next surface commit;
`unset(surface)` and `release` remove it. It maps to the same `ClientBlur` (`Whole` or rectangles) in
the same cached state, tagged as coming from KDE; if a surface has both, the ext object wins. The global
is always advertised (the protocol has no capability event) and ignored while blur is disabled. Contrast
and slide requests are not part of `blur.xml` v1 and nothing else is implemented.

### 7.3 Security

* **Rules are the user's**: the file is read as the user and applied; a client cannot add, remove or
  read a rule. IPC overrides (`set-window-opacity`, `set-window-blur`) need the `Window` class
  ([IPC.md] Classes) and apply to windows only.
* **Clients cannot exceed what they can already do.** A blur region only chooses where Skarn blurs the
  compositor's own picture behind that client's own surface; nothing about it is readable by the client.
  Capture policy is unchanged: a protocol capture of an output contains blur only because it contains
  the display.
* **Resource limits** (a client asking for many or huge regions): 64 rectangles per region, 16 backdrops
  and a blurred area of 4x the output's area per output, `MAX_BLUR_BYTES = 768 MiB` per renderer,
  `MAX_JOBS_PER_TURN = 6`. Beyond a limit the surface is drawn without blur and Skarn logs once per
  surface (rate-limited). `[blur] enabled = false` withdraws everything.
* **Never blurred**: a locked session, the secure band, surfaces the screenshot tool hides
  (`hide_pid`): they are not in the list, so they are in no beneath list (no leak into a neighbour's
  blur).
* **Sandboxed clients** get the same protocol (Flatpak apps such as Firefox request blur); nothing
  privileged is exposed.
* **Regex**: bounded pattern size, size-limited automata and the crate's linear-time matching; the
  title of a window (attacker-controlled) is matched against user patterns only when a rule uses
  `title`, capped at 1024 bytes (the IPC's own clip).

---

## 8. IPC, `--check-config`, documents

### 8.1 IPC (EFX.12): warranted, additive

* **Window object** (`ipc/src/model.rs`, `src/ipc/host.rs:291`): `effects: { opacity: f64, blur:
  "off"|"rule"|"client"|"ipc", rules: [u32] }` with `#[serde(default)]`: `opacity` is the effective
  value for the window's current state (focus, fullscreen), `blur` says where the blur comes from now
  (`"off"` also when a backdrop cannot show, e.g. opaque), `rules` the 1-based indexes of the matching
  `[[window_rule]]`s. The `Layer` object of the `layers` query gets the same `effects`. Old clients ignore the field.
* **Event.** `window-changed` carries `"effects"` in `changed` when the resolution changes; no new
  event type. (`ipc/src/event.rs:203`.)
* **Actions** (class `Window`, bindable, the three spellings of [IPC.md] "One syntax"):
  `set-window-opacity` = `{ opacity = 0.8 | "reset", id? }` (sets all three variants for that window
  until `"reset"` or the window closes; wins over rules; survives reloads) and `set-window-blur` =
  `{ state = "on" | "off" | "toggle" | "client" | "reset", id? }`. `skarn msg set-window-opacity 0.8`,
  `skarn msg set-window-blur toggle`. A new `Action` variant needs the catalogue's name test in
  `docs/IPC.md` and the class table updated (EFX.12 owns both).
* **Config.** `config-get blur`, `config-get window_rule` work through `effective_config` (§2.8).
* **Rule debugging.** `skarn msg windows` (the `windows` query) shows `effects.rules`; `--check-config` shows the rules'
  numbering.

### 8.2 `--check-config` and lints (`src/config/lint.rs`, EFX.1 and later packages)

Parse errors (fail the file, keep the old config on reload): unknown key, wrong type, a value outside
its range (`opacity 2 is outside 0.1 ..= 1.0`), a bad regex (`window_rule: app_id "(": unclosed group`),
a pattern over 512 bytes, more than 256 rules, an unknown `unset` name, an unknown layer or panel kind,
`blur = "client"` in a panel table, blur `on` for `lock`, `opacity_inactive` in a layer or panel table
(an unknown field there). Each carries line and column (the rule's own span).

Report lines (per [S1]'s one line per table, after `screenshot:`):
```
  blur: enabled=true size=12 passes=3 noise=0.0117 brightness=0.8172 contrast=0.8916 vibrancy=0.1696 vibrancy_darkness=0 xray=false client_requests=true
  window_rules: 2
    window_rule 1 (line 40): app_id=^(?:kitty)$ -> opacity=0.92 opacity_inactive=0.85 blur=on blur_size=6
  layer_rules: 1
    layer_rule 1 (line 52): namespace=^(?:rofi)$ layer=[overlay] -> blur=on blur_size=20 opacity=0.95
  panel_rules: 0
  panel effects: bar(blur=on blur_size=30 xray=on) popups(blur=on)
```
*(Superseded by L1 and L4: the report prints each table's own fields in groups-first order, e.g. `popups(blur=on) bar(blur=on blur_size=30)`, and not the bar's built-in `xray`; the effects of a rule are printed in a fixed order, opacity before blur.)*
`note:` lines (never errors): a rule that sets no effect; a rule that sets `blur*` while `[blur] enabled =
false`; `blur_size` beyond what `passes` can reach ("size 200 needs more than 6 passes: it will saturate at
N px"); `blur_passes` above the size's need ("size 6 needs at most 2 passes"); a `blur` rule whose
`panel_background` is at least 94 % opaque ("the panel is drawn over the blur: lower panel_background's
alpha to show it"); a group or `all` carrying blur that skips `lock`; a rule after which an earlier
rule's field is overwritten for every window (a catch-all after a specific rule that sets the same
field; detected for match-less rules only).

### 8.3 Documents (EFX.16 unless named)

New: `docs/EFFECTS.md` (the user's guide: schema, matching, recipes, how blur works, tuning at 4K,
debugging), `docs/EFX-TTY-CHECKLIST.md` (§12.2's table, copied). Amended: `docs/HDR.md` ("Blending":
opacity blends in the encoding; new "Blur" paragraph; the "Translucent panels" note points at blur),
`docs/ARCHITECTURE.md` (a "Blur and opacity" section: the element, the two phases, the renderer
additions, the file list), `docs/IPC.md` (EFX.12), `docs/PANEL.md` and `docs/UI-KIT.md` (surface kinds,
`[panel.effects]`, the backdrop behind the shadow), `README.md` (features), `e2e/README.md` (EF
scenarios, EFX.14), `config.example.toml` (every table: a commented section; `[blur]` with its defaults;
example rules commented out, so the example does not change behaviour; `skarn --check-config
config.example.toml` passes).

---

## 9. Performance and observability

### 9.1 Budgets (RTX 5090, DP-1 3840x2160 at 1.5, HDR PQ; checked by EFX.13 and the TTY rows)

| What | Budget |
|------|--------|
| A window or bar with no rule | unchanged: one `user_data` read per window per list build |
| Blur job, region = the screen, `levels = 3` | ≤ 0.25 ms GPU (expected ≈ 0.1) |
| Blur job, bar-sized region | ≤ 0.03 ms |
| Composite of a fully damaged full-screen backdrop | ≤ 0.1 ms |
| `track` per list, 4 backdrops, ~50 elements | ≤ 50 µs CPU |
| GPU memory per full-screen backdrop | ≤ 110 MB; total ≤ 768 MiB |
| Idle desktop with blurred windows | 0 frames, 0 jobs, 0 timer wake-ups |
| A blurred terminal, typing | frame damage = the text's rectangles; 0 jobs |
| Video under a blurred window | 1 job per video frame; damage = video rectangle ⊕ 2R, clipped |

### 9.2 What is counted and shown

`EffectsStats` per `BlurContext` (EFX.13): `jobs`, `job_pixels` (`Rs` area processed), `cache_hits`
(backdrop-frames that needed no job), `budget_deferred`, `allocated_bytes`, `pool_hits`,
`pool_misses`, reasons of the last jobs (`new`, `key`, `beneath`), `backdrops` (present per list).
Shown by (a) the `effects-state` verb of the headless test control (`src/backend/testctl.rs`,
`e2e/src/testctl.rs`): per backdrop `owner` (`window:<id>`, `layer:<namespace>`, `panel:<kind>`; *L5: the `Id`'s debug string for now*), shape,
plan (`levels`, `offset`, `reach`), `xray`, state, last reason, counters; (b) `RUST_LOG=skarn::effects=debug`,
one line per batch: `output=DP-1 backdrops=3 jobs=1 px=2073600 reason=beneath gpu_ms=0.09`; (c) DMG.1's
`damage-stats` reply and `skarn::damage` line, **extended additively** with an `effects` object /
field `blur_damage_px` (frame damage owed to backdrop expansion; *L5: the `skarn::damage` line carries `backdrop_px` and `blur_px` instead*), by EFX.13 after reading DMG.1 as
merged; if its shape does not fit, (a) alone carries it and only two counters are added to the log line.
`SKARN_EFFECTS_TIMING=1` records GPU timestamps around `blur_chain` and reports `gpu_ms` in (b); off by
default, no work while idle (the numbers are logged with the next job).

---

## 10. Testing

Layers, lowest first; each acceptance in §11 names the lowest layer that proves it ([S1] §1.7).

### 10.1 Unit tests (CPU, no GPU, run by `cargo test --workspace`)

* **Configuration (EFX.1, EFX.9)**: every table parses, defaults, `Serialize` mirrors `Deserialize`
  (a full round trip through `config-get`'s JSON like `tests` in `src/config/mod.rs`); every bound
  rejects its neighbour (`size 0.5`, `129`, `opacity 0.09`, `1.01`, `passes 0`, `7`); every unknown or
  misplaced key errors with the right line and column (`opacty`, `opacity_inactive` in `[[layer_rule]]`,
  `client` in a panel table, `on` for `lock`); regex errors point at the value; the 256-rule and
  512-byte limits; `the_example_has_one_line_per_table_in_order` (`src/config/lint.rs:686`) and the
  `--check-config` lines and notes of §8.2.
* **Rule engine (EFX.1)**: pure functions over plain subject structs — file order, per-field
  last-writer-wins, `unset` (group and single names, re-set after unset), lists as OR, `exclude`,
  the empty match, `focused`/`urgent` state fields, every window match field including X11 fields on a
  Wayland subject (never matches), `matched` indexes, the `uses_*` bits and the subject hash (same hash
  for a retitle when no rule uses `title`), opacity variants (`fullscreen` beats `inactive`).
* **Plan and reach (EFX.2)**: `BlurPlan` for a table of (size, passes, scale) including the
  `saturates` and `too_small` cases and the three examples of §4.3; `R(P, o)` monotone; `levels`
  never exceeds `passes`.
* **State and plumbing (EFX.4, EFX.9)**: evaluation counts (a retitle with no title rule evaluates
  nothing), reload re-resolves and repaints, a focus change re-runs only `uses_focus` rule sets, IPC
  overrides survive a reload and are cleared by `reset`, panel kind derivation for every `PopupId` and
  spec constructor, resolution order `all < group < kind < panel_rule`.
* **Protocols (EFX.5)**: an in-process harness in the style of `src/capture/tests.rs` (a
  `wayland-client` peer against the real Smithay state; the staging client bindings are already a
  dev-dependency, the plasma client feature is added for the KDE cases): capabilities on bind and on
  reload, `background_effect_exists`, copy semantics of the region (destroy the `wl_region` at once),
  double buffering (nothing changes until commit; `null` at the next commit; `destroy`), the initial
  empty region, `surface_destroyed`, region conversion (add, subtract, overlap, 100 000 rectangles
  bounded, empty), KDE `null` = whole surface, ext wins over KDE, subsurface requests ignored,
  `can_view` per client role.
* **Element and tracking (EFX.7, EFX.8) with a fake GPU** — `BlurContext` is written over a small
  trait (`BlurGpu`: allocate images, paint `S`, run the chain) whose fake records calls and is
  deterministic; the trackers are the real Smithay ones on `SolidColorRenderElement` scenes. Cases:
  * beneath damage `D` yields backdrop damage `(D ⊕ R) ∩ shape` (exact rectangles, several `R`);
  * **cache hit**: two lists with the same beneath produce one job, then none (`jobs` counter);
  * the window's own damage (elements in front) produces no job and no backdrop damage;
  * **the cursor**: a pointer element in front of the backdrop moves 100 times: zero jobs, zero
    backdrop damage, damage = the pointer's rectangles only;
  * a move re-blurs and damages the whole shape; a resize allocates a new bucket only when it crosses
    one; a plan change re-blurs only the affected backdrop; a `look` change re-blurs nothing and damages
    the whole shape; `enabled = false` removes the backdrops and frees the images;
  * **stacked**: two backdrops, the lower's change re-blurs both in order (lower first); an upper
    backdrop's beneath list contains the lower backdrop element;
  * **xray**: two xray backdrops of one plan share one job; a window moving under them costs none;
  * the budget: nine dirty backdrops run six jobs and defer three, all nine converge next turn;
  * budgets and limits: 64-rectangle regions, 16 backdrops, the byte cap refuse cleanly;
  * an opaque covered backdrop is not built; the lock and fullscreen branches contain none;
  * the `BackdropElement` contract Smithay needs: `damage_since(None)` is the whole geometry, an old
    commit falls back to it, `opaque_regions` are empty below alpha 1 and exclude the rounded corners;
  * opacity (EFX.7): element alphas per variant, popups at 1.0, decorations at 1.0, `Raw` mode,
    `underlying_storage` is `None` exactly when alpha < 1 or a backdrop exists.

### 10.2 Analytic and reference tests of the blur (EFX.2, then GPU-checked by EFX.6)

A CPU model of the *exact* chain (`src/render/blur/reference.rs`: the same taps, the same clamping,
FP32) is practical and is the ground truth of the shaders; on top of it the properties that make the
blur *right*, not just equal to itself, are asserted (all on small images, 64x64, `P` from 1 to 6,
offsets 0.5 ..= 4):

1. **Energy conservation**: a constant image stays constant (max deviation < 1e-6 in FP32); the sum of
   the kernel taps is 1 per pass; the impulse response sums to 1 ± 1e-5 and is non-negative (no
   ringing, no overshoot on a step).
2. **Support ≤ reach**: perturbing one source pixel changes no output pixel farther than `reach`
   (the property the damage expansion of §5.3 stands on), checked for every (P, o) of the table and
   for corners and borders.
3. **A two-colour split against a known kernel**: a step from `a` to `b`: the output at the edge is
   `(a + b)/2` ± 1e-3, is monotone, symmetric (`f(x) + f(−x) = a + b`), reaches `a` and `b` outside the
   reach exactly, and lies within 0.03·|b − a| of the Gaussian step response
   `½(a+b) + ½(b−a)·erf(x / (σ√2))` where σ is the measured standard deviation of the reference's own
   impulse response (dual Kawase is close to, not equal to, a Gaussian: this bounds "how close").
4. **No halo at edges**: a constant scene with a region touching each border and each corner of the
   output stays constant everywhere in `B`, including the four corners and with `Rs` clipped by the
   output on two sides (this is the black-edge bug).
5. **HDR is linear**: a step from 0 to 1000 cd/m² through the working state gives, at the edge, the
   linear mean (500 cd/m²) which then encodes to `PQ(500)`, **not** the mean of `PQ(0)` and `PQ(1000)`
   (about 0.51 vs 0.36 in PQ code space: a 40 % difference the test asserts); SDR sRGB 0/255 split
   gives the linear mean (188 in sRGB) rather than 128; highlights above 1.0 survive (`5.0` stays `5.0`
   in a constant region) and `brightness` scales them.
6. **Look**: `look_reference` — neutral parameters (`brightness 1, contrast 1, vibrancy 0, noise 0`)
   are the identity; contrast pivots at mid-grey; vibrancy leaves greys grey and keeps luma; noise has
   mean 0 and the stated amplitude and is a pure function of the pixel position.
7. **Plan ↔ reference**: the measured support of the reference equals `plan.reach` within one pixel
   for the table of plans.

`--test-renderer` (EFX.6) then draws the same five images (impulse, split, gradient, seeded noise,
HDR values) through the GPU chain and compares with the reference within FP16 tolerance (relative
2e-3 for values ≥ 1e-3), the composite against `look_reference`, the working-state round trip
(`sRGB, gamma-2.2, PQ, HLG` sources on SDR and PQ outputs, 1e-4), and asserts no validation message.

### 10.3 Renderer, headless and pixel tests

* `cargo test --workspace -- --ignored` (the GPU tests) gains the renderer cases of §10.2 that do not
  need the binary's validation setup.
* **In-process scene tests** (EFX.8, EFX.10, EFX.11): a scene of solid elements through the real
  `BlurContext` and the headless sink's `OutputDamageTracker`, read back with `copy_framebuffer`, the
  backdrop's pixels compared with `reference.rs` ∘ the existing composite model (the panel previews' CPU
  model of blending, including PQ), at scales 1, 1.5, 2; damage invariants of the previews
  (`panel-stats`' full-redraw vs incremental equality: an incremental frame equals a from-scratch frame
  pixel for pixel, with a blurred window, after each of: a beneath change, the window's own change, a
  move, a look change).
* **Buffer age**: the same scene rendered with ages 1, 2, 3 and 0 gives identical pixels
  (`render_output` with the age the swapchain would report), which is what DMG.1 must not break.

### 10.4 `--ui-preview` scenes and goldens (EFX.15)

New scenes in `src/panel/preview.rs` (each at scales 1, 1.5, 2, SDR and PQ, with the CPU model, the
damage invariants and goldens): `effects-bar-xray` (the bar over a two-colour wallpaper split with
`blur_size` 30), `effects-popup-real` (a popup over a window over the wallpaper), `effects-stack` (two
blurred cards, one over the other), `effects-opacity` (a card at 0.5 over a gradient; PQ blending
modelled as in `docs/HDR.md`), `effects-edge` (a blurred card touching the output's corner), `effects-look`
(brightness/contrast/vibrancy/noise at their defaults over colour bars), `effects-rounded`. They use
rectangles and gradients only: no text, no icon, so **no font digest gate**; goldens live in
`tests/golden/effects/<scene>-<scale>x.png` with a `manifest.json` (fixture version, the GPU-independent
checks are the model's; the golden tolerance is a channel step over 2 on at most 0.2 % of pixels and no
step over 48, as [S2] L51) and are strict under `SKARN_PREVIEW_STRICT=1`. Run under real Vulkan
validation. A bless is its own commit with the PNGs looked at (`--bless`).

### 10.5 End-to-end scenarios (EFX.14: `e2e/tests/effects.rs`, `make e2e`)

Headless Skarn, private buses, SDR unless stated; pixels read back through the output capture the
probes already make (`e2e-probe capture-output`), which contains effects by L5. Probes (EFX.3):
`e2e-solid-window` gains `--alpha A` (an Argb8888 buffer with uniform premultiplied alpha),
`--bg-effect X,Y,W,H[;…]` / `--bg-effect-null` (an `ext_background_effect_surface_v1`), `--kde-blur
[X,Y,W,H]`, and the stdin commands `bg-effect …`, `kde-blur …`, `alpha A`; `e2e-probe layer` gains
`--namespace`, `--split RRGGBB RRGGBB` (a two-colour surface, left and right halves: the "wallpaper"),
`--alpha` and `--bg-effect`. Pixel expectations use the models of §10.1–10.3.

| Id | Scenario | Proves |
|----|----------|--------|
| EF-1 | `[[window_rule]] app_id = "solid.a" opacity = 0.5` over a `--split` background layer: the window's pixels are the 50 % blend in the framebuffer's encoding; a second window with another app id is untouched | matching, opacity, blending model |
| EF-2 | `opacity_inactive` and `opacity_fullscreen`: focus moves between two windows and one goes fullscreen (`fullscreen` beats inactive) | variants; repaint on focus change |
| EF-3 | Reload: change the rule (`reload-config`) → pixels change; then write a bad rule → `reload-config` returns `config-error` with the line, the previous rules stay applied | reload; error keeps the old config |
| EF-4 | `[[layer_rule]] namespace = "wall.*" opacity` on the layer probe; `layer = ["top"]` does not match a bottom one | layer matching by namespace and layer |
| EF-5 | An `ext-background-effect` client asks blur for the right half only over the `--split` layer: pixels left half unblurred, right half blurred (compared to the reference), edge column continuous; the same with `--bg-effect-null` (removes it at the next commit) | the protocol, regions, double buffering, the model |
| EF-6 | Precedence table on one window: client asks / no rule; rule `blur = false` (denied); `blur = true` (whole surface, ignoring the client's region); `blur = "client"` with `[blur] client_requests = false` (allowed); `[blur] enabled = false` (nothing, capability 0) | allow, deny, override |
| EF-7 | KDE blur (`--kde-blur`, null region = whole) equals EF-5's `blur = true` result; ext + KDE on one surface: ext wins | KDE protocol |
| EF-8 | `lock` while a blurred window is up: the capture of the locked output shows only the lock colour and no window pixel; `effects-state` lists no backdrop | L6 |
| EF-9 | **Idle**: a blurred, translucent window over a static layer, 3 s after the last commit `effects-state.counters.jobs` and the output's frame counter (DMG.1's `damage-stats`, else the headless sink's `rendered`) do not move | idle stays idle |
| EF-10 | **Damage**: the window repaints (`colour`): `jobs` unchanged; the layer under it repaints a rectangle: exactly one job with reason `beneath`, frame damage = the rectangle ⊕ reach ∩ window; `pointer-move` 200 times over the window: `jobs` unchanged | expansion, cache, cursor |
| EF-11 | Stacked: window B blurred over window A blurred over the split: B's pixels equal reference(reference(split)) composited as A's, within tolerance | ordering |
| EF-12 | Two xray windows: `jobs` = 1 per wallpaper change and none when a window moves under them | xray sharing |
| EF-13 | IPC: `set-window-opacity 0.6`, `set-window-blur off/toggle/reset`, the window object's `effects`, `window-changed` with `effects`, a rule index in `effects.rules` | IPC |
| EF-14 | `[general] panel = true`, `[panel.effects.bar] blur = true`, translucent `panel_background`: the bar's pixels over the split wallpaper equal the model; opening the launcher with `[panel.effects.launcher] blur = true` over a window blurs the window | panel |
| EF-15 | A screenshot of the output contains the blur; a screenshot of the window (`window` target) is the raw client pixels | L5 |
| EF-16 | X11 (private Xwayland, `e2e-x11-window`): `x11_class` rule applies opacity | XWayland matching (skips when Xwayland is absent, as the existing X scenarios do) |
| EF-17 | HDR: if the headless backend runs an FP16/PQ output (EFX.14 checks; otherwise `--test-renderer` and `--ui-preview` PQ cover it): a 0/1000-nit split under a blurred window has the linear-light mean at the edge | L3 in a session |

Scenarios use only private XDG directories, buses and `SKARN_PANEL_OFFLINE=1` ([S2] §0.5).

---

## 11. Work packages

### 11.0 Rules

Ids are `EFX.<n>`. "Depends on" forms a DAG. The parallel rule and (A) are §0.2.4's. **DMG.1** (damage
tracking in the renderer and backend, branch `pkg/DMG.1`, in progress) is an external dependency
written "DMG.1" in the tables: a package that edits a file DMG.1 is expected to edit starts only when
DMG.1 is merged into `panel`. Acceptance names the lowest layer that proves it.

### 11.1 The package table

Sizes: S ≈ 300 lines with tests, M ≈ 600–900, L ≈ 1200–1800.

| Id | Package | Files | Depends on | Lane | Acceptance |
|----|---------|-------|------------|------|------------|
| EFX.1 | **Configuration schema, patterns and the rule engine** (L): `[blur]`, `[[window_rule]]`, `[[layer_rule]]`, `[[panel_rule]]`, the shared effect fields, `regex` patterns, `Serialize`, ranges, `--check-config` lines and the notes that need no runtime state, example sections; the pure engine (`resolve_*`, `uses_*`, hash) | `src/effects/mod.rs` (creates), `src/effects/config.rs`, `src/effects/pattern.rs`, `src/effects/rules.rs`, `src/config/mod.rs`, `src/config/lint.rs`, `config.example.toml`, `src/main.rs`, `Cargo.toml`, `Cargo.lock` | — | `rules` | §10.1 configuration and engine rows; `skarn --check-config config.example.toml` passes and prints the new lines; the example test of `lint.rs` updated; `regex` added with `default-features = false` and only the features the tests need |
| EFX.2 | **Blur plan, look and the CPU reference** (M): `BlurPlan`, `BlurLook`, `working_state`, `reference.rs`, `look_reference` | `src/render/blur/mod.rs` (creates), `src/render/blur/plan.rs`, `src/render/blur/reference.rs`, `src/render/blur/look.rs`, `src/render/mod.rs` | — | `render` | §10.2 items 1–7 on the CPU; the three worked plans of §4.3 |
| EFX.3 | **Test probes** (S): the alpha, `bg-effect`, KDE blur and split-layer flags and commands of §10.5 | `e2e/src/bin/e2e-solid-window.rs`, `e2e/src/bin/e2e-probe.rs`, `e2e/src/wl.rs`, `e2e/Cargo.toml`, `Cargo.lock` | — | `probes` | pure helpers unit-tested; the probes build and every existing e2e scenario passes; the requests are checked against the compositor by EFX.14 |
| EFX.4 | **Effective effects: subjects, evaluation, storage, hooks** (M): the three subject builders from `Window`, `LayerSurface`, `SurfaceSpec`; `WindowEffects` in user data; evaluation at the events of §2.6 with the hash skip; `Effects` state and `generation`; reload; the IPC override API (functions, not yet actions) | `src/effects/subject.rs`, `src/effects/state.rs`, `src/effects/window.rs`, `src/effects/layer.rs`, `src/effects/mod.rs`, `src/window.rs`, `src/layer.rs`, `src/shell.rs`, `src/hooks.rs`, `src/state.rs`, `src/config/mod.rs`, `src/ipc/actions.rs` | EFX.1 | `rules` | §10.1 state rows in-process (the seat harness): map, retitle, focus, tag, reload, layer namespace, `generation`, evaluation counters; nothing draws yet |
| EFX.5 | **Client protocols** (M): `ext-background-effect-v1`, KDE blur, `ClientBlur`, the cached state, capabilities, limits | `src/effects/client.rs`, `src/effects/protocol/mod.rs`, `src/effects/protocol/ext.rs`, `src/effects/protocol/kde.rs`, `src/effects/mod.rs`, `src/state.rs`, `src/hooks.rs`, `Cargo.toml`, `Cargo.lock` | EFX.1 | `proto` | §10.1 protocol row; `wayland-protocols-plasma` added with `default-features = false, features = ["server"]` |
| EFX.6 | **Renderer blur core** (L): `BlurImages`, `blur_chain`, `draw_backdrop`, the three shaders and pipelines, the working-state `dst_scale` line, `--test-renderer` cases, validation-clean | `src/render/blur/image.rs`, `src/render/blur/pass.rs`, `src/render/blur/mod.rs`, `src/render/frame.rs`, `src/render/pipeline.rs`, `src/render/mod.rs`, `src/render/selftest.rs`, `src/color/math.rs`, `shaders/blur_down.frag`, `shaders/blur_up.frag`, `shaders/backdrop.frag`, `shaders/prebuilt/blur_down.frag.spv`, `shaders/prebuilt/blur_up.frag.spv`, `shaders/prebuilt/backdrop.frag.spv`, `build.rs` | EFX.2, DMG.1 | `render` | §10.2 GPU part in `--test-renderer` under validation; the round-trip test in `math.rs`; eight jobs in a turn with no CPU fence wait; the push-block decision reported |
| EFX.7 | **Opacity in the list builders** (M): alpha from `Resolved`, popups built separately at 1.0, `EffectsMode`, `underlying_storage` rule, the capture call sites | `src/backend/render_elements.rs`, `src/effects/view.rs`, `src/effects/mod.rs`, `src/capture/scene.rs` | EFX.4, DMG.1 | `rules` | §10.1 opacity row; an in-process render of a window under a rule reads back the blend model; S1/S2 render tests unchanged |
| EFX.8 | **Backdrops: element, tracking, cache, pool, insertion, the decision** (L): `BackdropElement`, `BlurContext` (`track`/`execute`, `BlurGpu` trait and the real GPU), the pool and budgets, `blur_spec` (rule + client + policy → shape), insertion in windows and layers, `xray_start`, the call in `render_frame`, generation on session resume | `src/effects/backdrop.rs`, `src/effects/track.rs`, `src/effects/context.rs`, `src/effects/blurred.rs`, `src/effects/mod.rs`, `src/backend/render_elements.rs`, `src/backend/surface.rs`, `src/capture/pipeline.rs` | EFX.4, EFX.5, EFX.6, EFX.7, DMG.1 | `rules` | §10.1 element/tracking row (fake GPU) and §10.3 in-process pixel and buffer-age tests on the headless sink; EF-4/EF-5-style smoke by hand |
| EFX.9 | **Panel kinds, `[panel.effects]` and panel opacity** (M): `PanelKind`, `SurfaceSpec::kind`/`corner_radii`, the kind from `PopupId`, `PanelConfig::effects`, resolution and cache in the host, opacity multiplied into `PaintCx`, the popup clamp lift, panel lints | `src/panel/host.rs`, `src/panel/host/scene.rs`, `src/panel/config.rs`, `src/panel/apply.rs`, `src/panel/component.rs`, `src/panel/theme.rs`, `src/config/lint.rs`, `config.example.toml` | EFX.1, EFX.4 | `panel` | §10.1 panel rows; host tests; the `[panel.effects]` keys in the example and in `--check-config` |
| EFX.10 | **Panel blur** (M): backdrop requests from `ShellScene::paint` before the shadow, xray for the bar, alpha with the transition | `src/panel/host/scene.rs`, `src/panel/host.rs`, `src/panel/host/tests.rs` | EFX.8, EFX.9 | `panel` | host tests with the fake GPU: order (backdrop above the shadow, below the frame), alpha follows the transition, hover damages no job, the bar shares an xray slot; no lock backdrop |
| EFX.11 | **Captures** (S): a `BlurContext` per capture pipeline, `track` before the probe, `execute` on paint, window scenes raw, thumbnails and mirrors | `src/capture/scene.rs`, `src/capture/pipeline.rs`, `src/capture/render.rs`, `src/capture/views.rs`, `src/capture/mod.rs` | EFX.8 | `render` | in-process capture harness: an output capture equals the display model, a window capture is raw, an idle capture costs no job, the context ends with the session |
| EFX.12 | **IPC** (M): the window and layer `effects`, the two actions, the event entry, class table, `skarn msg`, docs | `ipc/src/model.rs`, `ipc/src/action.rs`, `ipc/src/event.rs`, `src/ipc/model.rs`, `src/ipc/actions.rs`, `src/ipc/host.rs`, `docs/IPC.md` | EFX.4 | `ipc` | round trips of the actions in three forms, the class table, the window object JSON, `window-changed` with `effects`, the IPC.md name test |
| EFX.13 | **Observability** (S): `EffectsStats`, `effects-state` verb and client, `skarn::effects` log, `SKARN_EFFECTS_TIMING`, the `damage-stats` extension | `src/effects/stats.rs`, `src/effects/context.rs`, `src/render/blur/pass.rs`, `src/backend/testctl.rs`, `e2e/src/testctl.rs` | EFX.8 | `rules` | verb reply schema test; counters equal the fake GPU's calls; timing off costs nothing; DMG.1's reply extended additively |
| EFX.14 | **End-to-end scenarios** (M): EF-1 … EF-17 | `e2e/tests/effects.rs`, `e2e/README.md` | EFX.3, EFX.5, EFX.10, EFX.11, EFX.12, EFX.13 | `probes` | `SKARN_E2E_VALIDATION=1 make e2e` passes with every scenario, skips only for a missing Xwayland (EF-16) or an SDR-only headless backend (EF-17) |
| EFX.15 | **Previews and goldens** (M): the `effects-*` scenes, model, damage invariants, goldens | `src/panel/preview.rs`, `src/panel/preview/golden.rs`, `tests/golden/effects/manifest.json` | EFX.6, EFX.10 | `render` | `skarn --ui-preview` with `SKARN_PREVIEW_STRICT=1` passes at 1, 1.5, 2 in SDR and PQ under validation; goldens under 1 MiB |
| EFX.16 | **Documents and the TTY checklist** (S): §8.3 | `docs/EFFECTS.md`, `docs/EFX-TTY-CHECKLIST.md`, `docs/HDR.md`, `docs/ARCHITECTURE.md`, `docs/PANEL.md`, `docs/UI-KIT.md`, `README.md`, `config.example.toml`, `docs/design/effects/00-contract.md` | EFX.9, EFX.12, EFX.14, EFX.15 | `panel` | every key of every table documented; `check-plan.py` passes on the final contract; §12.1 holds |

Honest sizes: the risk is concentrated in **EFX.6** (Vulkan: layouts and barriers across many small
passes, a push block that may not fit) and **EFX.8** (the tracker/cache/lifecycle logic and the two
phases); EFX.1 is long but plain. Everything else is medium or small plumbing.

### 11.2 Lanes

One agent per lane, one package at a time, in its own worktree with
`CARGO_TARGET_DIR=/mnt/HDD/Projects/Skarn/target/lanes/<lane>` (DMG.1's lane is `s2-dmg`: do not use it).

| Lane | Packages |
|------|----------|
| `rules` | EFX.1 → EFX.4 → EFX.7 → EFX.8 → EFX.13 |
| `render` | EFX.2 → EFX.6 → EFX.11 → EFX.15 |
| `probes` | EFX.3 → EFX.14 |
| `proto` | EFX.5 |
| `ipc` | EFX.12 |
| `panel` | EFX.9 → EFX.10 → EFX.16 |

### 11.3 Hot files

Packages that restructure a file are listed in merge order; append-only packages rebase onto them.

| File | Serialize (merge order) | Append-only (A) |
|------|-------------------------|-----------------|
| `src/effects/mod.rs` | EFX.1 (creates) | EFX.4, EFX.5, EFX.7, EFX.8 |
| `src/effects/context.rs` | EFX.8, EFX.13 | — |
| `src/render/blur/mod.rs` | EFX.2 (creates) | EFX.6 |
| `src/render/blur/pass.rs` | EFX.6, EFX.13 | — |
| `src/render/mod.rs` | EFX.6 | EFX.2 |
| `src/config/mod.rs` | EFX.1 | EFX.4 |
| `src/config/lint.rs` | — | EFX.1, EFX.9 |
| `src/state.rs` | — | EFX.4, EFX.5 |
| `src/hooks.rs` | — | EFX.4, EFX.5 |
| `src/ipc/actions.rs` | — | EFX.4, EFX.12 |
| `src/backend/render_elements.rs` | EFX.7, EFX.8 | — |
| `src/capture/scene.rs` | EFX.11 | EFX.7 |
| `src/capture/pipeline.rs` | EFX.11 | EFX.8 |
| `src/panel/host.rs` | EFX.9 | EFX.10 |
| `src/panel/host/scene.rs` | EFX.9, EFX.10 | — |
| `config.example.toml` | — | EFX.1, EFX.9, EFX.16 |
| `Cargo.toml` | — | EFX.1, EFX.5 |
| `Cargo.lock` | — | EFX.1, EFX.3, EFX.5 |

### 11.4 Waves

The packages of one wave have all their dependencies merged in earlier waves and no two of them
restructure the same file; inside a wave a restructuring package merges before the append-only ones on
the same file. A package may start before its wave when its dependencies are merged and no running
package shares a restructured file with it; the waves are the plan, the parallel rule is the law.

| Wave | Packages | Count |
|------|----------|------:|
| 1 | EFX.1, EFX.2, EFX.3 | 3 |
| 2 | EFX.4, EFX.5, EFX.6 | 3 |
| 3 | EFX.7, EFX.12 | 2 |
| 4 | EFX.8, EFX.9 | 2 |
| 5 | EFX.10, EFX.11, EFX.13 | 3 |
| 6 | EFX.14, EFX.15 | 2 |
| 7 | EFX.16 | 1 |
| | **Total** | **16** |

Critical path: EFX.2 → EFX.6 → EFX.8 → EFX.10 → EFX.14 → EFX.16 (seven packages deep; EFX.1 → EFX.4 →
EFX.7 → EFX.8 is as long). The first visible result (opacity rules, no blur) lands with EFX.7 in wave
3; the first blur in wave 4. **Checked mechanically**: `docs/design/effects/check-plan.py` (a copy of
`docs/design/panel/check-plan.py` for the `EFX` ids) reads §11.1's Id/Depends/Lane/Files columns, §11.2,
§11.3 and this table and checks: every dependency exists and there is no cycle; every package is in one
wave after all its dependencies; no two packages of a wave restructure one file; each file's
restructuring packages are in wave order; every package is in one lane and lanes run in increasing
waves; every package §11.3 names for a file lists it; a file two packages list is in §11.3 with both;
every editor of a created file depends on its creator; the counts add up. Run it after any amendment
to §11 (`python3 docs/design/effects/check-plan.py`).

### 11.5 Sequencing behind DMG.1

DMG.1 changes damage tracking in the renderer and backend; EFX must not be built on a moving floor. The
files below are the ones a damage-tracking change is expected to touch (the list is from the
architecture, not from DMG.1's branch, which this design did not read; DMG.1's author confirms or
amends it at merge):

| File | EFX packages that edit it | Rule |
|------|--------------------------|------|
| `src/backend/surface.rs` (`render_frame`, `SurfaceData`), `src/backend/sink.rs`, `src/backend/mod.rs` (`main_loop`) | EFX.8 (`surface.rs`: one call site and one field) | EFX.8 starts after DMG.1 is merged; it adds `track`/`execute` before `sink.render_frame` and does not touch the sink |
| `src/render/frame.rs`, `src/render/mod.rs`, `src/render/pipeline.rs` | EFX.6 | EFX.6 starts after DMG.1; it only *adds* draw entry points and pipelines, and reads the per-rect scissor convention from DMG.1's merged `frame.rs` |
| `src/backend/render_elements.rs` | EFX.7, EFX.8 | after DMG.1 |
| `src/capture/pipeline.rs`, `src/capture/scene.rs` | EFX.7 (one argument), EFX.8, EFX.11 | after DMG.1 |
| `src/backend/testctl.rs`, `e2e/src/testctl.rs` (`damage-stats`) | EFX.13 | after DMG.1; EFX.13 reads the merged verb and extends it additively |
| `src/panel/host/scene.rs` (panel damage accounting, [S2] A30) | EFX.9, EFX.10 | if DMG.1 touched it, EFX.9 rebases; otherwise independent |

Packages that touch none of these — **EFX.1, EFX.2, EFX.3, EFX.4, EFX.5, EFX.12** — run before or beside
DMG.1 (waves 1–3 minus EFX.7); EFX.9 needs only EFX.4 and may run early too but is placed with EFX.8 to
avoid a second panel rebase. If DMG.1 is late, the lead runs waves 1, EFX.4/EFX.5, EFX.9 and EFX.12 and holds
EFX.6/7/8. The design's compatibility promises to DMG.1 are §5.8.

---

## 12. Exit criteria and the TTY checklist

### 12.1 Automated

EFX is done when, on `panel` (then `main`), all of the following hold. The boxes and notes are
EFX.16's check on the machine of the lane (RTX 5090, headless, validation layer on):

1. [x] All 16 packages are merged, each with its acceptance, every merge gated on `cargo check` (§0.2).
   *(15 were on `panel` when EFX.16 started; EFX.16 is the sixteenth.)*
2. [x] `cargo test --workspace` and `cargo clippy --workspace --all-targets --all-features` are clean;
   `cargo test --workspace -- --ignored` (the GPU tests) passes on this machine. *(`cargo test
   --workspace`: 78 test binaries and doc tests, no failure; clippy on `skarn` with all targets and features: no
   warning; the 31 Vulkan tests of `--ignored` pass once the stale PNG count of `ui::preview::
   the_preview_passes_on_the_gpu` is fixed: the run also writes the panel's and the effects' scenes.
   The system-icon probe, the text timing, the X-server test and the 100-window benchmark, ignored
   for other reasons, were not run.)*
3. [x] Under the validation layer: `skarn --test-renderer` (with EFX.6's cases) and `skarn --ui-preview
   <dir>` with `SKARN_PREVIEW_STRICT=1` pass — every S2 scene and every `effects-*` scene at 1, 1.5, 2
   in SDR and PQ — with no `VUID-` and no hazard line. *(261 checks and the blur chain's timing, 0.044
   to 0.176 ms for 1 to 6 levels at 3840x2160; the preview: 2205 checks, 63 panel and 21 effects
   goldens compared, the effects ones 278 KiB of 1 MiB; both logs say "enabling
   VK_LAYER_KHRONOS_validation" and contain no `VUID-` and no hazard.)*
4. [x] `skarn --check-config config.example.toml` passes and prints every EFX table; a file with each
   error class of §8.2 fails with the right line. *(Checked by hand: unknown key, wrong type, out of
   range, bad regex, a pattern over 512 bytes, 257 rules, an unknown `unset` name, layer and panel
   kind, `client` in a panel table, blur on for `lock` in a table and in a rule, `opacity_inactive`
   in a layer rule and a panel table: each exits 1 with its line and column.)*
5. [ ] `SKARN_E2E_VALIDATION=1 make e2e` passes: every S1 and S2 scenario and EF-1 … EF-17 (skips only
   where §11.1 says). *(EFX.16 ran every file of `e2e/tests` under validation, with the Quickshell
   config pointed at an empty directory because `make e2e` exports the user's
   `~/.config/quickshell/skarn`, which the lane may not read: all pass, EF-1 … EF-17 with no skip,
   except the 28 scenarios that need the port (`port.rs`, `pr1`, `pr3`, `ws4`, `ws5`). The lead's
   `make e2e` closes this box.)*
6. [x] The idle budget holds ([S2] PN-43 and EF-9): no frame, no job and no timer wake-up over 5 s of an
   idle desktop with blurred windows and a blurred bar. *(`pn_43` and `ef9` pass.)*
7. [x] **Buffer age and scissors**: §10.3's age test passes on DMG.1's merged renderer. *(`effects::
   blur_tests::incremental_frames_equal_frames_from_scratch_at_every_buffer_age_at_scale_1` and its
   scale-1.5 twin.)*
8. [x] The documents of §8.3 exist and agree with the code; `docs/IPC.md`'s name test passes. *(`effects::
   config::tests::the_guide_lists_every_key_and_no_other`, `the_example_names_every_key_and_every_
   table` and `the_recipes_parse` keep `docs/EFFECTS.md`, `docs/EFX-TTY-CHECKLIST.md` and
   `config.example.toml` in step with the config types; `cargo test -p skarn-ipc --test docs` passes.)*
9. [x] `python3 docs/design/effects/check-plan.py` passes on the final contract.

### 12.2 The TTY checklist (the user, on the real machine)

Run from a TTY on the real machine: DP-1 3840x2160 at scale 1.5, `hdr = "on"` (PQ, `sdr_white` 203),
`vrr = "auto"`, with a config containing the blocks each row names. `RUST_LOG=skarn::effects=debug`
and `skarn::damage=debug` help where noted. Everything here is what the headless harness cannot show.
EFX.16 copies this table into `docs/EFX-TTY-CHECKLIST.md`.

| # | Check | How | Expected |
|---|-------|-----|----------|
| E1 | Opacity rule | `[[window_rule]] app_id = "kitty"` `opacity = 0.9`, `opacity_inactive = 0.75`; two kittys over a bright window and the wallpaper; click between them | the focused one is 0.9, the other 0.75; the client's own background transparency multiplies; titlebar and border unchanged; a menu opened from kitty (right-click) is opaque |
| E2 | Blur rule, HDR | `blur = true`, `blur_size = 18` on kitty over a bright window edge and over a dark wallpaper | smooth blur, no black or bright halo at the window's edges or the screen's, colours plausible in PQ; toggling `hdr = "off"` and back looks the same in brightness (SDR white 203); an HDR video corner under it does not flash black |
| E3 | Look | vary `blur_brightness`, `blur_contrast`, `blur_vibrancy`, `blur_noise` (reload) | each visibly does what it says; noise does not shimmer while the window or the content behind moves |
| E4 | Idle | a blurred kitty on a static desktop; `top -p $(pgrep -x skarn)` and the `skarn::damage` log for a minute | Skarn near 0 % CPU, no frames logged, no blur job |
| E5 | Typing | type in the blurred kitty; watch the damage log | frame damage is the typed text's rectangles; no blur job |
| E6 | Video behind | mpv windowed behind a large blurred window (and half behind the blurred bar) | the blur follows the video smoothly at its frame rate; the log shows one job per video frame and damage = the video's rectangle plus about twice the reach; GPU stays low (about 0.1 ms per job at 4K) |
| E7 | The pointer | move the pointer over the blurred window and the blurred bar, hover buttons | no blur job (`jobs` does not move); hover repaints only the button |
| E8 | Dragging | drag the blurred window across a bright and a dark window and the screen edge; resize it | smooth (VRR at your refresh); no stutter; no artefact at the edges |
| E9 | Stacked and xray | two blurred windows overlapping; then `blur_xray = true` on both and drag a bright window under them | stacked: the upper shows the blurred lower; xray: they show only the blurred wallpaper and do not react to the bright window |
| E10 | Layer rules | `[[layer_rule]] namespace = "rofi" blur = true opacity = 0.95` and rofi via `Super+Space`; a Quickshell bar if you run one (`namespace = "quickshell.*"`, `blur = "client"`) | rofi is a blurred, slightly translucent card; a bar that requests blur (if your Quickshell build asks for it) is blurred exactly where it asks, nothing where it does not |
| E11 | Client requests | any client that speaks `ext-background-effect-v1` or KDE blur; then `blur = false` for its app id; then `[blur] client_requests = false` | blurred in its requested region; denied by the rule; nothing once the switch is off; `blur = true` overrides its region with the whole window |
| E12 | The panel | `panel = true`; `[panel.effects.bar] blur = true, blur_size = 30`, `panel_background = "#202326b8"`; `[panel.effects.popups] blur = true`; open the launcher, calendar, control centre, a tray menu, a toast (`notify-send`) | the bar blurs the wallpaper and does not react to windows moving; popups blur what is under them; each kind is addressable separately (turn one off); shadows show only outside the cards; animations stay smooth |
| E13 | Lock | with blur on everything, `Super+L`; then a screencast of DP-1 running; unlock | the lock screen is what it was: no window, no blur of the session, the recording shows only the lock colour; unlocking brings the blurred windows back correctly (no stale blur) |
| E14 | Reload | edit `[blur] size`, a rule's `opacity`, add a rule, break a rule (typo), then fix it | applied at once; only blurred windows repaint (watch the damage log); the typo is refused with its line by the reload and by `--check-config` and the old rules stay |
| E15 | IPC | `skarn msg set-window-opacity 0.6`, `set-window-blur toggle`, `skarn msg windows` (its `effects`), a bind on `Super+Shift+O` | applies to the focused window, survives a reload, `reset` returns to the rules; the list shows the effective values and matching rule numbers |
| E16 | Captures | `Super+Print`-style output screenshot and a window screenshot (as you use the tool) | the output screenshot has the blur as on screen; the window screenshot is the client's raw pixels |
| E17 | Fullscreen and VRR | a game or mpv fullscreen with `vrr = "auto"`; a blurred window elsewhere | no blur work while fullscreen (log), zero-copy scanout as before, VRR unchanged |
| E18 | Multi-monitor (if available) | a blurred window spanning or moved between monitors | each output blurs its own picture; nothing tears or stalls |

---

## 13. Risks and questions

### 13.1 Risks

| # | Risk | Mitigation |
|---|------|------------|
| R1 | DMG.1 changes the renderer/backend under EFX.6/7/8 | §11.5 sequencing; EFX code never reads framebuffer contents or assumes redraw extent (§5.8); the age test (§10.3) fails loudly |
| R2 | The composite needs more push-constant room than the 240-byte block leaves | EFX.6 reads the block differently as `shadow.frag` does; fallback a 16-byte second push range (256-byte limit) |
| R3 | Vulkan barriers across many passes on NVIDIA | one recorder, `synchronization2`, validation run in EFX.6's acceptance, the existing offscreen conventions (`SHADER_READ_ONLY_OPTIMAL` at rest) |
| R4 | GPU memory with many blurred surfaces | size buckets, 5 s idle free, 768 MiB cap and a per-output limit; `effects-state` shows bytes |
| R5 | CSD windows with rounded corners blurred as rectangles (square blur corners peeking out) | `blur_radius` rule field; a client region that follows its shape; documented |
| R6 | Fractional-scale rounding leaves a one-pixel seam between the backdrop and its surface | the backdrop's shape is the surface element's own rounded geometry, drawn beneath it; the pixel model at 1.5 in §10.3 checks the edge row |
| R7 | Blur of popups (xdg_popup menus) adds list plumbing | stretch inside EFX.8: if it does not fit, it is a follow-up; nothing else depends on it |
| R8 | The `regex` dependency (`default-features = false`) | audited with the planned default-features sweep; the smallest feature set is EFX.1's decision, `regex-lite` would be a later swap behind `Pattern` |
| R9 | Default look (Hyprland's brightness 0.8172 etc.) darkens blurred HDR backdrops | Q1; the defaults are one struct, and rules and `[blur]` override |
| R10 | `damage_output` per backdrop per list with many elements | it works on the tail overlapping the region only; budget 50 µs; if a profile disagrees, backdrops with the same beneath list share a probe |
| R11 | Effects and the surface `Id` stability for panel surfaces | the panel key is the host's `ShellId` plus the output; tested with a popup closed and reopened |

### 13.2 Questions for the user (real decisions)

* **Q1 — the default look.** Should `[blur]` default to Hyprland's tuned look (brightness 0.8172, contrast
  0.8916, vibrancy 0.1696, noise 0.0117: frosted, darker glass), which this contract proposes because
  you asked for "like Hyprland", or to a neutral pure blur (1.0, 1.0, 0, 0)? On your PQ output the
  darker default lowers the blurred backdrop by about 18 %.
* **Q2 — opacity blending in HDR.** Opacity keeps blending in PQ like everything else (a 0.85 dark
  window over a bright desktop looks a few codes darker than in SDR). Accept that until linear-light
  compositing of the whole scene exists (a separate, larger milestone), or make it a reason to do that
  milestone next?
* **Q3 — popups of translucent windows.** Proposed: a window's `xdg_popup`s (menus, tooltips) stay fully
  opaque. Alternative: they inherit the window's opacity. Which do you want as the default?
* **Q4 — window screenshots.** Proposed: a screenshot or capture of a *window* is the client's raw pixels
  (no rule opacity, no blur), while a screenshot of a *screen* is what you see. Should window screenshots
  also show the rule's opacity over transparency?
* **Q5 — `xray` default.** Proposed false for windows and layer surfaces (true blur of what is
  behind), true for the bar only. Do you want windows to default to xray (cheaper, but blurs only the
  wallpaper)?
* **Q6 — KDE blur.** Included (about 250 lines, one dependency line, a LGPL XML that stays in the crate):
  keep, or leave KDE for later and ship only `ext-background-effect-v1`?

---

## 14. Implementation log

Amendments made while building are appended here, one entry each, in the form of [S1]/[S2]'s logs (the
lead writes them from package reports; a later package follows this section over the text above).

* **L1 (the user's answers to §13.2, 2026-09-30; DMG.1 merged into `panel` as eb4d79d).**
  Q1: the Hyprland look is the default (brightness 0.8172, contrast 0.8916, vibrancy 0.1696, noise 0.0117).
  Q2: opacity blends in PQ like everything else until linear-light compositing exists (accepted).
  Q3: not asked; the proposal stands: the `xdg_popup`s of a translucent window stay opaque.
  Q4: not asked; the proposal stands: a window capture is the client's raw pixels, an output capture is
  what is on screen. Q5: `xray` defaults to true for the bar only. Q6: KDE `org_kde_kwin_blur` is
  included (EFX.5). Rule syntax, per-rule strength, client-requested blur and the targets (panel and its
  popups, windows, layer surfaces; no titlebars or borders) are the user's earlier answers (§0.1).
  DMG.1 landed: `src/backend/padding.rs` (stable element positions), `src/backend/damage.rs` (counters,
  the `damage-stats` verb, `skarn::damage` log), `stable_order` in `render_elements.rs`; EFX.6/7/8/11/13
  build on it (read those files first). The lanes are named `efx-<lane>` (target/lanes/efx-rules, ...).
* **L2 (wave 1: EFX.1, EFX.2, EFX.3 merged).**
  **EFX.2 (blur plan, look, CPU reference; src/render/blur/).** §4.3's `R(P,o) = (o+0.5)(3·2^P−5)+1` is the
  kernel radius, not the support; the measured support is larger (up to half a coarsest block). The plan
  therefore computes the exact support (`plan::support_for`; `BlurPlan::reach`): the three worked plans
  reach **20, 39 and 73** (the contract said 18, 36, 72). **Damage expansion and `input_region` use
  `plan.reach`, never R.** `BlurPlan::new(size_logical, passes_max, scale) -> {levels, offset, reach,
  target}`, `passes()`, `level_size`, `allocation_size`, `input_region(region, output)`. Tap geometry (the
  shaders must match `reference.rs`): down into level i: centre c=(2x+1,2y+1) in input texels, result
  (4·T(c)+Σ T(c+(±o,±o)))/8; up into level i−1: c=((x+0.5)/2,(y+0.5)/2) in level-i texels, result
  (Σ T(c±(o,0)) + Σ T(c±(0,o)) + 2·Σ T(c+(±o/2,±o/2)))/12; composite samples B bilinearly at
  ((X+0.5)/2,(Y+0.5)/2); all taps bilinear, clamp-to-edge. The §10.2 Gaussian bound is 0.03 for o ≥ 1 (one
  level at o ≤ 2: 0.029; two levels up: 0.021) but 0.07 at o = 0.5 and for one level at o ≥ 3. §10.2
  item 5's "0.51 vs 0.36" is wrong (PQ(500) ≈ 0.679, mean of the PQ codes ≈ 0.376; the test asserts the
  relation) and the sRGB "188" holds only with `SdrTransfer::Srgb` (186 with the default `Gamma22`).
  **§4.4's `dst_scale` fix is incomplete:** `OutputColorState::is_passthrough` treats an sRGB/gamma-2.2
  source on an `ExtLinear` working state as a passthrough, so `conversion` is the identity and the scene
  would enter S still encoded: **EFX.6 must make `is_passthrough` (or `conversion`) false when the output
  description is `ExtLinear`** (`to_working` decodes those two curves by hand on the CPU and overrides
  `dst_scale`). Look: luma is Rec. 709 on the encoded signal, noise is one value on all channels,
  noise/vibrancy clamp to [0,1] before `^2.2`; `noise_hash(x,y)` is lowbias32 (`mix(x ^ mix(y ^
  0x68bc21eb))`, top 24 bits / 2^24), which the GLSL must reproduce with `uint` arithmetic. The look
  function is `render::blur::look::look_reference` (re-exported at `render::blur`; the contract said
  `backdrop::look_reference`). `working_state`, `to_working`, `from_working`, `WORKING_FORMAT =
  Abgr16161616f` in `render::blur`. The module carries `#![allow(dead_code)]` until EFX.6/EFX.8 use it.
  **EFX.1 (config, patterns, engine; src/effects/{mod,config,pattern,rules}.rs, config/lint).** Nothing
  draws yet. `regex` 1 with `std`, `unicode-case`, `unicode-perl` only. A bad pattern's error reads
  `invalid pattern "(": unclosed group` (line/column of the value; a list element points at the whole
  array). `--check-config` prints effects in a fixed order (opacity, blur); `blur = "on"`/`true` both
  serialise `true`, `"off"`/`false` serialise `false`, only `"client"` stays a word. An `exclude = {}`
  that names nothing excludes nothing. The lock screen takes no blur from any source: `resolve_panel`
  clears every blur field for kind `lock`; a `[[panel_rule]]` naming `lock` with `blur = on` and
  `[panel.effects.lock]` blur are parse errors. `PanelConfig` has no `effects` field yet: **EFX.9** adds
  `pub effects: PanelEffects`, passes it to `Rules::from_config` and to `lint::report`/`effect_notes`
  (today they use `PanelEffects::default()`). The size/passes notes assume the highest `[outputs]` scale
  and mirror EFX.2's offset clamp locally: switch them to `BlurPlan`. `config-get` prints the new `f32`
  fields short (`0.92`). Public API for EFX.4 and later (all `crate::effects`): config types `BlurConfig`,
  `BlurSetting{On,Off,Client}`, `PanelKind`/`PanelGroup`/`PanelSel`/`PanelKindSet`, `LayerSet`,
  `WindowRule`/`LayerRule`/`PanelRule` (`.effects()`, `.matcher()`, `.describe_match()`, `.line`);
  subjects `WindowSubject` (Default has `floating: true`), `X11Subject`, `LayerSubject`, `PanelSubject`
  (missing facts are `None` and match no pattern); `Rules::new`/`Rules::from_config(&Config,
  &PanelEffects)`; `resolve_window/layer/panel(&Rules, &Subject) -> Resolution{effects, matched}`;
  `Resolution::resolved() -> Resolved{opacity, opacity_inactive, opacity_fullscreen, blur: BlurMode,
  look: BlurOverrides}` with `opacity_for(focused, fullscreen)` (fullscreen > inactive > opacity > 1.0)
  and `BlurOverrides::over(&BlurConfig) -> BlurParams`; evaluation skipping: `Rules::window_uses()`
  (`uses_title/focus/urgent/workspace/tag/state/parent`) and `window_hash/layer_hash/panel_hash`
  (deterministic within a process only; store an `Option` and evaluate the first time);
  `EffectSet::overlay` for the IPC override layer; `Rules::describe()`. `src/effects/mod.rs` carries
  `#![allow(dead_code)]`/`#[allow(unused_imports)]`: **EFX.4 removes them.**
  **EFX.3 (probes; e2e/src/wl.rs `EffectClient`).** `e2e-solid-window`: `--alpha A` (Argb8888, byte
  `round(A*255)`, colour premultiplied `round(c*a/255)`: 0.5 is 128/255, so models use byte/255),
  `--bg-effect X,Y,W,H[;…]`, `--bg-effect-null`, `--kde-blur [REGIONS]` (none = null region = whole
  surface); stdin `alpha A`, `bg-effect REGIONS|null|destroy`, `kde-blur [REGIONS|off]`; `e2e-probe layer`:
  `--split RRGGBB RRGGBB` (left half `x < width/2` first colour), `--alpha A`, `--bg-effect REGIONS`
  (no stdin, no `--kde-blur`). Output, one JSON object per line: `{"event":"bg-effect","status":
  "set"|"removed"|"destroyed"|"unsupported","regions":[[x,y,w,h]…]}`, `{"event":"kde-blur","status":
  "set"|"unset"|"unsupported","regions":null|[…]}`, `{"event":"bg-effect-capabilities","flags":N,
  "blur":bool}`, `{"event":"alpha","alpha":A,"byte":N}`; a missing global prints `unsupported` and the
  probe carries on. Requests go before the first commit. `wayland-protocols-plasma = "0.3.12"`
  (`default-features = false`, `client`) in e2e; `ext-background-effect-v1` needed no new feature
  (`staging` was already on). Two scenarios (`pn_20`, `qs9`) failed once under load and passed alone.
* **L3 (waves 2 and 3: EFX.4, EFX.5, EFX.6, EFX.7, EFX.12 merged).**
  **EFX.4 (src/effects/{state,subject,window,layer}.rs).** `Skarn::effects` (`Effects`: compiled `Rules`,
  `BlurConfig`, `generation` starting at 1 and bumped on **every** config apply, `EvalCounts {window, layer,
  panel, skipped}`); `WindowEffects` in `window.user_data()`, `LayerEffects` in `LayerSurface::user_data()`;
  reads: `crate::effects::window::resolved(&Window) -> Resolved` (includes the IPC override; `Resolved::NONE`
  before the first evaluation), `layer::resolved(&LayerSurface)`, `WindowEffects::of(&w).{resolved, effects,
  matched, override_, evaluated}`, `LayerEffects::of(&l).resolution()`; panel: `Effects::resolve_panel(&
  PanelSubject) -> Resolution` and `subject::panel_subject(&SurfaceSpec)`: **EFX.9 must make
  `panel_kind_of` return `spec.kind`** (today a stopgap from the band: Bar, Toast, Secure→Lock, Popup→
  Tooltip or `Popup`, Wallpaper→None), **pass the real `PanelConfig::effects` to `Effects::compile`**, and
  cache the `generation` it resolved under. Triggers: window first change (map), `on_window_changed` when a
  rule reads what changed, `on_focus_changed`, `tag-window`, config apply (`Skarn::effects_apply_config`,
  called from `backend/apply.rs::apply_config`); layers: `new_layer_surface`, every layer commit, config
  apply. The override API on `Skarn`: `set_window_opacity(&Window, Option<f32>) -> Result<bool, String>`
  (0.1..=1.0), `set_window_blur(&Window, BlurRequest{On,Off,Client,Toggle,Reset}) -> bool`. X11: `x11_type`
  holds at most one word (Smithay's `window_type()`), underscore spellings; pid/comm arrive late.
  **EFX.5 (src/effects/{client,protocol}).** Both globals hand-written (`BackgroundEffectHandler`,
  `delegate_background_effect!`); `crate::effects::client::client_blur(&WlSurface) -> Option<ClientBlur>`
  (committed request, no policy or role filtering), `ClientBlur::rects_in(size)`, `MAX_RECTS = 64`
  (a larger region becomes its bounding box; conversion bound 100 000 rects), `client_requests_allowed(&
  BlurConfig)`; ext wins over KDE but an empty ext region is "no request" (so KDE's can show through);
  `release` clears the request only if that object is the current one; `can_view` by role (Regular and
  Sandboxed see both; Portal, PortalDialog, Typist and XWayland none); the `blur` capability flag is
  `enabled && client_requests` (not gated on FP16 support); `on_client_blur_changed(surface)` is where
  **EFX.8** adds backdrop invalidation (today it only repaints); EFX.8 uses only roots of toplevels, layers
  and popups (subsurface requests are stored and ignored); a rule `blur = false` denies, `true` ignores the
  client region (whole geometry), `"client"` allows a request even when `client_requests` is off; KDE
  requests follow `[blur] enabled` and (suggested) `client_requests`. The two items in `client.rs` EFX.8 uses
  (`from_region`, `rects_in`, `client_blur`) carry a temporary `#[allow(dead_code)]` (lead's merge edit).
  **EFX.6 (src/render/blur/{image,pass}.rs, shaders/blur_*.frag, backdrop.frag).** `renderer.
  blur_images(size, levels) -> BlurImages` (allocation rounded up to a multiple of 2^levels; every level
  `Abgr16161616f`, resting in `SHADER_READ_ONLY_OPTIMAL`), `renderer.blur_chain(&images, &plan, valid)`
  (one command buffer, one submit, no CPU wait; needs `plan.levels <= images.levels()`; errors if `S`
  was never drawn), `frame.set_source_color(working_state(&output).description)`, `set_corner_clip`,
  `frame.draw_backdrop(images.backdrop(), src, dst, damage, &look, alpha) -> Result` (`src` in B texels;
  pixel (X,Y) of the region maps to ((X+0.5)/2,(Y+0.5)/2); `damage` relative to `dst`; grain hash uses the
  frame position `v_pos`); drawing S: `bind(images.scene_mut())`, `set_output_color(working_state(out))`,
  paint the beneath list, finish, restore the display colour state; an opaque draw over S must pass
  `opaque_regions`; dropping `BlurImages` retires through the deferred queue. The 240-byte push block is
  enough (composite: `color` = (brightness, contrast, vibrancy, vibrancy_darkness), `uv_off.w` = grain;
  blur passes: `color.x` = offset, `color.zw` = the source level's valid size, identity `mvp`). **Taps are
  fetched and weighted by hand** (`texelFetch` ×4 per tap; ~1.7× the chain time of hardware bilinear,
  vendor-independent). GPU vs the CPU reference: 1.7e-3 against the FP16-stored reference, 5.4e-3 against
  FP32 (the 2e-3 FP32 bound is unreachable: the ROP truncates FP16 stores; the test measures the device once).
  3840×2160 chains: 0.038 (1 level) … 0.103 ms (6); a full-screen composite 0.05 ms (with validation on).
  `is_passthrough` (src/color/mod.rs) is now false for an `ExtLinear` output and an extended-linear output
  no longer rolls off (math.rs). **`MAX_JOBS_PER_TURN = 6`** (a job is S paint + chain = 2 ring slots; eight
  jobs + a display frame need 17 of 16). `mod blur` is `pub`; `RenderStats` gained `backdrop` and `blur`
  (counted in `total()`; `Scissored::from_render` in `backend/damage.rs` does not list them: EFX.13).
  `renderer.blocked_waits` counts waits on a full ring. **EFX.7 (src/effects/view.rs, render_elements.rs).**
  `EffectsMode{Display, Raw}`, `window_alpha(window, mode)`, `window_alpha_with(window, mode, fullscreen)`,
  `layer_alpha(layer, mode)`; `framed_window_elements(.., mode)`; popups built at 1.0 (`window_surface_
  elements`); fullscreen windows use `opacity_fullscreen`; `ColorManaged::underlying_storage` is `None` when
  `inner.alpha() < 1` (no scanout of a translucent element); window captures are `Raw`, output captures show
  it. Focus is the window's **pending Activated state** (the list builders have no `Skarn`), so the opacity
  can lag the titlebar by a frame, and `effects_focus_changed` does not repaint by itself (the client's
  commit does); the window/layer `resolved` allows in src/effects are now stale. **Where EFX.8 inserts a
  backdrop:** `output_elements_except` is the single assembly point (front to back: custom/pointer, popup
  band, overlay layer, toast band, top layer, `Slot::Front`, bar band `Slot::Bar`, one group per window
  `Slot::Window`, layers below `layer::BELOW`, wallpaper band); a window's backdrop goes at the end of its
  surface elements, before the decoration elements (after the `.map` that builds `elements`, before `if let
  Some((rect, layout)) = frame`); for a layer surface, inside `layer_elements`' `for surface in ...` loop
  right before `elements.extend(surface_elements...)`. An element's `alpha()` is the truthful translucency
  test. **EFX.12 (IPC).** `effects: {opacity, blur: "off"|"rule"|"client"|"ipc", rules: [..]}` on window and
  layer objects (opacity = `opacity_for(focused, fullscreen)` rounded to 4 places, focus = `ipc.active`);
  `window-changed`/`layer-changed` name `"effects"`; actions `set-window-opacity` (`opacity` 0.1..=1.0 or
  `reset`; parse-time range check) and `set-window-blur` (`state` on/off/client/toggle/reset), class
  `Window`, bindable, optional `id`, no-focused-window error, reply `{window: id}`. `blur: "client"` is never
  reported yet (`ipc_window_effects` in `src/ipc/host.rs` passes `false`: **EFX.8 passes the real value**, and
  "off when a backdrop cannot show"). The blur look and the override are not in `effects` (additive later).
* **L4 (wave 4: EFX.8, EFX.9 merged; verified: 3404 tests, e2e 223, strict goldens unchanged).**
  **EFX.9 (panel kinds, `[panel.effects]`, panel opacity).** `PanelConfig::effects: PanelEffects`; the lock-blur
  error is raised at parse time (`deserialize_with`, so it carries the table's line and column); `SurfaceSpec`
  gains `kind` and `corner_radii` (`new` derives the kind from the band; `menu()` gives `TaskMenu`, `tooltip()`
  gives `Tooltip`; `PopupId::kind()/menu_kind()` refine it in `panel/apply.rs`; a submenu takes its parent menu's
  kind; a menu opened from a non-menu popup is `task_menu`); `panel_kind_of` returns `spec.kind` (None for the
  wallpaper band, which carries the placeholder `Popup`). **Resolution is pushed, not lazy:** the compositor hands
  the host a `PanelRules` snapshot (`Effects::panel_rules()`, `Effects::rules` is an `Arc<Rules>`) at every
  config apply (`ShellHost::set_effects`), and each `Surface` stores a `SurfaceEffects` re-resolved at `open`,
  `update` and `set_effects`; the cache key is (generation, kind, `panel_hash`). `ShellScene::paint` sets
  `PaintCx::opacity = transition × rule` (shadow and text fade with it). Host API for EFX.10:
  `ShellHost::effects(id) -> Option<&SurfaceEffects>` (`kind`, `matched`, `resolved`, `blur: BlurParams`,
  `blurred()`, `opacity()`), radii in `host.spec(id).corner_radii` (logical px). The popup colour clamp
  (`panel_popup_background`) falls from 90 % to 40 % while any `[panel.effects]` table other than `bar`/`lock` has
  `blur = true` (a `[[panel_rule]]` does not lift it). Lints: a blurred table/rule hidden by an opaque
  `panel_background`/`panel_popup_background`, a rule that blurs popups cannot lift the clamp, size and
  `[blur] enabled = false` checks apply to the panel tables; `--check-config` prints `panel effects: ...`. Modal
  dialogs (polkit etc.) are not host surfaces and have no kind. `EvalCounts.panel` is not incremented by the host
  (it has a test-only `resolutions()`). Radii: lock and bar 0, covers 0, popup and toast bands 8.
  **EFX.8 (backdrops; src/effects/{backdrop,track,context,blurred}.rs).** `blur_spec` (rule + client request +
  policy → shape), `BackdropElement`, `BlurContext` (`track`/`execute` over a `BlurGpu` trait: a fake GPU for the
  logic tests, `RenderGpu` for the real one), `BlurScene` (`BlurScene::new(&mut ctx, &config, ListSpec{scale,
  size, color})`, `blur.request(BackdropRequest{owner, shape, params, alpha}, corner) -> Option<SkarnRender
  Element>`, `blur.list()`, `blur.config()`), per-output context `SurfaceData::blur`, `MAX_JOBS_PER_TURN = 6` with
  a stale fallback (the deferred job runs next frame by itself), `MAX_BLUR_BYTES` per `BlurContext` (per output),
  images freed lazily on the next `track` after 5 s, xray sharing (a backdrop at/after `xray_start` ignores `xray`).
  Measured (headless 3840×2160 @1.5, validation on): SDR error vs the reference 0.78/255 at scales 1, 1.5, 2; PQ
  about 0.1/255; idle 2 s: 0 frames, 0 jobs; own patch: exactly the patch (45 000 px), 0 jobs; a 30-frame pointer
  sweep: ~58k px, 0 jobs; a patch beneath: 64 600 px (340×190 = patch + reach 20 per side), 1 job; first job ~114 ms
  CPU (pipeline build + allocation), steady ~1.0 ms CPU; `track` ~3 µs for 4 backdrops / 51 elements; GPU time
  not measured (EFX.13). **Deviations from the text:** a window's backdrop is the LAST element of its group,
  **after** the decoration elements (a titlebar change never re-blurs); a layer surface's backdrop goes **after** its
  surface elements (before would paint it over the surface); the scene is drawn relative to the region's corner so a
  window's rounded clip (in list coordinates) is moved (`ColorManaged::draw_moved`, `Beneath::draw`); the clear
  colour goes to S as the display's encoded value; `BackdropElement::src()` is constant (half the geometry size):
  the picture's place comes from the state's origin at draw time (a changing `src` made the trackers damage
  everything); `ipc_window_effects` and its layer twin now report the real values (`"cannot show"` is only `[blur]
  enabled = false`; the opaque case has no IPC hook); `on_client_blur_changed` has no explicit invalidation (the list
  builder reads the committed request every list) and touches the IPC object so `effects.blur` follows; output
  captures show blurred windows WITHOUT blur until EFX.11; popup blur (a window's popups) is not built; the lock band
  returns before any builder (untested); `set_output_color` logs at debug twice per job; four allows in
  client/window/layer remain with reasons. `Scissored::from_render` does not list the `backdrop`/`blur` counters
  (EFX.13). The PanelConfig diff gains an `effects` class that rebuilds the theme for the clamp lift.
* **L5 (wave 5: EFX.10, EFX.11, EFX.13 merged; verified: 3436 tests, e2e 224, strict goldens unchanged).**
  **EFX.10 (panel blur).** `ShellScene::band`/`paint` take `Option<&mut BlurScene>` (the secure band, fullscreen and
  capture lists pass `None`; `band` also drops it for `Band::Secure`); a surface the rules blur
  (`fx.blurred()`) asks for a backdrop of its card (`physical_rect(rect.loc, frame.bounds(), scale)` clipped to
  the output; corner clip = `corner_radii` × scale only when the card is wholly on the output; look =
  `resolved.look.over(blur.config())`; nothing when `[blur] enabled = false`; stable `Surface.backdrop: Id`).
  **Amends §4.7/§6.3 (the lead's decision): front to back it is frame fills, SHADOW, BACKDROP** (the backdrop is the
  last element of the surface's group, behind the shadow, so the card's shadow is not in the backdrop's beneath
  list: with the literal order the blur was ~20 % too dark and re-blurred on every frame of the fade). Alpha is the
  transition's opacity only (a rule opacity fades the card's fill, not its blur); no slide offset on the backdrop
  (up to 6 px off during the 110 ms rise; applying it would re-blur every frame); `panel-stats` `last_damage` shows
  backdrop damage one frame late; HDR panel blur is not tested. Measured on the real headless renderer
  (tolerance 2/255): bar 0.59 / 0.64, bar with shadow 1.11 / 1.20, popup 1.12 / 1.14, popup with shadow 1.18 /
  1.18 at scale 1 / 1.5; a fade costs exactly 1 job; hover and a content bump cost 0 jobs; bar + xray toast = 2
  backdrops, 1 job; the lock gets none. To blur in a test config: `[panel.effects.bar|popups|all] blur = true` and a
  translucent `[decorations] panel_background`/`panel_card`/`panel_border` (e.g. `#00000000`); a blurred popup's
  background alpha is clamped down to 40 % (`panel_popup_background`). Test fixtures: `TestSurface::Split`
  (`SPLIT_LEFT = #d03030`, `SPLIT_RIGHT = #3040d0`), `world(scale, effects_toml, decorations_toml)`, `list`/`run`/
  `screen` in src/panel/host/tests/blur.rs (`bar_case`, `popup_case`). **EFX.11 (captures).** `output_scene` takes an
  optional `CaptureBlur { context, config }`; **one `BlurContext` per captured output** (not per session: the
  scene is built once per repaint and shared by all the output's sessions and its mirror), pruned when no live
  session, all-outputs session or thumbnail needs it (`prune_blurs`), invalidated while the backend is inactive
  (`invalidate_blurs`; `schedule_repaint_device` untouched), dropped when `[blur] enabled = false` or no FP16;
  `CaptureScene` has `xray_start`, `track`, `execute`; output captures, mirrors, output thumbnails and the
  screenshot tool's stills (`screenshot_render_stills`, a cold one-shot context per output; the freeze display copy
  reuses the SDR-pass blur) show blur as on screen; window captures and window thumbnails stay raw; output
  capture == display frame to 0.00/255 (SDR) and an HDR output's capture equals an SDR one's (PQ display opacity
  blends in PQ while a capture blends in sRGB, §3.5). A pending capture frame with budget-deferred jobs relies on
  the output repaint to finish. Not tested: the `draw_frame` probe gate itself, mirrors/thumbnails by construction.
  `output_elements_at`/`_except` are test-only now. The headless test harness holds a process-wide lock (one world
  per test at a time). **EFX.13 (observability; src/effects/stats.rs).** Verb `effects-state` (optional
  `{"reset":true}`), reply `{generation, eval:{window,layer,panel,skipped}, outputs:{NAME: {backdrops,
  planned_jobs, jobs, job_pixels, cache_hits, budget_deferred, pool_hits, pool_misses, pooled, refusals,
  failures, allocated_bytes, generation, reasons (≤8), timing, gpu:{chains,total_ns,last_ns,max_ns}, list:[{owner,
  shape[{x,y,width,height}], levels, offset, reach, xray, alpha, state: current|pending|none, reason}]}}}`; e2e
  `TestCtl::effects_state()`/`effects_state_reset()` with `EffectsState` (`.of(output)`), `OutputEffects`,
  `BackdropInfo`, `GpuTime`, `Evaluations`; `damage-stats` gains `scissored_*.backdrop` and `.blur` additively
  (`#[serde(default)]` in the client); the `skarn::effects` line (`output= backdrops= jobs= px= deferred= reason=
  cpu_us= gpu_ms= skipped_lines=`) is rate-limited (100 ms at debug, every batch at trace) and the
  `skarn::damage` line carries `backdrop_px`/`blur_px`; `SKARN_EFFECTS_TIMING=1` brackets each chain with two GPU
  timestamps (`ChainTimer` in render/blur/pass.rs; never waits; with the variable unset no pool is created): in a
  session use `SessionBuilder::skarn_env("SKARN_EFFECTS_TIMING","1")`. Gaps: composite GPU time is not measured
  (it is inside the display frame's command buffer), `BackdropInfo.owner` is the `Id`'s debug string (no
  `window:<id>`/`layer:<ns>`/`panel:<kind>` labels yet), no `blur_damage_px`, the `eval` counters are global and
  never reset (tests take a delta), the jobs' scene-paint draws are not counted in `blur`.
* **L6 (wave 6: EFX.14, EFX.15 merged; verified: 3458 tests, e2e 242, preview 2205 checks, strict).**
  **EFX.14 (e2e/tests/effects.rs, README 'Effects (EFX)').** EF-1..EF-17 as 18 scenarios (`ef5b` is EF-5's null
  region), all pass on the real compositor and renderer under `SKARN_E2E_VALIDATION=1` (1280×720, scale 1; EF-16
  Xwayland and EF-17 HDR ran here and skip only without Xwayland or without a PQ headless output). Pixel
  expectations are closed forms (flat colours far from an edge; a point-symmetric edge profile with its midpoint at
  the linear mean; a transition-width check; an alpha window blends to `byte/255`; 0.8·total for the stack; 500
  cd/m² at the PQ edge). EF-10: 40×40 patch beneath a blurred window = exactly 1 job (reason `beneath`), frame
  damage exactly (40+2·reach)² = 4356 px; `effects-state.planned_jobs` is a gauge (jobs the last list needed), not a
  queue; `job_pixels` is the backdrop's whole input area, only the frame damage is exactly patch ⊕ reach; a
  fullscreen window blends with the black clear colour; `set-window-blur reset` with no change sends no
  `window-changed`. **Real bug found by EF-6 and fixed:** the `ext-background-effect` capability was only corrected by
  a reload (the globals are made in `Skarn::new` from `Config::default()` and startup applies the file through
  `apply_config`): `effects_apply_config` (src/effects/window.rs) now sets the capability from `[blur]` and repaints
  when it changes. Behaviours to document: a `blur = true` rule ignores the client's region; `blur = "client"` works
  with `client_requests = false`; the capability is 0 under `enabled = false` or `client_requests = false`; an
  override survives a reload; no blur under the lock, back after unlock; popup cards stay ≥ 90 % opaque unless some
  popup table blurs (then ≥ 40 %). Gap: nothing tests moving an xray window inside the shared slot. **EFX.15 (src/
  panel/preview/effects.rs, tests/golden/effects).** Seven `effects-*` scenes at 1, 1.5, 2 in SDR and PQ
  (`effects-bar-xray`, `effects-popup-real`, `effects-stack`, `effects-opacity`, `effects-edge`, `effects-look`,
  `effects-rounded`) through the real panel host, `BlurScene`, `BlurContext` and renderer, surfaces resolved by real
  `[panel.effects.*]` rules from TOML each scene carries; model error ≤ 1.68/255 SDR and 0.17/255 PQ; an idle second
  render = 0 damage, 0 jobs; own change/hover = 0 jobs; a change beneath = `(change ⊕ reach) ∩ shape` exactly for the
  backdrops' own damage (the display's damage is reshaped into stripes by Smithay's shaper: it covers it and stays
  inside the hull); 21 PNGs + manifest (278 KiB of 1 MiB; manifest = fixture version + tolerances, no font gate:
  a missing or stale manifest fails even without strict mode); `--golden-dir D` puts them in `D/effects`;
  `SKARN_BLESS_SUITE=effects|panel|all` limits `--bless` (main.rs's doc text still says "the panel's goldens").
  Findings: stacked backdrops take one extra frame to settle (the upper's picture is made before the lower's is
  visible: one more job, ~28 600 px of damage at 1×, then idle); a translucent element beneath a blurred surface
  blends in linear light inside S (§4.4), so an unmodelled stack differs from a framebuffer readback by up to
  14/255; backdrops do not cull the elements hidden under them (a change under the bar is redrawn even where the
  backdrop covers it, with no job). `--ui-preview` reads the user's `[decorations]`: **nine panel goldens
  (`panel-power-armed-*`, `panel-polkit*`) fail on a machine without that config** (they were blessed under it): not
  a regression of this work. The scenes use fills (no real toplevels or layers: the EFX.8 seat tests cover those).
