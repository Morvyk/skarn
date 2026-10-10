#version 450
#extension GL_GOOGLE_include_directive : require
// Skarn: the drop shadow of a rounded box, drawn analytically (02 §6.2).
//
// The coverage of the box convolved with a Gaussian of standard deviation sigma: the error
// function gives the exact blur along x of each row of the box, and four rows sampled over
// ±3 sigma integrate it along y (Evan Wallace's "fast rounded rectangle shadows"). It is exact at
// every scale and costs no memory, where a shadow rasterised on the CPU would be a texture of a
// million pixels for a large popup at 1.5.
//
// The push block is the solid shader's, read differently (it stays 240 bytes):
//   color        the premultiplied shadow colour, converted like solid.frag's (color.glsl)
//   corner_rect  the box, in the frame's physical space (like v_pos), not a clip
//   corner_radii its corner radii (top-left, top-right, bottom-right, bottom-left)
//   uv_off.x     sigma in physical pixels; quad.vert only turns uv_off into v_uv, which this
//                shader ignores
//   uv_mat       the hole: a rounded rectangle (xy origin, zw size, frame's physical space)
//                where no shadow is drawn, the box that casts it, so a translucent card does not
//                show its own shadow through itself; zw = 0: no hole
//   uv_off.y     the hole's corner radius
// `render::frame::shadow_coverage` mirrors this function by function: keep the two in sync.
#include "push_constants.glsl"
#include "color.glsl"

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec2 v_pos;
layout(location = 0) out vec4 out_color;

const float PI = 3.141592653589793;

float gaussian(float x, float sigma) {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (sqrt(2.0 * PI) * sigma);
}

// Abramowitz and Stegun 7.1.27 (error below 5e-4), for two values at once.
vec2 erf2(vec2 x) {
    vec2 s = sign(x);
    vec2 a = abs(x);
    x = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    x *= x;
    return s - s / (x * x);
}

// The corner radius of the quadrant of q (relative to the box's centre), clamped to half the box.
float corner_at(vec2 q, vec4 radii, vec2 half_size) {
    float top = q.x < 0.0 ? radii.x : radii.y;
    float bottom = q.x < 0.0 ? radii.w : radii.z;
    return clamp(q.y < 0.0 ? top : bottom, 0.0, min(half_size.x, half_size.y));
}

// The blurred coverage along x of the box's row at y (both relative to the box's centre): the
// row is narrowed by the corner where it crosses one.
float row_coverage(float x, float y, float sigma, float corner, vec2 half_size) {
    float delta = min(half_size.y - corner - abs(y), 0.0);
    float curved = half_size.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    vec2 integral = 0.5 + 0.5 * erf2((x + vec2(-curved, curved)) * (sqrt(0.5) / sigma));
    return integral.y - integral.x;
}

float shadow_coverage(vec2 p, vec4 rect, vec4 radii, float sigma) {
    vec2 half_size = max(rect.zw * 0.5, vec2(0.0));
    vec2 q = p - (rect.xy + half_size);
    // Only the rows within 3 sigma of the point matter.
    float low = q.y - half_size.y;
    float high = q.y + half_size.y;
    float start = clamp(-3.0 * sigma, low, high);
    float end = clamp(3.0 * sigma, low, high);
    float step = (end - start) / 4.0;
    float y = start + step * 0.5;
    float value = 0.0;
    for (int i = 0; i < 4; i++) {
        float row = q.y - y;
        float corner = corner_at(vec2(q.x, row), radii, half_size);
        value += row_coverage(q.x, row, sigma, corner, half_size) * gaussian(y, sigma) * step;
        y += step;
    }
    return clamp(value, 0.0, 1.0);
}

// How much of the shadow shows at p outside the hole (a rounded rectangle of corner radius r):
// none inside it, all outside, a pixel's antialiasing at its edge.
float outside_hole(vec2 p, vec4 hole, float r) {
    if (hole.z <= 0.0 || hole.w <= 0.0) {
        return 1.0;
    }
    vec2 half_size = hole.zw * 0.5;
    float radius = clamp(r, 0.0, min(half_size.x, half_size.y));
    vec2 q = abs(p - (hole.xy + half_size)) - (half_size - radius);
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
    return clamp(d + 0.5, 0.0, 1.0);
}

void main() {
    // Below half a pixel the blur is invisible; the floor keeps the division finite.
    float sigma = max(pc.uv_off.x, 0.5);
    out_color = color_convert(
        pc.color, pc.color_params, pc.color_params2,
        pc.color_matrix[0], pc.color_matrix[1], pc.color_matrix[2])
        * shadow_coverage(v_pos, pc.corner_rect, pc.corner_radii, sigma)
        * outside_hole(v_pos, pc.uv_mat, pc.uv_off.y);
}
