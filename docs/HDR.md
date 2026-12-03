# HDR, colour management and configuration

Goals set for this milestone:

1. SDR content must look identical whether an output is in SDR or HDR mode, and the
   SDR path must stay as close to lossless as possible.
2. Only real HDR content changes the picture, and then it must be mathematically
   exact with respect to the metadata the client provided.
3. Outputs (and HDR on/off) and key bindings are configured in a config file that
   is live-reloaded.

## Facts about the target machine (probed)

* Primary and overlay planes accept `ABGR16161616F`/`XBGR16161616F` (FP16) and
  `ABGR2101010`/`XBGR2101010` with the NVIDIA block-linear modifiers and linear.
* The connector exposes `Colorspace` (`Default`, `BT2020_RGB`, `BT2020_YCC`) and
  `HDR_OUTPUT_METADATA`.
* The monitor's EDID CTA-861 block advertises PQ (ST 2084) and traditional SDR,
  BT.2020 RGB colorimetry, max luminance about 1015 cd/m², max frame-average about
  265 cd/m² and min luminance about 0.00016 cd/m².
* NVIDIA also exposes proprietary per-plane colour properties (`NV_INPUT_COLORSPACE`,
  `NV_PLANE_DEGAMMA_TF`, ...). Skarn does not use them: the generic path below is
  exact by construction and works with `DrmCompositor`'s plane assignment.

## Colour pipeline

Every drawn element carries an *image description* (`color::ImageDescription`):
transfer function, primaries, luminance (min, max, reference white) and optional
mastering/CLL metadata. Every output has an *output colour state*
(`color::OutputColorState`): the image description its framebuffer encodes plus the
SDR white level and the transfer curve used to decode SDR content.

* **SDR mode**: framebuffer `ARGB8888`/`XRGB8888` (or 10-bit), description
  sRGB/BT.709. sRGB sources are passed through untouched (no conversion at all), so
  8-bit SDR content is bit-exact. Sources tagged `gamma22` (with sRGB primaries and a
  plain SDR luminance range) are passed through as well when the output's
  `sdr_transfer` is `gamma22` (the default): decoding and re-encoding with the same
  curve is the identity and the display applies that curve itself. Every other tag
  goes through the shader. HDR sources (PQ, HLG) shown on an SDR output are decoded,
  scaled so that the *source's* reference white (`reference_lum`, 203 cd/m² by
  default) lands on SDR white, clipped and re-encoded (a plain clip, not a tone
  mapper; documented limitation). The output's `sdr_white` is an HDR-mode setting and
  plays no part here. Only the native screenshot rolls HDR content off instead (see
  "HDR content on SDR targets" below).
* **HDR mode**: framebuffer `ABGR2101010` on NVIDIA outputs with VRR support,
  `ABGR16161616F` elsewhere, description PQ (ST 2084) with BT.2020
  primaries, connector `Colorspace = BT2020_RGB` and an `HDR_OUTPUT_METADATA` blob
  (EOTF PQ, mastering primaries/luminance and CLL from the EDID unless overridden by
  config or by fullscreen HDR content). The fragment shaders convert each source:
  decode with the source transfer function to linear light in cd/m² (sRGB-tagged and
  untagged sources use the configured `sdr_transfer`, gamma 2.2 by default, times
  `sdr_white`, 203 cd/m² by default; extended sRGB always uses the piecewise curve;
  an SDR description whose `max_lum` exceeds its `reference_lum` is scaled by that
  ratio so that its reference white still lands on `sdr_white`; HLG uses the BT.2100
  OOTF with the system gamma of its peak luminance, `1.2 + 0.42 log10(peak / 1000)`),
  multiply by the exact source-to-BT.2020 matrix (derived from the chromaticities
  with a Bradford adaptation to D65), and encode with the PQ inverse EOTF. The
  bounded curves (sRGB, gamma, BT.1886, power) clamp their input to `[0, 1]` before
  decoding, so an untagged FP16 buffer with values above 1.0 looks the same in HDR
  mode as on an 8-bit SDR framebuffer. FP16 storage gives about 11 bits of precision
  in PQ space, better than 10-bit PQ. The NVIDIA default is a workaround for device
  loss when VRR turns off with Skarn's FP16 HDR path: the tested 10-bit path retained
  HDR and survived the transitions (see the VRR investigation in `ARCHITECTURE.md`).
  This changes output-buffer precision, not the PQ transfer, BT.2020 primaries or
  HDR metadata. `SKARN_HDR_10BIT=0` prefers FP16 for further investigation;
  `SKARN_HDR_10BIT=1` prefers 10-bit on any driver. These are preferences with format
  fallbacks; the selected format is logged. Headless HDR keeps its FP16 preference.
* **Blending**: blending happens in the framebuffer's encoded space, like the SDR
  path. On an HDR output that space is PQ, so translucent (alpha < 1) SDR elements,
  window shadows, fades and anti-aliased edges are blended in PQ rather than in the
  gamma-2.2-ish space of SDR mode; the result differs slightly from SDR mode for
  such pixels (opaque pixels are unaffected). Compositing in linear light or in an
  intermediate buffer is on the roadmap. The `opacity` of a window or layer rule
  (`docs/EFFECTS.md`) is one more such element: the surface's alpha is multiplied by the rule's
  and the result blends in PQ, so a dark window at `opacity = 0.85` over a bright desktop looks a
  little darker than the same rule in SDR mode (the figures of "Translucent panels" below apply:
  tens of codes for a 50 % dark fill over white, a few for 90 %). A surface with an opacity
  below 1 is composited and never put on a plane. Blur is the exception, see "Blur" below.
* **Translucent panels**: the panel's bar, popups, menus, toasts and cards are translucent
  sRGB SDR fills (the bar's default background is 94 % opaque, a popup's 96 %, a card's fill 5 %
  white, the wallpaper picker's and the polkit dialog's scrim 35 % black) and, like every
  translucent element, they blend in the framebuffer's encoding. On an HDR output that is PQ,
  where the blend of a dark colour with a bright backdrop lands lower than in the gamma-2.2-ish
  encoding of SDR mode, so the panel looks somewhat *darker* over a bright desktop than on the
  same desktop in SDR. The difference grows with the fill's transparency and the backdrop's
  brightness. With the default 203 cd/m² SDR white, sRGB values `0x20` over a white backdrop come
  out about 7 codes darker (of 255, in gamma 2.2) at 94 % opacity (38 against 45), about 5 at
  96 %, and about 3 over a mid-grey one; over a dark desktop it vanishes. A 50 % dark fill over
  white is about 40 codes darker, the 35 % scrim about 40, which is why the pixel checks of the
  previews model PQ blending for HDR targets instead of comparing with the SDR render. Nothing
  else changes: opaque fills, the wallpaper's picture and the panel's opaque backdrop are exact,
  and each element's own colour is converted exactly (sRGB, times `sdr_white`); only the mix with
  what is behind it differs. The panel keeps its popups at least 90 % opaque
  (`PanelTheme::from_config`), which also bounds this effect; a user who sets a much more
  translucent `panel_background` sees the HDR/SDR difference grow. The fix is the
  roadmap item above: compositing in linear light or in an intermediate buffer. With
  `[panel.effects]` blur on, the floor of the popups' background drops from 90 % to 40 %
  opaque, because the blurred backdrop, not the desktop, is then what shows through (the
  difference above applies to the fill's blend with that backdrop, which is an opaque,
  correctly blurred picture: "Blur" below). See `docs/UI-KIT.md` for how the kit draws and
  `docs/EFFECTS.md` for the panel's blur.
* **Blur** (`docs/EFFECTS.md`): a blurred surface has a private backdrop, a copy of what is
  behind it that is blurred in **linear light**, for SDR and PQ outputs alike. The copy is an FP16
  texture in a *working colour state* (`render::blur::working_state`): extended-linear transfer in
  the output's own primaries (BT.2020 on a PQ output, sRGB on an SDR one), 1.0 = the output's
  `sdr_white` (203 cd/m² by default), values above 1.0 HDR highlights, nothing clamped. The scene
  beneath is drawn into it by the ordinary shader path, which decodes every source to linear
  light (`is_passthrough` is false for an extended-linear target, so even an sRGB source is
  decoded); the blurred result is drawn into the frame tagged with the same working state, so the
  ordinary conversion encodes it as PQ (or gamma 2.2/sRGB) with the usual `sdr_white` scale. The
  blur of a 0 / 1000 cd/m² edge is therefore 500 cd/m² at its middle, where a blur of the PQ
  codes would give about 90; an sRGB 0 / 255 edge gives the linear mean (about 186 of 255 in gamma 2.2), not 128. The
  composite is opaque, so what a translucent window or panel blends with is an already
  correct picture; only the final fill's blend is in PQ, as above. `brightness` scales the linear
  colour (highlights included), `contrast` and `vibrancy` act on the SDR range (as a gamma 2.2
  signal) and leave the part above SDR white alone, and `noise` is added in the encoded signal at
  a fixed pixel position, so it never moves. Measured on the headless renderer against the CPU
  reference (`render/blur/reference.rs`), at scales 1, 1.5 and 2: about 0.8/255 of error in SDR and
  0.1/255 in PQ. On an **SDR** output HDR content under a blurred surface is not clipped at white
  before it is blurred (the working state does not roll off or clip), so a bright highlight
  can bleed into the blur; `hdr = "auto"` puts the output in HDR mode while HDR content is visible,
  so this is a transient. Captures render in SDR, so a blurred or translucent surface in a
  capture blends in the sRGB encoding, not in PQ as on your screen.
* **Passthrough**: when `OutputColorState::is_passthrough` accepts a source (same
  curve and primaries as the framebuffer, or the SDR `gamma22` rule above), no
  arithmetic is done at all. PQ/BT.2020 client buffers on an HDR output are
  therefore bit-exact and eligible for direct scanout on the primary or overlay
  planes. Elements the predicate rejects are wrapped so `DrmCompositor` never puts
  them on a plane (their pixels need the shader); the renderer's identity conversion
  and the backend's scanout eligibility come from the same predicate.
* **Cursor plane**: the compositor's cursor image is converted on the CPU to the
  output's encoding (8-bit PQ for the ARGB8888 cursor buffer) and the element is
  tagged as already encoded, so it is correct both on the cursor plane and when
  composited. A client's `wl_shm` cursor surface is converted on the CPU the same
  way and keeps the cursor plane: it is first resampled to the physical size it has
  at the output's scale (24 px at buffer scale 1 and 48 px at scale 2 are both 36
  pixels at 1.5; the plane shows a buffer 1:1 and never scales), then converted, and
  cached per buffer commit and scale. Only a dma-buf client cursor, which cannot be
  converted on the CPU, is composited instead. `RUST_LOG=skarn::frames=debug` says
  why the pointer is off the plane when it is (docs/ARCHITECTURE.md, "Frame pacing").

All constants and matrices live in `src/color/math.rs` with a CPU reference
implementation that the GLSL mirrors; unit tests pin PQ/sRGB round trips and the
BT.709 to BT.2020 matrix against published values.

## SDR settings never reach HDR content

Three per-output keys say how **SDR** content is shown while the output is in HDR mode, and
they are all that may change a pixel there:

| key | what it does to SDR content |
|---|---|
| `sdr_white` (203) | the luminance of SDR reference white, cd/m² |
| `sdr_transfer` (`"gamma22"`) | the curve sRGB-tagged content is decoded with |
| `sdr_saturation` (1.0) | how vivid it is: 1.0 exact, 0.0 grey, up to 2.0 |

Real HDR content is converted from its own description and from nothing of these:

| source | on an HDR output |
|---|---|
| PQ, BT.2020 primaries | not converted at all: the identity, bit-exact, eligible for direct scanout |
| PQ, other primaries | absolute by the ST 2084 curve; the exact primaries matrix; PQ again |
| HLG | absolute through the BT.2100 OOTF at its own peak luminance |
| Windows scRGB | absolute: 1.0 = 80 cd/m², 125.0 = 10 000 cd/m², chromaticity kept |

`no_sdr_setting_reaches_real_hdr_content` (`src/color/math.rs`) holds it: over every
combination of the three keys (four white levels, both curves, five saturations) the conversion
of each of those sources is bit for bit the one of the defaults, directly and into the blur's
working state. Nothing is tone-mapped, rolled off or clipped below the encoding's own limits on
an HDR output either: what the content asks for is what is sent, and the display is told what
it is (the metadata, "Output modes" below).

`sdr_saturation` is one 3 x 3 matrix, `rgb' = Y + s * (rgb - Y)` with `Y` the colour's own
luminance, applied in the source's linear light and folded into the primaries matrix every draw
already has (`math::saturation_matrix`). So the shaders are the same as without it, the HDR
paths cannot be reached by it, and at 1.0 the matrix is exactly what it was.

* White, black and every grey are fixed points, and every colour keeps its luminance.
* Above 1.0 a strong colour leaves sRGB; the primaries matrix runs on the unclamped values,
  so it lands *inside* BT.2020 where an HDR display has the room, and only what is outside
  BT.2020 after it is clipped, by the PQ encode.
* It applies to every SDR source: windows, the wallpaper, the panel, decorations and the
  cursor (which is converted on the CPU for its plane and takes the same matrix). It is on
  the conservative side of the line: a source that *could* carry HDR is left alone, which
  besides the four above means extended sRGB, extended linear light and an SDR curve tagged
  with a range above its reference white (`ImageDescription::is_hdr`).
* Through the blur it is applied once: on the way into the working state (which carries the
  output's mapping), never on the way out (the working state is extended linear).
* Not in SDR mode, where SDR content is passed through untouched, and not in screenshots or
  recordings, which are rendered for an SDR target: they keep the content's own colours.

What still follows `sdr_white`, by its own definition: content that describes itself relative
to SDR white and merely allows more (extended sRGB, extended linear light whose 1.0 is its
reference white, an SDR curve with a wider range). Its white *is* SDR white.

The one setting that does reach HDR content is `brightness`, the software dimmer of the whole
output: below 1.0 it multiplies everything shown, HDR included, and takes fullscreen content
off its plane. It is 1.0 unless set.

## HDR content on SDR targets

An SDR target has room for reference white and nothing above it. Every output
colour state says how HDR sources get there (`OutputColorState::hdr_to_sdr`):

* **`HdrToSdr::Clip`** (every state but one): the source's reference white becomes
  1.0 and everything brighter clips, per channel. The display, ext-image-copy-capture
  sessions (and so the portal's Screenshot and PickColor), thumbnails and mirrors all
  clip (portal contract D30: protocol captures are "8-bit sRGB SDR by clipping at
  reference white", which is all the protocol can say).
* **`HdrToSdr::Rolloff { knee, peak_cap }`**: "white stays white", used only for the
  native screenshot's stills. Only sources whose description is HDR
  (`ImageDescription::is_hdr`: PQ, HLG, extended linear or sRGB, or an SDR curve tagged
  with a range above its reference white) are touched; every other source converts
  exactly as with the clip, so SDR windows come out bit-exact, 255 where they are
  white. The state is ignored on HDR targets and by `is_passthrough`.

The curve (`color::math::Rolloff`, mirrored by `rolloff_maxrgb` in
`shaders/color.glsl`) runs per surface in the shader, right after the source is
decoded to cd/m² and before the primaries matrix, on m = max(R, G, B). With L_ref the
luminance that becomes 1.0 (the source's reference white for PQ and HLG, the SDR white
for SDR-relative sources), x = m / L_ref, the knee k (`[screenshot]
tone_mapping_knee`, 0.90 by default), w = L_w / L_ref and S = (w − k) / (1 − k):

```
x <= k:  y = x                                        (untouched)
x >  k:  s = (x − k) / (1 − k)
         y = k + (1 − k) · min(1, s · (1 + s / S²) / (1 + s))
         RGB ← RGB · y / x                            (hue and saturation kept)
```

and the result is converted and clipped per channel as before. The curve is the
identity up to the knee (an HDR image's shadows and midtones are exactly the clip's),
C¹ there, strictly increasing above it, and lands the peak exactly on 1.0. HDR paper
white comes out at (1 + k)/2 + (1 − k)/(2S²): 0.950 linear, 249 of 255 after gamma
2.2, for k = 0.9 and any peak from 400 to 10000 cd/m²; highlights share the six code
values above it. A lower knee keeps more highlight detail at the cost of paper white
(0.80: 243); `tone_mapping = "clip"` gives the clip for the screenshot too.

The peak L_w is `min(source peak, peak_cap)` (`color::math::source_peak`): PQ uses
`max_cll`, else the mastering display's maximum, else 10000; HLG its description's
peak; SDR-relative sources the SDR white times their range above reference white.
`peak_cap` is `[screenshot] tone_mapping_peak` when set, else the peak of the display
the still is of (the configured or EDID maximum in HDR mode, about 1015 cd/m² here;
1000 in SDR mode), since that is the most the user could have seen. A peak within 1 %
of reference white leaves the plain clip.

The parameters reach the shader in push constant slots that were spare:
`color_params2.w` = 1 turns the curve on and the `w` of the three matrix rows carry
L_ref, k and S. The block stays 240 bytes (256 is the device's limit), and no spare
slot is left. `skarn --test-renderer` checks a 1024-step PQ ramp, 64 saturated PQ
colours and PQ solids drawn through the curve into 8-bit sRGB against the CPU
reference (within 1 LSB), and that everything below the knee, and every sRGB pixel,
is byte for byte what the clip draws.

Each still takes the peak of its own output: a region spanning outputs uses each
output's display peak for its part, and a window the peak of the output it is shown
on. The screenshot's reply and the IPC's `screenshot-taken` event say whether any
pixel came from an HDR surface (`hdr_content`).

The screenshot editor's frozen screen is not a still: each output shows a copy of
what it was showing, drawn from the same scene in the output's own colour state into
a lossless offscreen format (FP16 on an HDR output), so the picture does not change
when it freezes, highlights included. Only the saved image is rolled off. While the
editor is up, `hdr = "auto"` is held (below). `docs/SCREENSHOT.md` describes the tool
itself.

## Output modes

`hdr = "off"` (default): SDR. `hdr = "on"`: HDR whenever the output supports it
(PQ in the EDID, `Colorspace` and `HDR_OUTPUT_METADATA` present, FP16 on the
primary plane). `hdr = "auto"`: SDR until an HDR surface (PQ, HLG or extended-range
description) is visible on the output, then HDR; back to SDR a few seconds after
the last HDR surface disappears. A fullscreen HDR window that lost the focus to another window
(`[general] fullscreen_unfocus`) is composited among the windows, still visible or not by the same rule,
and `vrr = "auto"` follows the window that *covers* the output, not merely one that is fullscreen: it is
off while that window is behind another, and on again, with direct scanout, when it is focused again.

Switching modes: the swapchain format changes through `DrmCompositor::set_format`,
the connector properties are committed with a separate atomic commit (with
`ALLOW_MODESET`) at a point where no page flip is pending, buffers are reset and a
full frame is rendered. While an output is in HDR mode every frame is rendered with
`ALLOW_PRIMARY_PLANE_SCANOUT_ANY` (the FP16 swapchain never matches a client's 10-bit
PQ buffers, and the primary plane accepts both), so a fullscreen PQ/BT.2020 window is
still scanned out directly; `SKARN_PRIMARY_SCANOUT_ANY=1` forces the flag in SDR too.
The connector state is re-applied after session activation.
**What the display is told** (`HDR_OUTPUT_METADATA`, CTA-861.3 static metadata type 1: EOTF
PQ, mastering primaries and luminance, MaxCLL, MaxFALL):

* With nothing else to go by, the display's own values: its EDID's primaries and luminance
  range (or `max_luminance` / `min_luminance` / `max_fall` from the config), with MaxCLL at its
  peak. A display that maps tones by what it is told then has nothing to map: content up to
  its peak is shown as it is.
* While **fullscreen HDR content that carries metadata** is what the output shows: that
  content's mastering display and light levels, as it gave them (what it leaves out comes from
  the display). The picture is its own (bit for bit when it is PQ/BT.2020, which is also what
  goes on a plane), and the display is told what it is.
* When that content is no longer what the output shows (it closed, went behind another
  window, or content without metadata took the output), the metadata is kept for
  `auto_hdr_timeout` seconds (3), so that looking away from a game for a moment costs nothing,
  and then the display's own values are sent again. Before 2026-12-03 it stayed until the
  output left HDR, which with `hdr = "on"` is never: a display went on mapping the desktop and
  the next game by what the last one had said. `hdr = "auto"` without HDR content left skips
  the step, since the switch back to SDR forgets it in the same modeset.
* Metadata is never changed by an SDR setting: a change of `sdr_white`, `sdr_transfer` or
  `sdr_saturation` is a new mapping (a full frame), not a new blob (a modeset).

While the screenshot editor has frozen an output (`OutputColor::hold`), content-driven
changes wait: `hdr = "auto"` neither switches nor arms or cancels its timer, and
fullscreen metadata is not adopted; the first decision after the editor closes sees
the content then on screen. Explicit changes (`toggle-hdr`, a reload, hotplug) are not
held.
Clients with a colour-management surface feedback object get `preferred_changed`.

## NVIDIA 10-bit client buffers

With NVIDIA's proprietary Vulkan driver, the linux-dmabuf global and surface
feedback omit `XRGB2101010` (XR30)
and `ARGB2101010` (AR30). DOOM: The Dark Ages selected XR30 on an RTX 5090 with
driver 615.71.09 and displayed red and blue swapped, including with Wineland
20260930. This workaround steers client format negotiation to `XBGR2101010` /
`ABGR2101010` or FP16. It needs a compositor restart because the advertised format
table is built at startup. Confirm the selected format in Skarn's dma-buf import
log when retesting a game.

The renderer retains the standard DRM-to-Vulkan mapping and full import/render
support for all four 10-bit formats. Other drivers, including NVK, keep their advertised
formats. The swapchain recreation loop observed alongside DOOM's swapped colours
has not been established to have the same cause; the likelier one is the missing
`windows_scrgb` feature (see "Windows scRGB" below), which only a run of the game can confirm.

## wp_color_management_v1

Implemented in `src/color/protocol/` (version 1 of the protocol; the bindings in
wayland-protocols 0.32 are used). Supported: parametric image descriptions with
named transfer functions (sRGB, extended sRGB, gamma 2.2/2.8, BT.1886, extended
linear, PQ, HLG) and power curves, each with the default luminances the protocol
implies for it (BT.1886: 0.01 / 100 / 100 cd/m², PQ: 0.005 / 10000 / 203, HLG:
0.005 / 1000 / 203, otherwise 0.2 / 80 / 80); named primaries (sRGB, BT.2020,
DCI-P3, Display-P3, Adobe RGB, CIE XYZ) and custom chromaticities; luminances,
mastering display primaries/luminance, max CLL/FALL; render intents perceptual and
relative (both treated as relative colorimetric, which is what the passthrough/clip
pipeline does); output image descriptions; surface feedback with
`preferred_changed`; Windows scRGB (`create_windows_scrgb`, below). ICC profiles are
not supported and are not advertised.

The surface image description is real double-buffered state, kept in smithay's
cached surface state and applied when the commit's transaction applies (after
explicit-sync acquire points and, for synchronized subsurfaces, with the parent's
commit). An HDR output's image description keeps the PQ luminance range (a 10000
cd/m² span, as `get_information` reports it) and carries the display's real range
only as the mastering (target) luminance. Image descriptions get identity numbers
from a bit-exact table capped at 4096 distinct descriptions; beyond that new
descriptions fail with `unsupported`. `preferred_changed` is only sent to a feedback
object when the identity differs from the one its client last learned about, and a
surface that is momentarily occluded (no primary scanout output) keeps reporting the
description of the output it was last shown on.

### Windows scRGB (what Wine and Proton need)

Windows HDR games present scRGB: FP16, linear light, BT.709 primaries, 1.0 = 80 cd/m²,
negative values for colours outside BT.709, 125.0 = 10 000 cd/m². Wine's Wayland driver maps
such a swapchain to `wp_color_manager_v1.create_windows_scrgb` and, when the compositor does
not advertise the `windows_scrgb` feature, prints "Wayland compositor doesn't expose
windows_scrgb image description (HDR may look broken)!"; DXVK then enables HDR for a swapchain
the driver cannot back and recreates it over and over until it falls back to SDR. Skarn
advertises the feature and answers `create_windows_scrgb` with a description that is ready
at once (no `failed`, no `get_information`, as the protocol says: only the output's and the
surface's preferred descriptions allow it).

The description is `ImageDescription::WINDOWS_SCRGB`: extended-linear transfer function, sRGB
primaries and white point, luminances min 0 / max 80 (the luminance of 1.0) / reference 203.
The protocol calls the reference white unknown and says to assume R=G=B=2.5375, which is 203
cd/m², when the compositor must. It is the same description a client gets by creating
a parametric one with `ext_linear`, sRGB primaries and those luminances (same identity number),
so there is one pipeline: `math::conversion` decodes it linearly (no clamp, negatives
included), scales it to cd/m², applies the BT.709 to output-primaries matrix on the unclamped
values and encodes. In practice:

* **HDR output (PQ/BT.2020)**: absolute, as the protocol defines it ("maintaining the CIE 1931
  chromaticity and mapping the luminance as above. No adjustment is made"): 1.0 is 80
  cd/m², 2.5375 is 203, 125.0 is PQ 1.0 (10 000 cd/m²), whatever `sdr_white` is; chromaticity
  is kept. A colour with a negative component reaches the matrix with it (outside BT.709 is
  valid BT.2020) and only what is still negative afterwards is clipped, by the PQ encode.
  The rule is `ImageDescription::is_absolute_linear`: extended linear light whose 1.0 is
  *not* its reference white says what every value is in cd/m², as PQ and HLG do. (Until
  2026-12-03 its assumed reference white was put on the output's SDR white, which is the same
  thing at the default 203 and made a game 1.5 times brighter at 300.)
* **SDR output**: the assumed reference white, 2.5375, is white; brighter clips (the plain
  clip, also for captures and thumbnails). A game in scRGB on an SDR output is dark rather than
  blown out. The screenshot's roll-off sees a peak at or below reference white and clips too.
* **Never scanned out**: extended linear in sRGB primaries is not the framebuffer's encoding, so
  `is_passthrough` is false on both output kinds and the surface is always composited by the
  shader, FP16 dma-buf or not. Opacity, rounded corners and the blur's working state use the
  same conversion (the working state's round trip is tested with scRGB as a source).
* **Buffers**: FP16 (`AB4H` / `XB4H`) is in the dma-buf feedback of every driver, the NVIDIA
  withholding of XR30/AR30 does not touch it (pinned by a test); the scanout tranche only has
  it where the planes do.
* **Preferred description**: unchanged. An HDR output still prefers PQ/BT.2020; choosing scRGB
  for the swapchain is accepted and changes no preferred identity. `hdr = "auto"` counts an
  scRGB surface as HDR content, so the output goes to HDR while it is visible. scRGB carries no
  mastering metadata, so it never changes the output's HDR metadata.

`preferred_changed` is only sent when the output's colour state really changes (a feedback
object's tracker holds the identity its client last learned, and identities are stable: the
same description always has the same number). A regression test has a client set, unset and
query descriptions 40 times, with the backend re-announcing the unchanged output each time,
and expects no event; a real SDR/HDR change gives exactly one however often it is repeated.

The checks: `src/color/math.rs` (the CPU reference), `src/color/protocol/scrgb_tests.rs` (a real
client in process), `skarn --test-renderer` (FP16 scRGB on PQ and SDR targets against the
reference), and the `hl7_scrgb_client_on_an_hdr_output` e2e scenario (an 8-bit scRGB client:
codes are linear, so at most 80 cd/m²; the harness has no FP16 client).
`docs/S1-TTY-CHECKLIST.md` T35 is the manual check with a real game.

## Configuration

`$XDG_CONFIG_HOME/skarn/config.toml` (default `~/.config/skarn/config.toml`),
watched with inotify; every successful parse is applied immediately (outputs,
HDR state, key bindings, cursor, keyboard). A parse error keeps the previous
configuration and is logged. See `config.example.toml` for every key.

## Logging

`tracing` writes to stderr, to journald (`journalctl --user -t skarn`, or
`journalctl -t skarn` when not run under a user manager) and to
`$XDG_STATE_HOME/skarn/skarn.log` (`~/.local/state/skarn/skarn.log`), rotated
daily. `RUST_LOG` controls the filter for all three.
