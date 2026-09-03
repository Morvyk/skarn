#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: solid (premultiplied) colour fill. The colour is sRGB SDR unless the frame was told
// otherwise and is converted to the output encoding (a no-op on SDR outputs); `clear` uses
// the no-blend variant of this pipeline, so the clear colour is converted too.
#include "push_constants.glsl"
#include "color.glsl"
#include "rounded.glsl"

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

void main() {
    out_color = color_convert(
        pc.color, pc.color_params, pc.color_params2,
        pc.color_matrix[0], pc.color_matrix[1], pc.color_matrix[2])
        * rounded_coverage(v_pos, pc.corner_rect, pc.corner_radii);
}
