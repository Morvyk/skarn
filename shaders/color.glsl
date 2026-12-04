// Skarn: colour conversion shared by the fragment shaders.
//
// Mirrors src/color/math.rs function by function; that file is the reference and its unit
// tests pin the constants, so keep the two in sync. Every curve decodes to linear light
// relative to its own nominal peak (PQ: 10000 cd/m², HLG: the description's peak, SDR curves:
// reference white); `params.z` / `params.w` carry the scales that turn those into cd/m² and
// back, and m0..m2 hold the source-to-output primaries matrix.
#ifndef SKARN_COLOR_GLSL
#define SKARN_COLOR_GLSL

// Transfer function identifiers (color::math::TfId).
const int TF_IDENTITY = 0;
const int TF_SRGB = 1;
const int TF_GAMMA22 = 2;
const int TF_GAMMA28 = 3;
const int TF_BT1886 = 4;
const int TF_LINEAR = 5;
const int TF_PQ = 6;
const int TF_HLG = 7;
const int TF_POWER = 8;

// A destination curve at or above this is TF_POWER with its exponent added to it
// (color::math::DST_POWER_BASE): the display's own curve, from its ICC profile.
const float DST_POWER_BASE = 100.0;

// SMPTE ST 2084.
const float PQ_M1 = 2610.0 / 16384.0;
const float PQ_M2 = 2523.0 / 4096.0 * 128.0;
const float PQ_C1 = 3424.0 / 4096.0;
const float PQ_C2 = 2413.0 / 4096.0 * 32.0;
const float PQ_C3 = 2392.0 / 4096.0 * 32.0;

// BT.2100 HLG.
const float HLG_A = 0.17883277;
const float HLG_B = 0.28466892;
const float HLG_C = 0.55991073;
const float HLG_GAMMA = 1.2;
const vec3 HLG_LUMA = vec3(0.2627, 0.6780, 0.0593);

// Sign-preserving power curve (pow() is undefined for negative bases in GLSL).
float signed_pow(float v, float p) {
    return v < 0.0 ? -pow(-v, p) : pow(v, p);
}

// sRGB piecewise curve, mirrored for negatives and extended above 1.0 (extended sRGB).
float srgb_eotf_ext(float v) {
    float a = abs(v);
    float lin = a <= 0.04045 ? a / 12.92 : pow((a + 0.055) / 1.055, 2.4);
    return v < 0.0 ? -lin : lin;
}

float srgb_inverse_eotf_ext(float v) {
    float a = abs(v);
    float enc = a <= 0.0031308 ? a * 12.92 : 1.055 * pow(a, 1.0 / 2.4) - 0.055;
    return v < 0.0 ? -enc : enc;
}

// PQ: encoded [0, 1] to luminance relative to 10000 cd/m².
float pq_eotf(float v) {
    v = clamp(v, 0.0, 1.0);
    float vp = pow(v, 1.0 / PQ_M2);
    float num = max(vp - PQ_C1, 0.0);
    float den = PQ_C2 - PQ_C3 * vp;
    return pow(num / den, 1.0 / PQ_M1);
}

float pq_inverse_eotf(float y) {
    y = clamp(y, 0.0, 1.0);
    float yp = pow(y, PQ_M1);
    return pow((PQ_C1 + PQ_C2 * yp) / (1.0 + PQ_C3 * yp), PQ_M2);
}

// HLG inverse OETF: signal [0, 1] to scene-linear [0, 1].
float hlg_inverse_oetf(float v) {
    v = clamp(v, 0.0, 1.0);
    return v <= 0.5 ? v * v / 3.0 : (exp((v - HLG_C) / HLG_A) + HLG_B) / 12.0;
}

float hlg_oetf(float e) {
    e = clamp(e, 0.0, 1.0);
    return e <= 1.0 / 12.0 ? sqrt(3.0 * e) : HLG_A * log(12.0 * e - HLG_B) + HLG_C;
}

// Achromatic HLG EOTF (inverse OETF then the OOTF, Y^gamma, with the system gamma of the
// source's peak luminance, color::math::hlg_system_gamma); colour pixels use `decode`.
float hlg_eotf_gamma(float v, float gamma) {
    return pow(hlg_inverse_oetf(v), gamma);
}

float hlg_inverse_eotf(float y) {
    return hlg_oetf(pow(clamp(y, 0.0, 1.0), 1.0 / HLG_GAMMA));
}

// One channel, encoded to linear (color::math::decode_channel). `p` is the exponent of
// TF_POWER and the OOTF system gamma of TF_HLG.
float decode1(int tf, float v, float p) {
    switch (tf) {
        case TF_SRGB: return srgb_eotf_ext(v);
        case TF_GAMMA22: return signed_pow(v, 2.2);
        case TF_GAMMA28: return signed_pow(v, 2.8);
        case TF_BT1886: return signed_pow(v, 2.4);
        case TF_PQ: return pq_eotf(v);
        case TF_HLG: return hlg_eotf_gamma(v, p);
        case TF_POWER: return signed_pow(v, p);
        default: return v; // TF_IDENTITY, TF_LINEAR
    }
}

// One channel, linear to encoded; everything but linear clips to [0, 1]
// (color::math::encode_channel). `p` is the exponent of TF_POWER.
float encode1(int tf, float v, float p) {
    switch (tf) {
        case TF_SRGB: return srgb_inverse_eotf_ext(clamp(v, 0.0, 1.0));
        case TF_GAMMA22: return pow(clamp(v, 0.0, 1.0), 1.0 / 2.2);
        case TF_GAMMA28: return pow(clamp(v, 0.0, 1.0), 1.0 / 2.8);
        case TF_BT1886: return pow(clamp(v, 0.0, 1.0), 1.0 / 2.4);
        case TF_PQ: return pq_inverse_eotf(v);
        case TF_HLG: return hlg_inverse_eotf(v);
        case TF_POWER: return pow(clamp(v, 0.0, 1.0), 1.0 / p);
        default: return v; // TF_IDENTITY, TF_LINEAR
    }
}

// RGB, encoded to linear relative to the curve's peak (color::math::decode_rgb). HLG applies
// the BT.2100 OOTF with the pixel's luminance: rgb_d = Y_s^(gamma - 1) * rgb_s, where the
// system gamma arrives in `p`.
vec3 decode(int tf, vec3 v, float p) {
    if (tf == TF_HLG) {
        vec3 s = vec3(hlg_inverse_oetf(v.r), hlg_inverse_oetf(v.g), hlg_inverse_oetf(v.b));
        float ys = max(dot(HLG_LUMA, s), 0.0);
        return s * pow(ys, p - 1.0);
    }
    return vec3(decode1(tf, v.r, p), decode1(tf, v.g, p), decode1(tf, v.b, p));
}

vec3 encode(int tf, vec3 v, float p) {
    return vec3(encode1(tf, v.r, p), encode1(tf, v.g, p), encode1(tf, v.b, p));
}

// "White stays white" (color::math::Rolloff): HDR content keeps everything up to `knee` times
// reference white and rolls off above it, its peak landing on reference white. rgb is in cd/m²,
// source primaries; all three channels are scaled by the factor of the brightest, which keeps
// hue and saturation in linear light.
vec3 rolloff_maxrgb(vec3 rgb, float lref, float knee, float s_peak) {
    float m = max(max(rgb.r, rgb.g), rgb.b);
    float x = m / lref;
    if (x <= knee) {
        return rgb;
    }
    float s = (x - knee) / (1.0 - knee);
    float h = min(s * (1.0 + s / (s_peak * s_peak)) / (1.0 + s), 1.0);
    return rgb * ((knee + (1.0 - knee) * h) / x);
}

// Converts a premultiplied source pixel to the output encoding (color::math::convert_pixel).
//   params  = (src_tf, dst_tf, src_scale, dst_scale); a dst_tf of DST_POWER_BASE + p is
//             TF_POWER with the exponent p
//   params2 = (src_power, identity flag, clamp flag, roll-off flag)
//   m0..m2  = rows of the row-major source-to-output primaries matrix; their w carry the
//             roll-off's (lref, knee, s_peak) and are only read with the roll-off flag set
// With the identity flag set the pixel is returned untouched: no arithmetic at all. With the
// clamp flag set the (unpremultiplied) source values are clamped to [0, 1] before decoding:
// the bounded curves are only defined there, and this keeps an FP16 buffer with values above
// 1.0 looking the same as it does on an 8-bit SDR framebuffer. With the roll-off flag set (only
// the native screenshot's stills of HDR sources) the decoded cd/m² go through rolloff_maxrgb.
vec4 color_convert(vec4 c, vec4 params, vec4 params2, vec4 m0, vec4 m1, vec4 m2) {
    if (params2.y > 0.5) {
        return c;
    }
    int src_tf = int(params.x + 0.5);
    bool dst_power = params.y >= DST_POWER_BASE - 0.5;
    int dst_tf = dst_power ? TF_POWER : int(params.y + 0.5);
    float dst_p = dst_power ? params.y - DST_POWER_BASE : 2.2;
    float a = c.a;
    bool has_alpha = a > 0.0;
    vec3 rgb = has_alpha ? c.rgb / a : c.rgb;
    if (params2.z > 0.5) {
        rgb = clamp(rgb, 0.0, 1.0);
    }
    rgb = decode(src_tf, rgb, params2.x) * params.z;
    if (params2.w > 0.5) {
        rgb = rolloff_maxrgb(rgb, m0.w, m1.w, m2.w);
    }
    rgb = vec3(dot(m0.xyz, rgb), dot(m1.xyz, rgb), dot(m2.xyz, rgb));
    rgb = encode(dst_tf, rgb * params.w, dst_p);
    return vec4(has_alpha ? rgb * a : rgb, a);
}

#endif
