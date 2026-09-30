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
//   color_params.xy  the source texture's allocated size in texels (to normalise the taps)
#include "push_constants.glsl"

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

// A bilinear tap at `c` (source texel coordinates, a texel centre is at k + 0.5). Clamping the
// coordinate to the centres of the outermost valid texels is what clamp-to-edge does at the
// valid rectangle, which is smaller than the allocated texture.
vec4 tap(vec2 c) {
    vec2 u = clamp(c, vec2(0.5), pc.color.zw - 0.5);
    return texture(u_tex, u / pc.color_params.xy);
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
