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
//   color_params.xy  the source texture's allocated size in texels
#include "push_constants.glsl"

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

vec4 tap(vec2 c) {
    vec2 u = clamp(c, vec2(0.5), pc.color.zw - 0.5);
    return texture(u_tex, u / pc.color_params.xy);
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
