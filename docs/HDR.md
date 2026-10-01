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
* **HDR mode**: framebuffer `ABGR16161616F`, description PQ (ST 2084) with BT.2020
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
  in PQ space, better than 10-bit PQ.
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
  way (cached per buffer) and keeps the cursor plane; only a dma-buf client cursor,
  which cannot be converted on the CPU, is composited instead.

All constants and matrices live in `src/color/math.rs` with a CPU reference
implementation that the GLSL mirrors; unit tests pin PQ/sRGB round trips and the
BT.709 to BT.2020 matrix against published values.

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
the last HDR surface disappears.

Switching modes: the swapchain format changes through `DrmCompositor::set_format`,
the connector properties are committed with a separate atomic commit (with
`ALLOW_MODESET`) at a point where no page flip is pending, buffers are reset and a
full frame is rendered. While an output is in HDR mode every frame is rendered with
`ALLOW_PRIMARY_PLANE_SCANOUT_ANY` (the FP16 swapchain never matches a client's 10-bit
PQ buffers, and the primary plane accepts both), so a fullscreen PQ/BT.2020 window is
still scanned out directly; `SKARN_PRIMARY_SCANOUT_ANY=1` forces the flag in SDR too.
The connector state is re-applied after session activation.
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
has not yet been established to have the same cause.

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
`preferred_changed`. ICC profiles and Windows scRGB are not supported and are not
advertised.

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
