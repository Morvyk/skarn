#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: textured quad. Wayland buffers are premultiplied alpha, so the alpha
// multiplier (pc.uv_off.z) scales all four channels. Views of alpha-less formats
// use an A=ONE component swizzle, so no special casing is needed here.
// pc.uv_off.w == 1.0 applies the DebugFlags::TINT tint (same formula as smithay's
// GL renderer: mix with translucent green), in the source encoding.
// The result is then converted from the source encoding to the output encoding
// (color.glsl); a passthrough conversion returns the sampled value bit for bit.
#include "push_constants.glsl"
#include "color.glsl"
#include "rounded.glsl"

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

void main() {
    vec4 c = texture(u_tex, v_uv) * pc.uv_off.z;
    if (pc.uv_off.w > 0.5) {
        c = vec4(0.0, 0.2, 0.0, 0.2) + c * 0.8;
    }
    // The rounded-corner mask is applied to the converted (premultiplied) colour, i.e. in
    // the space the blend happens in; a rounded draw always uses the blending pipeline.
    out_color = color_convert(
        c, pc.color_params, pc.color_params2,
        pc.color_matrix[0], pc.color_matrix[1], pc.color_matrix[2])
        * rounded_coverage(v_pos, pc.corner_rect, pc.corner_radii);
}
