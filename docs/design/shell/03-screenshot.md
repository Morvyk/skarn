# 03 — S1 area `shot`: Skarn's native screenshot tool

> **Status.** Design for milestone S1, area SHOT. **`00-contract.md` (the S1 contract) is authoritative**: where it
> and this document disagree the contract wins, and the sections it changes start with a **Contract** note. In this
> document "portal contract" is `docs/design/portal/00-contract.md`. Amendments that touch this document (S1
> contract §0.2): **A18 replaces the tone mapping** (SH-14…SH-16, §6: the identity below a knee and a roll-off that
> brings the content's peak to white; SDR surfaces bit-exact); **A19 the defaults** (Ctrl+C copies and saves, OCR
> saves the image; SH-24, §3.4, §14.1); A17 the screenshot interface and wire (§3.8, `Deliveries::memory`, target
> spellings in binds, §14.2); A11 `is_locked()` and the hook `on_lock_changed` (§15, §20.2); A21 error codes; A22
> the `screenshot` arm in `src/ipc/actions.rs` (§14.2); A29 notifications through the portal (§13, as written). The
> package table is S1 contract §2.3; the user's checklist §3.2.

This is the design contract for the screenshot tool of milestone S1. It covers the bind actions, the capture
interface the IPC area calls, offscreen capture from the composited scene, freezing, tone mapping to
SDR, multi-output regions, the selection and annotation editor in Skarn's UI kit, PNG encoding and saving,
the clipboard, OCR through tesseract, notifications, the `[screenshot]` config, security and the tests. It follows
the house style of `docs/design/portal/00-contract.md`: numbered decisions, exact interfaces, then work packages.
Implementers follow this document. Where it touches something another S1 area owns (the IPC, the compositor-owned
selection, workspaces, session lock), §20 names the interface and who provides it.

**Conventions**

* Repository paths are relative to `/mnt/HDD/Projects/Skarn`, branch `portal`, commit `c3ec632`. Every `file:line`
  in this document was checked at that commit; the line numbers match `35b43af` too, except `src/main.rs`, which
  gained two lines at the top.
* `smithay:` means `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/smithay-0.7.0/src/`. `png:`,
  `tiny-skia:`, `chrono:` and `xkbcommon:` mean the crates of those names in the same registry directory, at the
  versions `Cargo.lock` pins: png 0.18.1, tiny-skia 0.12.0 (reached through `resvg 0.47`), chrono 0.4.45 and
  xkbcommon 0.8.0.
* The research reports cited are in `research/` (next to this document): **[skarn]** `s1-skarn.md`, **[prior]**
  `s1-prior-art.md`, **[port]** `s1-port.md`, **[consumers]** `ipc-consumers.md`, **[compositors]**
  `ipc-compositors.md`, **[qs]** `s1-quickshell.md`.
* "Logical" and "physical" follow Smithay. "Still" means an 8-bit sRGB image of one output taken for a
  screenshot. "Display copy" means the frozen picture of one output in that output's own encoding. **"All
  outputs"** is the composite of every output in the global layout. This document never calls it a
  "workspace", because S1 introduces workspaces with a different meaning. The existing capture code keeps its
  names (`CaptureSource::Workspace` and so on).
* Kinds of decisions: **U** = the user's decision (binding), **N** = a new rule this design sets, **R** = a
  rule reconciled with the existing code or the portal contract, **Q** = a choice the user may want to revisit,
  implemented with the default given (implementers do not wait for it; §19 lists them).

**What I verified by reading, and what I did not.** Every statement about Skarn's code comes from reading it at
the commit above. The numbers in the tone mapping tables (§6.5) were computed with Python from the ST 2084
constants in `src/color/math.rs:96-106`. I measured nothing at runtime: GPU timings, PNG encoding speed,
tesseract speed and memory use are estimates and are marked as such. I did not start Skarn, did not connect to
the session, and changed nothing in the repository or in `~/.config`.

---

## 0. Summary

1. **One pipeline for binds and the IPC.** A `ScreenshotRequest` goes to `Skarn::screenshot` (§3), which
   renders **stills** of outputs offscreen from the capture subsystem's element lists, crops or composes the
   region on the GPU, reads it back asynchronously, and hands the pixels to a **worker thread**. The worker
   draws the annotations, encodes PNG, writes the file, runs OCR and makes the notification thumbnail. The
   compositor loop never waits on the GPU, on the disk or on a child process.
2. **Freeze** renders, for each output, both the still (8-bit sRGB, tone-mapped, what the file gets) and a
   **display copy** in the output's own encoding (FP16 PQ on an HDR output, 10-bit or 8-bit on an SDR
   output). Both come from the same element list, drawn in two renderer colour states. The display copy is
   drawn as an opaque, full-output element at the back of the screenshot dialog's overlay. The picture on
   screen therefore does not change when it freezes, HDR highlights included. `hdr = "auto"` decisions are
   held while it is frozen. Direct scanout pauses only while the UI is up; the UI's frames are composited.
3. **Tone mapping keeps white white** (S1 contract U3, A18). SDR surfaces come out bit-exact, as in any capture.
   HDR-tagged surfaces go through a roll-off on max(R, G, B), per surface in the shader: the identity below a knee
   (0.9 × reference white by default), then a curve that brings the source's peak (content metadata, capped at
   the peak of the display the content was seen on) to exactly 1.0, so HDR paper white lands at 0.95 (249/255).
   It lives in `src/color/math.rs` with a GLSL mirror. Only the native screenshot turns it on
   (`HdrToSdr::Rolloff`). The display, protocol captures, the portal,
   thumbnails and mirrors keep D30's clip.
4. **Multi-output regions** are exported at the largest scale of the outputs they touch. The pixel grid is
   anchored at one output with that scale, so that output's part is bit-exact (for example 1.5 on the user's
   DP-1). Parts from lower-scale outputs are resampled by the GPU.
5. **The UI is a dialog of the existing modal manager** (`ModalOwner::Screenshot`). It gets the seat grabs,
   focus restore, the VT and `exit` escape hatches and queueing for free. The kit gains:
   * raw pointer input (press, drag and release of every button, with modifiers);
   * a dialog-chosen host output;
   * typed text in `UiKey`;
   * a multi-line text model and multi-line text rasterisation;
   * toolbar glyphs;
   * a per-output canvas.

   Annotations are a vector model in global logical coordinates, rasterised with `resvg::tiny_skia`. The live
   preview is drawn on the main thread, bounded by dirty rectangles. The export is drawn on the worker at the
   export resolution.
6. **Delivery.**
   * Save: a strftime path template; `mkdir -p`; write a temporary file, then `renameat2(RENAME_NOREPLACE)`;
     never overwrite.
   * Clipboard: `image/png` or OCR text, through the compositor-owned selection that the wm area builds.
   * OCR: `tesseract` as a child process on the worker, fed a 2× greyscale PGM on stdin.
   * Notifications: through xdg-desktop-portal-skarn, over a new portal-only global `skarn_notifier_v1`.
7. **Security.** The IPC's `capture` class follows `[capture] clients`. Interactive IPC screenshots always need
   the user's confirmation in Skarn's UI. Sandboxed peers never get this far. A locked session refuses
   screenshots and cancels an open UI. Rate limits bound what a peer can take.

---

## 1. Decisions

### 1.1 Scope and structure

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-1 | **The tool is built into Skarn.** It captures offscreen through Skarn's renderer from the composited scene, never disturbs the screen or direct scanout (beyond showing its own UI), writes SDR PNG only (no HDR companion file), rolls HDR highlights off while SDR content stays bit-exact (S1 contract A18), has a movable and resizable region, pen/arrow/rectangle/ellipse/text annotations with per-stroke colours, undo/redo, OCR copying text, copy image, save lossless PNG, notification, and an IPC for programs. The QML `Screenshot` module and `screenshot-finish.sh` go away ([port] §6). | [prior] §1.7 R-H3 (HDR companion) dropped | U |
| SH-2 | **Modules.** `src/screenshot/` (state, requests, freeze, compose, worker, PNG, save, OCR, notify, annotations, config) and `src/ui/screenshot/` (the dialog). `Skarn` gains one field, `screenshot: ScreenshotState`. Following D7, the subsystem keeps its own state and does its own work, and `src/state.rs` gains only the field and its constructor call. | portal contract D7 | N |
| SH-3 | **One pipeline.** Bind actions and IPC requests both become a `ScreenshotRequest` (§3.2) handled by `Skarn::screenshot`. A bind is `Requester::Bind`, an IPC call is `Requester::Ipc`. Only the requester decides policy (§15). | — | N |
| SH-4 | **Naming.** The composite of every output is **"all outputs"**: `ScreenshotTarget::AllOutputs`, bind and IPC target `"all-outputs"` (S1 contract A17: the IPC's spellings everywhere). The word "workspace" is not used in this area. | [skarn] §7 naming clash | N |

### 1.2 Capture and freeze

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-5 | **Stills come from the capture subsystem's scenes.** An output's still is `capture::scene::output_scene` (`src/capture/scene.rs:129`), rendered with a fresh `OutputDamageTracker` into an `Abgr8888` offscreen texture at the output's native resolution, upright, with the renderer in `OutputColorState { hdr_to_sdr: Rolloff{..}, ..SDR }` (S1 contract A18). A window's still is `window_scene` (`scene.rs:176`). The swapchain is never read. Skarn's overlays (dialogs, the screenshot UI, the sharing indicator, the debug strip) never appear, because they exist only in the display's `custom` list (`src/backend/overlay.rs:1-15`, `src/backend/surface.rs:625-632`). Layer surfaces (the bar, toasts) are content and do appear. | [skarn] §4.1–4.4 | R |
| SH-6 | **One scene, two draws.** The still and the display copy are drawn from the **same** `CaptureScene` in two renderer colour states. This is sound because a draw's conversion depends only on the renderer's state and the element's source description (`ColorManaged::draw`, `src/backend/render_elements.rs:188-205`, `frame.rs:378-381`, `render/mod.rs:485-493`); the element's passthrough flag only matters for plane scanout (`render_elements.rs:207-213`), which offscreen draws never use. Decorations and overlays are tagged `SDR_SRGB` whatever the state (`src/decor/mod.rs:793`). The prior-art advice to build the scene twice ([prior] R-H4) is not needed. | [skarn] §4.6 | N |
| SH-7 | **Display copy format.** The display copy is drawn in the output's own `OutputColorState` (`surface.color.state`) into the offscreen equivalent of its swapchain format: `Abgr16161616f` when the state is HDR; `Abgr2101010` when the SDR swapchain is 10-bit, which it is by default (`src/backend/device.rs:55-60` tries `Abgr2101010` first); `Abgr8888` otherwise. Unsupported formats fall back to `Abgr16161616f`, then `Abgr8888`. The still doubles as the display copy only when both would hold the same pixels: the output is SDR with `sdr_transfer = "gamma22"`, no HDR surface is in the scene, and the display format is `Abgr8888`. | [prior] R-H4 | N |
| SH-8 | **Freeze on screen.** The screenshot dialog draws each output's display copy as a new `SkarnRenderElement::Physical`: a `ColorManaged<PhysicalTexture>` that draws a texture 1:1 onto a rectangle of physical pixels (§8.6). The existing `Thumbnail` variant (`render_elements.rs:228`) cannot be used for this, because a `TextureRenderElement` gets its size in whole logical pixels, and at 1.5 not every pixel width can be written that way (`smithay: backend/renderer/element/texture.rs:571-576`). The element is tagged with the description of the state it was drawn in, declared fully opaque, and placed at the back of the dialog's output elements, in front of every client. On the unchanged output it is a passthrough, bit-exact to what the screen showed. The damage tracker culls everything under it. While it is up the output is composited, so no client is scanned out, and it goes back to direct scanout on the first frame after the UI closes. The live pointer stays on the cursor plane in front. | [skarn] §4.6, portal contract D10 (one more variant, with its owner named) | N |
| SH-9 | **Freeze holds `hdr = "auto"`.** While the screenshot UI shows a frozen picture of an output, `OutputColor::hold` is set. `update_auto_hdr`, `auto_hdr_expired` and the metadata timer (which calls `update_auto_hdr`, `src/backend/hdr.rs:1257-1270`) make no content-driven change. Explicit changes (`toggle-hdr`, a config reload) still apply, and the frozen picture follows its tag through the shader. Overlays never count as HDR content: `OutputContent::hdr_content` is only set from surfaces (`render_elements.rs:464, 549, 632`). | [prior] R-H4 | N |
| SH-10 | **Freeze happens when the dialog is shown, not when it is asked for,** in `Dialog::prepare` (§8). The stills of every output are rendered in that loop turn. They show every commit handled before it. | — | N |
| SH-11 | **The cursor** is in the image when `[screenshot] cursor = true` (default false) or when the request says so. It is drawn from `capture_pointer_elements` into the still **and** into the display copy (what you see is what you get); the live pointer moves over the frozen picture in both cases. The UI has no toggle for it in S1. | [port] §6 | Q |
| SH-12 | **Window target = client area** via `window_scene`: no decorations, occlusion-free, also for minimized windows and windows on hidden workspaces, as D23 has it. Interactive "window snap" is different: it only preselects the window's **visible** rectangle on the frozen picture (its frame with decorations by default, `window_snap`). | portal contract D23 | R |
| SH-13 | **`freeze = false`**: the dialog draws its dim, selection and annotations over the live screen, and the stills are rendered when the user confirms, from the scene at that moment. | — | Q |

### 1.3 Colour

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-14 | **The roll-off for the native tool** (S1 contract U3, A18). `OutputColorState` gains `hdr_to_sdr: HdrToSdr` = `Clip` (every existing state, D30 unchanged) or `Rolloff { knee, peak_cap }`. With `Rolloff`, an SDR target maps **HDR-tagged** sources (`ImageDescription::is_hdr`) through §6.1's curve on max(R, G, B): the identity up to `knee` × reference white, then a roll-off that brings the source's peak to reference white (1.0). Every other source converts exactly as with `Clip`, so SDR content is bit-exact. `[screenshot] tone_mapping = "clip"` gives D30's behaviour for HDR content too. | portal contract D30 (kept for everything else), [prior] R-H2 | U |
| SH-15 | **Source peak.** Lw = min(content peak, display peak), where: (a) the content peak is `max_cll`, else the mastering `max_luminance`, else the transfer function's peak (PQ 10000, HLG `luminance.max`, an SDR-relative range `sdr_white × max/reference`); (b) the display peak is that of the output the still is of: the EDID or configured maximum luminance when the output is in HDR mode, else 1000 cd/m². `[screenshot] tone_mapping_peak > 0` replaces the display peak. No roll-off (plain clip) when Lw ≤ 1.01 × reference white. The knee is `[screenshot] tone_mapping_knee` (default 0.90). | [prior] R-H2, gamescope's EDID reasoning | N |
| SH-16 | **The roll-off's parameters travel in push constants that are already there and unused:** `color_params2.w` (the flag), `color_matrix[0].w` = L_ref, `color_matrix[1].w` = knee, `color_matrix[2].w` = S (§6.2). The block stays 240 bytes (`shaders/push_constants.glsl:2-16`, `src/render/pipeline.rs:21-48`), inside the 256 bytes the target device offers ([ARCHITECTURE] "Max push constant size is 256 bytes"). | — | N |

### 1.4 Export

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-17 | **Export grid.** The export scale is the largest scale among the outputs the region intersects, lowered only if a side would exceed `min(renderer.max_target_side(), 16384)`. The pixel grid is anchored at the output that has that scale and the largest share of the region. The interactive selection snaps to the same grid. A single-output region is cropped straight from its still: no render, bit-exact. Anything else is composed on the GPU over opaque black. | [prior] R-H5 | N |
| SH-18 | **Read back in strips** of at most 8 MiB, each with its own `copy_texture_async` and fence, and copy one strip per ready fence. This bounds the main-thread `memcpy` per loop turn. | `src/render/export.rs:409-428` | N |
| SH-19 | **One worker thread** `skarn-screenshot` (nice +5, started lazily), with a FIFO queue of at most 4 jobs. It rasterises annotations, encodes PNG, writes files and fds, runs OCR and makes thumbnails. Results come back on a calloop channel. For the clipboard it first encodes a separate `Fast` PNG and sends it back immediately (§9.2). | — | N |
| SH-20 | **PNG:** 8-bit, sRGB chunk, no cICP. RGB for outputs, regions and all outputs (opaque); RGBA with straight alpha for windows. `png_compression = "fast" \| "balanced" \| "high"`, default `"balanced"` (the old flow used ImageMagick level 6, [port] §6). | [prior] R-H1, D30 | Q |
| SH-21 | **Saving:** a strftime template (chrono); `~`, `$HOME` and `$XDG_PICTURES_DIR` expanded; parent directories created; the file written to a temporary name in the target directory, then renamed with `RENAME_NOREPLACE`; a taken name gets `-2` … `-999`. **Never overwrite** (§10). | portal `png.rs:67-80` pattern | N |

### 1.5 UI

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-22 | **The UI is a `Dialog` of the modal manager**, `ModalOwner::Screenshot(ScreenshotId)`, `Outcome::Screenshot(ScreenshotOutcome)`. It has no scrim; it draws its own dim, selection, handles and annotation layer on every output (`Dialog::output_elements`). Its toolbar is its card, on the output that holds the selection. | `src/ui/mod.rs:1-60` | N |
| SH-23 | **The screenshot bind passes the modal key filter.** `passes_modal` gains `Action::Screenshot`/`NamedAction::Screenshot`. While the screenshot UI is up, pressing the bind again cancels it ("Print again cancels", [port] §6). While another dialog is up the bind does nothing and is logged. | `src/input.rs:143-151` | N |
| SH-24 | **Shortcut semantics** (S1 contract U3, A19: the old flow's defaults). Enter/✓ does what the request or config says (by default save and copy). **Ctrl+C copies, and also saves when `copy_saves`** (default true, as the old flow's Ctrl+C did). Ctrl+S saves only. Ctrl+T runs OCR: it copies the recognised text **instead of** the image, and **also saves the image when `ocr_save`** (default true). | [port] §6 | U |
| SH-25 | **Outputs changing** (an output added or removed, or a mode, scale, transform or position change) **cancel an open UI** (`outputs-changed`), and so does locking the session (`locked`). | — | N |

### 1.6 Delivery

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-26 | **Clipboard** through the compositor-owned selection of the wm area (§11): `image/png`, or OCR text as `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `STRING` and `TEXT`. It is offered to Wayland clients, data-control clients and X11 clients. | [skarn] §6 | R |
| SH-27 | **Notifications through the portal.** A new portal-only global `skarn_notifier_v1` (version 1, §13): Skarn sends `notify`; the portal calls `org.freedesktop.Notifications.Notify` and answers `sent` or `failed`; it carries out the actions itself (open the image, show it in the file manager). With no portal bound, nothing is shown and a line is logged. There is no `notify-send` fallback. This follows the contract's rule that additions are new portal-only globals (portal contract §3.4). | portal contract §3.4, [prior] §1.7 | N/Q |
| SH-28 | **OCR:** `ocr_command` (default `tesseract`), run from `PATH` on the worker as `tesseract stdin stdout -l <ocr_language> --dpi <n>`. Its input is a greyscale image upscaled 2×, sent as binary PGM on stdin. The run times out after 30 s. The output is tidied (trailing whitespace and blank lines removed, as the old script did) and goes to the clipboard as text. OCR reads the image **without** annotations. | [port] §6 | N |

### 1.7 IPC

| # | Decision | Refines | Kind |
|---|----------|---------|------|
| SH-29 | **An IPC reply comes after delivery** (file written, fd written and closed, clipboard set), never before ([consumers] L5). The clipboard is never forced. Every finished screenshot reaches `Skarn::on_screenshot_taken`, which the IPC area turns into the `screenshot-taken` event. | [consumers] R4 | N |
| SH-30 | **Limits.** One interactive screenshot at a time. One screenshot in flight per IPC connection. At most 2 non-interactive IPC screenshots per second per connection (token bucket, burst 2). At most 4 jobs queued for the worker. Beyond any of these the answer is `busy` or `rate-limited`. | [prior] §2.7 | N |

---

## 2. Architecture

### 2.1 Modules

| Path | Contents | Package |
|------|----------|---------|
| `src/screenshot/mod.rs` | `ScreenshotState` (jobs, limits, the worker handle, notification thumbnails), `impl Skarn { screenshot, screenshot_action, screenshot_cancel, screenshot_connection_closed, … }`, worker event handling, delivery (clipboard, notify, hook, reply) | S1.SHOT.2 (skeleton), .4, .7, .8, .10 |
| `src/screenshot/config.rs` | `ScreenshotConfig`, `PathTemplate` (the bind action is `skarn_ipc::Action::Screenshot`, IPC.1; S1 contract A1, A17) | S1.SHOT.2 |
| `src/screenshot/request.rs` | `ScreenshotId`, `FinishAction` (S1.SHOT.2); `ScreenshotRequest`, `ScreenshotTarget`, `Deliveries`, `Requester`, `ScreenshotDone`, `ScreenshotError`, `ErrorCode`, `ScreenshotTaken` (S1.SHOT.4) | S1.SHOT.2, .4 |
| `src/screenshot/freeze.rs` | `Still`, `FrozenView`, `Frozen`, `FrozenWindow`, `Skarn::screenshot_render_stills`, `render_scene_into`, the display format rule (SH-7), colour holds | S1.SHOT.4 |
| `src/screenshot/compose.rs` | `ExportGrid`, `export_grid`, `snap_region`, the GPU compose, strip readback (`Readback`) | S1.SHOT.4 |
| `src/screenshot/annotate.rs` | `Tool`, `Annotation`, `Shape`, `Annotations` (undo/redo), `ToPixels`, `rasterise`, `TextRaster` | S1.SHOT.3 |
| `src/screenshot/worker.rs` | `Worker`, `Job`, `WorkerEvent`, `WorkerOutput`, the thread body | S1.SHOT.3 |
| `src/screenshot/png.rs` | `RgbaImage`, `encode` | S1.SHOT.3 |
| `src/screenshot/save.rs` | `PathEnv`, `write_new`, `write_path`, `write_fd` | S1.SHOT.3 |
| `src/screenshot/ocr.rs` | `OcrPlan`, `preprocess`, `pgm`, `run`, `tidy` | S1.SHOT.3 |
| `src/screenshot/notify.rs` | the notification texts for each outcome (§13.1) | S1.SHOT.8 |
| `src/screenshot/tests.rs` | GPU tests (`#[ignore]`), golden tests | S1.SHOT.3/.4 |
| `src/screenshot/testdata/*.png` | annotation goldens | S1.SHOT.3 |
| `src/ui/screenshot/mod.rs` | `ScreenshotUi` (`impl Dialog`), phases, input | S1.SHOT.7 |
| `src/ui/screenshot/select.rs` | selection geometry: handles, hit testing, snapping through `compose::snap_region` | S1.SHOT.7 |
| `src/ui/screenshot/canvas.rs` | each output's elements: display copy, dim, border, handles, window highlight, size label, caret | S1.SHOT.7 |
| `src/ui/screenshot/layer.rs` | `AnnotationLayer`: the live tiny-skia raster, uploaded into an `ImportMem` texture and shown as a `PhysicalTexture` | S1.SHOT.7 |
| `src/ui/screenshot/toolbar.rs` | the toolbar card's layout | S1.SHOT.7 |
| `src/ui/kit/text_edit.rs` | `TextEdit`, `EditKey` | S1.SHOT.6 |
| `src/color/{mod,math}.rs`, `shaders/color.glsl`, `src/render/pipeline.rs` | `HdrToSdr`, `Rolloff`, `source_peak`, the `Conversion.tone` field, GLSL, push constant packing | S1.SHOT.1 |
| `src/portal/notify.rs` | the `skarn_notifier_v1` global and `Skarn::notify` | S1.SHOT.8 |
| `src/backend/render_elements.rs` | `PhysicalTexture`, `SkarnRenderElement::Physical`; `decoration_frame` made `pub(crate)` | S1.SHOT.4 |
| `src/backend/hdr.rs` | `OutputColor::hold`, `display_peak`, `content_decision`, `Skarn::set_color_hold` | S1.SHOT.5 |
| `portal/src/notify.rs` | the portal side: `Notify`, `ActionInvoked` | S1.SHOT.9 |

### 2.2 What runs where

| Thread | Work | Bound |
|--------|------|-------|
| Main loop (calloop) | Checking and accepting requests. Building scenes and submitting the renders of stills, display copies and composes (the same kind of work as the capture pass, `src/capture/render.rs:317-431`). The UI: input, layout, canvas elements, live annotation raster limited to dirty rectangles, text layout of the one text box being edited. Copying readback strips (≤ 8 MiB each, one per ready fence). Clipboard hand-off, notification events, replies. | No blocking call. No file I/O. No waiting on the GPU (fences are watched as calloop sources, like `capture_watch`, `render.rs:465-484`). |
| GPU (the one queue) | Renders and readbacks. The order is guaranteed by submission order and layout barriers (`src/render/offscreen.rs:6-10`). | — |
| Worker `skarn-screenshot` | Annotation raster at export resolution (with its own `TextRenderer`, loaded on first use), PNG encoding, file and fd writes, `mkdir`, OCR (spawn, write stdin, read, time out), notification thumbnails. | One job at a time, FIFO, at most 4 queued. |
| tesseract child | OCR | Killed after 30 s. |
| Portal process | `Notify` over D-Bus, and the actions. | — |

### 2.3 Life of a screenshot

```
accept ── non-interactive ──► Render ──► Readback ──► Worker ──► Deliver ──► done
   │                             ▲
   └─ interactive ──► Waiting ──► Shown (frozen, editing) ──► confirmed ─┘
                         │               │
                         └─── cancelled ─┴──► reply Err(cancelled), nothing delivered
```

* **accept** (`Skarn::screenshot`) checks policy, limits and arguments synchronously (§3.5) and gives an id.
* **Render** (same loop turn):
  * outputs: stills of the outputs involved (freeze.rs);
  * a window: its window scene;
  * the region is then cropped from the single still, or composed on the GPU (compose.rs).
* **Readback** watches the fences and copies strips into an `RgbaImage`.
* **Worker**: first the clipboard PNG, reported at once; then annotations, the file PNG, the file or fd, OCR and the thumbnail.
* **Deliver** (main loop): set the clipboard, notify, call `on_screenshot_taken`, reply.

The GPU textures of a job are dropped once its readback is copied. The display copies are dropped when the dialog closes.

### 2.4 State

```rust
// src/screenshot/mod.rs
pub struct ScreenshotState {
    config: ScreenshotConfig,                   // applied by apply_config on every (re)load
    next_id: u64,
    jobs: BTreeMap<ScreenshotId, Job>,          // accepted and not yet finished
    interactive: Option<ScreenshotId>,          // the one interactive screenshot (SH-30)
    buckets: HashMap<u64, TokenBucket>,         // per IPC connection: capacity 2, one token per 500 ms
    worker: Option<Worker>,                     // started on first use
    thumbnails: VecDeque<PathBuf>,              // the notification thumbnails kept (8)
}
struct Job {
    requester: Requester,
    request: RequestPlan,                       // target, cursor, freeze, resolved deliveries
    stage: Stage,                               // Waiting | Shown | Rendering | Readback(Readback) | Worker | Delivering
    stills: Vec<Still>,                         // until the readback is copied
    cancel: Arc<AtomicBool>,
    reply: Option<ScreenshotReply>,
    started: Instant,                           // the 60 s `timeout` (armed at accept or at confirmation)
    clipboard_set: bool,
    hdr_content: bool,
}
impl ScreenshotState {
    pub fn new(config: &ScreenshotConfig) -> ScreenshotState;
    pub fn apply_config(&mut self, config: &ScreenshotConfig);   // the next screenshot uses it; an open UI keeps its snapshot
}
// Crate-internal entry points, called by the UI, hooks and the event loop:
impl Skarn {
    pub(crate) fn screenshot_ui_prepare(&mut self, id: ScreenshotId) -> Result<(Vec<FrozenView>, Vec<FrozenWindow>), Cancel>;
    pub(crate) fn screenshot_ui_closed(&mut self, id: ScreenshotId);           // releases the colour holds
    pub(crate) fn screenshot_ui_answered(&mut self, id: ScreenshotId, outcome: ScreenshotOutcome);
    pub(crate) fn screenshot_outputs_changed(&mut self);                        // hooks.rs, output added or removed
    pub(crate) fn screenshot_session_locked(&mut self);                         // from the body of the hook on_lock_changed(true) (S1 contract A11)
    pub(crate) fn screenshot_worker_event(&mut self, event: WorkerEvent);       // the worker channel's callback
}
```

`Skarn::new` creates the state from `config.screenshot`. `Skarn::apply_config` (`src/backend/apply.rs:238-260`, next to `self.capture.set_policy`)
calls `self.screenshot.apply_config(&config.screenshot)`.

---

## 3. The capture interface (what the IPC area calls)

### 3.1 API

```rust
// src/screenshot/mod.rs
impl Skarn {
    /// Takes a screenshot. Errors found before anything is done come back as `Err` at once, and
    /// `reply` is then dropped without being called. Otherwise `reply` is called exactly once,
    /// from the main loop, after delivery (SH-29) or when the screenshot failed or was cancelled.
    pub fn screenshot(&mut self, request: ScreenshotRequest, reply: Option<ScreenshotReply>)
        -> Result<ScreenshotId, ScreenshotError>;

    /// The `screenshot` action. `run_action`'s `screenshot` arm (SHOT.4, S1 contract A17, A22)
    /// calls it for a bind (`Requester::Bind`, `reply` None) and for the IPC `action` method
    /// (`Requester::Ipc` built from the admitted peer, so the peer's policy applies, §15; `reply`
    /// completes the IPC job with `ActionReply { screenshot: Some(done.info()) }`). Deliveries come
    /// from `[screenshot]` overridden by the action's booleans (§3.4 first row). Errors at accept
    /// are returned (and, for binds, logged and notified when `[screenshot] notify` is on); later
    /// ones go to `reply` as for `screenshot`.
    pub fn screenshot_action(&mut self, spec: &skarn_ipc::action::ScreenshotAction, requester: Requester,
                             reply: Option<ScreenshotReply>) -> Result<ScreenshotId, ScreenshotError>;

    /// Cancels `id` in any stage: the UI closes (no answer to anyone else), GPU work finishes
    /// but is discarded, and the worker drops the job at its next stage boundary, removing its
    /// temporary file. `reply` gets `Err(cancelled)`. Nothing is delivered after this.
    pub fn screenshot_cancel(&mut self, id: ScreenshotId);

    /// An IPC connection closed: its screenshots are cancelled and its rate-limit state dropped.
    pub fn screenshot_connection_closed(&mut self, connection: u64);

    /// Whether the interactive tool is up (or waiting to be shown), and for which request.
    pub fn screenshot_interactive(&self) -> Option<ScreenshotId>;
}

pub type ScreenshotReply = Box<dyn FnOnce(&mut Skarn, Result<ScreenshotDone, ScreenshotError>)>;
```

### 3.2 Types

```rust
// src/screenshot/request.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScreenshotId(pub u64);                 // from 1, never reused while Skarn runs

#[derive(Clone, Debug, PartialEq)]
pub enum ScreenshotTarget {
    /// Skarn's interactive tool; `start` chooses what is preselected.
    Interactive(InteractiveStart),
    /// A rectangle of the global logical layout (the IPC's `region`); must intersect an output.
    Region(Rectangle<i32, Logical>),
    /// An output by connector name.
    Output(String),
    /// `Skarn::focused_output()` (wm area, §20), else the output under the pointer.
    FocusedOutput,
    /// A window by its ext-foreign-toplevel identifier (= the IPC window id).
    Window(String),
    /// `Skarn::focused_window()` (`src/input.rs`), a popup counting for its window.
    FocusedWindow,
    /// Every output in the global layout, black between them.
    AllOutputs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InteractiveStart {
    #[default]
    Region,        // nothing selected; drag to select
    Output,        // the focused output selected
    Window,        // window snap on; the focused window's rectangle preselected when there is one
    AllOutputs,    // everything selected
}

#[derive(Debug, Default, PartialEq)]
pub enum SaveTarget {
    #[default]
    No,
    /// `[screenshot] path`, formatted with the time of the capture, never overwriting.
    Template,
    /// An absolute path the caller chose (IPC). Overwrites only with `overwrite`.
    Path { path: PathBuf, overwrite: bool },
}

#[derive(Debug, Default)]
pub struct Deliveries {
    pub save: SaveTarget,
    pub clipboard: bool,
    pub notify: bool,
    /// The PNG is written here and the fd closed (IPC, received through SCM_RIGHTS). A pipe,
    /// a socket or a regular file; written with `O_NONBLOCK` and poll, 10 s per stall.
    pub fd: Option<OwnedFd>,
    /// S1 contract A17: return the pixels (RGBA8, straight alpha) in `ScreenshotDone::pixels` and deliver
    /// nothing else; regions of at most 64 × 64 pixels only (the IPC's `pick-color`), else `invalid-region`.
    pub memory: bool,
}

#[derive(Debug)]
pub struct ScreenshotRequest {
    pub target: ScreenshotTarget,
    /// Draw the pointer. `None`: `[screenshot] cursor`.
    pub cursor: Option<bool>,
    /// Interactive only: freeze the screen. `None`: `[screenshot] freeze`.
    pub freeze: Option<bool>,
    /// `None`: as a bind would, from `[screenshot] save/clipboard/notify`.
    pub deliveries: Option<Deliveries>,
    pub requester: Requester,
    /// Window targets only (the IPC's `decorations`, S1 contract A36): the frame, Skarn's titlebar
    /// and border included, instead of the client area; `invalid-params` with any other target.
    pub frame: bool,
    /// The IPC's `hide_caller` (A36): surfaces of Wayland clients whose credentials pid is this are
    /// left out of output, region and all-outputs stills (XWayland clients are not matched).
    pub hide_pid: Option<i32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Requester {
    /// The user's own key press ([binds]).
    Bind,
    /// An IPC peer, filled in by the IPC area after admission (§15).
    Ipc(IpcPeer),
}

#[derive(Clone, Debug, PartialEq)]
pub struct IpcPeer {
    pub connection: u64,
    pub pid: Option<i32>,
    /// `/proc/<pid>/comm`, shown in the UI's toolbar and logged.
    pub program: Option<String>,
    /// Always `ClientClass::Regular` for admitted peers; anything else is refused (§15).
    pub class: crate::capture::policy::ClientClass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishAction { Done, Copy, Save, Ocr }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardContent { Image, Text }

#[derive(Clone, Debug, PartialEq)]
pub struct ScreenshotDone {
    pub id: ScreenshotId,
    /// Who asked (S1 contract A17: the event names the IPC peer).
    pub requester: Requester,
    /// What was captured, resolved (a focused-window target names the window).
    pub target: TakenTarget,
    /// When it finished, on the IPC's clock (02's `time_ms`).
    pub time_ms: u64,
    /// `Done` for non-interactive requests; what the user chose otherwise.
    pub action: FinishAction,
    /// The PNG's pixel size, and the pixels per logical pixel it was taken at.
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    /// What was captured, in the global logical layout (a window: its geometry then).
    pub region: Rectangle<f64, Logical>,
    pub path: Option<PathBuf>,
    /// The size of the PNG written to the file or the fd (0 for OCR without saving).
    pub bytes: u64,
    pub clipboard: Option<ClipboardContent>,
    /// The OCR text (also on the clipboard), tidied (§12).
    pub text: Option<String>,
    /// Some pixel came from an HDR source (rolled off, or clipped with `tone_mapping = "clip"`).
    pub hdr_content: bool,
    /// The pixels, for `Deliveries::memory` (S1 contract A17).
    pub pixels: Option<Vec<u8>>,
}

/// S1 contract A17, A21: the one error enum is the IPC's (`skarn_ipc::ErrorCode`, kebab-case on the
/// wire); the codes of §3.5 are its variants, and a bad request is `InvalidParams` (03 no longer has
/// an `ErrorCode` or an `InvalidRequest` of its own).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenshotError { pub code: skarn_ipc::ErrorCode, pub message: String }

#[derive(Clone, Debug, PartialEq)]
pub enum TakenTarget { Region(Rectangle<i32, Logical>), Output(String), Window(String), AllOutputs }

/// What `Skarn::on_screenshot_taken` gets (hooks.rs, SH-29): `ScreenshotDone` without `text` and
/// `pixels` (`ScreenshotDone::taken()`), so the `screenshot-taken` event has every field of
/// `ScreenshotInfo` (S1 contract A17). No fds, no pixels, no OCR text.
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenshotTaken {
    pub id: ScreenshotId,
    pub requester: Requester,               // Bind | Ipc(IpcPeer)
    pub action: FinishAction,
    pub target: TakenTarget,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub region: Rectangle<f64, Logical>,
    pub path: Option<PathBuf>,
    pub bytes: u64,
    pub clipboard: Option<ClipboardContent>,
    pub hdr_content: bool,
    pub time_ms: u64,
}

impl ScreenshotDone {
    pub fn taken(&self) -> ScreenshotTaken;
    /// The wire object (02 §15.2 as merged by A17), `text` included.
    pub fn info(&self) -> skarn_ipc::model::ScreenshotInfo;
}
impl ScreenshotTaken {
    /// The wire object with `text: None`, for the event.
    pub fn info(&self) -> skarn_ipc::model::ScreenshotInfo;
}
```

### 3.3 Targets

| Target | Rendered from | Pixels | Alpha | Cursor over it | Errors at accept |
|--------|---------------|--------|-------|----------------|------------------|
| `Output(name)`, `FocusedOutput` | a still of that output | its native resolution, upright (`SourceGeometry::output`, `src/capture/geometry.rs`) | opaque, RGB PNG | when on it | `no-such-output`, `no-outputs` |
| `Region(r)` | stills of the outputs `r` intersects, composed (§4.4) | export grid (SH-17) | opaque | when inside | `invalid-region` (empty, or no output under it) |
| `AllOutputs` | stills of every output, composed over the bounding box | largest scale, lowered to fit | opaque (black gaps) | when on an output | `no-outputs` |
| `Window(id)`, `FocusedWindow` | `window_scene` with its X11 companions (`scene.rs:176-216, 336-364`), `SourceGeometry::toplevel` | the window's content scale (`geometry::toplevel_scale`) | RGBA, straight alpha | when over it (never for a minimized window) | `no-such-window` |
| `Interactive(start)` | stills of every output at `prepare` (freeze) or at confirmation (no freeze), then as `Region` | export grid | opaque | per config/request | `busy` (one already up or waiting), `locked` |

### 3.4 Deliveries and their defaults

| Requester, `deliveries` | Save | Clipboard | Notify | Fd |
|-------------------------|------|-----------|--------|----|
| Bind, or IPC with `deliveries: None` | `[screenshot] save` (Template) | `[screenshot] clipboard` | `[screenshot] notify` | — |
| IPC with `deliveries: Some(d)` | `d.save` | `d.clipboard` | `d.notify` | `d.fd` |

* A non-interactive request with nothing to deliver (no save, no clipboard, no fd) is `invalid-params`. For a
  bind whose `[screenshot] save` and `clipboard` are both off, nothing is captured; the bind logs "nothing to
  deliver" and notifies when `notify` is on.
* For an interactive request, the deliveries apply to **Done** (Enter or ✓). **Copy**, **Save** and **OCR** always do only what they say:
  * Copy: clipboard, plus Done's save when `copy_saves` is on (default true, S1 contract A19).
  * Save: the template, or `d.save` when that is a path.
  * OCR: text on the clipboard, plus the image saved when `ocr_save` is on (default true, A19).
  * All three notify as `notify` says.
  * `d.fd`, when given, also receives the PNG for Done, Copy and Save.
* A bind's table form overrides single keys (`{ screenshot = { target = "focused-output", clipboard = false } }`, §14.2).

### 3.5 Errors

| Code (IPC) | When | Stage |
|------------|------|-------|
| `capture-denied` | a non-interactive IPC request under `[capture] clients = "portal"`, or a peer that is not `Regular` | accept |
| `busy` | an interactive screenshot is up or waiting; the connection already has one in flight; the worker queue is full | accept |
| `rate-limited` | the connection's token bucket is empty (non-interactive IPC only) | accept |
| `locked` | the session is locked (lock area), or it locked while the UI was up | accept / later |
| `session-inactive` | Skarn's session is on another VT (`backend.session.is_active()` is false) | accept |
| `no-outputs` | no output in the space | accept |
| `no-such-output` / `no-such-window` | unknown name or identifier; no focused window | accept |
| `invalid-region` | empty, or intersecting no output; the confirmed selection is empty | accept / confirm |
| `invalid-params` | nothing to deliver; `save.path` not absolute, longer than 4096 bytes, or containing NUL | accept |
| `cancelled` | the user pressed Esc or ✕; `screenshot_cancel`; the connection closed | later |
| `outputs-changed` | outputs changed while the UI was up (SH-25) | later |
| `render-failed` | an offscreen texture, a render or a readback failed (the `VulkanError` is in the message) | later |
| `encode-failed` | PNG encoding failed | worker |
| `write-failed` | mkdir, write or rename failed, or 999 names were taken (the path and OS error are in the message) | worker |
| `file-exists` | `save.path` exists and `overwrite` is false | worker |
| `fd-write-failed` | the fd write failed, or stalled for more than 10 s | worker |
| `ocr-unavailable` | `ocr_command` not found (spawn `ENOENT`) | worker |
| `ocr-failed` | tesseract exited non-zero (first stderr line in the message), or timed out | worker |
| `timeout` | a non-interactive job, or an interactive one after confirmation, took more than 60 s | any |

Partial success is reported by the most important failure. For example, clipboard set but the save failed gives
`write-failed`; the clipboard stays set and the notification says what happened.

### 3.6 Timing

| Step | When | Cost (estimates, not measured) |
|------|------|-------------------------------|
| Scene and still render | inside `screenshot()` for non-interactive requests; inside `Dialog::prepare` for interactive ones | CPU ~1–3 ms per output (scene build as the capture pass); GPU < 1 ms per 4K still |
| What the image shows | every client commit handled before the IPC request line was read, or the key press was handled; the pointer where it was then | — |
| Readback | the fences of the strips signal after the render; one strip is copied per loop turn it becomes ready | ≤ 8 MiB `memcpy` per strip, ~1–2 ms |
| Clipboard | as soon as the worker has the fast PNG | 4K: ~50–150 ms |
| File | after the configured-level encode and the write (the HDD may have to spin up) | 4K `balanced`: ~0.3–1 s, plus disk |
| OCR | worker, after the fast PNG | seconds |
| Reply and `on_screenshot_taken` | after everything the request asked for is done | — |

For interactive requests the clock starts at confirmation. The UI disappears on the first frame after
confirmation; export and delivery then run in the background.

### 3.7 Cancellation

* `screenshot_cancel(id)`, `screenshot_connection_closed(conn)`, Esc or ✕, outputs changing and locking all end a
  job the same way:
  * the UI is closed through `Ui::cancel`, or through `Ui::remove_owner` when the requester is gone;
  * in-flight fences are left to finish, and their results dropped;
  * the job's `Arc<AtomicBool>` cancel flag is set;
  * the worker checks the flag before annotating, before each encode, before writing, before spawning OCR,
    and every 100 ms while waiting for tesseract, which is then killed;
  * a temporary file is removed;
  * the reply gets `Err(cancelled)` (or `outputs-changed` / `locked`).
* A job whose file has already been renamed into place is not undone. A cancel that arrives after that point
  is ignored, and the job completes.

### 3.8 JSON mapping

> **Contract (A17).** Replaced: the wire is the IPC's (02 §4, §15), with the fields below.

Request, the IPC method `screenshot` (every field but `target` optional):

```json
{"id":7,"method":"screenshot","params":{
 "target":"interactive" | "focused-output" | "focused-window" | "all-outputs"
        | {"output":"DP-1"} | {"window":"<identifier>"}
        | {"region":{"x":100,"y":100,"width":801,"height":601}},
 "edit":false,
 "cursor":true,
 "freeze":true,
 "save":"none" | "config" | {"file":"/abs/file.png","overwrite":false},
 "clipboard":false,
 "notify":false,
 "decorations":false,
 "hide_caller":false,
 "fd":false}}
```

* `edit: true` with `focused-output`, `focused-window` or `all-outputs` opens the editor with that preselected
  (`InteractiveStart::Output`, `Window`, `AllOutputs`); with any other target it is `invalid-params`.
* `save` defaults to `"config"` (the `[screenshot] path` template) without `fd` and to `"none"` with it; `clipboard`
  and `notify` default to false. The method always carries its deliveries (`deliveries: Some(..)`); the bind
  behaviour of §3.4's first row is the `screenshot` **action** (`{"method":"action","params":{"screenshot":
  "focused-window"}}`), which runs `screenshot_action` with the peer as requester.
* `fd: true`: the fd sent with this line (`SCM_RIGHTS`) receives the PNG. Without a received fd the request is
  `invalid-params`.
* A non-interactive request with nothing to deliver is `invalid-params` (§3.5, S1 contract A21).
* `decorations: true` (window targets only, else `invalid-params`) sets `ScreenshotRequest::frame`; `hide_caller: true`
  sets `hide_pid` to the peer's pid (S1 contract A36).
* The `action` method's reply to a `screenshot` action is the same `{"screenshot": …}` object, sent when the screenshot
  is delivered (the arm answers `Pending`, S1 contract A17); a bind gets no reply.

Reply, after delivery:

```json
{"id":7,"ok":{"screenshot":{"id":12,"action":"done","width":1202,"height":902,"scale":1.5,
  "target":{"region":{"x":100,"y":100,"width":801,"height":601}},
  "region":{"x":100.0,"y":100.0,"width":801.333,"height":601.333},
  "path":"/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png","bytes":812345,
  "clipboard":"image","text":null,"hdr_content":false,
  "requester":{"ipc":{"pid":4711,"program":"skarn"}},"time_ms":81234950}}}
{"id":7,"error":{"code":"capture-denied","message":"[capture] clients = \"portal\": only interactive screenshots"}}
```

Event, to subscribers of the IPC's `capture` topic for every finished screenshot (none for cancelled or failed
ones), with `text` always `null`:

```json
{"event":"screenshot-taken","screenshot":{"id":12,"action":"done", … ,"text":null, … }}
```

CLI: 02 §17.6 (`skarn msg screenshot [TARGET] [--edit] [--cursor] [-o FILE|-] [--save] [--clipboard] [--notify]`;
`skarn msg screenshot region 0,0 800x600 -o - | satty -f -` works).

---

## 4. Rendering the image

### 4.1 Stills

```rust
// src/screenshot/freeze.rs
/// One output as a screenshot took it: what the file gets.
pub(crate) struct Still {
    pub output: WeakOutput,
    pub name: String,
    pub area: Rectangle<i32, Logical>,   // in the global layout, when it was taken
    pub scale: f64,
    pub size: Size<i32, Physical>,       // native resolution, upright (SourceGeometry::output)
    pub texture: VulkanTexture,          // Abgr8888, sRGB (tone-mapped), opaque
    pub hdr_content: bool,               // an HDR surface was in the scene
}

/// One output as the screen showed it, for the frozen screen (§5).
pub(crate) struct FrozenView {
    pub name: String,
    pub area: Rectangle<i32, Logical>,
    pub texture: VulkanTexture,          // the display copy, or a clone of the still's texture (SH-7)
    pub description: ImageDescription,  // the description of the state it was drawn in
    pub id: Id,                          // the canvas element's id, stable while the UI is up
}

/// A window's rectangles when the screen was frozen, front to back (interactive window snap).
pub(crate) struct FrozenWindow {
    pub identifier: Option<String>,     // its ext-foreign-toplevel identifier, when listed
    pub frame: Rectangle<i32, Logical>, // with Skarn's decoration (the client area without one)
    pub client: Rectangle<i32, Logical>,
}

pub(crate) struct Frozen {
    pub stills: Vec<Still>,
    pub views: Vec<FrozenView>,           // empty unless asked for
    pub windows: Vec<FrozenWindow>,
    pub taken: std::time::SystemTime,     // for the file name (formatted on the worker)
}

impl Skarn {
    /// Renders the stills of `outputs` (the pointer in them iff `cursor`) and, with `views`, their
    /// display copies, on the primary GPU, in this loop turn. Returns once everything is submitted.
    pub(crate) fn screenshot_render_stills(&mut self, outputs: &[Output], cursor: bool, views: bool)
        -> Result<Frozen, ScreenshotError>;
}

/// Draws `scene` (with the pointer iff `paint_cursors`) whole, into a new offscreen texture of
/// `fourcc` and `size`, with elements built at `scale`, in the renderer's current colour state.
pub(crate) fn render_scene_into(renderer: &mut VulkanRenderer, scene: &CaptureScene, paint_cursors: bool,
    fourcc: Fourcc, size: Size<i32, Physical>, scale: Scale<f64>) -> Result<(VulkanTexture, SyncPoint), VulkanError>;
```

`render_scene_into` creates the texture with `Offscreen::create_buffer` (`src/render/offscreen.rs:117`). It binds
the texture and renders `scene.elements(paint_cursors)` with a new `OutputDamageTracker::new(size, scale,
Transform::Normal)` at age 0, over `scene.clear()`, as `SceneView::update` does (`src/capture/views.rs:269-305`).

`screenshot_render_stills` does the following, in order:

1. It returns `session-inactive` unless `backend.session.is_active()`, and `render-failed` without a primary
   device. Everything is drawn on the primary node's renderer, as window captures are (`render.rs:645-663`).
2. It builds the `CapturePointer` exactly as the output hook does (`render.rs:373-379`), and saves
   `renderer.output_color()`.
3. For each output:
   1. Take the geometry: `SourceGeometry::output(area.loc, mode.size, transform, scale)`.
   2. Put the renderer in the **still state**: `OutputColorState { hdr_to_sdr: tone(output), ..OutputColorState::SDR }`,
      where `tone(output)` is `HdrToSdr::Clip` when `tone_mapping = "clip"`, else
      `Rolloff { knee: tone_mapping_knee, peak_cap: cap }`. `cap` is `tone_mapping_peak` when that is > 0, else
      `surface.color.display_peak()` (§6.3).
   3. Build `scene::output_scene(..)`. It returns `CaptureScene` with the new `hdr_content()` accessor (§4.7).
   4. Draw the still into `Abgr8888`.
   5. With `views`, take `(state, fourcc) = display_target(&surface.color, renderer.offscreen_formats())` (SH-7). If the
      still can double as the display copy, the view is a clone of the still's texture. Otherwise put the renderer
      in `state` and draw the view from the **same scene** into `fourcc` (SH-6).
   6. Keep the scene (an `Rc`) until every fence of its renders is readable: one `capture_keep` per fence
      (`render.rs:438-458`, made `pub(crate)`). Client buffers are released only after the GPU has read them.
4. It restores the saved colour state and collects the `FrozenWindow`s: `space.elements().rev()`, each window's
   `space.element_geometry` as `client`, and as `frame` the rectangle `decoration_frame` computes
   (`src/backend/render_elements.rs:660-668`: `frame_layout_for` plus the client geometry), made `pub(crate)`.

```rust
/// The state the screen shows `color`'s output in, and the offscreen fourcc that holds it
/// without losing precision (SH-7).
pub(crate) fn display_target(color: &OutputColor, offscreen: &[Fourcc]) -> (OutputColorState, Fourcc) {
    let state = color.state;
    let wanted = if state.is_hdr() {
        Fourcc::Abgr16161616f
    } else if matches!(color.sdr_format, Fourcc::Abgr2101010 | Fourcc::Argb2101010
                                        | Fourcc::Xbgr2101010 | Fourcc::Xrgb2101010) {
        Fourcc::Abgr2101010
    } else {
        Fourcc::Abgr8888
    };
    let fourcc = [wanted, Fourcc::Abgr16161616f, Fourcc::Abgr8888]
        .into_iter().find(|f| offscreen.contains(f)).unwrap_or(Fourcc::Abgr8888);
    (state, fourcc)
}
/// The still doubles as the display copy (SH-7).
fn shares(state: &OutputColorState, fourcc: Fourcc, hdr_content: bool) -> bool {
    !state.is_hdr() && state.sdr_transfer == SdrTransfer::Gamma22 && !hdr_content && fourcc == Fourcc::Abgr8888
}
```

On the user's DP-1 (`hdr = "on"`, 3840×2160 at 1.5, `~/.config/skarn/config.toml`), freezing makes:
* a 33 MB `Abgr8888` still;
* a 66 MB `Abgr16161616f` display copy.

Both are rendered in the same loop turn.

### 4.2 Windows

For `Window(id)` or `FocusedWindow`:
* `capture.toplevel(id)` finds the window;
* `window_place` gives its place (`src/capture/mod.rs:421-436`; the workspace area extends it to windows on
  hidden workspaces, §20);
* its scale comes from `window_scale`;
* its geometry is `SourceGeometry::toplevel(place.area, scale, max_side)`.

`scene::window_scene` gets the X11 companions (`scene.rs:336-364`), and the pointer when it is over the window and
the window is not minimized. The scene is drawn into `Abgr8888` in the still state (with its tone mapping) over
transparent, and read back whole (§4.5). Those window helpers become `pub(crate)` (`mod.rs:395, 421, 440`).

### 4.3 The export grid

```rust
// src/screenshot/compose.rs
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridOutput { pub area: Rectangle<i32, Logical>, pub scale: f64 }

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExportGrid {
    pub scale: f64,                    // pixels per logical pixel
    pub anchor: usize,                 // index into the outputs, whose grid this is
    pub left: i32, pub top: i32,       // the image's corner in the anchor's pixels (may be < 0 or past its edge)
    pub size: Size<i32, Physical>,     // the image
    pub lowered: bool,                 // the scale was lowered to fit max_side: nothing is 1:1
}

/// The grid a region of the global layout is exported on (SH-17). `max_side` is
/// `min(renderer.max_target_side(), 16384)`.
pub fn export_grid(region: Rectangle<f64, Logical>, outputs: &[GridOutput], max_side: i32)
    -> Result<ExportGrid, ErrorCode>;

/// `region` with its edges moved onto the export grid (the interactive selection is kept snapped).
pub fn snap_region(region: Rectangle<f64, Logical>, outputs: &[GridOutput], max_side: i32)
    -> Option<Rectangle<f64, Logical>>;
```

The algorithm is normative, and its unit tests pin every step:

1. `I` = the outputs whose area has a non-empty intersection with `region` (f64). If `I` is empty, or the region
   is narrower or lower than one logical pixel: `InvalidRegion`.
2. `s` = the largest scale in `I`. The anchor `A` is the output in `I` with scale `s` and the largest
   intersection area; ties go to the lower index (space order).
3. If `max(region.w, region.h) × s > max_side`: `s = max_side / max(region.w, region.h)` and `lowered = true`.
4. `px(v, o) = round_half_away_from_zero((v − o) × s)`, with `o` the anchor's origin on that axis.
   * `left = px(region.x, A.x)`, `right = px(region.x + region.w, A.x)`, and the same for top and bottom.
   * `size = (right − left, bottom − top)`; each side must be ≥ 1, else `InvalidRegion`.
5. The snapped region is `A.loc + (left, top) / s`, of size `size / s`.

Worked example (the user's DP-1: area 2560×1440 at scale 1.5; an IPC region `{x:100, y:100, width:801,
height:601}`):
* `left = round(150) = 150`, `right = round(1351.5) = 1352`, so the width is 1202;
* likewise the height is 902;
* the image is cropped from pixels (150, 150) to (1352, 1052) of the still, 1:1.

Two outputs: DP-1 at (0,0) at 1.5 and HDMI-A-1 at (2560,0), 1920×1080 at 1.0. For the region (2400,200) 400×300:
* `s = 1.5`, and the anchor is DP-1 (the only output at 1.5);
* `left = 3600`, width 600, top 300, height 450;
* DP-1's still lands at x = −3600, 1:1;
* HDMI's still lands at x = round((2560 − 0) × 1.5) − 3600 = 240, 2880 pixels wide: scaled 1.5×, bilinear.

### 4.4 Cropping and composing

* **Single output, not lowered** (`I` has one output, which is then the anchor): nothing is rendered. The
  readback (§4.5) reads the rectangle (`left`, `top`, `size`) of that still. Bit-exact.
* **Otherwise**, compose on the GPU:
  * Target: a new `Abgr8888` texture of `size`, the renderer in `OutputColorState::SDR` (the stills are sRGB, so
    their draws are passthroughs), a new `OutputDamageTracker::new(size, 1.0, Normal)` at age 0, cleared to
    opaque black.
  * For each output of `I`, in space order front to back, one element
    `SkarnRenderElement::Physical(ColorManaged::new(PhysicalTexture::new(..), SDR_SRGB, &SDR))` (§8.6) drawing
    its whole still onto the physical rectangle:
    * `x = round((o.area.x − A.area.x) × s) − left` (the same for y);
    * `w = round(o.size.w × s / o.scale)` (the same for h).

    For the anchor this is exactly (−left, −top, still size): 1:1, bit-exact unless `lowered`.
  * The sampler's filters do the rest: linear when scaling up, as for mirrors.
  * `AllOutputs` is this with `region` = the bounding box of every output.

The PNG's `scale` and `region` in the reply are `s` and the snapped region.

### 4.5 Readback

```rust
// src/screenshot/compose.rs
/// A texture region coming back to the CPU in strips (SH-18).
pub(crate) struct Readback {
    job: ScreenshotId,
    texture: VulkanTexture,               // kept until every strip is copied
    image: RgbaImage,                     // premultiplied RGBA8, rows packed, filled strip by strip
    strips: Vec<Strip>,                   // outstanding
}
struct Strip { rows: std::ops::Range<u32>, mapping: VulkanTextureMapping, source: RegistrationToken }
pub const STRIP_BYTES: usize = 8 << 20;
```

* Rows per strip: `max(1, STRIP_BYTES / (width × 4))`.
* Every strip is submitted at once, with `renderer.copy_texture_async(&texture, strip_rect, Fourcc::Abgr8888)`
  (`src/render/export.rs:409-428`). The fourcc must be the texture's own (`export.rs:202`), and `R8G8B8A8_UNORM` is
  R, G, B, A in memory: tiny-skia's layout.
* Each fence gets a `Generic` source, as in `capture_watch`. When it is readable, `map_texture` does not wait
  (`export.rs:483-490`), and the rows are copied into `image`. That is one copy per event, never more than
  8 MiB.
* When the last strip is in, the job goes to the worker (§9) and the texture is dropped.
* A fence that cannot be watched is waited for, as `capture_watch` does.
* Any `VulkanError` fails the job with `render-failed`.

### 4.6 What is and is not in the image

| In | Not in |
|----|--------|
| every window on the outputs, with Skarn's decorations and rounded corners as the display draws them | Skarn's overlays: the screenshot UI, the portal pickers and dialogs, the colour picker, the sharing indicator, the debug strip (overlay.rs) |
| layer surfaces of every layer (the bar, toasts, the wallpaper), the fullscreen window and its dialogs | the pointer, unless `cursor` |
| a drag icon, as content (`scene.rs:153-160`) | windows on hidden workspaces, minimized windows (except with the window target) |
| HDR content, tone-mapped (§6) | anything the display shows only through a plane without an element; nothing does today, since captures draw what the elements are |

### 4.7 Changes to existing capture code

| File | Change | Why |
|------|--------|-----|
| `src/capture/scene.rs` | `CaptureScene` gains `hdr_content: bool` and `pub fn hdr_content(&self) -> bool`. `output_scene` stores `content.hdr_content` instead of discarding it (`:162` `let (elements, clear, _)`); `window_scene` sets it when any surface's description `is_hdr()` (`window_elements`, `:299-316`). | SH-7 sharing and `ScreenshotDone::hdr_content` |
| `src/capture/render.rs` | `capture_keep` and `fence_fd` become `pub(crate)` (`:438`, `:1322`) | Freeze and compose keep scenes the same way |
| `src/capture/mod.rs` | `capture_geometry`, `window_place`, `window_scale` and `capture_max_side` become `pub(crate)` (`:395`, `:421`, `:440`, `:458`) | Window target |
| `src/backend/render_elements.rs` | `decoration_frame` becomes `pub(crate)`. New `PhysicalTexture` element and `SkarnRenderElement::Physical` variant (§8.6) | Window snap; frozen pictures and annotation layers |

---

## 5. The frozen screen

### 5.1 How it is drawn

The screenshot dialog's `output_elements(output, …)` returns, front to back (§7.6 has the whole list):

```
… canvas: caret, size label, handles, border, window highlight, dim …
annotation layer            SkarnRenderElement::Physical  (tagged SDR_SRGB, translucent)
frozen picture              SkarnRenderElement::Physical  (tagged view.description, opaque)
```

* The frozen picture is `PhysicalTexture::new(view.id, renderer.context_id(), view.texture, (0,0) + texture
  size, opaque = true)`, wrapped as `ColorManaged::new(.., view.description, output_color)`.
* Its physical rectangle is the texture's own size at the output's top-left corner. It lands exactly on the pixels
  it was rendered for at any fractional scale; a logical size could not express every pixel width at 1.5, for
  example 2560 px is 1706.67 logical.
* On the output it was taken on, in the state it was taken in, the conversion is the identity
  (`OutputColorState::is_passthrough`, `src/color/mod.rs:315-330`). The display shows the same PQ, 10-bit or
  8-bit values it showed before.
* Its opaque region is the whole output, so `OutputDamageTracker` culls every client element under it. Its
  commit never changes, so after the first frame an idle UI damages nothing.

### 5.2 Scanout, frame callbacks, VRR

* While the UI is up, every output's frame contains the frozen picture. `PhysicalTexture` offers no underlying
  storage, so `DrmCompositor` composites into the swapchain; a fullscreen game is not scanned out meanwhile.
* The pointer stays a `Kind::Cursor` element on the cursor plane (`surface.rs:597-613`).
* The client elements under the picture are skipped, so their surfaces lose their primary scanout output, and
  with it their full-rate frame callbacks (`update_primary_scanout_output`). A game or a video under a frozen
  screen slows to the throttled rate. That is intended.
* On the first frame after the UI closes the frozen picture is gone and the next `render_frame` puts the
  fullscreen window back on the primary plane.
* VRR is unchanged: `vrr::apply` looks at the fullscreen window, not at overlays (`surface.rs:587`).

### 5.3 HDR outputs and `hdr = "auto"` (SH-9)

```rust
// src/backend/hdr.rs — OutputColor gains:
/// The screenshot tool shows a frozen picture of this output: no content-driven colour change
/// (the `hdr = "auto"` switch and its timer, adopted fullscreen metadata) until it is released.
pub hold: bool,
/// The peak the display can show, cd/m², for tone-mapping screenshots (SH-15): the configured or
/// EDID maximum luminance (`display_metadata`) while in HDR mode, else `DEFAULT_MAX_LUMINANCE`.
pub fn display_peak(&self) -> f32;

impl Skarn {
    /// Sets or clears `hold` on the outputs named (every output of the primary device if empty). A
    /// release schedules a repaint, after which `update_auto_hdr` decides as usual.
    pub(crate) fn set_color_hold(&mut self, outputs: &[String], hold: bool);
}
```

* `update_auto_hdr` (`hdr.rs:1166`) returns at once when `surface.color.hold`, before it arms or cancels the timer
  and before any request. `auto_hdr_expired` (`hdr.rs:1305`) returns at once when `hold`.
  `metadata_timer_expired` goes through `update_auto_hdr` and is covered too.
* `hdr_content` and `set_fullscreen_content` are still recorded after every render
  (`surface.rs:930-931`), so the first decision after the release sees the present content.
* Explicit requests are not held: `toggle-hdr` (`src/backend/apply.rs:305`), a config reload (`apply.rs:425`) and
  hotplug. The frozen picture is tagged, so the shader converts it into the new state (a PQ picture on a
  now-SDR output is clipped at reference white, as any PQ content would be).
* The hold is set in `prepare` for every frozen output and cleared in `Dialog::closed`, which runs however the
  dialog ends (`src/ui/mod.rs`, `UiCommand::Closed`).

### 5.4 Other events while frozen

| Event | Effect |
|-------|--------|
| VT switch away and back | The modal manager's `reshown` (`ui/mod.rs:947-955`). The textures survive (Vulkan memory is not lost on a DRM pause). |
| An output added or removed, or its mode, scale, transform or position changed | The UI is cancelled with `outputs-changed`. `on_output_added`/`on_output_removed` call `screenshot_outputs_changed()`; `Dialog::refresh` (every `TICK` = 250 ms) compares `(name, area, scale, transform, mode)` with the freeze. |
| Session locked (lock area hook) | Cancelled with `locked` before the lock surface is shown. |
| A client maps, closes or commits | Nothing visible. The frozen picture covers it; window snap uses the frozen list. |
| A portal dialog is asked for | It waits in the modal manager's queue (`MAX_MODALS`), as behind any dialog. |
| `stop-sharing` | Unrelated: screenshots are not capture sessions. |

---

## 6. Tone mapping (SH-14 … SH-16)

> **Contract (U3, A18).** This section replaces the draft's BT.2390 design, which mapped the content's peak onto
> reference white and so dimmed HDR paper white to 0.78 linear (0.89 encoded). The user chose "white stays white":
> SDR surfaces bit-exact, HDR surfaces with the identity below a knee and a roll-off above it that brings the
> content's peak to 1.0.

### 6.1 The curve

It is applied per surface, to surfaces whose description `is_hdr()` (`src/color/mod.rs:198`: PQ, HLG, extended
linear or sRGB, or any curve tagged with a luminance range above its reference white). It works on
m = max(R, G, B) in cd/m², in the source's primaries, right after the decode (`rgb = decode(…) * params.z`,
`shaders/color.glsl:156`), and scales the RGB triple by one factor, which keeps hue and saturation in linear light;
the triple is then converted to the target primaries and clipped per channel, as today.

With
* L_ref: the luminance that becomes 1.0 on the SDR target, `sdr_peak` in `conversion()`
  (`src/color/math.rs:264-301`): the source's reference white for PQ and HLG sources, the SDR white for
  SDR-relative sources (203 cd/m² by default);
* L_w: the source peak of §6.3;
* k: the knee, `[screenshot] tone_mapping_knee` (default 0.90, allowed 0.5 ..= 0.98);
* x = m / L_ref, w = L_w / L_ref, S = (w − k) / (1 − k):

```
x ≤ k:   y = x                                                    (untouched: the shader returns the pixel as it is)
x > k:   s = (x − k) / (1 − k)
         y = k + (1 − k) · min(1, s · (1 + s / S²) / (1 + s))
         RGB ← RGB · y / x
```

Properties (each pinned by a unit test, §16.1):
* **Identity below the knee.** Content up to k × L_ref (183 cd/m² at the defaults) is converted exactly as with
  `Clip`: an HDR image's shadows and midtones are bit-identical to D30's result.
* **C¹ at the knee.** y(k) = k and dy/dx = h'(0) = 1 with h(s) = s(1 + s/S²)/(1 + s).
* **Strictly increasing** on [k, w]: h' has the numerator 1 + 2s/S² + s²/S² > 0.
* **The peak lands on white:** h(S) = 1, so y(w) = 1 exactly; anything above the stated peak clips at 1.0.
* **Paper white** (x = 1, s = 1): y = (1 + k)/2 + (1 − k)/(2S²), which is 0.950 (within 5e-4) for k = 0.9 and any
  peak from 400 to 10 000 cd/m² (S from 10.7 to 484; 0.95044 at 400, 0.95003 at 1015), 249 of 255 after the
  capture's gamma 2.2. Lower peaks lift it: 0.9515 at 300 cd/m² (S = 5.78), still 249.
* With w ≤ 1.01 there is no roll-off (`tone = None`, the plain clip).

### 6.2 Where it lives

```rust
// src/color/mod.rs
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum HdrToSdr {
    /// Reference white to 1.0, everything brighter clipped (D30). The display and every capture but
    /// the native screenshot.
    #[default]
    Clip,
    /// math::Rolloff: HDR-tagged sources keep everything up to `knee` × reference white and roll off above
    /// it, their peak (at most `peak_cap` cd/m²) landing on reference white. SDR sources as with `Clip`.
    Rolloff { knee: f32, peak_cap: f32 },
}
pub struct OutputColorState {
    pub description: ImageDescription,
    pub sdr_white: f32,
    pub sdr_transfer: SdrTransfer,
    /// Only read when the target is SDR (description not PQ/HLG). `is_passthrough` ignores it.
    pub hdr_to_sdr: HdrToSdr,
}
// OutputColorState::SDR and OutputColorState::hdr(..) set HdrToSdr::Clip; so does
// OutputColor::sdr_state() (src/backend/hdr.rs:590-596), the other struct literal.

// src/color/math.rs
pub const ROLLOFF_KNEE: f32 = 0.9;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rolloff {
    /// Reference white, cd/m² (x = m / lref).
    pub lref: f32,
    /// The knee, relative to reference white.
    pub knee: f32,
    /// S = (w − knee) / (1 − knee), w = peak / lref.
    pub s_peak: f32,
}
impl Rolloff {
    /// For content peaking at `peak` cd/m² against reference white `lref`, with knee `knee`. `None` when
    /// `peak <= 1.01 * lref`, when a value is not finite or not positive, or when `knee` is not in (0, 1):
    /// the clip is then exact.
    pub fn new(lref: f32, peak: f32, knee: f32) -> Option<Rolloff>;
    /// §6.1 on one luminance in cd/m².
    pub fn map(&self, nits: f32) -> f32;
    /// §6.1 on an RGB triple in cd/m², through its maximum.
    pub fn map_rgb(&self, rgb: [f32; 3]) -> [f32; 3];
}
/// SH-15 (a): the content peak of `source` in the cd/m² of a conversion with SDR white `sdr_white`.
/// PQ: max_cll, else mastering max_luminance, else 10000; HLG: luminance.max; SDR-relative:
/// sdr_white * sdr_range_scale(&luminance). Non-finite or non-positive metadata is skipped.
pub fn source_peak(source: &ImageDescription, sdr_white: f32) -> f32;

pub struct Conversion {
    // … existing fields …
    /// Applied after decoding to cd/m² and before the primaries matrix. `None` everywhere but
    /// `HdrToSdr::Rolloff` conversions of HDR-tagged sources whose peak exceeds reference white.
    pub tone: Option<Rolloff>,
}
```

* `conversion()`: `is_passthrough` still returns `IDENTITY` first (an HDR source never passes through to an SDR
  target). Then, when the output's transfer is not PQ or HLG, `output.hdr_to_sdr` is `Rolloff { knee, peak_cap }`
  and `source.is_hdr()`, it sets `tone = Rolloff::new(sdr_peak, source_peak(source, sdr_white).min(peak_cap),
  knee)`. `IDENTITY` has `tone: None`. Everything else is unchanged, so with `Clip`, and for every SDR source with
  `Rolloff`, every result equals today's, which unit tests pin.
* `convert_pixel`: `if let Some(t) = conversion.tone { rgb = t.map_rgb(rgb) }`, right after `rgb *= src_scale`
  (`math.rs:303-330`).
* `src/render/pipeline.rs` `set_conversion` (`:80`) fills the push constants:
  * `color_params2[3] = 1.0` when `tone` is set, else `0.0`;
  * `color_matrix[0][3] = lref`, `color_matrix[1][3] = knee`, `color_matrix[2][3] = s_peak`, else 0.

  The comments in `push_constants.glsl` and `pipeline.rs` say so. The block stays 240 bytes, which the existing
  size test pins (`pipeline.rs:121`).
* `shaders/color.glsl`: `rolloff_maxrgb` below, called in `color_convert` right after the decode line, as
  `if (params2.w > 0.5) { rgb = rolloff_maxrgb(rgb, m0.w, m1.w, m2.w); }`. `solid.frag` goes through
  `color_convert` too, so a PQ-tagged single-pixel buffer is covered. `shaders/prebuilt/*.spv` are rebuilt with
  glslc in the same package (`build.rs` keeps them in step when glslc exists).

```glsl
// "White stays white" (color::math::Rolloff): HDR content keeps everything up to `knee` times reference
// white and rolls off above it, its peak landing on reference white. rgb is in cd/m², source primaries.
vec3 rolloff_maxrgb(vec3 rgb, float lref, float knee, float s_peak) {
    float m = max(max(rgb.r, rgb.g), rgb.b);
    float x = m / lref;
    if (x <= knee) {
        return rgb;
    }
    float s = (x - knee) / (1.0 - knee);
    float h = min(s * (1.0 + s / (s_peak * s_peak)) / (1.0 + s), 1.0);
    return rgb * ((knee + (1.0 - knee) * h) / x);
}
```

### 6.3 The source peak (SH-15)

`L_w = min(source_peak(source, sdr_white), peak_cap)`, where `peak_cap` is:

| Situation | `peak_cap` |
|-----------|------------|
| `tone_mapping_peak > 0` | that value |
| a still of an output in HDR mode | `OutputColor::display_peak()`: the configured `max_luminance`, else the EDID maximum, else 1000 (`src/backend/hdr.rs:600-616`); ≈ 1015 on the user's monitor ([HDR.md] "Facts") |
| a still of an output in SDR mode | 1000 (`DEFAULT_MAX_LUMINANCE`, `src/backend/hdr.rs:88`): the user saw it clipped, and 1000 is a common mastering peak |
| a window | the `display_peak()` of the window's primary output, else of the first output |

The display's peak is the most the user could have seen, which is the reasoning gamescope uses for its HDR
screenshots ([prior] §1.2). With the roll-off the cap matters less than it did for the BT.2390 draft: paper white
lands at 0.95 whatever the peak (§6.5); the cap decides only where highlights between 1× and the peak fall inside
the top five per cent.

### 6.4 What stays D30

* Every existing `OutputColorState` has `Clip`: the display, ext-image-copy-capture sessions, the portal's
  Screenshot and PickColor (they are protocol captures), thumbnails and mirrors.
* Only the stills of §4.1 and §4.2 are drawn with `Rolloff`, and only when `tone_mapping = "rolloff"` (the
  default).
* SDR sources are converted identically in both modes: a still of SDR content is byte for byte an
  ext-image-copy-capture of it (§16.2).
* Protocol captures stay "8-bit sRGB SDR by clipping at reference white" (portal contract D30): the protocol cannot
  say anything else. The portal keeps its PNGs as they are.

### 6.5 What it does (computed, L_ref = 203 cd/m², knee 0.90)

Output values are SDR linear (1.0 = reference white), and in brackets the 8-bit value after the capture's gamma
2.2 (the still's `sdr_transfer`). Computed with Python from §6.1; "clip" is D30.

| L_w (cd/m²) | 100 | 180 | 203 (paper white) | 250 | 300 | 400 | 600 | 1000 | L_w |
|-------------|-----|-----|-------------------|-----|-----|-----|-----|------|-----|
| 1015 (user's EDID cap) | 0.493 (185) | 0.887 (241) | **0.950 (249)** | 0.977 (252) | 0.986 (253) | 0.992 (254) | 0.997 (255) | 1.000 (255) | 1.0 (255) |
| 400 (`tone_mapping_peak = 400`) | 0.493 (185) | 0.887 (241) | 0.950 (249) | 0.979 (253) | 0.990 (254) | 1.0 (255) | 1.0 | 1.0 | 1.0 |
| 10 000 (`tone_mapping_peak = 10000`, untagged PQ) | 0.493 (185) | 0.887 (241) | 0.950 (249) | 0.977 (252) | 0.985 (253) | 0.992 (254) | 0.995 (254) | 0.998 (255) | 1.0 |
| clip (D30) | 0.493 (185) | 0.887 (241) | 1.0 (255) | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 | 1.0 |

The knee trades paper white against highlight detail (L_w = 1015):

| `tone_mapping_knee` | 0.80 | 0.85 | **0.90** | 0.95 |
|---------------------|------|------|----------|------|
| paper white | 0.900 (243) | 0.925 (246) | **0.950 (249)** | 0.975 (252) |
| 2 × paper white (406 cd/m²) | 0.974 (252) | 0.984 (253) | 0.992 (254) | 0.998 (255) |

An SDR window beside the HDR content keeps its 255; HDR paper white is 249; highlights have the six code values
above it. That is the user's choice (U3): white stays white, and highlights roll off instead of blowing out.

---

## 7. The interactive tool

### 7.1 Model

```rust
// src/ui/screenshot/mod.rs
pub struct ScreenshotUi {
    id: ScreenshotId,
    start: InteractiveStart,
    /// The IPC peer's program, shown in the toolbar ("Screenshot for <program>").
    requester: Option<String>,
    /// IPC requests only: confirming actions do nothing until then (picker::GUARD, 500 ms).
    guard_until: Option<Duration>,
    config: UiConfig,                  // snapshot of [screenshot]: palette, widths, text sizes, text font, bold, dim, window_snap, freeze
    outputs: Vec<UiOutput>,            // one per output at prepare
    windows: Vec<FrozenWindow>,        // front to back (refreshed on every tick when not frozen)
    phase: Phase,
    selection: Option<Rectangle<f64, Logical>>,   // always snapped (compose::snap_region)
    tool: Tool,
    color: usize,                      // index into config.colors
    width: usize,                      // index into config.widths / config.text_sizes
    annotations: Annotations,
    drawing: Option<Annotation>,       // the shape being drawn
    text: Option<TextBox>,             // the text box being edited
    window_snap: bool,
    hover: Hover,
    mods: ModifiersState,
    damage: DamagedOutputs,
}

struct UiOutput {
    name: String,
    area: Rectangle<i32, Logical>,
    scale: f64,
    view: Option<FrozenView>,          // None when not frozen
    layer: Option<AnnotationLayer>,    // made when an annotation first touches this output
    painter: Painter,                  // the canvas fills and the size label
}

enum Phase {
    Idle,                                                          // nothing selected
    Selecting { anchor: Point<f64, Logical>, moved: bool },
    Selected,
    Moving { grab: Point<f64, Logical>, start: Rectangle<f64, Logical> },
    Resizing { edges: Edges, start: Rectangle<f64, Logical> },     // Edges: TOP|BOTTOM|LEFT|RIGHT bits
    Drawing,                                                       // `drawing` is Some
    EditingText,                                                   // `text` is Some
}

struct TextBox { index: Option<usize> /* editing an existing annotation */, at: Point<f64, Logical>,
                 edit: TextEdit, color: Rgba, size: f32 }

enum Hover { Nothing, Window(usize), Handle(Edges), Inside, Text(usize) }

// src/ui/mod.rs (derives as the other outcomes, which `Outcome` needs)
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenshotOutcome {
    Finish { action: FinishAction, selection: Rectangle<f64, Logical>, annotations: Vec<Annotation> },
    Cancel(Cancel),
}
```

Construction:
* `ScreenshotUi::new(id, start, requester, config, now)`, and `Skarn::ui_open(Modal::new(ui),
  ModalOwner::Screenshot(id), None)`.
* In `prepare` the dialog calls `skarn.screenshot_ui_prepare(id)`. That renders the stills and views of every
  output in the space (§4.1), stores the stills in the job, sets the colour holds, and returns the views and
  windows. Without freeze it renders nothing and returns only the windows.
* `start` then preselects:
  * `Output`: the focused output's area;
  * `AllOutputs`: the bounding box;
  * `Window`: window snap on, and the focused window's rectangle (per `window_snap`) preselected when there is one;
  * `Region`: nothing.

The preview builds the dialog with `ScreenshotUi::with_views(..)`, which skips `prepare` (§16.4).

### 7.2 Pointer

A drag is a press and a release more than 3 logical pixels apart; anything shorter is a click. A double click is
two clicks within `DOUBLE_CLICK` (400 ms, `ui/mod.rs`).

| Phase / tool | Left press | Motion while pressed | Left release | Other |
|--------------|-----------|----------------------|--------------|-------|
| Idle | `Selecting { anchor }` | the selection is the snapped rectangle from anchor to pointer | click: selects the output under the pointer (window snap: the window under it); drag: `Selected` | — |
| Selected, tool Select | on a handle: `Resizing`; inside: `Moving`; outside: a new `Selecting` | resize or move, snapped and kept inside the outputs' bounding box | `Selected` | double click inside: **Done** |
| Selected, Pen | start a `Pen` stroke | add points (skip a point closer than 0.75 physical pixels to the last; start a new stroke after 8192 points) | commit (`Edit::Add`) | right button while drawing: drop the stroke |
| Selected, Arrow / Rectangle / Ellipse | start at the pointer | the end point or opposite corner follows; **Shift**: 45° steps for arrows, square or circle for shapes | commit, unless it is shorter than 2 logical pixels | right button while drawing: drop it |
| Selected, Text | on a text annotation: edit it (`EditingText`, `index`); else a new box at the pointer | — | — | — |
| EditingText | outside the box: commit and act as the tool would | — | — | — |
| any | — | — | — | wheel with a drawing tool: width ±1 (Shift+wheel: colour ±1); otherwise nothing |

Pointer shapes (`Dialog::cursor_at`):

| Where | Shape |
|-------|-------|
| Idle, drawing tools | `Crosshair` |
| over a handle | `NResize`, `SeResize`, … as for window resizing |
| inside the selection, Select tool | `Move` |
| Text tool | `Text` |
| over the toolbar | the kit's own shape |

### 7.3 Keys

Keys go to `Dialog::key` first (`ui/mod.rs`, `Ui::key`). The dialog answers `Ignored` for Tab and Shift+Tab, so the
manager moves the keyboard focus through the toolbar. A key typed into a text box never triggers a tool key.

| Key | Effect |
|-----|--------|
| Esc | while editing text: commit it; while drawing: drop the shape; while moving or resizing: undo the drag; otherwise **cancel** the screenshot |
| Enter, KP_Enter | while editing text: a new line (Ctrl+Enter commits); with the toolbar's focus ring shown: `Ignored` (the manager activates the focused button); otherwise **Done** |
| Ctrl+C / Ctrl+S / Ctrl+T | **Copy** / **Save** / **OCR** (SH-24) |
| Ctrl+Z / Ctrl+Shift+Z, Ctrl+Y | undo / redo (not while drawing) |
| 1 or V, 2 or P, 3 or A, 4 or R, 5 or T, 6 or E | Select, Pen, Arrow, Rectangle, Text, Ellipse. 1–5 are the old QML's keys ([port] §6). |
| W | window snap on or off (Idle and Selected) |
| F | select the whole output under the pointer |
| arrows | move the selection by one export pixel (Alt: ten); Shift+arrows move its right or bottom edge |
| `[` / `]` | width down / up |
| the screenshot bind (Print) | cancel (SH-23, through `run_action`) |

Confirming actions (Done, Copy, Save, OCR) do nothing while the selection is empty, and for IPC requests before
`guard_until`.

### 7.4 Selection

* The selection is a `Rectangle<f64, Logical>` in the global layout. It is always snapped with
  `compose::snap_region` (the grid of §4.3, with `max_side` from the renderer), after every change.
* The size label shows the grid's size (`1202 × 902`).
* It is kept inside the bounding box of the outputs, and moving it clamps.
* There are eight handles, at the corners and edge midpoints. Their hit area is 12×12 logical pixels, and edges
  are hit within 4 logical pixels.
* Window snap: hovering highlights the topmost `FrozenWindow` under the pointer, and a click selects its `frame`
  (`window_snap = "frame"`) or its `client` rectangle, cut to the outputs.

### 7.5 Toolbar (the card)

Its layout (`toolbar.rs`, `Dialog::layout`) is one row, 36 logical pixels high, with 4 px gaps:

```
[caption]  select pen arrow rect ellipse text | ● ● ● ● ● ● ● ● | ∙ • ● | undo redo | OCR copy save | ✓ ✕
```

* The caption appears for IPC requests only: "Screenshot for <program>".
* Tools are `icon_button`s with the new glyphs; the active one uses `selected`.
* The palette is one `swatch` per `config.colors`; the current one is ringed.
* Widths are `dot` chips, their diameters the widths.
* ✓ is Done and a primary button; ✕ is cancel.
* Undo and redo are disabled when their stack is empty. Copy is disabled without the clipboard interface (§11).
  OCR is always enabled (§12).
* When `2 × 16 + row width > host width` it wraps into two rows (tools, palette and widths; then the actions).
* Before a selection exists the frame is empty (size 0): nothing is drawn, and nothing is hit.

Placement (`Dialog::card_origin`), in host-local logical pixels:
1. centred horizontally on the selection's centre and clamped to 8 px from the host's edges;
2. 8 px **below** the selection when it fits there;
3. else 8 px **above**;
4. else **inside**, 8 px above the selection's bottom edge.

This is the old QML's rule ([port] §6).

The host is `Dialog::preferred_host()`: the output holding the selection's bottom-centre point, else the one
with the largest share of it. The manager moves the card when that changes (§8.1).

### 7.6 The canvas on each output

`Dialog::output_elements(output, …)`, front to back. Every part has a stable id and keeps its commit counter unless
it changes.

| # | Part | Element | Colour |
|---|------|---------|--------|
| 1 | text caret (the output holding the edited box) | `Fill`, 1 logical px × line height | the box's colour |
| 2 | size label, above the selection's top-left corner (below it when there is no room) | `Fill` pill + `Text` (Caption) | `theme.card` at 0xE0 alpha, `theme.text` |
| 3 | handles (the ones on this output) | `Fill` 8×8 logical + a 1 px outline | white, outline black at 0x99 |
| 4 | selection border (the parts on this output) | two concentric 1-logical-px lines: inner white at 0xE6, outer black at 0x99 | readable on any background, like the colour picker's crosshair (`src/ui/color_picker.rs:64-65`) |
| 5 | window-snap highlight | 4 `Fill` lines of 2 px | `theme.accent` |
| 6 | dim: the whole output with no selection, else up to 4 rectangles around it | `Fill` | black at `dim` (default 0.45, the old QML's) |
| 7 | annotation layer | `SkarnRenderElement::Physical` | tagged `SDR_SRGB` |
| 8 | frozen picture (§5.1) | `SkarnRenderElement::Physical` | tagged with the view's description |

Parts 1–6 are a kit `Frame` in output-local logical coordinates, laid out by `canvas::frame(..)` and drawn by the
output's `Painter` at origin (0, 0), as the colour picker's crosshair is (`color_picker.rs:241`). Everything is sRGB
SDR, converted on HDR outputs like any overlay. The scrim is off (`Dialog::scrim() = false`).

### 7.7 Annotations

```rust
// src/screenshot/annotate.rs
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool { Select, Pen, Arrow, Rectangle, Ellipse, Text }

#[derive(Clone, Debug, PartialEq)]
pub struct Annotation { pub shape: Shape, pub color: Rgba, pub width: f32 /* logical px */ }

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Pen(Vec<Point<f64, Logical>>),                          // global logical
    Arrow { from: Point<f64, Logical>, to: Point<f64, Logical> },
    Rectangle(Rectangle<f64, Logical>),
    Ellipse(Rectangle<f64, Logical>),
    Text { at: Point<f64, Logical>, text: String, size: f32 /* logical px */ },
}

pub struct Annotations { items: Vec<Annotation>, undo: Vec<Edit>, redo: Vec<Edit> }
enum Edit { Add(usize), Change(usize, Annotation /* before */) }
impl Annotations {
    pub fn items(&self) -> &[Annotation];
    pub fn add(&mut self, a: Annotation) -> Option<usize>;          // None past MAX_ANNOTATIONS (1024)
    pub fn change(&mut self, index: usize, a: Annotation);          // a text box edited again
    pub fn undo(&mut self) -> Option<Rectangle<f64, Logical>>;      // what to redraw
    pub fn redo(&mut self) -> Option<Rectangle<f64, Logical>>;
    pub fn text_at(&self, p: Point<f64, Logical>, fonts: &mut dyn TextRaster) -> Option<usize>;
}
/// Global logical coordinates to the pixels of a target.
#[derive(Clone, Copy, Debug)]
pub struct ToPixels { pub origin: Point<f64, Logical>, pub scale: f64 }
/// Draws `items` into `target`, whose top-left pixel is `offset` in `map`'s pixel space
/// (a dirty rectangle, or 0,0 for a whole image). Premultiplied RGBA8, source-over, anti-aliased.
pub fn rasterise(items: &[Annotation], map: ToPixels, offset: (i32, i32),
                 target: &mut resvg::tiny_skia::PixmapMut<'_>, fonts: &mut dyn TextRaster);
pub trait TextRaster {
    fn block(&mut self, text: &str, font: &FontSpec, color: Rgba) -> Option<TextBlock>;
}
```

`Edit` only records additions and changes: nothing is ever deleted except through undo. A new edit clears `redo`.
Undo and redo work on committed annotations only.

How the shapes are drawn (tiny-skia 0.12: `PathBuilder`, `Pixmap::stroke_path`, `fill_path`, `draw_pixmap`;
`tiny-skia:painter.rs:125-160`):

| Shape | Drawing (in pixels: `(p − origin) × scale`, width `width × scale`) |
|-------|---------------------------------------------------------------------|
| Pen | a path through the points: a line to the first midpoint, then a quadratic curve from each point to the next midpoint; round caps and joins |
| Arrow | a line from `from` to where the head starts, butt cap; then a filled triangle: head length `max(4 × width, 12)`, half-angle 25°, tip at `to` |
| Rectangle | the rectangle stroked on its edges, miter joins |
| Ellipse | `PathBuilder::from_oval` stroked |
| Text | a `TextBlock` at `at`, drawn with `draw_pixmap`: the text is bold when `text_bold`, family `text_font` (else `[decorations] font`), size `size × scale` px |

* Paint: `Color::from_rgba8(color)`, anti-aliasing on, `SourceOver`. Blending happens in the image's sRGB-encoded
  space, as the compositor blends on SDR targets.
* Stroke widths and text sizes come from `config.widths[width]` and `config.text_sizes[width]`.
* A shape takes the current colour and width when it starts. A text box being edited takes a new colour or width
  at once, and records a `Change` when it is committed.

Limits: 1024 annotations, 8192 points per pen stroke (a longer stroke continues as a new annotation), 4000 bytes
per text box.

### 7.8 The live annotation layer

```rust
// src/ui/screenshot/layer.rs
/// What the annotations look like on one output, drawn on the CPU with tiny-skia at the output's
/// native resolution and uploaded where they changed.
pub struct AnnotationLayer {
    pixmap: resvg::tiny_skia::Pixmap,   // the output's still size, premultiplied RGBA8
    texture: Option<VulkanTexture>,     // ImportMem, Abgr8888 (the same byte order)
    damage: DamageBag<i32, Buffer>,     // the element's damage history
    commit: CommitCounter,
    dirty: Option<Rectangle<i32, Physical>>,
}
impl AnnotationLayer {
    pub fn invalidate(&mut self, rect: Rectangle<i32, Physical>);
    /// Draws the dirty rectangle again and uploads it; the element that shows the layer.
    pub fn element(&mut self, renderer: &mut VulkanRenderer, items: &[Annotation], extra: Option<&Annotation>,
                   map: ToPixels, fonts: &mut dyn TextRaster) -> Option<PhysicalTexture>;
}
```

* Model changes only record dirty rectangles: a new pen segment's bounds plus the stroke width, a shape's old and
  new bounds, an undone annotation's bounds.
* Nothing is rasterised until the output is drawn. At most one raster per output per frame, however many
  motion events came.
* In `element()`:
  1. Allocate a scratch `Pixmap` the size of the dirty rectangle.
  2. Rasterise every annotation (and the one being drawn) whose bounds meet it, with `offset` = the rectangle's
     corner.
  3. Copy its rows into `pixmap`.
  4. `renderer.update_memory(&texture, pixmap.data(), rect)` uploads only that region (`src/render/upload.rs:458`).
  5. Add the region to `damage` and bump `commit`.
* The layer is made when an annotation first touches the output; it is as large as the output's still (a 4K
  output: 33 MB CPU plus 33 MB GPU).
* The text of the box being edited is rasterised by `Decorations::text_renderer()` (`src/decor/mod.rs:678`)
  through its `TextRaster` implementation.
* Cost: a pen segment redraws a few thousand pixels. Undo or redo of a large shape redraws its bounds; the worst
  case, 1024 annotations over a 4K output, is unmeasured but bounded by the limits.

### 7.9 Finishing

On a confirming action the dialog answers:

```rust
Outcome::Screenshot(ScreenshotOutcome::Finish { action, selection, annotations })
```

with any text box being edited committed first. The modal manager sends the answer and then closes the dialog.
`Dialog::closed` releases the colour holds and drops the views and layers. The next frame shows the live screen.
`screenshot_ui_answered(id, outcome)`:

1. without freeze, renders the stills of the outputs the selection touches, now;
2. makes the export grid of the selection;
3. crops or composes (§4.4) and starts the readback;
4. hands the worker the annotations, mapped with `ToPixels { origin: snapped selection corner, scale: grid.scale }`.

For OCR it hands none (SH-28).

---

## 8. What the UI kit gains

[skarn] §5.5 lists what an annotation editor needs and the kit lacks. This is how each gap is filled:

| Gap ([skarn] §5.3, §5.5) | Addition | Where |
|--------------------------|----------|-------|
| press, drag and release off the card; right and middle buttons; pointer modifiers | raw pointer hooks (§8.1); `Ui` tracks modifiers | `src/ui/mod.rs` |
| a dialog that runs work with the whole compositor before it shows | `Dialog::prepare` | `src/ui/mod.rs` |
| the card's output chosen by the dialog | `Dialog::preferred_host` | `src/ui/mod.rs` |
| repainting several outputs when the dialog's model changes | `Dialog::take_damage` → `DamagedOutputs` | `src/ui/mod.rs` |
| text input | `UiKey::text`; `TextEdit` (§8.3); `TextRenderer::render_block` (§8.4) | `src/ui/mod.rs`, `src/ui/kit/text_edit.rs`, `src/decor/text.rs` |
| a stroke primitive | not in the kit: annotations are rasterised with tiny-skia (§7.7–7.8) | `src/screenshot/annotate.rs` |
| toolbar icons | new line glyphs (§8.5) | `src/decor/buttons.rs` |
| toolbar widgets | `icon_button`, `swatch`, `dot`, `vseparator` | `src/ui/kit/widgets.rs` |
| pixel-exact textures at fractional scales | `PhysicalTexture` + `SkarnRenderElement::Physical` (§8.6) | `src/backend/render_elements.rs` |
| undo | model-side only (`Annotations`) | `src/screenshot/annotate.rs` |

### 8.1 `Dialog` additions (all with defaults, so the existing dialogs do not change)

```rust
pub trait Dialog {
    // … existing methods (src/ui/mod.rs:342-458) …

    /// Called by `ui_show_next` after `refresh` and before `shown`, with the whole compositor.
    /// `Err(reason)` refuses the dialog: its owner is answered `cancelled(reason)` and the next
    /// one is shown. The screenshot tool freezes the outputs here.
    fn prepare(&mut self, _skarn: &mut Skarn) -> Result<(), Cancel> { Ok(()) }

    /// Whether the dialog takes the pointer as it is: every button pressed or released off the
    /// card, and the wheel off the card, go to `pointer_button` and `pointer_axis`.
    fn raw_pointer(&self) -> bool { false }

    /// A raw-pointer dialog's button `button` (Linux input code) went `state` with the pointer at
    /// `spot` (`None`: over no output) and `mods` held, at `now`. The release of a button pressed
    /// off the card comes here even when it ends over the card.
    fn pointer_button(&mut self, _button: u32, _state: ButtonState, _spot: Option<&PointerSpot>,
                      _mods: &ModifiersState, _now: Duration) -> Reaction { Reaction::Ignored }

    /// The wheel off the card of a raw-pointer dialog: `delta` logical pixels (positive: down).
    fn pointer_axis(&mut self, _delta: f64, _spot: Option<&PointerSpot>, _mods: &ModifiersState)
        -> Reaction { Reaction::Ignored }

    /// The output the card should be on, by name. The manager moves the card there when it differs
    /// and the output exists; unlike `move_to`, this does not count as appearing anew.
    fn preferred_host(&self) -> Option<String> { None }

    /// The pointer's shape at `spot`, for dialogs whose shape depends on where the pointer is.
    fn cursor_at(&self, _spot: Option<&PointerSpot>) -> Option<CursorIcon> { self.cursor() }

    /// The outputs whose `output_elements` changed since last asked; polled after every call
    /// into the dialog.
    fn take_damage(&mut self) -> DamagedOutputs { DamagedOutputs::None }
}

pub enum DamagedOutputs { None, Outputs(Vec<String>), All }
```

Manager changes (`src/ui/mod.rs`):

1. **Modifiers.** `Ui` keeps `mods: ModifiersState`, updated in `key()` (every press, modifiers included, arrives
   there; `src/ui/grab.rs` forwards modifier presses) and in `modifiers_changed()`.
2. **Buttons.** `pointer_button` (`:1195`) gains, before its `BTN_LEFT` check: if the dialog is a raw-pointer
   dialog and either the press is off the card or a raw press is outstanding (`raw_press: Option<u32>`), it
   calls `dialog.pointer_button(button, state, self.spot.as_ref(), &self.mods, now)` and `react`s. Left clicks on
   the card still go to the widgets.
3. **Wheel.** `pointer_axis` (`:1254`): off the card, raw-pointer dialogs get `pointer_axis`.
4. **Pointer motion.** `pointer_spot` (`:1145`): after `pointer_moved`, raw-pointer dialogs get `cursor_at` →
   `UiCommand::Cursor` when it changed.
5. **Damage.** After every call into the dialog (key, button, axis, motion, activate, tick, refresh),
   `take_damage()` becomes `RepaintOutput`/`RepaintAll`.
6. **Host.** After every reaction, `preferred_host()` is compared with the host. A different, existing output
   becomes the host through a new `Ui::rehost(&Output)`: layout reset, `RepaintAll`, no `reshown`.
7. **Prepare.** `ui_show_next` (`:1604-1627`) calls `entry.dialog.prepare(self)` after `refresh` (`:1616`). On
   `Err(reason)` it calls `self.ui.refuse(entry.owner, reason)` and continues with the next entry.
8. **Owners and answers.** `ModalOwner::Screenshot(ScreenshotId)`; `Outcome::Screenshot(ScreenshotOutcome)`;
   `ModalOwner::cancelled` maps to `ScreenshotOutcome::Cancel(reason)`; `ui_answer` (`:1555`) gains
   `(Screenshot(id), Screenshot(o)) => self.screenshot_ui_answered(id, o)`.
9. **Pointer spot.** `PointerSpot` gains `global: Point<f64, Logical>` (filled in `PointerSpot::on`).

`src/ui/grab.rs` needs no change: it already hands every button (`:229-234`) and the wheel to the `Ui`.

### 8.2 `UiKey::text`

`UiKey` gains `pub text: Option<char>`. `UiKey::new` fills it from
`smithay::input::keyboard::xkb::keysym_to_utf32(handle.modified_sym())` (`xkbcommon:src/xkb/mod.rs:370`); 0,
control characters (< 0x20, 0x7F) and private-use values give `None`.

Dead keys and compose sequences produce nothing: Skarn has no xkb compose state. Keys a layout types directly (å,
ä, ö on the user's `se` layout, AltGr levels) work.

### 8.3 `TextEdit`

```rust
// src/ui/kit/text_edit.rs
/// Multi-line text being typed: the text and a caret on a char boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit { text: String, caret: usize, max_bytes: usize }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKey { Insert(char), Newline, Backspace, Delete, Left, Right, Up, Down, Home, End,
                   WordLeft, WordRight, DeleteWordBack }

impl TextEdit {
    pub fn new(text: String, max_bytes: usize) -> TextEdit;      // caret at the end
    pub fn text(&self) -> &str;
    pub fn caret(&self) -> usize;
    /// The edit a key asks for: printable `text` → Insert, Return → Newline, BackSpace, Delete,
    /// arrows, Home, End; with Ctrl: Left/Right → Word*, BackSpace → DeleteWordBack.
    pub fn key(key: &UiKey) -> Option<EditKey>;
    /// Applies `key`; false when nothing changed. Up and Down keep the column counted in chars
    /// (the text has no wrapping, so lines are its '\n'-separated lines).
    pub fn apply(&mut self, key: EditKey) -> bool;
    /// The caret's line and its byte offset within that line.
    pub fn caret_line(&self) -> (usize, usize);
}
```

It moves by chars, not grapheme clusters: no new dependency, and combining sequences may split (§18). Inserts past
`max_bytes` are ignored.

### 8.4 Multi-line text

```rust
// src/decor/text.rs
pub struct TextBlock {
    pub image: Image,            // premultiplied ARGB8888 (BGRA in memory), as `render`'s
    pub line_height: u32,
    /// For each line: its byte range in the text and the x of every char boundary in it, px.
    pub lines: Vec<(std::ops::Range<usize>, Vec<(usize, f32)>)>,
}
impl TextRenderer {
    /// Rasterises `text` with its '\n' line breaks and no wrapping (cosmic-text `Wrap::None`);
    /// control characters other than '\n' become spaces. `None` for text of only whitespace, or
    /// without fonts. The caret stops come from the laid-out glyphs' byte ranges.
    pub fn render_block(&mut self, text: &str, spec: &FontSpec, color: Rgba) -> Option<TextBlock>;
}
impl TextBlock { pub fn to_rgba_pixmap(&self) -> resvg::tiny_skia::Pixmap; }   // swaps B and R
impl crate::screenshot::annotate::TextRaster for TextRenderer { /* render_block */ }
```

The main thread uses `Decorations::text_renderer()`. The worker makes its own `TextRenderer::new()` when a job
first has text; that loads the fonts, 10 ms or more (`decor/text.rs:79-103`). Both see the same fontconfig
database, so a text box is laid out the same in the preview and in the file.

### 8.5 Glyphs

`Glyph` (`src/decor/buttons.rs:27-46`) gains `Select`, `Pen`, `Arrow`, `Rectangle`, `Ellipse`, `Text`, `Undo`,
`Redo`, `Copy`, `Save` and `Ocr`, drawn as segment lists like the others (`segments()`, `:107-…`):

| Glyph | Segments |
|-------|----------|
| Select | a pointer arrow outline |
| Pen | a pencil: a slanted rectangle with a tip |
| Arrow | a diagonal line with a V head |
| Rectangle | a 1:0.7 rectangle |
| Ellipse | a 24-segment polygon |
| Text | a "T" |
| Undo, Redo | a 3/4 arc of 12 segments with a V head, mirrored |
| Copy | two offset rectangles |
| Save | a down arrow over a tray |
| Ocr | a "T" in four corner brackets |

`Check` and `Close` exist.

### 8.6 `PhysicalTexture`

```rust
// src/backend/render_elements.rs
/// A texture drawn onto a rectangle of physical pixels, whatever the target's scale. It is 1:1 when
/// the rectangle has the texture's size: the screenshot tool's frozen pictures, annotation layers
/// and export compositions, which must land on exactly the pixels they were made for (a logical
/// size cannot express every pixel width at fractional scales).
#[derive(Debug)]
pub struct PhysicalTexture {
    id: Id,
    context_id: ContextId<VulkanTexture>,
    texture: VulkanTexture,
    rect: Rectangle<i32, Physical>,
    opaque: bool,
    commit: CommitCounter,
    damage: DamageSnapshot<i32, Buffer>,   // texture pixels; mapped into `rect` by the scale factor
}
impl PhysicalTexture {
    pub fn new(id: Id, context_id: ContextId<VulkanTexture>, texture: VulkanTexture,
               rect: Rectangle<i32, Physical>, opaque: bool) -> Self;       // no damage after the first draw
    pub fn with_damage(self, commit: CommitCounter, damage: DamageSnapshot<i32, Buffer>) -> Self;
}
// Element: geometry(_) = rect (whatever the scale); src = the whole texture; transform Normal;
// opaque_regions = [0, rect.size] when opaque; damage_since = the snapshot's damage mapped into
// rect, or everything for an unknown commit.
// RenderElement<VulkanRenderer>: draw = frame.render_texture_from_to(texture, src, dst, damage,
// opaque, Transform::Normal, 1.0). underlying_storage = None.
render_elements! { …, /// A texture on exact physical pixels (the screenshot tool).
                   Physical = ColorManaged<PhysicalTexture>, }
```

The `Debug` arm is added next to `Thumbnail`'s (`:231-241`). No capture scene ever contains one: they are made only
by the screenshot dialog and the compose (§4.4).

---

## 9. The worker

### 9.1 Types

```rust
// src/screenshot/png.rs
/// Pixels for the worker: premultiplied RGBA8, rows packed, top-down.
pub struct RgbaImage { pub width: u32, pub height: u32, pub pixels: Vec<u8>, pub opaque: bool }
/// SH-20: RGB when `opaque`, else RGBA with straight alpha (`value * 255 / alpha`, rounded, as
/// portal/src/screenshot/png.rs:121-127); 8-bit; sRGB chunk (perceptual); a `tEXt` "Software" =
/// "Skarn <version>"; no cICP.
pub fn encode(image: &RgbaImage, compression: PngCompression, out: impl std::io::Write)
    -> Result<(), png::EncodingError>;

// src/screenshot/worker.rs
pub(crate) struct Job {
    pub id: ScreenshotId,
    pub image: RgbaImage,
    pub annotations: Vec<Annotation>,           // empty for OCR (SH-28)
    pub map: ToPixels,                          // global logical → image pixels
    pub text_font: FontSpecTemplate,            // family and bold; size per annotation
    pub clipboard_png: bool,                    // encode the fast PNG for the clipboard first
    pub save: Option<SavePlan>,                 // Template { template, taken } | Path { path, overwrite }
    pub fd: Option<OwnedFd>,
    pub compression: PngCompression,
    pub ocr: Option<OcrPlan>,
    pub thumbnail: Option<PathBuf>,             // notification image, when no file is saved and notify is on
    pub cancel: Arc<AtomicBool>,
}
pub(crate) enum WorkerEvent {
    /// The clipboard's PNG, as soon as it exists.
    ClipboardPng { id: ScreenshotId, png: Arc<[u8]> },
    Done { id: ScreenshotId, result: Result<WorkerOutput, ScreenshotError> },
}
pub(crate) struct WorkerOutput { pub path: Option<PathBuf>, pub bytes: u64, pub text: Option<String>,
                                 pub thumbnail: Option<PathBuf> }
pub(crate) struct Worker { jobs: std::sync::mpsc::SyncSender<Job> /* bound 4 */ }
impl Worker {
    /// Spawns the thread `skarn-screenshot` (nice +5 via setpriority on its tid) and inserts the
    /// calloop channel whose events `Skarn::screenshot_worker_event` handles.
    pub fn start(handle: &LoopHandle<'static, Skarn>) -> std::io::Result<Worker>;
    /// Err(job) when 4 jobs are queued (`busy`).
    pub fn submit(&self, job: Job) -> Result<(), Job>;
}
```

### 9.2 One job, in order

The worker checks `cancel` before each step. On cancel it removes the temporary file it made and sends
`Done { Err(cancelled) }`.

1. **Annotations** (when there are any) are drawn into `image` itself (`rasterise` with `offset` (0, 0)). Text
   uses the worker's own `TextRenderer` (§8.4). OCR jobs carry no annotations (§7.9), so the image OCR reads is
   never annotated; with `ocr_save` the saved file is not annotated either.
2. **Clipboard PNG** (`clipboard_png`): encoded with `png::Compression::Fast` (fdeflate,
   `png:src/common.rs:326-348`) and sent as `ClipboardPng` right away.
3. **File PNG.** For a save or an fd, the image is encoded at `compression`. With `fast` the clipboard's bytes are
   reused.
4. **Save** (§10) and/or **fd**. The fd is set `O_NONBLOCK`, and written with `poll` waiting at most 10 s per
   stall, then closed. A failure of one does not skip the other; the first error is reported.
5. **OCR** (§12).
6. **Thumbnail** (only when `thumbnail` is set): at most 256 px on its long side (box filter), a `Fast` PNG, written
   to `thumbnail` (under `$XDG_RUNTIME_DIR/skarn/screenshots/`, §13.1).
7. `Done`.

A panic in a job is caught (`catch_unwind`) and becomes `encode-failed` ("the screenshot worker failed"); the
thread goes on with the next job.

### 9.3 Back on the main loop

`Skarn::screenshot_worker_event`:

| Event | What happens |
|-------|--------------|
| `ClipboardPng` | `set_compositor_clipboard(CompositorSelection::Png(png))` (§11) when the job wants the clipboard |
| `Done`, with OCR text | `set_compositor_clipboard(CompositorSelection::Text(text))` when the text is not empty |
| every `Done` | notify (§13); on success `on_screenshot_taken`; reply; drop the job |

---

## 10. Saving

```rust
// src/screenshot/config.rs
/// `[screenshot] path`, checked when the config is parsed (a bad template is a config error with
/// its line and column: `#[serde(try_from = "String")]`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct PathTemplate(String);
impl PathTemplate {
    /// Expands `~`/`$HOME`/`$XDG_PICTURES_DIR` with `env` and formats the strftime items for `time`.
    pub fn render(&self, time: &chrono::DateTime<chrono::Local>, env: &PathEnv) -> Result<PathBuf, String>;
}
// src/screenshot/save.rs
pub struct PathEnv { pub home: PathBuf, pub pictures: PathBuf }   // dirs::home_dir, dirs::picture_dir (else home/Pictures)
/// Writes `bytes` to a new file at `path` or, when taken, at `stem-N.ext` (N = 2..=999); returns the path.
pub fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf>;
/// Writes `bytes` to exactly `path` (IPC): O_CREAT|O_EXCL, or O_TRUNC with `overwrite`; O_NOFOLLOW.
pub fn write_path(path: &Path, bytes: &[u8], overwrite: bool) -> std::io::Result<()>;
pub fn write_fd(fd: OwnedFd, bytes: &[u8], stall: Duration) -> std::io::Result<()>;
```

Rules:

1. **The template.**
   * A leading `~/` is `$HOME/`. `$HOME`, `${HOME}`, `$XDG_PICTURES_DIR` and `${XDG_PICTURES_DIR}` are expanded
     anywhere (from `dirs`; no other variables).
   * Then the strftime items are formatted with chrono, in the local time zone, for the moment the screenshot was
     taken (the freeze, or the call for non-interactive requests). That time is taken on the main loop as a
     `SystemTime` and formatted on the worker.
   * At parse time `chrono::format::StrftimeItems::new(t).parse()` must succeed (`chrono:format/strftime.rs:377`).
     The expansion of a sample date must be absolute and end in `.png` (case-insensitive). Otherwise it is a
     config error.
   * `%` items that produce `/` (`%D`) make subdirectories; that is allowed.
2. **Directories.** The parent is made with `fs::create_dir_all`, with the umask's permissions.
3. **Never overwrite** (`write_new`):
   * The bytes are written to `.<name>.skarn-<pid>-<id>.tmp` in the target directory (`O_CREAT|O_EXCL|O_CLOEXEC`),
     followed by `sync_data`.
   * Then `rustix::fs::renameat_with(CWD, tmp, CWD, final, RenameFlags::NOREPLACE)`. On `EEXIST` the next name is
     tried: `Screenshot_20260925_141503-2.png`, … up to `-999`, then `write-failed`.
   * If the filesystem does not support the flag (`EINVAL`), `fs::hard_link(tmp, final)` (which fails with `EEXIST`
     the same way) and unlinking the temporary file take its place.
   * If hard links are not supported either (`EPERM`/`EOPNOTSUPP`, for example on exFAT), the file is opened
     `create_new` and written directly, and the temporary file removed.
   * `write_new` never opens a path with `O_TRUNC`; only `write_path` does, and only with `overwrite`.
4. **Errors** (`write-failed`, `file-exists`) carry the path and the OS error ("cannot write
   /mnt/HDD/Pictures/Screenshots/…: No space left on device"). A file that could not be written whole is
   removed.
5. **The user's setting**: `path = "/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"` ([port] §6).

---

## 11. Clipboard (what the wm area must provide)

The wm area designs the compositor-owned selection ([skarn] §6). The screenshot tool needs exactly this:

```rust
/// Data Skarn itself offers as the clipboard selection.
pub enum CompositorSelection {
    /// Offered as `image/png`.
    Png(Arc<[u8]>),
    /// Offered as `text/plain;charset=utf-8`, `text/plain`, `UTF8_STRING`, `STRING`, `TEXT`.
    Text(Arc<str>),
}
impl Skarn {
    /// Makes `data` the clipboard selection (not the primary selection), replacing whatever a client
    /// or Skarn set, until a client sets another.
    pub fn set_compositor_clipboard(&mut self, data: CompositorSelection);
}
```

Required behaviour:
* **Wayland clients.** Offered to `wl_data_device` clients through `set_data_device_selection` with a
  `SelectionUserData` that carries the data (today it is `()`, `src/state.rs:1217-1238`).
* **Data-control clients.** Offered to ext- and wlr-data-control clients, so `wl-paste --watch cliphist store`
  records screenshots, as `wl-copy --type image/png` did in the old flow ([port] §4).
* **X11 clients.** Offered through the XWM (`wm.new_selection`, since Smithay does not call it for compositor
  selections; [skarn] §6.4), served by `XwmHandler::send_selection`.
* **Serving.** Every read is served **without blocking the loop**: a non-blocking fd and a calloop writer, or a
  thread. A 4K PNG is several MB, and a pipe holds 64 KB.

Until that exists:
* `set_compositor_clipboard` is absent;
* Copy is disabled in the toolbar;
* Done saves only;
* IPC requests with `clipboard: true` fail at accept with `invalid-params` ("the clipboard is not available");
* OCR text goes only into the reply and the notification.

S1.SHOT.10 wires the call once the wm package lands.

---

## 12. OCR

```rust
// src/screenshot/ocr.rs
pub struct OcrPlan { pub command: String, pub language: String, pub dpi: u32, pub timeout: Duration }
/// Luma of the sRGB-encoded values (BT.709 weights, 8-bit; translucent pixels over white),
/// upscaled 2× bilinearly, as the old flow's `-colorspace gray -resize 200%` ([port] §6).
pub fn preprocess(image: &RgbaImage) -> GreyImage;
/// Binary PGM: "P5\n<w> <h>\n255\n" + rows.
pub fn pgm(image: &GreyImage) -> Vec<u8>;
/// Runs `<command> stdin stdout -l <language> --dpi <dpi>`, writes `pgm` to its stdin from a
/// scoped thread, reads stdout and stderr to the end, kills it (SIGKILL to its process group)
/// after `timeout` or when `cancel` is set.
pub fn run(plan: &OcrPlan, pgm: &[u8], cancel: &AtomicBool) -> Result<String, OcrError>;
/// Trailing whitespace off every line, form feeds and trailing blank lines dropped.
pub fn tidy(text: &str) -> String;
```

* **dpi** = `round(96 × export scale × 2)`, clamped to 70..=1200 (Tesseract warns about, and guesses, a missing
  resolution).
* **The child**: its own process group, stdio piped, cwd `$HOME`, with Skarn's `child_env`. `PATH` is searched: it is
  the user's tool, not a private helper (D54 is about helpers).
* **Result**: tidied text → clipboard as text + notification (§13.1). An empty result is not an error: "No text
  found", and the clipboard is left alone.
* **Failures**:
  * `ENOENT` → `ocr-unavailable` ("tesseract not found, install it or set [screenshot] ocr_command");
  * a non-zero exit → `ocr-failed` with the first stderr line (for example "Failed loading language 'deu'");
  * the timeout (30 s) → `ocr-failed` ("timed out").

  Each is shown as a notification.
* **Availability** is not checked in advance: the OCR button is always enabled, and a missing command is
  reported when it is used (`ocr-unavailable` and a notification). `--check-config` shows whether it is found
  (§14.3).
* **Installed on the user's machine**: tesseract 5.5.3 with `eng` and `osd` ([skarn] §4.4). `ocr_language = "eng+swe"`
  would need `tesseract-data-swe`.

---

## 13. Notifications

### 13.1 What is shown

App name "Screenshot", icon `applets-screenshooter` (as the old script had, [port] §6), expiry −1 (the server's
default), urgency normal.

| Outcome | Summary | Body | Image | Actions |
|---------|---------|------|-------|---------|
| Done or Save with a file (and the clipboard) | "Screenshot copied" if copied, else "Screenshot saved" | "Saved as <file name>" | the file | open, show in folder |
| Copy only | "Screenshot copied" | "" | thumbnail | — |
| OCR with text | "Text copied" | the first 200 chars | — | — |
| OCR without text | "No text found" | "" | — | — |
| Failure | "Screenshot failed" | the error's message | — | — |
| Cancelled | none | | | |

Thumbnails go to `$XDG_RUNTIME_DIR/skarn/screenshots/<id>.png` (directory mode 0700). The last 8 are kept; older
ones are deleted when a new one is written and at startup.

The notification is sent only when the request's `notify` is on. Binds follow `[screenshot] notify`; the IPC
default is off.

### 13.2 Protocol addition: `skarn_notifier_v1`

This follows the contract's versioning rule: no existing interface changes version, and additions are new
portal-only globals (portal contract §3.4, as `skarn_screenshot_manager_v1` was). The interface is appended to
`protocols/protocols/skarn-portal-v1.xml`, whose protocol description gets one more sentence naming the global.

```xml
  <interface name="skarn_notifier_v1" version="1">
    <description summary="desktop notifications on Skarn's behalf">
      A third global of this protocol, advertised to exactly the same client as
      skarn_portal_manager_v1, by a Skarn that sends notifications: its
      presence is the capability. Skarn has no D-Bus connection of its own;
      it asks the portal to show notifications through the session bus's
      org.freedesktop.Notifications service.

      Skarn sends notify events. The portal answers each with exactly one
      sent or failed request naming its serial, and carries out the actions
      the user invokes itself. Serials start at 1 for each bound object, grow
      by one per notify, and are never 0. Skarn keeps every notify within the
      4096-byte message limit (summary at most 256 bytes, body at most 1024,
      paths at most 1024; a longer path is sent as the empty string with no
      actions).
    </description>

    <enum name="error">
      <entry name="invalid_string" value="0" summary="a string argument is too long or not UTF-8"/>
      <entry name="invalid_serial" value="1" summary="sent or failed for a serial never notified, or answered twice"/>
    </enum>

    <enum name="action" bitfield="true">
      <entry name="open" value="1" summary="clicking the notification opens file with the default application"/>
      <entry name="show_in_folder" value="2" summary="a 'Show in Folder' button shows file in the file manager"/>
    </enum>

    <enum name="urgency">
      <entry name="low" value="0"/>
      <entry name="normal" value="1"/>
      <entry name="critical" value="2"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="stop receiving notifications">
        Notifications already shown are not affected.
      </description>
    </request>

    <event name="notify">
      <description summary="show a notification">
        image is the absolute path of an image to show (the image-path
        hint), or empty. file is the absolute path the actions act on, or
        empty, in which case actions is 0. timeout is in milliseconds; -1
        leaves it to the server, 0 never expires.
      </description>
      <arg name="serial" type="uint"/>
      <arg name="app_name" type="string"/>
      <arg name="app_icon" type="string"/>
      <arg name="summary" type="string"/>
      <arg name="body" type="string"/>
      <arg name="image" type="string"/>
      <arg name="file" type="string"/>
      <arg name="actions" type="uint" enum="action"/>
      <arg name="urgency" type="uint" enum="urgency"/>
      <arg name="timeout" type="int"/>
    </event>

    <request name="sent">
      <description summary="the notification server took the notification"/>
      <arg name="serial" type="uint"/>
    </request>

    <request name="failed">
      <description summary="the notification could not be shown">
        reason is for Skarn's log (no notification server, a D-Bus error).
      </description>
      <arg name="serial" type="uint"/>
      <arg name="reason" type="string"/>
    </request>
  </interface>
```

Following the protocol's rule, errors are only for malformed requests. Unknown bits of `actions` are ignored.

### 13.3 Skarn side (`src/portal/notify.rs`)

```rust
pub struct Notification {
    pub app_name: String, pub app_icon: String, pub summary: String, pub body: String,
    pub image: Option<PathBuf>, pub file: Option<PathBuf>, pub actions: NotifyActions,
    pub urgency: Urgency, pub timeout_ms: i32,
}
#[derive(Debug)] pub struct NotifyUnavailable;       // no portal has bound skarn_notifier_v1
impl Skarn {
    /// Sends `n` to the bound notifier (the newest bind): clips the strings to the limits
    /// (§13.2), returns the serial. Never blocks.
    pub fn notify(&mut self, n: Notification) -> Result<u32, NotifyUnavailable>;
}
// PortalState gains `notifier: Notifier { bound: Option<(SkarnNotifierV1, u32 /* next serial */)> }`.
// PortalState::new creates the global with the manager's visibility rule (D5), next to
// create_screenshot_global (src/portal/mod.rs:82-83). GlobalDispatch/Dispatch for SkarnNotifierV1
// live in notify.rs (D7). `delegate_portal!` gains the two lines, and `PortalHandler` its two
// bounds (src/portal/protocol.rs:182-199). `sent` is logged at debug, `failed` at warn;
// `invalid_serial` is posted for an unknown or answered serial.
```

The `skarn_notifier_v1` global is advertised with the same `ManagerGlobalData { allow_unprivileged }` filter as
the manager.

### 13.4 Portal side

| Piece | File | What |
|-------|------|------|
| bind | `portal/src/media/skarn_portal.rs` | binds `skarn_notifier_v1` v1 when advertised; `notify` → `MediaEvent::Notify { serial, notification }` |
| API | `portal/src/media/api.rs` | `MediaEvent::Notify { serial: u32, notification: NotifyRequest }`; `MediaCommand::NotifyResult { serial, result: Result<(), String> }` → `sent`/`failed` |
| D-Bus | `portal/src/notify.rs` (new) | a zbus proxy for `org.freedesktop.Notifications` on the portal's session connection; `GetCapabilities` once, cached |
| dispatch | `portal/src/dbus/mod.rs` `handle_event` (`:403`) | `MediaEvent::Notify` → `notify::show` |

`Notify` arguments:
* app_name and app_icon as sent; `replaces_id` 0; summary as sent;
* the body escaped for `& < >` only when the server has `body-markup` (otherwise it is shown as text);
* actions: `["default", "Open"]` for `open` and `["show-in-folder", "Show in Folder"]` for `show_in_folder`, only
  when the server has `actions`;
* hints: `image-path` = the image's `file://` URI; `x-kde-urls` = `[file URI]` when there is a file; `urgency` as a
  byte;
* `expire_timeout` as sent.

Actions, on `ActionInvoked` for an id the portal sent, matched per notification id and forgotten on
`NotificationClosed`:
* `default`: spawn `xdg-open <file>` detached (own process group, stdio to `/dev/null`). Its environment is the
  portal's own, overlaid with the session environment Skarn last exported to the portal (`export_environment`
  batches: `WAYLAND_DISPLAY`, `DISPLAY`, `XDG_CURRENT_DESKTOP`, …; portal contract D36). The viewer it starts then
  reaches Skarn even though the portal itself is connected through `WAYLAND_SOCKET`;
* `show-in-folder`: call `org.freedesktop.FileManager1.ShowItems([file URI], "")`; if that service is neither
  owned nor activatable, `xdg-open <parent directory>`.

No notification server on the bus → `failed("no org.freedesktop.Notifications")`. The portal never blocks its media
thread on D-Bus: notify runs in the D-Bus runtime, as the other D-Bus work does.

---

## 14. Configuration

### 14.1 `[screenshot]`

```rust
// src/screenshot/config.rs — Config gains `pub screenshot: ScreenshotConfig` (src/config/mod.rs:48).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenshotConfig {
    pub path: PathTemplate,
    pub save: bool,
    pub clipboard: bool,
    pub notify: bool,
    pub freeze: bool,
    pub cursor: bool,
    pub tone_mapping: ToneMapping,
    pub tone_mapping_knee: f32,             // S1 contract A18: 0.5 ..= 0.98
    pub tone_mapping_peak: f32,
    pub png_compression: PngCompression,
    pub ocr_command: String,
    pub ocr_language: OcrLanguage,          // try_from String: [A-Za-z0-9_]+ joined by '+'
    pub ocr_save: bool,
    pub copy_saves: bool,                   // S1 contract A19
    pub colors: Vec<Rgba>,                  // src/decor/image.rs:89-94 parses "#rrggbb[aa]"
    pub widths: Vec<f32>,
    pub text_sizes: Vec<f32>,
    pub text_font: String,
    pub text_bold: bool,
    pub dim: f32,
    pub window_snap: WindowSnap,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToneMapping { #[default] Rolloff, Clip }
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PngCompression { Fast, #[default] Balanced, High }   // png::Compression::{Fast, Balanced, High}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WindowSnap { #[default] Frame, Client }
```

| Key | Type | Default | Meaning |
|-----|------|---------|---------|
| `path` | string | `"$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"` | where saved screenshots go (§10) |
| `save` | bool | `true` | Done saves the PNG |
| `clipboard` | bool | `true` | Done copies the image |
| `notify` | bool | `true` | notify when a bind's screenshot is done |
| `freeze` | bool | `true` | freeze the screen while selecting (SH-13) |
| `cursor` | bool | `false` | include the pointer |
| `tone_mapping` | `"rolloff"` \| `"clip"` | `"rolloff"` | HDR to SDR (§6, S1 contract A18) |
| `tone_mapping_knee` | float | `0.90` | where the roll-off starts, relative to reference white; 0.5..=0.98 (§6.5) |
| `tone_mapping_peak` | float, cd/m² | `0.0` | 0 = the display's peak (SH-15); > 0 replaces it; must be 0 or 100..=10000 |
| `png_compression` | `"fast"` \| `"balanced"` \| `"high"` | `"balanced"` | the saved file's compression; the clipboard's is always fast |
| `ocr_command` | string | `"tesseract"` | the OCR program, looked up on `PATH`; not empty |
| `ocr_language` | string | `"eng"` | tesseract `-l` (`eng`, `eng+swe`) |
| `ocr_save` | bool | `true` | OCR also saves the image, without annotations (SH-24, S1 contract A19) |
| `copy_saves` | bool | `true` | Copy (Ctrl+C) also saves the image, as Done does (SH-24, S1 contract A19) |
| `colors` | array of colours | `["#da4453", "#f67400", "#fdbc4b", "#27ae60", "#3daee9", "#9b59b6", "#fcfcfc", "#232629"]` | the palette, 1..=16 (the old QML's, [port] §6) |
| `widths` | array of floats | `[2.0, 4.0, 8.0]` | stroke widths, logical px, 1..=8 entries, each 0.5..=64 |
| `text_sizes` | array of floats | `[18.0, 24.0, 36.0]` | text size for each width (old: 12 + 3 × width), same length as `widths`, each 6..=200 |
| `text_font` | string | `""` | font family of text boxes; `""` = `[decorations] font` |
| `text_bold` | bool | `true` | text boxes are bold (the old QML's) |
| `dim` | float | `0.45` | darkening outside the selection, 0..=1 |
| `window_snap` | `"frame"` \| `"client"` | `"frame"` | window snap selects the window with or without Skarn's decoration |

All checks are serde errors with the line and column (`try_from` newtypes, or a `deserialize_with` that checks
the value). A reload applies to the next screenshot; an open UI keeps the snapshot it started with.

### 14.2 Bind actions

> **Contract (A1, A17, A22).** The bind action is `skarn_ipc::Action::Screenshot` (IPC.1), with the IPC's target
> spellings; 03's `BindTarget` (`"region"`, `"output"`, `"window"`, `"all"`) and `ScreenshotSpec` types are not
> built: `screenshot_action` takes `skarn_ipc::action::ScreenshotAction`. SHOT.4 replaces the `unsupported` arm
> of `run_action` (`src/ipc/actions.rs`) with the call below.

```rust
// ipc/src/action.rs (IPC.1): the variant `Action::Screenshot(ScreenshotAction)`; primary field `target`.
pub struct ScreenshotAction {
    target: ShotTarget,               // default Interactive
    edit: bool,                       // focused-output / focused-window / all-outputs: open the editor preselected
    freeze: Option<bool>, cursor: Option<bool>,
    save: Option<bool>, clipboard: Option<bool>, notify: Option<bool>,   // override [screenshot] key by key
}
```

| Bind | Request |
|------|---------|
| `"screenshot"`, `{ screenshot = "interactive" }` | `Interactive(Region)` |
| `{ screenshot = "focused-output" }` | `FocusedOutput`, at once |
| `{ screenshot = "focused-window" }` | `FocusedWindow`, at once |
| `{ screenshot = "all-outputs" }` | `AllOutputs`, at once |
| `{ screenshot = { target = { output = "DP-1" } } }` | `Output("DP-1")`, at once |
| `{ screenshot = { target = "focused-output", edit = true } }` | `Interactive(Output)` |
| the table's `save`, `clipboard`, `notify`, `cursor`, `freeze` | override `[screenshot]`, key by key |

`run_action` maps the action to `self.screenshot_action(spec, Requester::Bind)` (or the peer for the IPC's
`action` method). `passes_modal` (`src/input.rs:143-151`) adds it (SH-23). `screenshot_action` does the following:
* when the screenshot UI is visible: cancels it;
* when another dialog is visible: logs "a dialog is up" and does nothing;
* otherwise: builds the request and calls `screenshot()`; an `Err` is logged, and notified when `notify` is on.

`config.example.toml` gains `[screenshot]` with every key and these commented bind examples:

```toml
# "Print" = "screenshot"                                          # select a region, annotate, copy and save
# "Shift+Print" = { screenshot = "focused-output" }               # the focused output, at once
# "Alt+Print" = { screenshot = "focused-window" }                 # the focused window's content, at once
# "Ctrl+Print" = { screenshot = "all-outputs" }                   # every output
# "Super+Print" = { screenshot = { target = "focused-output", edit = true } }
```

Bare `Print` is a valid chord ([port] §7; portal contract A5).

### 14.3 `--check-config`

`src/main.rs` (`:274-…`) prints one more line after `capture:`:

```
  screenshot: path=/mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png (next: /mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png) save=true clipboard=true notify=true copy_saves=true freeze=true cursor=false tone_mapping=rolloff knee=0.90 peak=display png=balanced ocr=tesseract (/usr/bin/tesseract) -l eng ocr_save=true colors=8 widths=[2, 4, 8] text_sizes=[18, 24, 36] dim=0.45 window_snap=frame
```

* `next:` is the template formatted for the current time.
* `peak=` is `display` or the number.
* `ocr=` shows the command resolved on `PATH`, or `(not found)`. That is a warning, not a failure, and the exit
  code stays 0.
* Screenshot binds print as the other binds do (`bind +Print -> Screenshot`).

---

## 15. Security

| Requester | Non-interactive | Interactive | Notes |
|-----------|-----------------|-------------|-------|
| Bind | allowed | allowed | the user's own key |
| IPC peer, `ClientClass::Regular`, `[capture] clients = "unsandboxed"` | allowed | allowed | the same trust as grim over Wayland (`src/capture/policy.rs:20-24`) |
| IPC peer, Regular, `clients = "portal"` | `capture-denied` | allowed; the user's confirmation in Skarn's UI is the consent | [consumers] R4, [prior] §2.7; the toolbar names the program |
| IPC peer, anything else | refused (`capture-denied`) | refused | the IPC admits no sandboxed peer (R1); this is defence in depth |
| any, session locked | `locked` | `locked` | WM.13's `is_locked()` (S1 contract A11) |

Further rules:

* **The capture class follows the policy.** `may_screenshot(requester, interactive)` calls
  `policy::may_capture(class, self.capture.policy())` (`src/capture/policy.rs`) for non-interactive IPC. A reload
  that switches to `"portal"` affects requests accepted afterwards; jobs already rendering finish.
* **Nothing of Skarn's own UI is ever captured** (SH-5). A program therefore cannot screenshot a portal picker or
  the sharing indicator, and cannot learn what a consent dialog shows.
* **Synthetic input** (the IPC input verbs, virtual keyboard or pointer, EIS; other S1 areas) must never reach the
  screenshot UI, since it is a modal dialog ([consumers] R3: "Never deliver synthetic input to Skarn's own modal
  UI"). An interactive IPC screenshot's consent depends on this. It is required from those areas (§20).
* **IPC-initiated interactive UIs** ignore confirming actions for the first 500 ms (`picker::GUARD`,
  `src/ui/picker.rs:93`), so a click meant for a window does not confirm a UI that appeared under it. Cancelling
  is always possible.
* **Files an IPC peer names**: absolute path, at most 4096 bytes, no NUL; opened `O_NOFOLLOW|O_CLOEXEC` and
  `O_CREAT|O_EXCL` unless `overwrite`. Skarn writes with the peer's own uid, which is no more than the peer can
  do itself.
* **Limits** (SH-30) keep a peer from turning stills into an unannounced screencast: at most 2 per second per
  connection. Screenshots are not capture sessions, so the sharing indicator does not show for them, just as a
  grim screenshot never shows it (portal contract M6.4 acceptance). Every IPC screenshot is logged at info with the
  peer's pid and program, the target and the deliveries. The `screenshot-taken` event lets a bar show that one
  was taken.
* **The clipboard** is only set when asked for (IPC default off); a program cannot make Skarn put a screenshot on
  the clipboard behind the user's back unless it asks for it explicitly.
* **Thumbnails** are in `$XDG_RUNTIME_DIR/skarn/screenshots/` (0700), readable only by the user.

---

## 16. Tests that run without a live session

Nothing here starts Skarn on KMS, opens libseat or connects to the user's session:
* The CPU tests need nothing.
* The GPU tests need only a Vulkan device, through the render node (`VulkanRenderer::new_for_any_device`, as
  `src/capture/tests.rs:1590-1592`); `/dev/dri/renderD128` is mode 0666 here ([skarn] §8).
* The portal tests run on a private `dbus-daemon` with a fake Skarn (`portal/tests/common/mod.rs:1-7`).

### 16.1 CPU unit tests (`cargo test -p skarn`, `cargo test -p skarn-protocols --all-features`)

| Module | What is tested |
|--------|----------------|
| `color::math` | `Rolloff` (S1 contract A18):<br>• the identity up to the knee, exactly (bit for bit on the CPU path);<br>• `map(L_w) = L_ref` within 1e-4, and `map(> L_w) = L_ref`;<br>• strictly increasing over 10 000 samples from the knee to L_w;<br>• value and slope continuous at the knee (finite differences, 1e-3);<br>• paper white (L_ref) maps to 0.950·L_ref ± 1e-3 for knee 0.9 and peaks 400, 1015, 4000 and 10 000 cd/m², and to the closed form (1 + k)/2 + (1 − k)/(2S²) within 1e-5 for every peak from 210 to 10 000 cd/m² (300 gives 0.9515);<br>• `map_rgb` keeps channel ratios within 1e-5;<br>• `Rolloff::new` is `None` at ≤ 1.01 × L_ref, for NaN or 0, and for a knee outside (0, 1);<br>• the §6.5 tables within 1e-3.<br>`source_peak` for PQ with and without `max_cll` and mastering, HLG, extended sRGB with a range, and invalid metadata.<br>`conversion()` with `Clip` equals a pinned snapshot for 12 sources × 3 states (D30 unchanged); with `Rolloff`, `tone` is set only for HDR-tagged sources on SDR targets and never on PQ targets, and **for every SDR source the conversion equals the `Clip` one** (white stays white); `convert_pixel` gives identical results for SDR sources in both modes. |
| `render::pipeline` | tone packing into `color_params2.w` and the matrix rows' `w`; still 240 bytes |
| `color` | `OutputColorState::SDR` and `hdr()` are `Clip`; `is_passthrough` does not depend on `hdr_to_sdr` |
| `backend::hdr` | `content_decision(&OutputColor)`, extracted from `update_auto_hdr` so it can be tested: with `hold` there is no timer arming or cancelling and no request, in auto, on and metadata-change situations; without `hold`, today's decisions (the existing tests keep passing) |
| `screenshot::compose` | `export_grid`: §4.3's two worked examples; ties; lowering to `max_side`; empty or outside regions; half-pixel rounding away from zero; a rotated output (swapped sides); negative layout coordinates. `snap_region` is idempotent. |
| `screenshot::annotate` | undo, redo and a new edit clearing redo; `Change` of a re-edited text box; the limits; `text_at` with a fake `TextRaster`; **goldens**: each shape (and a text box with a fixed stand-in `TextRaster`) rasterised into 64×48 at scales 1 and 1.5, compared with `src/screenshot/testdata/annotate-*.png` (per channel ±2, ≤ 0.1 % of pixels differing; `SKARN_BLESS=1` rewrites them) |
| `screenshot::png` | decoding with the `png` crate:<br>• RGB for opaque images, RGBA with straight alpha (exact, per the rounding rule) for translucent ones;<br>• an sRGB chunk, no cICP, `tEXt` Software;<br>• all three compressions decode to the same pixels. |
| `screenshot::save` | `PathTemplate` errors (`%Q`, relative, no `.png`, empty) with line and column through the config parser; rendering with a fixed time and environment (the user's template → `/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png`), `~` and `$XDG_PICTURES_DIR`; `write_new` in a temporary directory (makes directories; `-2` and `-3` when taken; existing files keep their content and mtime; no temporary file left); the `EINVAL` and `EPERM` fallbacks through an injected renamer; `write_path` without overwrite → `file-exists`, and `O_NOFOLLOW` refuses a symlink; `write_fd` to a pipe with a reader thread, and a stalled pipe failing after a 100 ms stall limit |
| `screenshot::ocr` | `preprocess` (grey values, double size, translucent over white), the PGM header, `tidy`; `run` with fixture scripts in `src/screenshot/testdata/`:<br>• `fake-tesseract.sh` checks its arguments and the PGM on stdin, and prints fixed text;<br>• `fail.sh` exits 1 with "Failed loading language 'xyz'" → `OcrFailed`;<br>• `hang.sh` is killed by a 200 ms timeout, and by the cancel flag;<br>• a missing command → `OcrUnavailable`. |
| `screenshot::worker` | a whole job on the CPU:<br>• pattern + annotations → the file decodes to the golden;<br>• `ClipboardPng` arrives before `Done`;<br>• a cancel between steps removes the temporary file;<br>• a full queue returns the job;<br>• a panicking job (test hook) → `encode-failed`, and the next job runs. |
| `screenshot` (state) | the policy table of §15 (bind or IPC × policy × interactive); the limits with a fake clock (token bucket, one per connection, one interactive, the queue); the deliveries of §3.4; the kebab-case error codes; bind action → request |
| `config` | defaults; every key of §14.1 with a bad value → an error with line and column; `"screenshot"`, `{ screenshot = "focused-window" }`, `{ screenshot = { target = "focused-output", edit = true } }`, `{ screenshot = "window" }` → error (A17); `{ screenshot = { bogus = 1 } }` → error; `config.example.toml` parses |
| `input` | `KeyFilter::press` with `modal = true`: a screenshot bind → `KeyAction::Bind`; any other bind → `KeyAction::Ui` |
| `ui::kit::text_edit` | inserting and deleting across multi-byte chars (å, 🙂); newlines; Up and Down keeping the column; Home and End per line; word moves; `max_bytes` |
| `ui::screenshot` | the dialog through the modal manager with made-up outputs (the colour picker tests' helpers, `src/ui/color_picker.rs:447-485`):<br>• a drag gives a snapped selection;<br>• a click selects the output;<br>• window snap;<br>• handles resize;<br>• moving clamps;<br>• the toolbar below, above or inside;<br>• `preferred_host` moves it between two outputs;<br>• Esc in each phase;<br>• Enter with and without a focus ring;<br>• Ctrl+C/S/T give the outcomes;<br>• the IPC guard;<br>• undo and redo;<br>• committing a text box;<br>• outputs changing → `Cancel(Unavailable)` answered as `outputs-changed`. |
| `decor` | `render_block`: lines and caret stops (skipped when no font is found, as the existing text tests do); the new glyphs are drawn inside their box |
| `ui` (manager) | a test raw-pointer dialog gets every button off the card and the release of a press that ends over the card; `prepare` refusing answers `cancelled`; `rehost` |
| protocols | the roundtrip covers `skarn_notifier_v1`: a regular client does not see it, the portal does; the `notify` arguments; `sent` and `failed`; `invalid_serial` |
| `portal` (Skarn side, `src/portal/tests.rs`) | `Skarn::notify` → a `notify` event on the bound object; `NotifyUnavailable` without a bind; string clipping; serials counting from 1 |

### 16.2 GPU tests (`cargo test -p skarn -- --ignored`)

| Test | Check |
|------|-------|
| `still_is_the_capture` | a `CaptureScene::for_test` of solid SDR elements through `render_scene_into` (`Abgr8888`, scale 1) reads back exactly; the same scene in 10-bit and FP16 views keeps the passthrough values |
| `display_copy_is_exact` | a PQ FP16 texture with values above reference white, tagged `HDR_PQ_BT2020` and drawn in the HDR state into FP16, keeps its bits. Drawing that result as a `PhysicalTexture` into another FP16 target keeps them again: the frozen screen is the screen. |
| `physical_texture_one_to_one_at_1_5` | a 2560×1440 checkerboard as a `PhysicalTexture` in a tracker at scale 1.5 → every pixel identical; the same texture as a `TextureRenderElement` of logical size 1707 is **not** (documents SH-8) |
| `crop_and_compose` | §4.3's two-output example with a gradient still at 1.5 and one at 1.0: the anchor's part is bit-exact, the other within bilinear tolerance; a single-output crop in strips equals a direct `copy_texture` |
| `readback_strips` | a 3840×2160 texture in 8 MiB strips equals one copy, row placement included |
| `tone_mapped_still` | a PQ ramp with `max_cll` 1000 in a still with `Rolloff { knee: 0.9, peak_cap: 1015 }` vs `convert_pixel`: within 1 LSB; its values below the knee equal a `Clip` still's exactly |
| `sdr_still_equals_capture` | a scene of sRGB, gamma 2.2 and BT.1886 SDR surfaces drawn as a `Rolloff` still and as an ext-image-copy-capture frame (`Clip`, portal D30): byte-identical |

### 16.3 `skarn --test-renderer` (`src/render/selftest.rs`)

Three more checks, printed like the others:

1. **Roll-off parity.** A 1024-step PQ ramp and 64 saturated colours drawn into 8-bit sRGB with `Rolloff`, against
   `convert_pixel` quantised: ≤ 1 LSB. With `Clip` the results equal the existing clip check.
2. **`solid.frag` with a PQ source** and `Rolloff` (single-pixel buffers); an sRGB solid is unchanged by `Rolloff`.
3. **A `PhysicalTexture` passthrough** on an FP16 PQ target is bit-exact.

### 16.4 `skarn --ui-preview [dir]` (`src/ui/preview.rs`)

The screenshot tool is shown by the modal manager over stand-in frozen views. The SDR view is a gradient with
text-like stripes; the HDR view is FP16 PQ with a 1000 cd/m² patch. It is rendered at scales 1, 1.5 and 2, SDR
and HDR, as `screenshot-<sample>-<scale>x-<sdr|hdr>.png`.

Samples:
* `idle`: everything dimmed;
* `selected`: toolbar below;
* `bottom`: toolbar above;
* `full`: toolbar inside;
* `annotated`: one of each shape in palette colours, and a text box with its caret;
* `two-outputs`: a selection over a 1.0 and a 1.5 output, the toolbar on the one with the bottom centre;
* `window-snap`: a highlighted stand-in window.

Checks:
* **Pixels.**
  * Inside the selection: the view's texels exactly (SDR bytes; HDR FP16 PQ bits, a passthrough).
  * Outside it: the view blended with the dim in the target's encoding (modelled as the existing `expected`,
    `preview.rs:1715`).
  * The border's two lines and the handle centres.
  * The toolbar per the kit's model (`check_pixels`).
  * The centre points of each stroke in its colour (±2/255 SDR).
* **Damage.** An idle second render damages nothing. A pen segment damages only its bounds (and the pointer's).
  Moving the selection damages the old and new border and dim areas only.
* **The other output** shows its own view and dim; the toolbar is only on the host.

### 16.5 Portal (`cargo test -p xdg-desktop-portal-skarn --test notify`)

`portal/tests/notify.rs` (new) uses the private bus, a fake `org.freedesktop.Notifications` written with zbus in
the test (it records `Notify` arguments; `GetCapabilities` is configurable), and the fake Skarn
(`portal/tests/common/skarn.rs`), which gains the notifier global. It checks:
* `notify` → `sent`, with the right `Notify` arguments: hints, actions only with the `actions` capability, escaping
  only with `body-markup`;
* `ActionInvoked("show-in-folder")` → a fake `org.freedesktop.FileManager1.ShowItems` is called;
* `default` → the `xdg-open` stub (a fixture script first on `PATH`) writes its marker file;
* no notification service → `failed`.

### 16.6 What needs a live session

The milestone test of §17.2. When the IPC area's headless backend exists, an end-to-end check becomes possible
without KMS: `skarn msg screenshot output HEADLESS-1 -o - > a.png`, compared with the headless output's own
readback.

---

## 17. Work packages

> **Contract (S1 contract §2.3).** That table, with its lanes, hot files and waves, is binding; this section keeps
> the detail. Changes: SHOT.1 is the roll-off (A18); SHOT.2 has no action types (IPC.1's) and adds
> `tone_mapping_knee` and `copy_saves`; SHOT.4 adds `Deliveries::memory`, the `screenshot` arm with its IPC reply
> (A17), `frame` and `hide_pid` (A36), the complete `ScreenshotDone`/`ScreenshotTaken` with `info()`, and depends on
> SHOT.5 and IPC.3 as well; SHOT.7 follows A19 and owns the scenarios SH-2, SH-3, SH-5, SH-6, SH-8 (it depends on
> TEST.5 and TEST.6); SHOT.10 owns SH-1 and SH-4; SHOT.11 writes `docs/SCREENSHOT.md` and the HDR section only
> (README and ARCHITECTURE are DOC.1's). The clipboard's provider is WM.11. The lock query SHOT.4 uses is WM.2's
> placeholder until WM.13 (A31).

### 17.0 Rules

These are the house rules (portal contract §6.0):
* A package is done when its acceptance passes, `cargo test` and `cargo clippy` of the crates it touched pass,
  renderer packages keep `skarn --test-renderer` green, UI packages keep `skarn --ui-preview` green, and every
  config key it adds is in `config.example.toml`.
* Two packages run at the same time only if they share no file, except the append-only files marked (A).

Hot files of this area (other S1 areas that edit them must serialise with these packages):
* `src/config/mod.rs`, `config.example.toml`, `src/main.rs`, `src/state.rs`, `src/backend/apply.rs`, `Cargo.toml` (.2);
* `src/input.rs` and `src/backend/render_elements.rs` (.4);
* `src/ui/mod.rs` (.6, then .7 for the `mod` line and the `ui_answer` arm);
* `src/backend/hdr.rs` (.1 literal, .5);
* `src/portal/{mod,protocol}.rs` and the protocol XML (.8);
* `portal/src/dbus/mod.rs` (.9);
* `src/hooks.rs` (A, .4).

### 17.1 Packages

| Id | Package | Files | Depends on | Acceptance |
|----|---------|-------|------------|------------|
| S1.SHOT.1 | The roll-off (S1 contract A18): `HdrToSdr`, `Rolloff`, `source_peak`, `Conversion.tone`, GLSL, push constant packing, selftest parity, HDR.md section | `src/color/{mod,math}.rs`, `shaders/{color,push_constants}.glsl`, `shaders/prebuilt/{texture,solid}.frag.spv` (rebuilt with glslc), `src/render/{pipeline,selftest}.rs`, `src/backend/hdr.rs` [H] (the `sdr_state` literal only), `docs/HDR.md` | — | §16.1 colour and pipeline tests; `skarn --test-renderer` PASS with the roll-off checks, under the validation layer; the D30 snapshot unchanged; a live session looks the same (the display never uses `Rolloff`) |
| S1.SHOT.2 | `[screenshot]` config, `PathTemplate`, bind actions, `--check-config`, `ScreenshotState` skeleton (`new`, `apply_config`, `ScreenshotId`, `FinishAction`), the `Skarn.screenshot` field; `screenshot_action` logs "not yet" | `src/screenshot/{mod,config,request}.rs` (new), `src/config/mod.rs` [H], `src/main.rs` [H], `src/state.rs` [H], `src/backend/apply.rs` [H] (one line), `src/input.rs` [H] (the `run_action` arm only), `config.example.toml` [H], `Cargo.toml` [H] (`chrono = { version = "0.4", default-features = false, features = ["clock", "std"] }`, `dirs = "6"`: the versions the portal already locks) | — | §16.1 config tests; `skarn --check-config config.example.toml` prints the screenshot line; the user's path renders to `/mnt/HDD/…`; `"Print" = "screenshot"` parses |
| S1.SHOT.3 | CPU pipeline: PNG, saving, OCR, worker, annotation model and rasteriser, goldens, `TextRenderer::render_block`, `TextRaster` | `src/screenshot/{png,save,ocr,worker,annotate}.rs` (new), `src/screenshot/testdata/*` (new), `src/decor/text.rs` | .2 | §16.1 tests of these modules, goldens included |
| S1.SHOT.4 | Capture engine and non-interactive screenshots: requests, policy, limits, stills, window target, grid, crop and compose, strip readback, `PhysicalTexture` + `SkarnRenderElement::Physical`, `hdr_content` in scenes, `on_screenshot_taken` and output hooks, `screenshot_action` for focused-output/focused-window/all-outputs; clipboard and notify are "unavailable" stubs | `src/screenshot/{mod,request,freeze,compose,tests}.rs`, `src/capture/{scene,render,mod}.rs` (visibility, `hdr_content`), `src/backend/render_elements.rs` [H], `src/hooks.rs` (A), `src/input.rs` [H] (`passes_modal`) | .1, .2, .3 | §16.2 GPU tests. Live: `{ screenshot = "focused-output" }` on an SDR output gives the same decoded pixels as `grim -o <output>`, on an HDR output with HDR content a tone-mapped PNG; `{ screenshot = "focused-window" }` equals `grim -T <id>`; `{ screenshot = "all-outputs" }` over two outputs; nothing on screen changes, and a fullscreen mpv stays zero-copy (`element presentation changed` does not log) |
| S1.SHOT.5 | `hdr = "auto"` hold: `OutputColor::hold`, `display_peak`, `content_decision`, `set_color_hold` | `src/backend/hdr.rs` [H] | — | §16.1 `backend::hdr`. Live: in `auto`, freeze while an HDR video plays, close the player and wait 5 s: the output stays HDR until the UI closes, then switches after `auto_hdr_timeout` |
| S1.SHOT.6 | UI kit: `Dialog` hooks, manager changes (§8.1), `ModalOwner::Screenshot`/`Outcome::Screenshot`, `UiKey::text`, `PointerSpot::global`, `DamagedOutputs`, `rehost`; `TextEdit`; toolbar widgets; glyphs | `src/ui/mod.rs` [H], `src/ui/kit/{text_edit (new),widgets}.rs`, `src/decor/buttons.rs` | .2 (`ScreenshotId`), .3 (`Annotation`) | §16.1 kit, manager and glyph tests; the existing `ui` tests and `--ui-preview` samples pass unchanged |
| S1.SHOT.7 | The screenshot dialog (§7), the interactive path in `src/screenshot/mod.rs` (`screenshot_ui_prepare`, `screenshot_ui_answered`), strings, preview samples | `src/ui/screenshot/{mod,select,canvas,layer,toolbar}.rs` (new), `src/ui/mod.rs` (A: `mod` line, `ui_answer` arm), `src/ui/{strings,preview}.rs`, `src/screenshot/mod.rs` | .4, .5, .6 | §16.1 `ui::screenshot`; `--ui-preview` screenshot samples PASS; items 1–6 of the milestone test (clipboard excepted) |
| S1.SHOT.8 | `skarn_notifier_v1`: XML, roundtrip, Skarn side (`Skarn::notify`), notification texts and thumbnails | `protocols/protocols/skarn-portal-v1.xml` [H], `protocols/tests/roundtrip.rs`, `src/portal/{notify (new),mod,protocol}.rs` [H], `src/portal/tests.rs`, `src/screenshot/notify.rs` (new), `src/screenshot/mod.rs` | .4 | protocol roundtrip; `src/portal/tests.rs` notify cases; with `SKARN_PORTAL=target/debug/examples/portal-probe` the probe prints `notify` events (the probe learns `notifier`) |
| S1.SHOT.9 | Portal notifications: D-Bus `Notify`, capabilities, actions | `portal/src/notify.rs` (new), `portal/src/media/{api,skarn_portal}.rs`, `portal/src/dbus/mod.rs` [H], `portal/tests/{notify.rs (new), common/skarn.rs}` | .8 | §16.5; the existing portal tests pass. Live: a Done shows the Quickshell toast with the image, and "Show in Folder" opens Dolphin on the file |
| S1.SHOT.10 | The clipboard: `set_compositor_clipboard` for images and OCR text; enabling Copy; the IPC `clipboard` field | `src/screenshot/mod.rs`, `src/ui/screenshot/toolbar.rs` | .7, the wm area's compositor-owned selection package | Live: after Done, `wl-paste --list-types` shows `image/png` and `wl-paste` yields the same pixels as the file; `cliphist list` has it; `xclip -selection clipboard -t image/png -o` in an X11 terminal gets it; OCR → `wl-paste` prints the text |
| S1.SHOT.11 | Documentation | `docs/SCREENSHOT.md` (new), `docs/{HDR,ARCHITECTURE}.md`, `README.md`, `config.example.toml` [H] | all | review; `skarn --check-config config.example.toml` |

Lanes:
* colour: `.1`;
* CPU: `.2 → .3`;
* HDR: `.5`;
* kit: `.6` (after `.2` and `.3`);
* then `.4` (after `.1`, `.2`, `.3`), then `.7` (after `.4`, `.5`, `.6`), then `.10` (with the wm package);
* protocol: `.8` (after `.4`), then `.9`;
* `.11` last.

`.1`, `.2` and `.5` can start at once.

### 17.2 Milestone test (human, on the user's session: DP-1 4K at 1.5, `hdr = "on"`)

> **Contract.** The user's checklist is S1 contract §3.2 (T8, T9, T10, T27–T30 carry these items, with A19's keys:
> Ctrl+C copies and saves, OCR saves the image).

1. **Freeze.** `Print` freezes with no visible change to the picture; an HDR video's highlights stay bright. The
   screen dims and the pointer is a crosshair.
2. **Selection.**
   * Dragging selects, with handles, and a label in physical pixels (`1920 × 1080`).
   * The toolbar is below the selection, or above it at the bottom edge.
   * Moving, resizing and arrow-key nudges work.
   * `W` snaps to windows, and a click selects the whole output.
3. **Annotations.** Draw pen strokes in two colours, an arrow, a rectangle, an ellipse and a text box ("åäö test").
   Undo twice and redo once; the picture follows.
4. **Done.**
   * Enter: the UI is gone on the next frame.
   * Within about a second, a notification "Screenshot copied — Saved as Screenshot_….png".
   * The file in `/mnt/HDD/Pictures/Screenshots` is the selection with its annotations at 1.5.
   * `wl-paste | file -` says PNG (after `.10`).
5. **OCR.** `Print`, select text, Ctrl+T: "Text copied", and the text is on the clipboard.
6. **Cancel.** `Print` `Print`, and `Print` Esc, cancel; nothing is saved.
7. **HDR.** `{ screenshot = "focused-output" }` over an HDR game: HDR paper white at about 249, highlights rolled off
   into 252–255, SDR windows exactly as on screen (S1 contract §3.2 T27). With `tone_mapping = "clip"` they clip.
8. **Scanout.** A fullscreen mpv: freeze, then close the UI; `RUST_LOG=skarn=debug` shows the output back to zero-copy
   right after.
9. **IPC.**
   * `skarn msg screenshot focused-window -o - | file -` says PNG.
   * With `[capture] clients = "portal"` it answers `capture-denied`.
   * `--interactive` opens the UI captioned "Screenshot for skarn".
10. **Two outputs** of different scales: a region over both is saved at the higher scale, and the anchor output's
    pixels match a `grim -o` of it.

---

## 18. Risks

1. **The roll-off leaves highlights little room.** Paper white lands at 0.95 (249) and everything from 2× paper
   white to the peak within the top four code values (§6.5): that is what keeping white white costs.
   * Mitigations: a lower `tone_mapping_knee` (0.80 keeps more highlight detail, paper white 243), or
     `tone_mapping = "clip"`.
   * The numbers are computed, not viewed on the user's monitor.
2. **Push constant reuse.** The roll-off uses the `w` of the matrix rows and `color_params2.w`. Any later use of those
   slots collides; the GLSL and Rust comments must say so. The block cannot grow past 256 bytes on this GPU
   anyway ([ARCHITECTURE] facts).
3. **GPU memory while frozen:** about 100 MB per 4K HDR output (still + FP16 copy) plus 33 MB per annotation layer.
   With three 4K HDR outputs that is about 300 MB. A failed allocation fails the freeze with `render-failed` rather
   than degrading. Not measured.
4. **Main-thread costs.** Scene builds and submissions at freeze (a few ms per output), readback `memcpy`
   (≤ 8 MiB per event), the live annotation raster (bounded by dirty rectangles; an undo of a large shape redraws
   its bounds), and text layout of the box being edited. All are estimates; nothing is measured.
5. **Text input.** No compose, dead keys or IME; movement by chars, not graphemes. Swedish dead keys (´ ¨ ~) type
   nothing in text boxes.
6. **Notifications depend on the portal** (default on) and a notification server (Quickshell's NotificationServer
   for the user). If the portal is disabled, or has failed, nothing is shown.
7. **The clipboard depends on the wm area's selection refactor**, including non-blocking serving and XWM
   bridging. Until then Copy is disabled and IPC `clipboard` is refused.
8. **Filesystems.** `RENAME_NOREPLACE` and hard links are not everywhere. The last fallback (`create_new` +
   write) is not atomic: a crash can leave a partial file under the final name. On `/mnt/HDD` the filesystem type
   was not checked.
9. **Multi-output exports** resample the non-anchor outputs (bilinear): not bit-exact there, by design.
10. **Freeze forces composition** of every output while the UI is up: an FP16 4K composition per UI change at
    240 Hz. Only the damage is redrawn, but the first frame is full.
11. **Timing.** PNG encoding and OCR take long on 4K images (unmeasured). The clipboard gets a separate fast encode,
    which doubles the CPU time for Done.
12. **Consent.** Interactive IPC screenshots under `clients = "portal"` rely on synthetic input never reaching the
    modal UI. That rule is another area's to implement (§20).
13. **Outputs changing cancels** the UI: a monitor that sleeps and wakes (DPMS) mid-selection loses the
    screenshot, if DPMS changes the output's mode or presence (the DPMS design decides).
14. **tiny-skia's anti-aliasing** may change between versions; the goldens have a tolerance for that.
15. **The contract's element-variant rule.** D10 made `Thumbnail` a one-time addition; `Physical` is a second one,
    with an owner (S1.SHOT.4). Another area must not add a similar one.

---

## 19. Decisions the user may want to revisit

> **Contract (U3, U6).** Items 1–3 are decided by the user: the roll-off keeping white white (A18), Ctrl+C copying
> and saving (`copy_saves = true`) and OCR saving the image (`ocr_save = true`) (A19). Every other item is accepted
> as proposed. `hide_caller` (item 11) and the frame for a window target (item 8's alternative) are available to the
> IPC on request (A36: `ScreenshotRequest::{hide_pid, frame}`); the defaults stay as items 8 and 11 say.

| # | Decision taken | Alternatives |
|---|----------------|--------------|
| 1 | `tone_mapping = "perceptual"` by default: BT.2390 with the target at reference white and the source peak capped at the display's (§6.5: paper white at 0.78) | `"clip"` (D30, bit-exact SDR, highlights blown); a curve that keeps reference white at 1.0 and compresses only above it with a small headroom; a different default for `tone_mapping_peak` (for example 400: paper white 0.90, highlights above 400 clipped) |
| 2 | Ctrl+C copies only; Enter does copy + save per config | the old flow: Ctrl+C = copy + save |
| 3 | OCR copies text and does not save (`ocr_save = false`) | the old flow saved the image too |
| 4 | `png_compression = "balanced"` for files | `"fast"` (larger files, faster), `"high"` |
| 5 | `cursor = false`, and no toggle in the UI | a `P` toggle in the UI (needs a still with and one without the pointer) |
| 6 | Multi-output regions are exported at the largest scale; lower-scale parts are upscaled | the smallest scale; forbid spanning outputs (the old QML could not span) |
| 7 | Outputs changing cancel the UI | keep going on the unaffected outputs |
| 8 | The window target is the client area without decorations (D23); interactive window snap takes the frame | decorations in the window target (needs a frame-aware window scene) |
| 9 | `freeze = false` captures at confirmation and draws over the live screen | freeze only the region once selected |
| 10 | Notifications only through the portal, no `notify-send` fallback | spawn `notify-send` when the portal is not bound |
| 11 | Not in S1: `hide_caller` for IPC, an HDR companion file (the user said SDR only), blur/pixelate/highlighter tools, moving or deleting single annotations | add later; the model has room (`Edit`) |
| 12 | Default `path` = `$XDG_PICTURES_DIR/Screenshots/Screenshot_%Y%m%d_%H%M%S.png`; the user sets `/mnt/HDD/…` | make the user's path the default |
| 13 | Interactive IPC screenshots are allowed under `clients = "portal"` | refuse them too |
| 14 | No sharing indicator for IPC stills (parity with grim) | a short "screenshot taken" flash in the indicator |
| 15 | Selection border in black and white rather than the theme accent | the theme accent (`#4c5a78` in the user's config, poor contrast) |
| 16 | The screenshot bind toggles the UI and does nothing while another dialog is up | queue a screenshot behind the dialog |
| 17 | The roll-off only for the native tool; the portal's Screenshot and the display keep the clip | use it for the portal's Screenshot too (a change of D30) |

---

## 20. Interfaces

### 20.1 This area provides

| Interface | Where | For |
|-----------|-------|-----|
| `Skarn::screenshot`, `screenshot_action`, `screenshot_cancel`, `screenshot_connection_closed`, `screenshot_interactive`; the types of §3.2 | `src/screenshot/{mod,request}.rs` | IPC area (requests, `action`, cancellation, `skarn msg`) |
| JSON field names, error codes and the event of §3.8 | this document | IPC area (the `skarn-ipc` types crate) |
| `Skarn::on_screenshot_taken(&ScreenshotTaken)` | `src/hooks.rs` (A) | IPC area (the `screenshot-taken` event) |
| the semantics of `skarn_ipc::Action::Screenshot` (S1 contract A1, A17) | `src/screenshot/mod.rs` (`screenshot_action`) | IPC area (action parity), port area (`"Print" = "screenshot"`) |
| `Skarn::notify(Notification)` and `skarn_notifier_v1` | `src/portal/notify.rs`, protocol XML | any area that wants a desktop notification (config errors, lock, …) |
| `HdrToSdr`, `Rolloff`, `source_peak` | `src/color/{mod,math}.rs` | S2 panel thumbnails, future HDR-to-SDR paths |
| `Dialog` hooks (§8.1), `TextEdit`, `render_block`, toolbar widgets and glyphs, `PhysicalTexture` | `src/ui/…`, `src/decor/…`, `src/backend/render_elements.rs` | any later Skarn dialog (lock screen fallback, S2) |
| `OutputColor::hold`, `display_peak`, `Skarn::set_color_hold` | `src/backend/hdr.rs` | any feature that freezes an output |

### 20.2 This area consumes

| Interface | Provider | Needed by | Without it |
|-----------|----------|-----------|------------|
| `Skarn::set_compositor_clipboard(CompositorSelection)`, with Wayland, data-control and X11 offers and non-blocking serving (§11) | wm area (compositor-owned selection) | S1.SHOT.10 | Copy disabled; IPC `clipboard` refused |
| `Skarn::focused_output() -> Option<Output>` | wm/workspace area | `FocusedOutput`, `InteractiveStart::Output`, `{ screenshot = "focused-output" }` | the output under the pointer |
| `window_place` / `capture.toplevel` covering windows on hidden workspaces | workspace area ([skarn] §7 "Capture" row) | the window target | hidden-workspace windows cannot be captured by id |
| `Skarn::is_locked() -> bool` and the hook `on_lock_changed(locked)`, whose body SHOT.4 extends with `screenshot_session_locked()` (S1 contract A11) | lock area: WM.2's placeholder answering `false` from wave 1 (S1 contract A31), WM.13's real state from wave 8 | §15 and SH-25 | until WM.13 merges the placeholder says unlocked, which is true: there is no session lock before WM.13 |
| IPC admission filling `Requester::Ipc(IpcPeer { class: Regular, … })`, fd passing, JSON mapping, per-connection close notification, `skarn msg screenshot` | IPC area | §3 | no IPC screenshots |
| Synthetic input (IPC input verbs, virtual keyboard or pointer, EIS) never delivered to a modal dialog | IPC and input areas ([consumers] R3) | §15 consent | interactive IPC consent is weakened |
| The portal binding `skarn_notifier_v1` | this area (S1.SHOT.9) | §13 | no notifications |

### 20.3 Notes for the port area

* `Print` binds to `"screenshot"` in `~/.config/skarn/config.toml`.
* `modules/Screenshot.qml`, `scripts/screenshot-finish.sh` and `IpcHandler { target: "screenshot" }` go. The last
  may stay as a forwarder that runs `skarn msg screenshot interactive`.
* The toast for screenshots comes from the portal's notification to Quickshell's NotificationServer, as
  `notify-send` did before, with the same app name and icon.
