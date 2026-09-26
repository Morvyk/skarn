// Skarn: the push constant block shared by every stage of every pipeline.
// Must match `render::pipeline::PushConstants` (240 bytes, all 32-bit floats).
#ifndef SKARN_PUSH_CONSTANTS_GLSL
#define SKARN_PUSH_CONSTANTS_GLSL

layout(push_constant) uniform PushConstants {
    mat4 mvp;             // unit quad -> clip space (includes the output transform)
    vec4 uv_mat;          // 2x2 matrix, column-major: (m00, m10, m01, m11)
    vec4 uv_off;          // xy: uv offset, z: alpha multiplier, w: 1.0 applies the debug tint
    vec4 color;           // solid colour (premultiplied), solid.frag only
    vec4 color_params;    // src_tf, dst_tf, src_scale, dst_scale (see color.glsl)
    vec4 color_params2;   // src_power (power exponent / HLG system gamma), identity flag, clamp flag, roll-off flag
    vec4 color_matrix[3]; // rows of the row-major source-to-output primaries matrix; w: the roll-off's
                          // lref, knee, s_peak (color.glsl rolloff_maxrgb). No spare slot is left.
    vec4 quad_rect;       // xy: origin, zw: size of the quad being drawn (physical space)
    vec4 corner_rect;     // xy: origin, zw: size of the rounded rectangle to clip to
    vec4 corner_radii;    // corner radii in pixels: top-left, top-right, bottom-right, bottom-left
} pc;

#endif
