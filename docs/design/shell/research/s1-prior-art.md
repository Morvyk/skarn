# Prior art and primary sources for S1: HDR screenshots, compositor IPC and workspaces

**Scope.** This is research only. I did not modify the repository, `~/.config` or the session. I read the user's configs without changing them.

**Conventions**
- `SK:` means `/mnt/HDD/Projects/Skarn` at commit `35b43af` on the `portal` branch.
- `$S` means `/tmp/claude-1000/-mnt-HDD-Projects-Skarn/1f23c9f6-25da-4f63-bf23-439b8841f9c6/scratchpad/shell/prior-art/src`. It holds shallow clones made for this report:

| Clone | Commit and date |
|---|---|
| kwin | `de127c1` (2026-09-25) |
| gnome-shell | `209865c` |
| mutter | `888a7b7`, `version: '51.0'` |
| niri | `e3c5225` |
| Hyprland | HEAD `e368c13`, plus tag `v0.56.2` (the installed version) |
| hyprland-wiki | `c04680a` |
| quickshell | `4594680` |
| spectacle | `e509850` |
| gamescope | `ad2763d` |
| grim | `155adb1` |
| sway | `1652c54` |
| satty | `2bcd911` |
| swappy | `ff7d641` |
| waybar | `1684389` |
| flameshot | `2d47806` |
| hyprshot | `f95068d` |

**Installed versions** (from `pacman -Q`): kwin and spectacle 6.7.5, hyprland 0.56.2, quickshell 0.3.1, gamescope 3.16.25, gtk4 4.22.5, qt6-base 6.11.2, libpng 1.6.58, libavif 1.4.2, libjxl 0.12.0, tesseract 5.5.3, wayland-protocols 1.49, xdg-desktop-portal 1.22.1.

---

## 1. HDR screenshots

### 1.1 What Skarn does today (facts)

- **Captures are always 8-bit sRGB.** "Captures are drawn, never copied from what the display scanned out, and are always 8-bit sRGB, upright, at the source's native resolution" (SK:`src/capture/mod.rs:62-73`).
- **The renderer is switched to SDR for each capture pass and switched back.** The comment says "Captures are sRGB SDR whatever the output shows; the output's next frame sets its own state again" (SK:`src/capture/render.rs:384-387, 424`; the same pattern is at 660-713, 863-886 and 973-1008). The pass is offscreen. It never touches the display framebuffer or the swapchain format, which matches the user's relayed requirement ("offscreen so it doesnt interfear").
- **HDR content in a capture is clipped at the source's reference white.** SDR content comes out bit-exact. HDR content goes "through the same clip at reference white the display uses for SDR outputs" (SK:`src/capture/scene.rs:1-8`).
  - Absolute PQ/HLG sources are scaled so that the *source's* reference white lands on 1.0, then clipped: "a plain clip, not a tone mapper" (SK:`src/color/math.rs:28-30, 256-263`; SK:`docs/HDR.md:39-43`).
  - The PQ default reference white is 203 cd/m² (SK:`src/color/mod.rs:139-144`). The default SDR white in HDR mode is also 203 (ITU-R BT.2408) (SK:`src/color/mod.rs:260-262`).
- **This is a recorded decision.** Contract D30 reads "HDR sources are captured as 8-bit sRGB SDR by clipping at reference white (the existing conversion path), not tone-mapped" (SK:`docs/design/portal/00-contract.md:151`, reconciled at `:2331`).
- **The renderer can already do FP16 offscreen and read it back.** `Abgr16161616f`/`Xbgr16161616f` are render and memory formats (SK:`src/render/format.rs:48-49`), and the self-test reads an FP16 target back (SK:`src/render/selftest.rs:196-199`). In HDR mode the framebuffer is FP16 PQ/BT.2020 at "about 11 bits of precision in PQ space" (SK:`docs/HDR.md:44-59`).
- **Output mirrors are 8-bit.** The workspace source and thumbnails use `create_buffer(Fourcc::Argb8888, …)` (SK:`src/capture/views.rs:235`). An HDR capture across outputs therefore cannot reuse the mirrors. It has to draw each output's own scene.
- **The element list is built for one colour state.** Elements are wrapped for a given `OutputColorState`, which fixes their passthrough flag (SK:`src/backend/render_elements.rs:84-86`). An HDR capture therefore needs its scene built for the output's HDR state.
- **The portal writes 8-bit PNGs.** It writes "an 8-bit sRGB PNG" with an sRGB chunk (SK:`portal/src/screenshot/png.rs:3, 81-89`). PickColor returns "sRGB; an HDR output clipped at its reference white" (SK:`portal/src/screenshot/mod.rs` header).
- **The capture protocols carry no colour metadata.** `grep -i "color|transfer|primar"` over `ext-image-copy-capture-v1.xml` and `ext-image-capture-source-v1.xml` finds nothing relevant, so any protocol capture has to be assumed sRGB. Whether a colour-aware capture extension is in progress: I could not verify this.
- **The `png` crate (0.18.1, used by SK:`Cargo.toml:37` and `portal/Cargo.toml:67`) can read the HDR chunks but does not write them.** It parses cICP, mDCV and cLLI (`src/decoder/stream.rs:1051-1118`) and `Info` has the fields (`src/common.rs:689-693`). But `encode_header` never writes them (`src/encoder.rs:571-651`). `Writer::write_chunk` is public (`encoder.rs:659`), so Skarn can emit the chunks by hand between `write_header()` and `write_image_data()`.

### 1.2 What other environments do

| Environment | HDR-output screenshot | Evidence |
|---|---|---|
| **KWin / Spectacle (Plasma 6.5+)** | Renders the scene from scratch into an offscreen `GL_RGBA8` target. The target's colour description defaults to `ColorDescription::sRGB`, which is BT.709 with gamma 2.2. HDR windows are **tone-mapped** per window. Spectacle does nothing HDR-specific. | `$S/kwin/src/plugins/screenshot/screenshot.cpp:69-109`; `screenshotlayer.cpp:22-27`; `src/core/rendertarget.h:23`; `src/core/colorspace.cpp:443`. Commit `7f1ac1136e` (2025-09-03): "render the scene from scratch… allows for tone mapping of HDR content to be applied for each window as needed. BUG: 498881". The bug is "RESOLVED FIXED in version 6.5.0" (bugs.kde.org/498881). `grep -i hdr\|cicp\|RGBA64` over `$S/spectacle/src` finds nothing. |
| **KWin tone mapper** | Extended Reinhard on the ICtCp intensity, applied when the source maximum exceeds the destination maximum. The source is scaled by `dst.ref/src.ref` first. sRGB defaults to ref = max = 80; PQ defaults to ref 203 and max 10000 unless metadata says otherwise. Can be disabled with `KWIN_DISABLE_TONEMAPPING`. | `$S/kwin/src/opengl/colormanagement.glsl:168-195`; `glshader.cpp:509-541`; `colorspace.cpp:470-472, 725-752`. By my reading only (not executed): with output range 1, `f(1)=(1+1/in²)/2≈0.5`, so reference white comes out at about 50 % luminance when the content maximum is large. |
| **GNOME Shell / Mutter** (mainline) | `clutter_stage_paint_to_buffer(... COGL_PIXEL_FORMAT_ARGB32_NATIVE, NULL ...)`. The `NULL` colour state falls back to the stage's colour state. Mutter's luminance mapping is one linear multiply `(tgt.ref/src.ref)·(src.max/tgt.max)` with no tone curve, so the 8-bit target clips. The PNG goes to the clipboard as `image/png`. | `$S/gnome-shell/src/shell-screenshot.c:343-356`; `$S/mutter/clutter/clutter/clutter-stage.c:2681-2682, 2746-2754`; `clutter-color-transform.c:1001-1020`; `js/ui/screenshot.js:2633`. |
| **GNOME (in progress)** | Draft MR gnome-shell !4223, opened 2026-05-22 and still open: "write_hdr_png() … 16-bit RGBA with a cICP chunk of {9, 16, 0, 1}", "A Hable tone-mapped 8-bit sRGB thumbnail for the notification icon … and a tone-mapped pixel for pick_color()", "keeps its .png extension and image/png MIME type". UHDR JPEG was rejected as lossy. Mutter MR !5077 (window paint with an explicit format and colour state) was merged 2026-05-27 with milestone GNOME 51. | GitLab API: `merge_requests/4223` and its commits; mutter `merge_requests/5077`. Inference: GNOME 47–50 releases write 8-bit only. I read HEAD, not the 47–49 tags. |
| **niri** | No HDR at all: the tty backend only resets `HDR_OUTPUT_METADATA` (`src/backend/tty.rs:3326`). Writes 8-bit RGBA PNG with no colour chunk. The compositor sets the clipboard selection (`image/png`) itself and sends a D-Bus notification. | `$S/niri/src/utils/mod.rs:317-327, 555-598`; `src/niri.rs:6200-6300`. |
| **Hyprland 0.56.2 + grim / hyprshot** | Monitor screencopy copies the monitor's mirror texture. For clients that have not bound `wp_color_manager_v1` it sets `cmBackToSRGB = !IS_CM_AWARE`. `misc:screencopy_force_8b` defaults to true. grim composites into `PIXMAN_a8r8g8b8` and writes 8-bit PNG even when it receives 10-bit formats. hyprshot is a grim + slurp + `hyprctl -j` + `wl-copy` script; its "freeze" is `hyprpicker -r -z`. | `$S/Hyprland/src/managers/screenshare/ScreenshareFrame.cpp:202-219` (v0.56.2: 198-215); `hyprland-wiki/.../config-options.md:638`; `src/config/values/ConfigValues.cpp:601`; `$S/grim/render.c:61-67, 174`; `write_png.c:60`; `$S/hyprshot/hyprshot:75-211, 144-145`. |
| **gamescope** | The format is chosen by file extension. `.avif` gives 10-bit **lossless** AVIF (YUV444, identity matrix, full range) with BT.2020/PQ and CLLI when the base layer is HDR. It takes the CLL from the display's EDID because "games give us very bogus values". `.png` gives XRGB8888 rendered through a BT.709/gamma 2.2 screenshot LUT. | `$S/gamescope/src/steamcompmgr.cpp:3518-3523, 3551-3597, 3669-3695, 3736-3758, 308-324`. I did not trace how those LUTs map PQ. |
| **Windows** | Game Bar saves "both an HDR (JXR) and SDR (PNG) version". Snipping Tool / Print Screen produce overexposed images in HDR. | learn.microsoft.com/en-us/answers/questions/5559717 (quoted). Not verified further. |
| **Steam** | A setting reported as "Save Uncompressed HDR Screenshots as AVIF". | steamcommunity forum thread 4349988819855552317. Forum only, unverified. |

### 1.3 File formats and HDR metadata

- **PNG Third Edition** is a W3C Recommendation dated 24 June 2025 (w3.org/TR/png-3; saved copy `$S/../png3.txt`).
  - cICP, §11.3.2.6, is "the highest-precedence color chunk". It "MUST come before the PLTE and IDAT chunks". "Matrix Coefficients shall be set to 0". The spec's example for BT.2100 PQ, full range, is `09 10 00 01`.
  - mDCV (§11.3.2.7): chromaticities in units of 0.00002 and luminance in 0.0001 cd/m².
  - cLLI (§11.3.2.8): MaxCLL and MaxFALL in 0.0001 cd/m². 0 means unknown.
  - The final chunk names are upper-case `mDCV` and `cLLI`, which match the `png` crate's constants (`$HOME/.cargo/.../png-0.18.1/src/chunk.rs:39-43`).
- **Decoder support** (W3C PNG 3e Implementation Report, w3c.github.io/png/Implementation_Report_3e): cICP is supported by Blink, Firefox, WebKit, Ladybird, libpng ≥ 1.6.45, FFmpeg and libavif. mDCV and cLLI are used for tone mapping by Blink only.
  - Installed libpng 1.6.58 exports `png_get/set_cICP`, `png_get/set_mDCV` and `png_get/set_cLLI` (`nm -D /usr/lib/libpng16.so.16`).
- **Precision.** A 16-bit PQ PNG is at least as fine as Skarn's FP16 PQ framebuffer for every luminance above about 0.02 cd/m². UNORM16 steps by 2⁻¹⁶; FP16 is only finer below a signal of 2⁻⁵, which is PQ 0.0215 cd/m² (computed with Python). At 203 cd/m² one 16-bit step is 0.015 % in luminance, against 0.94 % for 10-bit PQ.
- **Alternatives.**
  - AVIF: gamescope's lossless 10-bit identity-matrix approach; libavif 1.4.2 is installed.
  - JPEG XL: lossless 16-bit; libjxl 0.12 is installed.
  - Gain-map formats (UltraHDR JPEG, ISO 21496-1) are lossy or need extra libraries. GNOME's MR author rejected them. PNG 3e has no gain map; the saved spec text contains no mention.

### 1.4 What viewers and clipboard consumers do with a PQ PNG

- **Qt 6.11.2 does not read cICP.** `libQt6Gui.so.6` imports `png_get_iCCP` and `png_get_sRGB` but not `png_get_cICP` (`nm -D --undefined-only`). A 16-bit PQ PNG in Gwenview, other KDE/Qt apps, or Quickshell's own `Image` is therefore decoded as sRGB.
  - PQ(203 cd/m²) = 0.5807, which sRGB decodes to 29.6 % linear. White looks mid-grey, and BT.2020 primaries read as BT.709 look desaturated (computed).
- **GTK 4.22 does read and write cICP.** `libgtk-4.so.1` imports `png_get_cICP` and `png_set_cICP`. That GTK uses it for clipboard `image/png` is inferred from the symbols, not traced.
- **glycin 2.1.5** loaders carry a `color_cicp` field (strings in `/usr/lib/glycin-loaders/2+/glycin-image-rs`). gdk-pixbuf 2.44 links libglycin. What pixbuf consumers finally see: I could not verify this.
- **Browsers** decode cICP per the W3C report. Whether Helium/Chromium shows it as real HDR on Linux Wayland: I could not verify this.
- **OCR.** The user's current flow OCRs a greyscale PNG upscaled 200 % (`~/.config/quickshell/hyprland/scripts/screenshot-finish.sh:21-23`). A PQ-encoded image would lower text contrast. OCR should always read the SDR image.
- **Prior art on the clipboard.** Every compositor I checked (GNOME `screenshot.js:2633`, niri `niri.rs:6222-6236`) and every script (hyprshot `:122`, the user's own `screenshot-finish.sh:31`) puts a single `image/png` on the clipboard. The only HDR-on-clipboard design is GNOME's unmerged MR.

### 1.5 How reference white and tone mapping are chosen

- **Reference white.** KWin, Mutter and Skarn all align the **content's** reference white with SDR white (for KWin, `glshader.cpp:529`; for Mutter, `clutter-color-transform.c:1016-1017`; for Skarn, `math.rs:261-263`). On an HDR output, SDR content is displayed at `sdr_white`. These two conventions agree at Skarn's defaults, because `sdr_white` = 203 = the PQ reference. They differ only when the user changes `sdr_white`.
- **Highlights.**
  - Clip: Mutter, Skarn (D30), and Hyprland unless its CM shader tone-maps (`src/render/shaders/glsl/CM.glsl:23-27` has an optional tonemap; not traced).
  - Global curve: KWin (extended Reinhard, which also darkens diffuse white) and the GNOME MR (Hable, for thumbnails only).
  - Target peak: gamescope ties HDR metadata to the display the image was tone-mapped for (`steamcompmgr.cpp:3673-3690`).
- **Standard.** ITU-R BT.2446-1 (2021), "Methods for conversion of HDR to SDR", uses 203 cd/m² as HDR reference white (itu.int R-REP-BT.2446-1-2021). I have this only from a search summary; I did not read the PDF.

### 1.6 What "HDR works out of the box" should mean

- **Disk and clipboard** always receive an image that looks right in every viewer, chat app, browser, Qt or GTK app and OCR, with no configuration.
  - It is 8-bit sRGB with an sRGB chunk.
  - SDR content is **bit-identical** to what the same windows produce on an SDR output (the existing path).
  - HDR content keeps its hue, its reference white lands on SDR white, and highlights **roll off** instead of blowing out or looking washed out. Washed-out or overexposed files are the known failure mode: Windows Snipping Tool; any PQ pixels written as sRGB.
- **HDR fidelity is kept in a separate, correctly tagged file,** never by making the primary file incompatible. That is the Game Bar pattern, and what GNOME's MR produces as its main file.

### 1.7 Recommendation (HDR)

- **R-H1: primary artefact.** The saved file, the clipboard, the notification thumbnail and the OCR input all use the SDR PNG. Protocol and portal captures stay as they are: 8-bit sRGB, per D30, because the protocol cannot describe anything else.
- **R-H2: tone mapping for HDR-tagged sources in the native tool.** Map reference white to 1.0 as today. The input peak is min(content metadata `max_cll`, then mastering max, then the transfer function's maximum; the output's EDID peak when the output is in HDR mode). The EDID peak is the most the user could have seen, as gamescope reasons.
  - Use a curve with a knee, BT.2390 EETF style, applied to luminance or maxRGB. It keeps values below the knee unchanged and preserves hue. Then clip BT.2020 to BT.709 per channel as today.
  - Put the curve in `color/math.rs` with its GLSL mirror.
  - **Conflicts with D30.** Offer `tone_mapping = "clip"` to keep D30's behaviour, and ask the user which one should be the default.
- **R-H3: optional HDR companion file.** Build the scene a second time for the output's real HDR `OutputColorState` and draw it into an FP16 target in the same capture pass, so both files show the same frame.
  - Write a 16-bit RGB PNG with cICP `09 10 00 01`.
  - mDCV comes from the output's mastering data (EDID or config), which Skarn already holds in `OutputColorState::hdr`.
  - cLLI is computed from the captured pixels: MaxCLL is the maximum of max(R,G,B) in cd/m²; MaxFALL is the frame average. This is more accurate than gamescope's EDID values.
  - SDR parts are encoded at the output's `sdr_white`, so the file matches the screen.
  - Chunks are written with `Writer::write_chunk` before IDAT. Do not set an sRGB chunk on this file.
- **R-H4: freeze on HDR outputs.** Keep the frozen image in the output's own encoding (FP16 PQ, tagged `HDR_PQ_BT2020`, passthrough), so freezing does not visibly change the picture. Derive the SDR and HDR files at freeze time from the same scene.
  - The overlay must not count as HDR content for `hdr = "auto"` mode switching.
- **R-H5: region spanning outputs.** Draw each output's scene in turn; the 8-bit mirrors cannot be used for HDR.
- **R-H6: clipboard.** SDR `image/png` only. Possible future work: also offer `image/avif` or `image/jxl` in the same data offer. There is no known consumer today.
- **Proposed config:**

```toml
[screenshot]
path = "~/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png"  # strftime; "" = don't save; never overwrite
# user today: /mnt/HDD/Pictures/Screenshots/Screenshot_%Y%m%d_%H%M%S.png
freeze = true
cursor = false
clipboard = true              # SDR image/png
notify = true
tone_mapping = "perceptual"   # "perceptual" | "clip" (D30 behaviour)
sdr_reference = "content"     # "content" (KWin/Mutter/Skarn SDR-output parity) | "display" (map output sdr_white to 1.0)
hdr = "auto"                  # "off" | "auto" (companion only if HDR-tagged content is in the region) | "on" (whenever the region touches an HDR-mode output)
hdr_path = ""                 # default: `path` with "-hdr" before the extension
hdr_format = "png"            # later: "avif" | "jxl"
png_compression = "default"   # "fast" | "default" | "best" (lossless either way)
```

- **Defaults.** SDR always, and `hdr = "auto"`: a normal desktop screenshot produces one file, and an HDR game or video produces an SDR/HDR pair. Use `off` if pairs are unwanted.
- **Notifications.** The compositor has no D-Bus connection: `zbus` is only in `portal/`, and SK:`portal/src/session_env.rs:4-9` says "The portal has the D-Bus connection". Notifications therefore go through the portal process, or through the shell reacting to an IPC `screenshot-taken` event. niri sends them from the compositor (`utils/mod.rs:555-598`).

---

## 2. Compositor IPC

### 2.1 niri

- **Socket.** `$XDG_RUNTIME_DIR/niri.<WAYLAND_DISPLAY>.<pid>.sock` (`$S/niri/src/ipc/server.rs:82, 148-154`), exported as `NIRI_SOCKET` to children (`src/main.rs:205-208`; `niri-ipc/src/socket.rs:12`).
- **Framing.** One JSON request per line and one reply per line. `Reply = Result<Response, String>` serialises as `{"Ok":…}` or `{"Err":"…"}` (`niri-ipc/src/lib.rs:1-33, 132`). Serde enums are externally tagged, e.g. `{"Action":{"FocusWorkspace":{"reference":{"Index":2}}}}` (`docs/wiki/IPC.md:50-64`).
- **Requests.** Version, Outputs, Workspaces, Windows, Layers, KeyboardLayouts, FocusedOutput, FocusedWindow, PickWindow, PickColor, Action, Output, EventStream, OverviewState, Casts (`lib.rs:67-122`).
- **Event stream.** `EventStream` makes niri stop reading requests on that connection. "The event stream will always give you the full current state up-front" (`lib.rs:101-115`). The per-client buffer is 64 events; a slow client is disconnected (`server.rs:43, 120-133`).
- **Events.** WorkspacesChanged (full list), WorkspaceUrgencyChanged, WorkspaceActivated{id, focused}, WorkspaceActiveWindowChanged, WindowsChanged (full), WindowOpenedOrChanged, WindowClosed, WindowFocusChanged, WindowFocusTimestampChanged, WindowUrgencyChanged, WindowLayoutsChanged, KeyboardLayoutsChanged/Switched, OverviewOpenedOrClosed, ConfigLoaded{failed}, ScreenshotCaptured{path}, CastsChanged/StartedOrChanged/Stopped (`lib.rs:1612-1745`).
- **Objects.**
  - Window: id (u64, stable while open), title, app_id, pid, workspace_id, is_focused, is_floating, is_urgent, layout{…}, focus_timestamp (`:1331-1375`).
  - Workspace: id, idx, name, output, is_urgent, is_active, is_focused, active_window_id (`:1442-1481`).
  - Output: name, make, model, serial, physical_size, modes, current_mode, vrr, logical{x, y, w, h, scale, transform}, max_bpc (`:1210-1275`).
- **Screenshot actions.**
  - `Screenshot{show_pointer, path}` opens the UI.
  - `ScreenshotScreen{write_to_disk, show_pointer, path}` and `ScreenshotWindow{id, write_to_disk, show_pointer, path}`. The path "must be absolute" (`lib.rs:224-280`).
  - The compositor writes the file and sets the clipboard. The default `screenshot-path` is strftime'd (`resources/default-config.kdl:289-295`).
  - The screenshot UI always freezes: each output's texture is captured when it opens (`src/ui/screenshot_ui.rs:88-103`).
- **Compatibility and security.**
  - Existing fields are not renamed; new ones get added; niri-ipc is not semver-stable (`IPC.md:68-81`).
  - Unsandboxed clients are trusted. Anything that can reach the IPC socket can spawn processes. A sandbox must remove the IPC socket, and "One sandbox that satisfies all of these criteria is the Flatpak sandbox" (`docs/wiki/Security-Model.md:1-46`).

### 2.2 Hyprland

- **Sockets.** `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` takes requests (`[flags]/command args`, with `j/` for JSON). It is evaluated **synchronously**: "any unclosed connections will cause Hyprland to freeze until the five-second timeout" (`$S/hyprland-wiki/content/ipc/_index.md:14-23`).
- **Events.** `.socket2.sock` emits `EVENT>>DATA\n`. It has about 45 events, versioned by adding `…v2` variants next to the old ones: `workspace`/`workspacev2`, `createworkspacev2`, `movewindowv2`, `activewindowv2`, `activespecialv2`, `screencastv2`, … (`:25-81`).
- **`hyprctl clients -j` fields in 0.56.2:** address, mapped, hidden, visible, acceptsInput, at, size, workspace{id, name}, floating, monitor, class, title, initialClass, initialTitle, pid, xwayland, pinned, pinFullscreened, fullscreen, fullscreenClient, fullscreenHandler, allowedOverFullscreen, grouped, tags, swallowing, focusHistoryID, inhibitingIdle, xdgTag, xdgDescription, contentType, tearingHint, stableId. Source: `git show v0.56.2:src/debug/HyprCtl.cpp` → `$S/../HyprCtl-0.56.2.cpp:376-430`. HEAD changes `workspace` to {address, id?, type, name} (`$S/Hyprland/src/ipc/s1/Commands.cpp:385-440`).
- **Workspaces and monitors.** Workspace fields: id, name, monitor, monitorID, windows, hasfullscreen, lastwindow, lastwindowtitle, ispersistent, tiledLayout (`HyprCtl-0.56.2.cpp:487-514`). Monitors carry activeWorkspace and specialWorkspace (`:223-262`).
- **Commands.** The list includes `eval` and `repl` (`:2004-2043`). The user's Lua-style `hyprctl dispatch 'hl.dsp…'` calls (`~/.config/quickshell/hyprland/services/Windows.qml:79-86`) go through these.
- **Permissions.** Opt-in permission prompts cover `screencopy` and others, keyed by binary regex. The wiki tells users to block the IPC sockets themselves, because "Hyprland itself cannot enforce this" (`hyprland-wiki/.../permissions.md`).

### 2.3 sway / i3

- **Socket and framing.** `SWAYSOCK`/`I3SOCK`, `$XDG_RUNTIME_DIR/sway-ipc.<uid>.<pid>.sock` (`$S/sway/sway/ipc-server.c:99-141`). Each message is binary-framed: `"i3-ipc"` + u32 length + u32 type + JSON payload (`sway/sway-ipc.7.scd:12-31`).
- **Types.** RUN_COMMAND, GET_WORKSPACES, SUBSCRIBE, GET_OUTPUTS, GET_TREE, … GET_SEATS. Events 0x80000000+: workspace, output, mode, window, …, input (`:38-85, 1473-1512`).
- **Compatibility rule.** "any properties not listed are subject to removal" (`:37`). The workspace event `change` is one of init, empty, focus, … (`:1525-1545`).
- **Quickshell.** Quickshell has an I3 module that reads `I3SOCK`/`SWAYSOCK` (`$S/quickshell/src/x11/i3/ipc/connection.cpp:68-76`).

### 2.4 KWin `org.kde.KWin.ScreenShot2` and related D-Bus APIs

- **Methods.** CaptureWindow, CaptureActiveWindow, CaptureArea, CaptureScreen, CaptureActiveScreen, CaptureInteractive(kind 0 = window, 1 = screen) and CaptureWorkspace. Each takes `a{sv} options` plus an `h pipe` and returns `a{sv} results` (`$S/kwin/src/plugins/screenshot/org.kde.KWin.ScreenShot2.xml`).
- **Options.** `include-cursor` (default false), `include-decoration` (false), `include-shadow` (true), `native-resolution` (false), and `hide-caller-windows`, which "Defaults to true. Available since version 5" (`:32-41, 133-135`).
- **Results.** `type` ("raw" only), width, height, stride, `format` (a `QImage::Format` value), `scale`, `windowId`, `screen` (`:43-59`). The reply is sent first; then raw pixels are written to the fd.
- **Pipe handling.** The fd is `dup`ed with `F_DUPFD_CLOEXEC` (`screenshotdbusinterface2.cpp:251`). The writer sets `O_NONBLOCK` and loops on `poll(…, 60000)` in a thread pool (`:42-95, 187-205`). `version()` returns 5 (`:222-225`). Spectacle creates the pipe itself, "Do not set the O_NONBLOCK flag", and uses timeouts of 4 s, or 60 s for interactive captures (`$S/spectacle/src/Platforms/ImagePlatformKWin.cpp:232-266`).
- **Authorization.** Installed 6.7.5 still carries `KWIN_SCREENSHOT_NO_PERMISSION_CHECKS` (`strings /usr/lib/qt6/plugins/kwin/plugins/screenshot.so`). Spectacle declares `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2` (`/usr/share/applications/org.kde.spectacle.desktop:206`).
  - Master commit `0ea31ae72e` (2026-06-18) dropped the check: "The security benefits of the current approach are doubtful. The desktop files can be modified… The best available option at the moment are sandbox environments like flatpak". Which release ships this: I could not verify.
- **GNOME for comparison.** `org.gnome.Shell.Screenshot` takes a *filename* and saves the file inside the compositor (`data/dbus-interfaces/org.gnome.Shell.Screenshot.xml:21-51`). It uses a sender allow-list of `org.gnome.SettingsDaemon.MediaKeys` and `org.freedesktop.impl.portal.desktop.gnome` (`js/ui/screenshot.js:2848-2851`).
- **xdg-desktop-portal Screenshot** returns a `file://` URI. Skarn's portal already implements it (SK:`portal/src/screenshot/mod.rs`).

### 2.5 How the tools interoperate

- **grim** uses ext-image-copy-capture or wlr-screencopy. It supports `-g "<x>,<y> <w>x<h>"`, `-o <output>`, `-T <foreign-toplevel identifier>`, `-c`, `-t png|jpeg|ppm`, `-l` and output to `-` (`$S/grim/doc/grim.1.scd:28-60`). It already works on Skarn; `-T` takes the identifier Skarn gives each window in ext-foreign-toplevel-list (32 random characters per mapping, SK:`src/capture/toplevels.rs:41`).
- **slurp** needs only layer-shell, which Skarn has.
- **swappy** reads `-f -` and writes `-o -`; its `save_dir` and `save_filename_format` are strftime'd (`$S/swappy/README.md:14-69`).
- **satty** takes `--filename -` and `--output-filename` (chrono strftime); `--copy-command`, `--early-exit` and `--actions-on-enter`; tools Pointer, Crop, Line, Arrow, Rectangle, Ellipse, Text, Marker, Blur, Pixelate, Highlight, Brush (`$S/satty/cli/src/command_line.rs:20-170, 239-257`). Its usual pipeline is `grim -g "$(slurp)" -t ppm - | satty --filename - …` (`README.md:508`).
- **flameshot** on Wayland uses the non-interactive `org.freedesktop.portal.Screenshot` (`$S/flameshot/src/utils/screengrabber.cpp:52-150`), so on Skarn it needs the portal Screenshot route.
- **hyprshot** is Hyprland-only, because it depends on `hyprctl -j`.
- **Quickshell 0.3.1.**
  - Built-in modules: Hyprland IPC, which parses about 20 socket2 events plus `j/workspaces`, `j/clients` and `j/monitors` (`$S/quickshell/src/wayland/hyprland/ipc/connection.cpp:41-65, 276-570, 627-812`); I3 IPC; and `Quickshell.WindowManager`, backed by ext-workspace-v1 (see §3.4).
  - Generic IO: `Quickshell.Io.Socket` (path, connected, write, flush), `SplitParser` and `Process` (`/usr/lib/qt6/qml/Quickshell/Io/quickshell-io.qmltypes:188-307`). None of these pass fds.

### 2.6 Lessons from the prior art

1. The compositor must never block on a client. Hyprland's 5-second freeze is the anti-pattern; niri's bounded queue is the good example.
2. Send a full-state snapshot first, then deltas, so clients never desync (niri).
3. Add fields and events; never rename them (niri, and Hyprland's `v2` events).
4. Put window-to-workspace data in IPC, because no Wayland protocol carries it.
5. Hand large images over through an fd (KWin) or a compositor-written file (niri, GNOME, the portal).
6. Trust follows the sandbox boundary, not desktop-file allow-lists (KWin's 2026 reversal, niri's security model, SK:`src/capture/policy.rs:20-24`).

### 2.7 Proposed Skarn IPC (for the S1 contract; S2's Rust helper reuses it)

**Transport**
- A Unix stream socket at `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`, with the directory at 0700 and the socket at 0600. This path is predictable, unlike niri's and sway's pid-suffixed names.
- On `EADDRINUSE`, try to connect: `ECONNREFUSED` means a stale socket, so unlink it and bind again; anything else means another Skarn is running, so fail.
- Export `SKARN_SOCKET` to spawned children (the SK:`src/config/mod.rs:719` spawn context), and add it to the portal's `export_environment` batches so systemd- or D-Bus-started shells find it (SK:`portal/src/session_env.rs:4-9`).
- On `accept`, check `SO_PEERCRED` uid == own uid. Use `SO_PEERPIDFD` (present in `/usr/include/asm-generic/socket.h:136`; the kernel is 7.2) to identify the peer without races.
- Refuse Flatpak or snap peers. This is defence in depth: the socket's subdirectory is not exposed to sandboxes unless granted explicitly. The Flatpak exposure claim comes from niri's documentation; I did not verify it against Flatpak's.

**Framing and versioning**
- UTF-8 JSON lines, one object per line. The optional `id` is echoed back so requests can be pipelined.
- Names are kebab-case, matching the config vocabulary.
- Requests are internally tagged (`"request"`), events are internally tagged (`"event"`), and actions are exactly the TOML action values of `[binds]`: a string or a single-key table (SK:`config.example.toml:213-229`). One serde `Action` type then serves binds and IPC alike, which guarantees parity.
- `{"request":"version"}` returns `{"compositor":"0.x.y","ipc":1}`. Within `ipc` 1 only additive changes are allowed. Clients ignore unknown fields and events. Requests with unknown fields are rejected, like the config.
- Publish a `skarn-ipc` crate with the types and a JSON Schema, as niri does, for `skarn msg`, S2 and QML.

```json
{"id":1,"request":"windows"}
{"id":1,"ok":{"windows":[{"id":42,"identifier":"k3…","title":"…","app_id":"kitty","pid":1234,
  "workspace_id":2,"output":"DP-1","is_focused":true,"is_floating":true,"is_minimized":false,
  "is_fullscreen":false,"is_maximized":false,"is_urgent":false,"is_xwayland":false,
  "geometry":{"x":100,"y":80,"width":1280,"height":800},"focus_timestamp":{"secs":12,"nanos":5}}]}}
{"id":2,"request":"action","action":{"focus-workspace":3}}
{"id":2,"error":{"code":"no-such-workspace","message":"…"}}
```

**Requests**
- `version`, `outputs`, `workspaces`, `windows`, `focused-window`, `focused-output`, `layers`, `keyboard-layouts`, `capture-sessions`.
- `action` with any bind action: existing ones (`close-window`, `toggle-hdr`, `stop-sharing`, `spawn`, …) plus new ones. Window-targeted actions accept `{"close-window":{"id":42}}` as well as the bare string, which means the focused window.
- `screenshot`, `subscribe`, `reload-config`.

**Events** (`{"request":"subscribe","events":[…]}`)
- The connection becomes events-only, as in niri. Emit the full snapshot first: `outputs-changed`, `workspaces-changed`, `windows-changed`.
- Then send deltas, coalesced once per main-loop turn. This is the capture pass's "event sites only mark what changed" pattern (SK:`src/capture/mod.rs:19-27`).
- Deltas: `workspace-activated{id,output,focused}`, `workspace-urgency-changed`, `special-workspace-changed{output,id|null}`, `window-opened-or-changed{window}`, `window-closed{id}`, `window-focus-changed{id|null}`, `window-urgency-changed`, `keyboard-layout-switched`, `config-loaded{ok,error}`, `screenshot-taken{path,hdr_path,clipboard}`, `capture-sessions-changed{count}` (from the existing `on_capture_sessions_changed` hook, for a bar indicator), `output-hdr-changed{output,active}`.
- Bounded per-client queue (niri uses 64). On overflow, disconnect.
- Workspace and Output objects are defined in §3.5.

**Screenshot request**

```json
{"id":7,"request":"screenshot",
 "target":"focused-output" | {"output":"DP-1"} | {"window":42} | {"region":{"x":0,"y":0,"width":800,"height":600}} | "all-outputs" | "interactive",
 "cursor":false, "hide_caller":true, "hdr":"sdr"|"hdr"|"both",
 "deliver":"fd" | "memfd" | {"file":"/abs/path.png"} | "save",
 "clipboard":false, "notify":false}
{"id":7,"ok":{"width":3840,"height":2160,"scale":1.5,"encoding":"png","color":"srgb","path":null,"bytes":812345}}
```

- **Delivery**
  - `fd`: the client sends a pipe or file fd with the request line through `SCM_RIGHTS`. Skarn encodes on a worker thread and writes non-blocking with a deadline, as KWin does.
  - `memfd`: Skarn replies with a sealed memfd (seals SHRINK, GROW, WRITE, SEAL).
  - `file` (absolute path, as niri requires) and `save` (config template): Skarn writes the file off the main thread. This matters for a spun-down HDD. These are the modes QML can use, since `Quickshell.Io.Socket` cannot pass fds.
  - `interactive` opens Skarn's own tool and answers on confirm or cancel.
  - The window target reuses window capture, which already works for windows on no output (SK:`src/capture/mod.rs:29-36`).
  - `hide_caller` excludes the peer's surfaces. This is KWin's v5 default.
- **Who may call.** The same classes as SK:`src/capture/policy.rs`.
  - `[capture] clients = "unsandboxed"` (the default): any same-uid peer that is not sandboxed may take non-interactive screenshots. This is the same trust as grim over Wayland (`policy.rs:20-24`), KWin's conclusion, and niri's model.
  - `clients = "portal"`: non-interactive IPC screenshots fail with `capture-denied`; interactive ones are allowed, because the user's confirmation in Skarn's UI is the consent.
  - Sandboxed peers are refused. Sandboxed apps use the portal as today.
- **Rate limits.**
  - One screenshot in flight per connection (`busy` otherwise).
  - At most 2 concurrent encodes globally.
  - At most about 2 non-interactive screenshots per second per connection, otherwise `rate-limited`.
  - A pixel cap, reusing `WORKSPACE_MAX_SIDE` = 8192 (SK:`src/capture/geometry.rs:44`).
  - Log the peer's pid and executable.
  - Reason: a screenshot loop over IPC would be a screencast that never shows the sharing indicator, which appears only after 500 ms of a session ("a grim screenshot never shows it", SK:`docs/design/portal/00-contract.md:2251`).
- **CLI.** `skarn msg [--json] <request>`, with `event-stream`, `action …` and `screenshot … -o file|-`, modelled on `niri msg`. `-` writes to stdout, which enables `skarn msg screenshot --region … -o - | satty -f -`.

**Rejected for S1**
- A Hyprland IPC emulation: large, text-based, unversioned, and it would lock Skarn to Hyprland's semantics.
- An i3/sway IPC shim: it would work with Quickshell.I3 and waybar's sway module, but it duplicates ext-workspace. Revisit later if a tool needs it.

---

## 3. Workspaces

### 3.1 Hyprland, and how the user uses it

**Model**
- Workspaces are referred to by name or number, `previous`, `special:<name>`, `e±n` (all monitors), `m±n` (this monitor), `r±n` (including empty ones), or `empty[m][n]` (`$S/hyprland-wiki/content/configuring/naming-conventions.md:112-176`).
- Workspace rules include `monitor`, `default`, `persistent` ("Keep this workspace alive even if empty and inactive"), `default_name` and `on_created_empty` (`configuring/core/rules/workspace-rules.md`).
- Special workspaces are scratchpads you "toggle on/off on any monitor", with at most 97 existing at once. Dispatchers are `hl.dsp.workspace.toggle_special`, `move({workspace, monitor})` and `focus({workspace, on_current_monitor?})` (`dispatchers.md:65, 110, 129-197`).
- Related options: `workspace_back_and_forth`, `allow_workspace_cycles`, `hide_special_on_workspace_change`, `close_special_on_empty` (`config-options.md:611-680`).

**The user's setup** (read-only)
- `~/.config/hypr/hyprland.lua:285-298`: one monitor, DP-1 at 4K, 240 Hz, scale 1.5. `SUPER+1..0` focuses workspaces 1–10 and `SUPER+SHIFT+1..0` moves the window there. `SUPER+S` / `SUPER+SHIFT+S` toggle and use `special:magic`. `SUPER+wheel` does `e±1`. `Print` starts the QML region screenshot.
- The bar (`bar/Workspaces.qml`) lists workspaces with id > 0 on its monitor, sorted by id. It highlights the current one, colours urgent ones red, activates on click and uses the wheel to go to the next or previous one.
- The task list (`services/Windows.qml`) uses `hyprctl clients -j`, filtering `mapped`, `!hidden` and `workspace.id > 0`.

### 3.2 niri

- Workspaces are dynamic and per output, arranged vertically, with an empty one always kept at the end. Empty workspaces in the middle disappear.
- Indices are positional ("workspaces do not have indices on their own"). Named workspaces persist.
- After a monitor is unplugged, its workspaces move and "remember" their monitor, then return when it is plugged back (`$S/niri/docs/wiki/Workspaces.md:1-50`).
- `MoveWindowToWorkspace{window_id, reference: Id|Index|Name, focus=true}` (`niri-ipc/src/lib.rs:508-526, 979-986`).

### 3.3 sway

- Workspace names are strings, with `num:` used for ordering; `workspace number N` creates one if missing.
- `<ws> output <outputs…>` gives priority placement.
- A workspace is destroyed when it has no tiling or floating children, is not active on its output and has no seat focus (`$S/sway/sway/sway.5.scd:927-970`; `sway/tree/workspace.c:314-332`).

### 3.4 ext-workspace-v1

- **Protocol** (`/usr/share/wayland-protocols/staging/ext-workspace/ext-workspace-v1.xml`; bindings exist in wayland-protocols-0.32.13 `staging/ext-workspace`):
  - A manager announces groups and workspaces and batches changes with `done`; the client uses `commit`.
  - A group has outputs (`output_enter`/`output_leave`), capability `create_workspace`, and `workspace_enter`/`workspace_leave`.
  - A workspace has `id` (a string "likely stable across multiple sessions"), `name`, `coordinates` (N-dimensional; 1-D "without any geometric interpretation" is allowed), `state` (active = 1, urgent = 2, hidden = 4 meaning "clients … should not display such workspaces"), capabilities (activate = 1, deactivate = 2, remove = 4, assign = 8), and requests activate, deactivate, assign and remove.
  - **It carries no window-to-workspace mapping.**
- **Compositors that implement it:**
  - Hyprland 0.56.2 (`git ls-tree v0.56.2` shows `src/protocols/ExtWorkspace.cpp`): one group per monitor, 1-D coordinates set to the workspace number, special workspaces sent as `HIDDEN`, capabilities ASSIGN plus ACTIVATE when inactive or DEACTIVATE for a shown special workspace (`$S/Hyprland/src/protocols/ExtWorkspace.cpp:151-209`).
  - niri: groups are outputs, coordinates are `[0, index]`, and an `id` is sent only for named workspaces (`$S/niri/src/protocols/ext_workspace.rs:1-11, 428-473`).
  - sway: through wlroots (`sway/tree/workspace.c:8`, `output.c:341`).
  - Not found in KWin HEAD `src/wayland` or in Mutter `src`.
- **Clients that use it:**
  - **Quickshell 0.3.1.** The installed binary binds `ext_workspace_manager_v1`, `ext_workspace_group_handle_v1` and `ext_workspace_handle_v1` (`strings /usr/bin/quickshell`). The module is `Quickshell.WindowManager`, which "Currently only supports the ext-workspace-v1" (`$S/quickshell/src/windowmanager/module.md`).
    - `Windowset` has id, name, coordinates, active, urgent, shouldDisplay (= !hidden), canActivate, canDeactivate, canRemove, and activate(), deactivate() and remove().
    - `WindowManager.screenProjection(screen)` gives the windowsets on one screen (`/usr/lib/qt6/qml/Quickshell/WindowManager/quickshell-windowmanager.qmltypes`).
    - Quickshell's `ToplevelManager` binds only wlr-foreign-toplevel-management (`src/wayland/toplevel/`), which also has no workspace information.
  - **waybar `ext/workspaces`**, with sort-by id, name or coordinates, `ignore-hidden` and `all-outputs` (`$S/waybar/man/waybar-ext-workspaces.5.scd`).

### 3.5 Recommendation (workspaces)

**Model: Hyprland-shaped, adapted to a floating compositor**
- **Numbered workspaces.** Numbered workspaces 1…N have an optional name and are global. Each lives on exactly one output at a time, and each output shows one active workspace.
- **Lifetime.** A workspace is created when it is focused or a window is moved to it. It is destroyed when it is empty, not active and not in `persistent`.
- **Focusing across outputs.** `focus-workspace N` for a workspace on another output moves focus there, as Hyprland does by default. The option `focus_on_current_output = false` pulls the workspace to the current output instead.
- **Unplugged outputs.** Workspaces move to a remaining output and go back to their home output when it returns, as niri does.
- **Special workspaces.** Named special workspaces (`special:magic`) are an overlay toggled over an output's active workspace, with optional dimming. They are excluded from the numbered list.
- **Floating behaviour.** Windows keep their per-workspace position. Switching workspaces hides the windows of inactive workspaces through the existing minimize mechanism: they are unmapped from the space and marked suspended (SK:`src/shell.rs:929-952`; `src/window.rs:312-325`). They are *not* flagged minimized, and window capture keeps working for them.
- **Optional pinned windows** appear on every workspace, as Hyprland's `pin` does.

**Config**

```toml
[workspaces]
persistent = [1, 2, 3, 4, 5]
names = { 1 = "web" }
outputs = { "DP-1" = [1, 2, 3, 4, 5] }   # home output per workspace
back_and_forth = false
focus_on_current_output = false
```

**Keybinds** (the user's, in Skarn syntax)

```toml
"Super+1" = { focus-workspace = 1 }   # … "Super+0" = { focus-workspace = 10 }
"Super+Shift+1" = { move-to-workspace = 1 }   # follows the window, like Hyprland's move; { move-to-workspace = { workspace = 1, follow = false } }
"Super+S" = { toggle-special = "magic" }
"Super+Shift+S" = { move-to-workspace = "special:magic" }
"Super+WheelDown" = { focus-workspace = "+1" }   # "e+1": next existing; needs new wheel binds
"Print" = "screenshot"                             # Print needs no modifier (SK:src/config/mod.rs:1726)
```

- Skarn has no pointer or wheel binds today; `grep wheel|scroll` over `src/config/mod.rs` finds none. The bar's own wheel handler covers the widget in the meantime.

**ext-workspace mapping**
- One group per output, with no group capabilities (as Hyprland and niri do).
- Workspace `name` is the name or the number. `id` is `"1"`, `"name:web"` or `"special:magic"`, all stable. `coordinates` are `[number]` for numbered workspaces and empty for special ones.
- `state`: active, urgent, and hidden for special workspaces.
- Capabilities: ACTIVATE, ASSIGN, and DEACTIVATE for special workspaces.
- Existing workspaces are non-empty, active or persistent, so their existence is enough for the bar.

**The user's bar widget under this mapping:**

```qml
readonly property var workspaces: WindowManager.screenProjection(screen).windowsets
    .filter(w => w.shouldDisplay).sort((a, b) => a.coordinates[0] - b.coordinates[0])
current: modelData.active   urgent: modelData.urgent   onClicked: modelData.activate()
```

**IPC shape**
- Workspace: {id, name, output, is_active, is_focused, is_urgent, is_special, is_persistent, window_count, active_window_id}.
- Windows carry `workspace_id` and `is_special`, which the task list needs.
- Output: {…, active_workspace_id, special_workspace_id, hdr{mode, active, sdr_white}}.
- Events: `workspaces-changed` (the full list, on create, destroy, rename or move), `workspace-activated`, `workspace-urgency-changed`, `special-workspace-changed`.
- Actions: `focus-workspace {n|name|"+1"|"-1"|"previous"}`, `move-to-workspace`, `toggle-special`, `rename-workspace`, `move-workspace-to-output`.

---

## 4. Questions for the user (for the contract)

1. **Tone mapping in the native screenshot's SDR file:** a perceptual roll-off (recommended), or keep D30's clip? D30 stays for protocol and portal captures either way.
2. **`[screenshot] hdr` default:** `"auto"` (an SDR/HDR pair when HDR content is in the region), or `"off"`?
3. **Workspace focus across outputs:** follow Hyprland (focus the output that has the workspace), or pull the workspace to the current output?
4. **Notifications:** sent by the portal process, which has D-Bus, or left to the shell reacting to the `screenshot-taken` event?

## 5. Not verified

- GNOME 47–49 tags specifically (I read HEAD only).
- The numbers in KWin's tone curve (from reading the code, not from running it).
- The release that contains KWin commit `0ea31ae72e`.
- How gamescope's SDR screenshot LUTs map PQ.
- Steam's AVIF behaviour (forum only).
- Windows Game Bar (a Microsoft Q&A quote only).
- macOS (not researched).
- Chromium's HDR presentation on Wayland.
- How gdk-pixbuf and glycin convert cICP.
- Tesseract's handling of 16-bit PQ input.
- The content of BT.2446 (search summary only).
- Whether a colour-aware capture protocol is in progress.
- Flatpak's handling of the runtime directory (niri's documentation only).
- GTK's use of cICP for clipboard pastes (inferred from linked symbols).