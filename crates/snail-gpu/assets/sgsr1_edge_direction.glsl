// Snapdragon Game Super Resolution 1 (mobile, edge direction variant), adapted
// from sgsr/v1/include/glsl/sgsr1_shader_mobile_edge_direction.frag in
// https://github.com/SnapdragonStudios/snapdragon-gsr
//
// SnailXR changes: rewritten as a function of a compute shader; samples one eye
// inside a possibly shared texture (every read stays inside the eye bounds); the
// green channel is converted to sRGB when the sampler returns linear values, so
// the upstream thresholds keep their meaning. Constants are upstream defaults.
//
// Copyright (c) 2025, Qualcomm Innovation Center, Inc. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// Full licence text: ../THIRD_PARTY_LICENSES.md
//
// The including shader provides tex_left, tex_right and sample_eye_bilinear.

const float SGSR_EDGE_THRESHOLD = 8.0 / 255.0;
const float SGSR_EDGE_SHARPNESS = 2.0;

// Green of the 2x2 footprint around a texel corner, in sRGB space. The corner is
// kept one half texel inside [uv_lo, uv_hi] so the footprint cannot leave the eye.
vec4 sgsr_gather(bool is_right, vec2 corner, vec2 corner_lo, vec2 corner_hi, uint need_oetf) {
    vec2 p = clamp(corner, corner_lo, corner_hi);
    vec4 g = clamp(
        is_right ? textureGather(tex_right, p, 1) : textureGather(tex_left, p, 1),
        0.0,
        1.0
    );
    if (need_oetf != 0u) {
        vec4 lo = g * 12.92;
        vec4 hi = 1.055 * pow(g, vec4(1.0 / 2.4)) - 0.055;
        return mix(hi, lo, lessThanEqual(g, vec4(0.0031308)));
    }
    return g;
}

vec2 sgsr_weight(float dx, float dy, float c, vec3 data) {
    float std_dev = data.x;
    vec2 dir = data.yz;
    float edge_dis = (dx * dir.y) + (dy * dir.x);
    float x = ((dx * dx) + (dy * dy))
        + ((edge_dis * edge_dis) * ((clamp((c * c) * std_dev, 0.0, 1.0) * 0.7) - 1.0));
    float a = x - 4.0;
    float w = (x * a - a) * (a * a); // upstream fastLanczos2
    return vec2(w, w * c);
}

vec2 sgsr_edge_direction(vec4 left, vec4 right) {
    float rx_lz = right.x - left.z;
    float rw_ly = right.w - left.y;
    vec2 delta = vec2(rx_lz + rw_ly, rx_lz - rw_ly);
    float inv_length = inversesqrt((delta.x * delta.x + 3.075740e-05) + (delta.y * delta.y));
    return delta * inv_length;
}

vec3 sample_eye_sgsr(
    bool is_right,
    vec2 uv,
    vec2 tex_dim,
    vec2 uv_lo,
    vec2 uv_hi,
    uint need_oetf
) {
    vec3 color = sample_eye_bilinear(is_right, uv, uv_lo, uv_hi, need_oetf);

    vec2 texel = vec2(1.0) / tex_dim;
    vec2 corner_lo = uv_lo + 0.5 * texel;
    vec2 corner_hi = max(uv_hi - 0.5 * texel, corner_lo);

    vec2 img_coord = uv * tex_dim + vec2(-0.5, 0.5);
    vec2 img_pixel = floor(img_coord);
    vec2 coord = img_pixel * texel;
    vec2 pl = img_coord - img_pixel;

    // If left or right would have to shift inward to stay inside the eye
    // (1-texel perimeter or eye crop narrower than 4 texels), fall back to
    // bilinear so tap offsets `pl` never go out of sync with gathered texels.
    vec2 tol = 0.01 * texel;
    if (coord.x < corner_lo.x - tol.x
        || coord.x + 2.0 * texel.x > corner_hi.x + tol.x
        || coord.y < corner_lo.y - tol.y
        || coord.y > corner_hi.y + tol.y) {
        return color;
    }

    vec4 left = sgsr_gather(is_right, coord, corner_lo, corner_hi, need_oetf);
    float edge_vote = abs(left.z - left.y) + abs(color.g - left.y) + abs(color.g - left.z);
    if (edge_vote <= SGSR_EDGE_THRESHOLD) {
        return color;
    }

    coord.x += texel.x;
    vec4 right = sgsr_gather(
        is_right, coord + vec2(texel.x, 0.0), corner_lo, corner_hi, need_oetf);
    vec4 up_down;
    up_down.xy = sgsr_gather(
        is_right, coord + vec2(0.0, -texel.y), corner_lo, corner_hi, need_oetf).wz;
    up_down.zw = sgsr_gather(
        is_right, coord + vec2(0.0, texel.y), corner_lo, corner_hi, need_oetf).yx;

    float mean = (left.y + left.z + right.x + right.w) * 0.25;
    left -= vec4(mean);
    right -= vec4(mean);
    up_down -= vec4(mean);
    float center = color.g - mean;

    float sum = dot(abs(left), vec4(1.0)) + dot(abs(right), vec4(1.0))
        + dot(abs(up_down), vec4(1.0));
    if (!(sum > 1.0e-5)) {
        return color;
    }
    float sum_mean = 1.014185e+01 / sum;
    vec3 data = vec3(sum_mean * sum_mean, sgsr_edge_direction(left, right));

    vec2 acc = sgsr_weight(pl.x, pl.y + 1.0, up_down.x, data);
    acc += sgsr_weight(pl.x - 1.0, pl.y + 1.0, up_down.y, data);
    acc += sgsr_weight(pl.x - 1.0, pl.y - 2.0, up_down.z, data);
    acc += sgsr_weight(pl.x, pl.y - 2.0, up_down.w, data);
    acc += sgsr_weight(pl.x + 1.0, pl.y - 1.0, left.x, data);
    acc += sgsr_weight(pl.x, pl.y - 1.0, left.y, data);
    acc += sgsr_weight(pl.x, pl.y, left.z, data);
    acc += sgsr_weight(pl.x + 1.0, pl.y, left.w, data);
    acc += sgsr_weight(pl.x - 1.0, pl.y - 1.0, right.x, data);
    acc += sgsr_weight(pl.x - 2.0, pl.y - 1.0, right.y, data);
    acc += sgsr_weight(pl.x - 2.0, pl.y, right.z, data);
    acc += sgsr_weight(pl.x - 1.0, pl.y, right.w, data);

    if (!(abs(acc.x) > 1.0e-5)) {
        return color;
    }
    float max_y = max(max(left.y, left.z), max(right.x, right.w));
    float min_y = min(min(left.y, left.z), min(right.x, right.w));
    float delta_y = clamp(SGSR_EDGE_SHARPNESS * (acc.y / acc.x), min_y, max_y) - center;
    delta_y = clamp(delta_y, -23.0 / 255.0, 23.0 / 255.0);

    return clamp(color + vec3(delta_y), 0.0, 1.0);
}
