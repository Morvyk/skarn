#version 450
// Skarn: textured quad. Wayland buffers are premultiplied alpha, so the alpha
// multiplier (pc.uv_off.z) scales all four channels. Views of alpha-less formats
// use an A=ONE component swizzle, so no special casing is needed here.
// pc.uv_off.w == 1.0 applies the DebugFlags::TINT tint (same formula as smithay's
// GL renderer: mix with translucent green).
layout(push_constant) uniform PushConstants {
    mat4 mvp;
    vec4 uv_mat;
    vec4 uv_off;
    vec4 color;
} pc;

layout(set = 0, binding = 0) uniform sampler2D u_tex;
layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 out_color;

void main() {
    vec4 c = texture(u_tex, v_uv) * pc.uv_off.z;
    if (pc.uv_off.w > 0.5) {
        c = vec4(0.0, 0.2, 0.0, 0.2) + c * 0.8;
    }
    out_color = c;
}
