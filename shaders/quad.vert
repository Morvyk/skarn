#version 450
// Skarn: shared vertex shader for textured and solid quads.
// A unit quad [0,1]^2 is generated from gl_VertexIndex (triangle strip, 4 vertices)
// and mapped to clip space by pc.mvp. UVs are derived from the unit quad through a
// 2x2 matrix + offset so that src_transform (rotations/flips) and the src sub-rect are
// applied without any per-draw vertex buffers.
layout(push_constant) uniform PushConstants {
    mat4 mvp;       // unit quad -> clip space (already includes output transform & Y handling)
    vec4 uv_mat;    // 2x2 matrix, column-major: (m00, m10, m01, m11)
    vec4 uv_off;    // xy: uv offset, z: alpha multiplier, w: unused
    vec4 color;     // solid color (premultiplied), used by solid.frag only
} pc;

layout(location = 0) out vec2 v_uv;

void main() {
    vec2 pos = vec2(float(gl_VertexIndex & 1), float((gl_VertexIndex >> 1) & 1));
    gl_Position = pc.mvp * vec4(pos, 0.0, 1.0);
    mat2 m = mat2(pc.uv_mat.xy, pc.uv_mat.zw);
    v_uv = m * pos + pc.uv_off.xy;
}
