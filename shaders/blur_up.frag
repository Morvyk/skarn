#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: one up pass of the dual-Kawase backdrop blur (docs/design/effects/00-contract.md §4.3).
//
// Writes one texel of level i - 1 from level i: where the texel's centre falls in the source, four
// axis taps at +-offset (weight 1 each) and four diagonal taps at +-offset / 2 (weight 2 each),
// over 12. Bilinear, clamped to the source level's valid rectangle like blur_down.frag.
// `render::blur::reference::up_pass` is this function on the CPU: keep the two in sync.
//
// The push block is read as in blur_down.frag:
//   color.x          offset, in texels of the source level
//   color.zw         the source level's valid size in texels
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
    float h = 0.5 * o;
    // Texel x of the level being written has its centre at (x + 0.5) / 2 in the source.
    vec2 c = 0.5 * gl_FragCoord.xy;
    vec4 acc = tap(c + vec2(o, 0.0));
    acc += tap(c + vec2(-o, 0.0));
    acc += tap(c + vec2(0.0, o));
    acc += tap(c + vec2(0.0, -o));
    acc += 2.0 * tap(c + vec2(h, h));
    acc += 2.0 * tap(c + vec2(-h, h));
    acc += 2.0 * tap(c + vec2(h, -h));
    acc += 2.0 * tap(c + vec2(-h, -h));
    out_color = acc / 12.0;
}
