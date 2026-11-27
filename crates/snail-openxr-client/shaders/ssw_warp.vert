#version 450
// SSW mesh warp (plan PR-8, RFC-0007 §1): one quad per motion block, no
// vertex buffer. Each corner moves by `ratio` times the mean vector of its
// adjacent confident blocks, exactly like snail_ssw::warp::build_mesh. The
// depth key puts what moves more in front (−|mv| heuristic until PR-10).

layout(push_constant) uniform Push {
    vec4 src_rect;   // u0, v0, u_size, v_size of this eye inside the image
    vec2 eye_px;     // encoded eye size in pixels
    float ratio;     // r in (0, 1]
    float inv_quant; // 1 / quant
    uint grid_w;
    uint grid_h;
    uint block_px;
    uint eye_offset; // first block of this eye
} pc;

// One word per block: dx i8 | dy i8 << 8 | confidence << 16.
layout(std430, set = 0, binding = 1) readonly buffer Field {
    uint blocks[];
};

layout(location = 0) out vec2 v_uv;
layout(location = 1) flat out vec4 v_src_rect;

const uvec2 CORNERS[6] = uvec2[](
    uvec2(0, 0), uvec2(1, 0), uvec2(1, 1),
    uvec2(0, 0), uvec2(1, 1), uvec2(0, 1)
);

// Mesh depth stays in front of the background quad.
const float MESH_FAR = 0.99;
const float BACKGROUND = 0.995;

void main() {
    v_src_rect = pc.src_rect;
    uint quad = uint(gl_VertexIndex) / 6u;
    uvec2 local = CORNERS[uint(gl_VertexIndex) % 6u];
    if (quad >= pc.grid_w * pc.grid_h) {
        // Last quad: the unwarped eye behind the mesh, so pixels the mesh
        // leaves uncovered keep their value (as in the CPU reference).
        vec2 at = vec2(local);
        v_uv = pc.src_rect.xy + at * pc.src_rect.zw;
        gl_Position = vec4(at * 2.0 - 1.0, BACKGROUND, 1.0);
        return;
    }
    uvec2 corner = uvec2(quad % pc.grid_w, quad / pc.grid_w) + local;

    vec2 sum = vec2(0.0);
    float n = 0.0;
    for (int dy = -1; dy <= 0; ++dy) {
        for (int dx = -1; dx <= 0; ++dx) {
            int bx = int(corner.x) + dx;
            int by = int(corner.y) + dy;
            if (bx < 0 || by < 0 || bx >= int(pc.grid_w) || by >= int(pc.grid_h)) {
                continue;
            }
            uint word = blocks[pc.eye_offset + uint(by) * pc.grid_w + uint(bx)];
            if (((word >> 16) & 3u) == 0u) {
                continue;
            }
            sum += vec2(float(int(word << 24) >> 24), float(int(word << 16) >> 24));
            n += 1.0;
        }
    }
    vec2 mv = n > 0.0 ? sum / n * pc.inv_quant : vec2(0.0);

    vec2 src = min(vec2(corner) * float(pc.block_px), pc.eye_px);
    vec2 dst = src + pc.ratio * mv;
    v_uv = pc.src_rect.xy + src / pc.eye_px * pc.src_rect.zw;
    float depth = MESH_FAR * (1.0 - clamp(length(mv) / 256.0, 0.0, 0.99));
    gl_Position = vec4(dst / pc.eye_px * 2.0 - 1.0, depth, 1.0);
}
