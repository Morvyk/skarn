#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: the composite of a blurred backdrop (docs/design/effects/00-contract.md §4.4).
//
// Samples B (level 1 of the blur chain: linear light, 1.0 = SDR white, in the output's primaries,
// opaque) bilinearly, applies the look (brightness, contrast, vibrancy, noise) to the linear
// colour, converts the result from the working state to the output's encoding with the usual
// conversion (color.glsl), and fades it by the element's alpha. `render::blur::look::look_reference`
// is the look on the CPU: keep the two in sync (the grain hash included, bit for bit).
//
// The push block is the texture shader's, read differently (it stays 240 bytes, so no second
// push range is needed):
//   color        (brightness, contrast, vibrancy, vibrancy_darkness)
//   uv_off       xy: the uv offset as always, z: the alpha multiplier, w: the grain amplitude
//                (texture.frag's debug tint is not offered for backdrops, so the slot is free)
//   uv_mat, color_params*, color_matrix, corner_*: as in texture.frag
#include "push_constants.glsl"
#include "color.glsl"
#include "rounded.glsl"

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

// The exponent of the display-referred signal the look works in, and Rec. 709 luma.
const float LOOK_GAMMA = 2.2;
const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

// Wellons' lowbias32 step, in uint arithmetic (look::noise_hash).
uint mix32(uint h) {
    h ^= h >> 16;
    h *= 0x7feb352du;
    h ^= h >> 15;
    h *= 0x846ca68bu;
    return h ^ (h >> 16);
}

// The static grain at a pixel of the output, in [0, 1): 24 bits of the hash, exact in FP32.
float noise_hash(uvec2 p) {
    uint h = mix32(p.x ^ mix32(p.y ^ 0x68bc21ebu));
    return float(h >> 8) / 16777216.0;
}

vec3 look(vec3 c, vec4 p, float noise, vec2 pixel) {
    float grain = (noise_hash(uvec2(max(floor(pixel), vec2(0.0)))) - 0.5) * noise;
    vec3 v = max(c, vec3(0.0)) * p.x;
    vec3 u = min(v, vec3(1.0));
    vec3 high = v - u;
    vec3 e = (pow(u, vec3(1.0 / LOOK_GAMMA)) - 0.5) * p.y + 0.5;
    float y = dot(LUMA, e);
    float boost = p.z * (1.0 - (1.0 - p.w) * (1.0 - y));
    e = y + (e - y) * (1.0 + boost) + grain;
    return pow(clamp(e, vec3(0.0), vec3(1.0)), vec3(LOOK_GAMMA)) + high;
}

void main() {
    vec4 c = texture(u_tex, v_uv);
    float noise = pc.uv_off.w;
    bool neutral = pc.color.x == 1.0 && pc.color.y == 1.0 && pc.color.z == 0.0 && noise == 0.0;
    if (!neutral) {
        c.rgb = look(c.rgb, pc.color, noise, v_pos);
    }
    c *= pc.uv_off.z;
    out_color = color_convert(
        c, pc.color_params, pc.color_params2,
        pc.color_matrix[0], pc.color_matrix[1], pc.color_matrix[2])
        * rounded_coverage(v_pos, pc.corner_rect, pc.corner_radii);
}
