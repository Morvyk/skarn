# S2 research: what Skarn's UI kit and renderer can do today, and what the native panel needs

Key: `kit-renderer`. Research only; nothing in the repository, the user's files or session was
changed, and no Skarn or qs was started. Paths are relative to `/mnt/HDD/Projects/Skarn` unless
absolute. "Unverified" marks claims I could not check by reading code or running a command.

## 0. Short answer

* The kit (`src/ui/kit`) is a solid base for the panel. It keeps a **retained display list with
  stable element ids**, so an idle surface damages nothing and a hover damages two widgets. It
  rasterises **text sharply at fractional scales** (1.5 included), tags everything **sRGB SDR**
  so HDR outputs convert it for free, and has **rounded SDF corners** in the shader. It already
  has **live window thumbnails drawn off-screen**, which the hover preview needs.
* What it lacks is mostly **breadth**. Specifically:
  * five primitives only (fill, one-line text, square icon, fixed line glyph, live thumbnail);
  * no arbitrary images, JPEG, wrapped text, text measurement, paths/arcs, gradients, shadows or
    blur;
  * no slider, tabs, menus or tooltips;
  * no right click or drag;
  * no animation clock;
  * a **modal-only manager**: one system-modal dialog at a time, with a scrim and a seat grab.
* The panel also needs **scene integration** that does not exist yet:
  * a slot in the output's element list, so it is captured and hidden by fullscreen and lock;
  * a `PointerTarget`/`KeyboardFocusTarget` variant;
  * a **reserved zone** that Smithay's `LayerMap` cannot express (its zone state is private).
* **Recommendation.** A new module `src/panel/` drawn with the existing kit, extended. Keep the
  current hybrid: the GPU draws fills with SDF rounded corners; the CPU rasterises text, icons,
  vector shapes, SVG and blurred covers once per change and at the output's exact scale, and they
  are cached as textures. The panel goes into the **scene** between the top layer and the
  windows, not into the overlay path. Popups and toasts get their own band. The lock screen, the
  polkit dialog, the clipboard manager and the power grid go in the **overlay** path (never
  captured). **Backdrop blur is deferred**: v1 uses a translucent panel, and a blur over a
  wallpaper-only or output-mirror source comes later.

## 1. Inventory of what exists

### 1.1 The kit model (`src/ui/kit/mod.rs`)

* **Model.** A dialog's layout is a pure function `(model, WidgetState, Theme) -> Frame`
  (`src/ui/kit/mod.rs:1-17`). A `Frame` holds:
  * `prims`: back to front;
  * `hits`, `stops` (focus) and `scrolls` (`mod.rs:403-422`).
  The frame is cached until an input to it changes, and hit testing and navigation use the
  cached frame.
* **Primitives** (`mod.rs:273-322`). There are exactly five:
  * `Fill`: a rounded rect with four radii;
  * `Text`: one line, vertically centred, ellipsised, aligned Start/Centre/End;
  * `Icon`: an `IconSource` in the centred square;
  * `Glyph`: one of the fixed line glyphs in `decor::buttons::Glyph`;
  * `Thumb`: a live capture texture, aspect-fit, rounded.
  Every primitive carries an optional `clip` (the scroll viewport).
* **Identity.** `WidgetId` is an FNV-1a hash of a stable string key (`mod.rs:55-67`). `PrimKey` is
  `(WidgetId, part u8)`.
* **Theme** (`mod.rs:103-201`):
  * it is derived from `[decorations]`;
  * backgrounds are forced opaque (`.with_alpha(255)`, `mod.rs:146-147`);
  * the radius is clamped to 6..=16;
  * there is one font family (`[decorations] font`) and five text styles scaled from
    `font_size`.
  The panel needs its own theme: translucent colours, the JetBrains Mono Nerd font at 10 px, and
  a 46 px height.
* **Layout helpers** (`mod.rs:596-708`): `rect`, `inset`, `grow`, `centred`, `columns`, `grid`,
  `grid_height`, `row_end` and a `Column` cursor. It is all manual rectangle arithmetic, with no
  row/flex layout. **Nothing is measured while laying out** (`mod.rs:9-11`): text is fitted only
  when painted. So a layout cannot size a tray, a chip or a menu to its text today. The indicator
  measures by hand through `decor::text` (`src/ui/indicator.rs:28-33`).
* **Widgets** (`src/ui/kit/widgets.rs`): `card`, `label`, `section`, `separator`, `vseparator`,
  `button` (Primary/Secondary/Danger), `switch`, `tile` (thumbnail + title + subtitle),
  `chip`, `icon_button`, `swatch`, `dot`, `badge`, `scroll_view` (`widgets.rs:130-541`).
  * Every state is drawn with the same set of primitives. Rings and hover highlights are
    transparent fills while off, so the element list keeps its shape (`widgets.rs:19-23`).
  * Rings are nested fills: there is no stroke primitive (`widgets.rs:14-17`).
* **Scrolling** (`widgets.rs:541-570`, `nav.rs:256`):
  * vertical only, integer offsets;
  * a scrollbar fill;
  * everything inside is clipped to the viewport.
  No virtualization: every item is laid out and clip-tested, although only visible ones become
  elements.
* **Input** (`src/ui/kit/nav.rs`). Tab/Shift+Tab, spatial arrows, grouped rows, Home/End and
  PgUp/PgDn (`nav.rs:1-20`). Pointer hover, press and release-click (`nav.rs:223-256`).
  * The modal manager only operates dialogs with **the left button** (`src/ui/mod.rs:156,
    1614-1626`).
  * `Activation` is `Click{double}`, `Enter` or `Space` (`src/ui/mod.rs:367-374`).
  * There is no right click, middle click, drag, horizontal scroll, hover delay or
    enter/leave timing.
* **Text entry** (`src/ui/kit/text_edit.rs`). `TextEdit` is text plus a caret:
  * insert, newline, backspace/delete, arrows, Home/End, word moves and delete-word
    (`text_edit.rs:16-55`);
  * the caret moves by chars, not graphemes (`text_edit.rs:5-7`);
  * no selection, no clipboard paste, no masking.
  Keys become text through `key_text`, which has **no compose or dead-key state**
  (`src/ui/mod.rs:414-424`).
* **Painter** (`src/ui/kit/paint.rs`). This is the damage and caching model
  (`paint.rs:10-20`):
  * each `Fill` keeps a `SolidPart` (id + commit counter) per `PrimKey`, and the commit only
    moves when size or colour changes;
  * text textures are cached by `(text, size·64, bold, colour, max width, scale·1000, deco
    generation)` (`paint.rs:108-111`);
  * icons are cached by `(source hash, px, generation)`, glyphs by `(glyph, px, colour)`;
  * whatever a paint does not use is swept (`paint.rs:392-398`).
* **Fractional scale** (`paint.rs:22-28, 472-509`):
  * rectangles are rounded to physical pixels at both corners;
  * textures are rasterised at output scale and padded to a size that an element with an
    integer logical size can have, so they are drawn 1:1;
  * tests cover 1, 1.25, 1.5, 1.75 and 2 (`paint.rs:634-664, 742-773`).
  At 1.5 the panel's 46 px becomes 69 px and a 10 px font is rasterised at 15 px.
* **Colour.** Every element is `ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)`
  and rounded with `CornerClip` (`paint.rs:178-180, 207-215`). HDR conversion happens in the
  shader, so no kit change is needed for HDR.

### 1.2 The modal manager (`src/ui/mod.rs`)

* **One system-modal dialog at a time.** Up to `MAX_MODALS = 8` queue. While one is up, keyboard
  and pointer grabs take the seat, no client has keyboard focus, and a scrim dims every output
  (`src/ui/mod.rs:17-35, 147`).
* The `Dialog` trait hooks (`src/ui/mod.rs:434-575`) cover:
  * layout, shown/reshown, key, activate, refresh, tick, thumbnails, closed;
  * `card_origin`, `scrim`, `cursor`, `pointer_moved`, `clicked` (off-card), `output_elements`
    and `prepare`.
* **Time.** A tick every `TICK = 250 ms` runs only while dialogs are up (`src/ui/mod.rs:150`).
  Every function takes `now: Duration`, so tests use a fake clock (`src/ui/mod.rs:70-78`).
* **Fit for the panel.** The manager is a good host for **modal** S2 pieces: the polkit
  dialog, the power grid, maybe the wallpaper picker. It is the wrong model for the bar and its
  popups, which are non-modal and must coexist with client focus.

### 1.3 Text (`src/decor/text.rs`)

* **Rasteriser.** cosmic-text 0.15 + swash, grayscale masks and colour (emoji) glyphs. Subpixel
  masks are ignored (`text.rs:283-296`).
  * The font DB is loaded on a thread at start (`src/decor/mod.rs:648-677`).
  * The line height is 1.25 × size, rounded up (`text.rs:35, 108-110`).
* **`render`.** One line; control characters are replaced; ellipsis by binary search
  (`text.rs:120-167`).
* **`render_block`.** '\n' lines, **no wrapping**, caret stops (`text.rs:177-240`).
* **Font choice.** `FontSpec{family: Option<String>, size_px, bold}` (`text.rs:38-68`). The kit
  always passes `deco.font_spec(sf).family`, the `[decorations] font` (`paint.rs:336-340`), so
  the kit's `Font` has **no family field**.
* **Installed fonts.** The Nerd Font is installed:
  * `fc-match "JetBrainsMono Nerd Font"` gives `JetBrainsMonoNerdFont-Regular.ttf`;
  * `fc-list | grep -ci nerd` gives 180 faces.
  The user's Skarn config has `font = ""` and `font_size = 13` (`~/.config/skarn/*.toml:50-51`),
  so dialogs currently use the fontconfig sans default.
* **Nerd glyphs.** Nerd glyphs are in the Private Use Area. They render if the requested family
  is the Nerd font. Whether cosmic-text's fallback finds PUA glyphs when the family is another
  font is **unverified**: its fallback lists are script-based. The panel should always request
  the Nerd family for icon glyphs.
* **Missing features:**
  * word-wrapped paragraphs with a line limit (notification bodies, launcher descriptions);
  * simple markup (notification `body-markup`: b/i/u/a/img);
  * measurement at layout time;
  * tabular figures (a clock that does not jitter is free with a monospace font);
  * masked text (passwords).

### 1.4 Icons and images (`src/decor/icons.rs`, `src/decor/image.rs`)

* **`Image`.** CPU premultiplied ARGB8888, turned into a `MemoryRenderBuffer`
  (`image.rs:1-7`).
* **`IconLoader`.** Theme lookup with `freedesktop-icons`, falling back to
  hicolor/Adwaita/breeze (`icons.rs:10-13, 37`).
  * PNGs are decoded at native size; SVGs are rasterised by resvg to an exact **square**
    (`icons.rs:297-317`).
  * Results and misses are cached, up to 512 entries.
  * **Lookup and decode run on the main thread on first use** (`Decorations::icon`,
    `src/decor/mod.rs:786`). Only the desktop index is built on the `skarn-icons` thread
    (`src/ipc/icons.rs:22-26`). A cold launcher grid of about 200 apps would therefore stall
    the compositor; the size of the stall is unmeasured.
* **Formats.** PNG (the `png` crate) and SVG only. Skarn has **no JPEG, WebP or GIF decoder**:
  `zune-jpeg`, `image` and `image-webp` are in `Cargo.lock` only through iced for the file
  chooser.
  * The wallpaper folder `/mnt/HDD/Pictures/Wallpapers` has **370 jpg, 15 png and 1 gif, about
    1 GB** (`find` + `du`).
  * Album art is mostly JPEG.
* **resvg features.** resvg 0.47 is built with `default-features = false` (`Cargo.toml`). Its
  lock entry has no fontdb or zune-jpeg, so SVG `<text>` and embedded raster `<image>` do not
  render (`Cargo.lock` resvg 0.47 and usvg 0.47 dependency lists). The weather SVGs of the
  port are plain vector art (`~/.config/quickshell/skarn/controlcentre/weather/*.svg`, 480×300),
  so this is fine.
* **tiny-skia 0.12** comes through resvg and is already used for CPU vector drawing:
  * the screenshot annotations (`src/screenshot/annotate.rs:11`);
  * the live annotation layer with partial texture updates and exact damage
    (`src/ui/screenshot/layer.rs:1-9`);
  * icon scaling (`src/ipc/icons.rs:637-660`).
  This is the precedent for CPU-drawn arcs, rings and shapes.

### 1.5 Renderer (`src/render`, `shaders/`)

* **Shaders.** Three only: `quad.vert`, `solid.frag` and `texture.frag`, plus `color.glsl`,
  `rounded.glsl` and `push_constants.glsl` (`ls shaders`). Every draw is a unit quad placed by
  push constants (`src/render/pipeline.rs:1-6`).
* **Push constants.** 240 bytes, "no spare field"; the device offers 256 (`pipeline.rs:21-37`,
  `docs/ARCHITECTURE.md` "Colour pipeline").
  * A new effect (shadow, blur, arc) needs its own pipeline that reinterprets fields such as
    `color`, `uv_off`, `corner_*`, or the one free vec4 up to 256.
  * **Unverified:** whether 256 bytes is the limit on the user's NVIDIA card. `render/mod.rs:283`
    checks it at start.
* **Available features:**
  * premultiplied `ONE, ONE_MINUS_SRC_ALPHA` blending (`pipeline.rs:364-370`);
  * an alpha multiplier for textures (`uv_off.z`, `texture.frag`);
  * exact SDF rounded-rect coverage per draw, independent of the damage split
    (`shaders/rounded.glsl`);
  * bilinear or nearest samplers (`pipeline.rs:422-441`).
* **Not available:**
  * no mipmaps (`mip_levels(1)`, `src/render/offscreen.rs:37`), so large images must be
    downscaled before upload (the thumbnails do a 2:1 two-step for this reason:
    `src/capture/views.rs` "Thumbnails");
  * no gradients, shadows or blur;
  * no compute or multi-pass effect within a frame.
* **Offscreen textures** (`Offscreen`/`Bind<VulkanTexture>`) exist and can be drawn into and
  sampled later (`src/render/offscreen.rs:1-10`). A blur pipeline would build on this.
* **Blending** happens in the target's encoded space, which is PQ on HDR outputs, so
  translucency looks slightly different there (`docs/HDR.md` "Blending"; the roadmap has linear
  compositing).
* **Minor finding.** `build.rs` `INCLUDES = ["push_constants.glsl", "color.glsl"]` leaves out
  `rounded.glsl`. An edit to it does not trigger a shader rebuild. Anyone touching shaders for
  S2 should fix this first (trivial).

### 1.6 Element types and the scene (`src/backend/render_elements.rs`, `overlay.rs`)

* **`SkarnRenderElement`** has five variants (`render_elements.rs:221-236`): `Surface`, `Texture`
  (MemoryRenderBuffer), `Solid`, `Thumbnail` and `Physical` (`PhysicalTexture`, a texture on
  exact physical pixels with its own damage, `render_elements.rs:260-280`).
* **Overlays** (`src/backend/overlay.rs:1-15, 60-98`) sit in front of everything, including
  fullscreen windows and the overlay layer, behind only the pointer. They are **never in
  captures or thumbnails**.
* **Scene** (`output_elements_except`, `render_elements.rs:685-800`):
  * lock: only the lock surface;
  * fullscreen: the overlay layer, the window's dialogs, then only the window on black, which
    allows direct scanout;
  * otherwise: layers `ABOVE` (overlay, top), windows front to back, then `BELOW`.
  Captures use the same function (`render_elements.rs:27-32`).

### 1.7 Live previews (`src/capture/views.rs`, `src/ui/thumbs.rs`)

* **`thumbnail_create(ThumbnailSpec{source, max_size, max_fps, ..})`** (`src/capture/mod.rs:358`,
  `views.rs:434-442`):
  * draws a window **from its own scene, off-screen**: no overlap, no decorations
    (`views.rs:57-60`);
  * redraws only on change, at most `MAX_THUMBNAIL_FPS = 15` (`views.rs:409`);
  * gives hidden windows frame callbacks at the thumbnail's rate (`views.rs:69-75`);
  * uses a 2:1 supersample for quality.
* **`ThumbSet`** manages lifetimes (`src/ui/thumbs.rs:1-27`).
* This covers the "video preview off-screen" requirement. 15 fps is "video-ish"; for smooth
  video, raising the cap for one preview to 30 is a one-constant decision.

### 1.8 Layer shell, input and time

* **Work area.** `Skarn::work_area` is `LayerMap::non_exclusive_zone()` (`src/layer.rs:70-77`).
* **No reserved zone in Smithay.** Smithay 0.7's `LayerMap::arrange` always starts from the
  whole output rect, and layer positions live in a private `layer_state`
  (`~/.cargo/registry/.../smithay-0.7.0/src/desktop/wayland/layer.rs:248-267, 144-151, 420-426`).
  There is **no API to reserve a compositor-owned strip**.
* **Pointer targeting** (`Skarn::pointer_target`, `src/decor/mod.rs:1085-1140`) goes in this
  order: lock → overlay layer → fullscreen window (+dialogs) → top layer → windows (surfaces then
  frames) → bottom/background. `PointerTarget` is `Surface | Decoration`
  (`src/decor/mod.rs:469-472`). Decorations are the precedent for compositor-drawn, non-modal,
  clickable UI.
* **Keyboard focus.** `KeyboardFocusTarget` is `Window | Popup | Layer | Lock`
  (`src/state.rs:116-126`), with no variant for compositor UI. The modal manager avoids needing
  one by grabbing the seat.
* **Repaint.** `schedule_repaint_output/all/for_surface` (`src/backend/surface.rs:741-815`). An
  output that is off never renders (`surface.rs:440-450`), and an idle output renders nothing.
* **Animation.** None exists anywhere in `src/ui`, `src/decor` or `src/render` (grep). The
  roadmap lists "blur and animations" (`docs/ARCHITECTURE.md:1328`).
* **Lock.** The lock is `ext-session-lock` only (`src/lock.rs:1-10`), and dialogs are suspended
  while locked. A native lock screen needs Skarn to be its own locker.
* **Wallpaper.** Skarn draws no wallpaper today; the port does, as a Background layer client
  (`~/.config/quickshell/skarn/modules/Background.qml`). With `panel = true` and no Quickshell,
  Skarn must draw one.

### 1.9 Tests

* **`skarn --ui-preview`** (`src/ui/preview.rs:1-50`):
  * renders the dialogs, the editor and the indicator offscreen at 1, 1.5 and 2, into sRGB and
    FP16 PQ targets;
  * checks pixels against a CPU model;
  * checks that a second idle paint damages nothing and that hover damages only two widgets.
  This is the right harness to extend for the panel.
* **Headless e2e** (`docs/ARCHITECTURE.md` "Headless backend"). The test socket reads back
  outputs "overlays and pointer included", injects physical input and waits for idle
  (`src/backend/testctl.rs:123-186`). There is no wall-clock control: a ticking clock needs a
  test hook (§3.9).

## 2. Missing primitives by panel component

Legend: ✓ exists; ~ partial; ✗ missing.

| Component | Needs | Status today |
|---|---|---|
| **Bar (46 px, bottom, full width)** | translucent fill (✗: theme forces opaque), top border line (✓ fill), Nerd glyph text (~ family not selectable), measured widths for tray/buttons (✗), per-output instance (✓ painter per output, as the indicator does), reserved zone (✗), scene slot (✗), non-modal hit testing (✗) | |
| **Launcher** | anchored popup with dismiss-on-outside-click + Esc (✗), keyboard focus without a modal scrim (✗), `TextEdit` search field (~: no selection/paste), left pane list with selected row (~ buttons), divider (✓), category list (~), **virtualised scrollable grid** of ~200 icons (~ grid + scroll_view, no virtualisation), icons at 48–64 px loaded **off the main thread** (✗), result row for math/conversion with "copied" feedback (~), favourites toggle (context menu ✗) | |
| **Opened apps** | icon buttons (✓ `icon_button`), active/urgent/multi-window dots (✓ fills), **right-click** (✗), **context menu** with .desktop actions + Close (✗), **hover delay** popup (✗), live preview (✓ `Thumb` + thumbnails), **slider** + mute toggle (✗ slider), MPRIS buttons (~ icon buttons with Nerd glyphs), middle click (✗) | |
| **Clock** | text with 1 s tick aligned to the second (✗ timer; ✓ text caching), **tooltip** HH:MM:SS (✗), **calendar popup**: 7+1 column grid, week numbers, month navigation (~ grid helpers; no calendar widget) | |
| **System tray** | per-item icons from **pixmap bytes** (SNI `IconPixmap`, ARGB32 network order) or theme names (~ `IconSource.buffers` takes Images; the helper must convert), left/right click (✗ right), **DBusMenu** menus: nested submenus, separators, check/radio, icons, disabled, mnemonics stripped (✗) | |
| **Notifications** | history popup, scroll list (✓ scroll_view), app icon or **image-data/image-path** images (✗ arbitrary image), **age labels** refreshed 1 s→1 m→1 h (✗ timer), **wrapped body** with markup (✗), action buttons (✓ buttons), whole-card click for a single unlabelled action (✓ hit rect), dismiss (✓) | |
| **Toasts** | stacked cards above the bar (✗ placement band), **shrinking progress line** (✗ animation; a per-frame fill width), enter/exit animation (✗), hidden over fullscreen (✓ free if in the scene below fullscreen), reading-time timer (logic) | |
| **Audio mixer** | **tabs** (✗), sliders with value + mute (✗), app icons (✓), device rows with **dropdown/profile menu** incl. "Off" (✗ menu), divider (✓) | |
| **Control centre** | wide cards (✓ fills), **album cover oversized + blurred** under a scrim (✗ image, ✗ blur), shuffle/prev/play/next/loop (~ icon buttons), **seek slider** with live position (✗ slider, ✗ ticking), player **tabs** (✗), **speed dials**: 240° arcs with round caps + needle, eased value (✗ arcs, ✗ rotation, ✗ animation), **weather card**: cover-fitted SVG background (~ resvg only square), large temperature text (✓ with sizes), hourly strip (~), **doughnut clock**: ring filling per second, text in hole (✗ ring), pretty date (✓ text), power button (✓ icon_button) | |
| **Power grid** | fullscreen scrim + grid of big buttons (✓: fits the modal manager as a `Dialog`) | |
| **Clipboard manager (Super+C)** | popup at the pointer (✗ placement, ~ `PointerSpot` exists for dialogs), list of rows with **image previews** (✗ image), folder/file rows with freedesktop mime icons (~ icon names), text rows, keyboard navigation (✓ nav), search (~ TextEdit) | |
| **Lock screen (Super+L, 5 min idle)** | fullscreen per output, **blurred wallpaper** (✗), big clock (✓ text), **masked password field** (✗ masking), error shake/feedback (✗ animation), Skarn as its own locker (✗ lock module is ext-session-lock only) | |
| **Polkit dialog** | modal card with message, identity chooser (✗ dropdown), masked password (✗), buttons (✓): fits the modal manager | |
| **Wallpaper picker (Super+W)** | **virtualised grid of ~386 image thumbnails** decoded off-thread with a disk cache (✗), selection (✓ tile ring), scroll (✓), and a **wallpaper renderer** (cover-scaled per output, crossfade) (✗) | |

Cross-cutting primitives, and which components need them:

1. **`Prim::Image`**: an arbitrary RGBA texture by key, with fit (cover/contain/stretch), radii
   and alpha. Needed by album art, notification images, clipboard images, wallpaper thumbnails,
   tray pixmaps and the weather background.
2. **`Prim::Shape`**, rasterised on the CPU: arc/ring with caps, polyline and path, stroke
   width, colour or linear gradient. Needed by the dials, the doughnut and the needle
   (rotation).
3. **`Prim::Svg`**: any size, cover-fit. Needed by the weather and by Nerd-less icons.
4. **Wrapped text** (`Prim::Paragraph`) with max lines and simple markup, and **text
   measurement** in layout.
5. **Shadow** under popups and cards: optional, KDE-like.
6. **Group opacity and offset** for animations: fade and slide of popups and toasts.
7. **Blur**: of an image (cover) and of the backdrop (panel, lock).

## 3. Design constraints

### 3.1 Where the panel sits in the scene

* **The bar goes in the scene, not the overlay path.**
  * Overlays are in front of fullscreen windows and never captured (`overlay.rs:1-15`), which is
    wrong for a bar. The user expects fullscreen to cover it, KDE-like screenshots to show it, and
    `layer::ABOVE` clients (a launcher on the top layer, the overlay layer) to stack as usual.
  * Insert the panel's elements in `output_elements_except` after `layer_elements(ABOVE)` and
    before the windows, in the non-fullscreen branch only (`render_elements.rs:776-799`). The
    fullscreen branch then naturally omits it and keeps direct scanout (`render_elements.rs:
    718-760`). The lock branch returns before it (`render_elements.rs:703-715`).
  * Captures then include it automatically, because they build the same list.
  * The panel's owner (a `Panel` struct) must be reachable from `output_elements_except`, which
    today receives `space` and `decorations` only (a signature change).
* **Popups and menus** (launcher, calendar, mixer, notifications, control centre, context
  menus, previews):
  * They go in a **"shell popup band"** in the scene, above the top layer, so they cover client
    panels.
  * A popup opened from the bar is not reachable while fullscreen, since the bar is hidden. A
    keybind-opened launcher over a fullscreen window must either leave fullscreen or be drawn in
    the fullscreen branch too, which costs direct scanout only while it is open. **User
    decision.**
* **Toasts** go in the scene below fullscreen, which gives "never over fullscreen apps" for
  free. Deciding whether toasts should be captured in screen shares is a **user decision**; KDE
  captures them.
* **Privacy-sensitive surfaces go in the overlay path**, never captured: the lock screen, the
  polkit dialog and the clipboard manager (history may hold secrets). The first two are also
  system-modal, which is what `Ui` is.
* **Wallpaper.** A new bottom-most element set, below `BELOW`, per output, drawn with
  `PhysicalTexture` (cover-scaled to the output's pixels).

### 3.2 Reserved zone and layer-shell clients

* **Option A (S).** `work_area()` subtracts the panel strip from `non_exclusive_zone()`.
  * Maximized windows and placement respect it.
  * A client layer surface anchored to the bottom, such as a second bar, a dock or a
    notification daemon, would be arranged over the panel.
  * Acceptable when `panel = true` means "no other bar".
* **Option B (M).** Keep a Skarn-side arrange, as a patch or a vendored copy of `LayerMap::arrange`,
  about 180 lines at `smithay-0.7.0/src/desktop/wayland/layer.rs:248-431`, that starts from the
  output rect minus the panel strip.
  * Layer-shell clients then stack above the panel exactly as they would above a client bar.
  * This needs a Smithay fork or patch because `layer_state` is private.
* **Recommendation.** Option A for S2 v1, with Option B as a follow-up if the user runs any
  bottom-anchored client.

### 3.3 Fullscreen, lock and multi-output

* **Fullscreen.** Handled by §3.1. The panel's clock timer must **not** repaint outputs whose
  panel is hidden (fullscreen, locked, powered off). Otherwise a 1 Hz repaint would break the
  idle, zero-cost fullscreen path. Direct scanout does not break (the list is just the window),
  but frames are wasted.
* **Lock.** The scene branch already omits everything; the native lock is an overlay-drawn
  locker (§2).
* **Multi-output.**
  * One bar per output, each with its own `Painter`, since textures are rasterised per scale;
    the indicator already does this (`indicator.rs:28-33`).
  * Popups are hosted on the output of the button that opened them. Toasts go on the focused
    output (as in the port, `modules/Toasts.qml`).
  * Hot-unplug moves or closes popups; the modal manager already moves dialogs on output loss
    (`src/ui/mod.rs:28-33`).

### 3.4 HDR

* Kit content is sRGB SDR and converted per draw, with `sdr_white` 203 cd/m² by default
  (`docs/HDR.md:44-60`). No extra work is needed for opaque content.
* Translucent panels blend in PQ on HDR outputs and look slightly different from SDR
  (`docs/HDR.md:61-66`).
* A blur must blur a **sRGB source**. Output mirrors and captures are always sRGB
  (`views.rs:14-18`), so a mirror-based backdrop blur is colour-correct by construction. HDR
  content behind it is clipped at SDR white in the blur, which is acceptable.
* Album art and wallpapers are sRGB images: tag them `SDR_SRGB`.

### 3.5 Damage and idle cost

* **Idle.** The painter already gives zero damage when idle, and the backend renders nothing
  when nothing asked for a repaint.
* **Clock.**
  * The minute tick re-rasterises one short text, around 15 px tall at 1.5, and damages only
    its rect.
  * The seconds in the tooltip and the doughnut tick only while visible.
  * A text texture per distinct string is created and swept, which is fine.
* **Element-list shape.** An element that changes position damages everything after it
  (`widgets.rs:19-23`). Dynamic lists (task buttons, tray items, toasts) will damage the bar's
  right part when they change. This is fine for a 46 px strip.
* **Blur** would add damage whenever content behind the panel changes (video under a
  translucent bar), which is why it is deferred or opt-in.

### 3.6 Input routing

* **Pointer.** Add `PointerTarget::Shell(ShellHit)` and test it in `pointer_target`:
  * **popups** before the top layer;
  * the **bar** right after the fullscreen check, since the bar is hidden under fullscreen, and
    before or at the top layer.
  Clicks on shell UI must not focus or raise windows. Right, middle and wheel go to the kit.
* **Popup grab.** A light grab, unlike the modal one:
  * a click outside dismisses the popup and is **consumed**, as xdg_popup grabs do (the port
    relies on this, `common/BarPopup.qml:1-7`);
  * Esc closes it;
  * clicks on the bar still reach the bar, to switch popups.
* **Keyboard.** Add `KeyboardFocusTarget::Shell`, or route keys in the input filter while a
  shell popup with a text field is up.
  * Restore the previous focus on close, as `exclusive` layer surfaces do (`src/layer.rs:21-26`).
  * The existing `lock_keeps_keyboard` must win.
  * There are no dead keys or compose (`src/ui/mod.rs:414-418`). This is fine for Swedish
    å/ä/ö but not for all users, and should be documented.
* **Drag** (sliders, seek) needs pointer capture while pressed. The screenshot editor already
  takes raw pointer events via `Dialog::raw_pointer`, which is a precedent.

### 3.7 Animation and frame clock

* **None exists.** Needed for:
  * popup fade and slide;
  * the toast progress line (continuous);
  * dial easing (300 ms);
  * a smooth doughnut or seek bar;
  * the wallpaper crossfade;
  * lock-error feedback.
* **Proposal.** Layout takes `now`, as the Ui already does. A shell-wide `animating(output)`
  flag makes the backend request another repaint after each presented frame of that output, and
  is cleared when animations settle. So an idle panel costs nothing and animations run at the
  display's rate, and stop when the output is off.
* **Toast progress line.** Either repaint every frame, cheap because it is one fill, or step
  every 100 ms to save power. **User decision.**

### 3.8 Direct scanout

* Unaffected when fullscreen (§3.1).
* No attempt should be made to put the panel on an overlay plane: all elements are
  shader-converted or rounded and never plane-eligible (`render_elements.rs:95-105`).

### 3.9 Headless e2e and readback

* The bar is in the scene, so `readback` sees it. Overlays are in readbacks too
  (`testctl.rs:141-144`).
* **Determinism.** The wall clock (HH:MM, ages, the calendar's "today", the doughnut) needs an
  **injectable time source**: a test-socket verb `set-wall-clock` or a headless-only env. The
  1 Hz repaint could also delay `wait-idle` (`quiet_frames` frame durations).
* Extend `--ui-preview` with panel frames at 1, 1.5 and 2 in SDR and PQ, with pixel models and
  the damage invariants: idle gives nothing; a clock tick damages only the clock rect.
* The helper process needs a fake mode for e2e, with canned tray, MPRIS and notifications. That
  is outside this report's scope.

## 4. How to draw it: CPU raster vs GPU primitives

Keep the **hybrid the kit already uses**, and extend it along both axes.

* **GPU** (the existing solid pipeline with SDF corners) handles fills, borders (nested fills),
  highlights, progress bars and slider tracks.
  * They are crisp at every scale, have per-primitive damage and need no upload.
  * An **SDF shadow** can be a fourth fragment shader that reuses the push block (`color` = shadow
    colour, `corner_rect`/`corner_radii` = the box, one float for sigma, taken from `uv_off.w`
    or the 16 free bytes). M.
* **CPU at the output's exact scale**, cached as textures by content + size + scale, as
  text is today. This covers:
  * text and paragraphs (cosmic-text);
  * icons and SVG (resvg);
  * arcs, rings, the needle and gradients (tiny-skia, already linked);
  * decoded images (a JPEG/PNG decoder), downscaled on the CPU to the slot's pixel size, since
    there are no mipmaps;
  * the **blurred album cover**: downscale to about 64 px, three box-blur passes, which
    approximate a Gaussian, then upscale bilinear on the GPU. It is done once per cover change,
    and the cost is negligible (unmeasured estimate: well under 5 ms off-thread).

  Rationale:
  * The panel content changes at most a few times a second.
  * CPU rasterisation keeps every shape exactly anti-aliased at 1.5 without new shaders.
  * tiny-skia and resvg are already dependencies.
  * The painter's cache and sweep model handles lifetimes.
* **Not recommended:** one big tiny-skia pixmap for the whole panel. It loses per-widget damage
  and element identity, and turns every hover into a re-raster and upload of the strip.
* **Animated arcs.** The dials ease over 300 ms, which is about 18 re-rasters of a 110 px dial
  per change. That is acceptable on the CPU. A GPU arc SDF shader is an optional optimisation.
* **Backdrop blur (KDE-like).**
  * Phase 1: translucent colour, no blur.
  * Phase 2 (M): "xray" blur of the **wallpaper only**, pre-blurred once per wallpaper and
    output, drawn under the translucent panel and lock screen. It is static and costs nothing.
  * Phase 3 (XL): a true backdrop blur. Render the scene behind the panel's rect into an
    offscreen texture (or reuse the output mirror machinery, `views.rs` "Mirrors"), run
    dual-Kawase down/up passes in a new pipeline, expand damage by the blur radius, then draw.
    It needs new shaders, offscreen passes before the main frame, and damage bookkeeping.

## 5. Work items

Sizes: **S** is about a day or less (under 300 lines), **M** is 300–1000 lines, **L** is
1000–2500 lines, **XL** is over 2500 lines or needs new renderer infrastructure. The sizes are
estimates.

| # | Item | Size |
|---|---|---|
| K.0 | `build.rs`: add `rounded.glsl` to `INCLUDES` (rebuild correctness) | S |
| K.1 | `src/panel/` module: `Panel` state per output, `PanelTheme` (`[panel]` font family/size, colours with alpha, height 46, position bottom), `panel = true/false` config, per-output `Painter`s | M |
| K.2 | Scene integration: bar elements between `ABOVE` and the windows in `output_elements_except` (hidden in the fullscreen and lock branches), a popup band above the top layer, a toast band, a wallpaper band below `BELOW`; signature plumbing | M |
| K.3 | Reserved zone: work area minus the panel strip (Option A) | S |
| K.3b | Layer-shell clients arranged above the panel (vendored/patched `LayerMap::arrange`, Option B) | M |
| K.4 | Input: `PointerTarget::Shell`, hit order, right/middle/wheel activations, drag capture, hover enter/leave with delays (tooltips, previews); `KeyboardFocusTarget::Shell` or key routing plus focus restore; non-modal **popup grab** (outside click dismisses and is consumed, Esc) | L |
| K.5 | Kit generalisation: `Font` gets a family; `Theme` allows translucency; a text **measurement** API usable in layout (cached); row/flex helper | M |
| K.6 | Text: wrapped paragraphs with max lines + ellipsis; notification markup subset; masked password rendering; `TextEdit` selection + paste | M |
| K.7 | `Prim::Image` + image cache (key, fit, radii, alpha); async decode thread with PNG/JPEG/WebP/GIF first frame (e.g. `zune-jpeg`/`image`, already in the lockfile via iced), CPU downscale to slot pixels; thumbnail disk cache for the wallpaper picker | L |
| K.8 | Async icon loading (theme lookup + decode on `skarn-icons` or a pool; placeholder until ready; generation-keyed); needed for the launcher grid | M |
| K.9 | `Prim::Shape` via tiny-skia (arc/ring with caps, lines, rotated needle, linear gradients), cached by params × scale; `Prim::Svg` any size, cover/contain | M |
| K.10 | Widgets: slider (drag/wheel/keys), tabs, menu + context menu (submenus, separators, check/radio, icons, disabled: DBusMenu), tooltip, dropdown, calendar month grid with ISO week numbers, list row, progress line, toast card | L |
| K.11 | Virtualised scroll grids/lists (only visible rows laid out), optional smooth scrolling | M |
| K.12 | Animation and frame clock: `animating` → repaint-after-present per output; easing helpers; group opacity (texture alpha + colour alpha) and offset | M |
| K.13 | Wall-clock scheduler: second-aligned timers for clock, ages and seek; only outputs where visible; injectable time for tests | S |
| K.14 | Hover preview: anchored popup reusing `thumbnail_create` for windows (maybe `max_fps` 30) | S |
| K.15 | Blurred album art (CPU downscale + box blur) | S |
| K.16 | SDF drop-shadow shader (new pipeline, push-block reuse) | M |
| K.17 | Wallpaper: native background per output (cover-scaled `PhysicalTexture`, crossfade); prerequisite for the picker and lock | M |
| K.18 | Wallpaper-only "xray" blur for panel and lock | M |
| K.19 | True backdrop blur (offscreen scene copy + Kawase pipeline + damage expansion) | XL (defer) |
| K.20 | Overlay-hosted modals: polkit dialog and power grid as `Dialog`s; clipboard manager as a pointer-anchored overlay | M |
| K.21 | Native lock screen: Skarn as its own locker (reuse the `LockView` state machine, per-output overlay, PAM via helper), idle 5 min / DPMS 10 min wiring | L |
| K.22 | Tests: `--ui-preview` panel scenes (1/1.5/2 × SDR/PQ, pixel models, damage invariants) and headless e2e scenarios with a fake clock and a fake helper | M |

**Critical path for a first visible bar:** K.0, K.1, K.2, K.3, K.5, K.13, then K.4 for clicks.
Then add K.10, K.7, K.8 and K.9 per component.

## 6. Open questions and unverified points

* Does cosmic-text fall back to a Nerd font for PUA code points when the requested family lacks
  them? (Unverified; avoid depending on it.)
* The push-constant limit on the user's GPU: the code comments say 256 on the target
  (`pipeline.rs:36-37`). I did not query it.
* The cost of cold icon lookups on the main thread for a full launcher grid was not measured.
* Should the launcher or clipboard open over fullscreen windows, and should toasts appear in
  screen shares? These are user decisions (§3.1).
* 15 fps previews: acceptable, or raise to 30 for the hovered preview?
* The port's bar uses 34 px and 13 px text (`common/Theme.qml:10-11, 54`). S2 is specified at
  46 px and 10 px: follow the spec (`/mnt/HDD/Documents/Notes/qs_prompt.txt`).
