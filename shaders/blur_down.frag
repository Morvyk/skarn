#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: one down pass of the dual-Kawase backdrop blur (docs/design/effects/00-contract.md §4.3).
//
// Writes one texel of level i from level i - 1: the centre of the 2x2 block it covers, weight 4,
// and four diagonal taps at +-offset source texels, weight 1 each, over 8. Every tap is bilinear
// and clamped to the source level's valid rectangle, so the region's edge repeats instead of
// fading to black. `render::blur::reference::down_pass` is this function on the CPU: keep the two
// in sync. There is no colour conversion: the levels hold the working state (linear light).
//
// The push block is the shared one (quad.vert draws one quad over the whole target), read as:
//   color.x          offset, in texels of the source level
//   color.zw         the source level's valid size in texels (taps clamp to it)
#include "push_constants.glsl"

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

// A bilinear tap at `c` (source texel coordinates, a texel centre is at k + 0.5), clamped to the
// valid rectangle like a clamp-to-edge sampler of that size, and computed by hand from four
// texelFetch reads instead of the sampler's filter. The sampler keeps only a few fraction bits of
// the weights (eight on the desktop GPUs: an error of 2^-9 of the difference between two
// neighbouring texels, several per mille of a noisy image's value, differing from vendor to
// vendor), and this is a blur whose result the CPU reference and the goldens compare: the
// hand-written weights are exact, so the pass equals reference::Image::sample up to FP32
// rounding on every GPU. It costs four fetches a tap where the filter costs one: a whole chain
// takes about 1.7 times as long (0.08 ms instead of 0.045 at 3840x2160 and three levels on an RTX
// 5090). Nothing
// beyond the valid rectangle is ever read, so the rest of a level or of S may hold anything.
vec4 tap(vec2 c) {
    vec2 u = clamp(c, vec2(0.5), pc.color.zw - 0.5) - 0.5;
    vec2 f = fract(u);
    ivec2 i = ivec2(floor(u));
    ivec2 hi = ivec2(pc.color.zw) - 1;
    vec4 a = texelFetch(u_tex, min(i, hi), 0);
    vec4 b = texelFetch(u_tex, min(i + ivec2(1, 0), hi), 0);
    vec4 c2 = texelFetch(u_tex, min(i + ivec2(0, 1), hi), 0);
    vec4 d = texelFetch(u_tex, min(i + ivec2(1, 1), hi), 0);
    return mix(mix(a, b, f.x), mix(c2, d, f.x), f.y);
}

void main() {
    float o = pc.color.x;
    // Texel x of the level being written is the pixel x + 0.5 of the target: its block's centre
    // in the source is (2x + 1), which is twice the fragment coordinate.
    vec2 c = 2.0 * gl_FragCoord.xy;
    vec4 acc = 4.0 * tap(c);
    acc += tap(c + vec2(o, o));
    acc += tap(c + vec2(-o, o));
    acc += tap(c + vec2(o, -o));
    acc += tap(c + vec2(-o, -o));
    out_color = acc / 8.0;
}
