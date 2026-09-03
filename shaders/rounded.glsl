// Skarn: rounded-rectangle coverage, shared by the solid and texture shaders.
//
// Every draw carries an optional rounded rectangle (`pc.corner_rect` + `pc.corner_radii`,
// in the frame's physical coordinate space, the same space the destination rectangles use).
// The fragment's position in that space comes from the vertex shader (`v_pos`), so the
// rectangle is independent of the quad being drawn: a window clipped to its rounded corners
// still works when the damage tracker splits it into many small quads.
//
// The coverage is the exact signed distance to the rounded box, antialiased over one pixel.
// All-zero radii mean "not rounded" and cost one comparison.
#ifndef SKARN_ROUNDED_GLSL
#define SKARN_ROUNDED_GLSL

float rounded_coverage(vec2 p, vec4 rect, vec4 radii) {
    if (radii.x <= 0.0 && radii.y <= 0.0 && radii.z <= 0.0 && radii.w <= 0.0) {
        return 1.0;
    }
    vec2 half_size = max(rect.zw * 0.5, vec2(0.0));
    vec2 q = p - (rect.xy + half_size);
    // radii: top-left, top-right, bottom-right, bottom-left (CSS order).
    float top = q.x < 0.0 ? radii.x : radii.y;
    float bottom = q.x < 0.0 ? radii.w : radii.z;
    float r = clamp(q.y < 0.0 ? top : bottom, 0.0, min(half_size.x, half_size.y));
    vec2 d = abs(q) - half_size + vec2(r);
    float dist = min(max(d.x, d.y), 0.0) + length(max(d, vec2(0.0))) - r;
    return clamp(0.5 - dist, 0.0, 1.0);
}

#endif
