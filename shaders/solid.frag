#version 450
// Skarn: solid (premultiplied) color fill.
layout(push_constant) uniform PushConstants {
    mat4 mvp;
    vec4 uv_mat;
    vec4 uv_off;
    vec4 color;
} pc;

layout(location = 0) in vec2 v_uv;
layout(location = 0) out vec4 out_color;

void main() {
    out_color = pc.color;
}
