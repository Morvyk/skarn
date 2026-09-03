#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: shared vertex shader for textured and solid quads.
// A unit quad [0,1]^2 is generated from gl_VertexIndex (triangle strip, 4 vertices)
// and mapped to clip space by pc.mvp. UVs are derived from the unit quad through a
// 2x2 matrix + offset so that src_transform (rotations/flips) and the src sub-rect are
// applied without any per-draw vertex buffers.
#include "push_constants.glsl"

layout(location = 0) out vec2 v_uv;
// The fragment's position in the frame's physical space, for the rounded-corner clip.
layout(location = 1) out vec2 v_pos;

void main() {
    vec2 pos = vec2(float(gl_VertexIndex & 1), float((gl_VertexIndex >> 1) & 1));
    gl_Position = pc.mvp * vec4(pos, 0.0, 1.0);
    mat2 m = mat2(pc.uv_mat.xy, pc.uv_mat.zw);
    v_uv = m * pos + pc.uv_off.xy;
    v_pos = pc.quad_rect.xy + pos * pc.quad_rect.zw;
}
