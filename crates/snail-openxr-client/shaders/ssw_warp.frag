#version 450
// SSW mesh warp: the frame on screen, sampled where each vertex came from.

layout(set = 0, binding = 0) uniform sampler2D source;
layout(location = 0) in vec2 v_uv;
layout(location = 1) flat in vec4 v_src_rect;
layout(location = 0) out vec4 color;

void main() {
    vec2 half_texel = 0.5 / vec2(textureSize(source, 0));
    vec2 uv = clamp(
        v_uv,
        v_src_rect.xy + half_texel,
        v_src_rect.xy + v_src_rect.zw - half_texel
    );
    color = vec4(texture(source, uv).rgb, 1.0);
}
