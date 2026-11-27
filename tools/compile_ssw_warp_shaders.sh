#!/usr/bin/env bash
# Recompiles the headset SSW mesh-warp shaders (plan PR-8) to the checked-in
# SPIR-V. Needs glslc (shaderc) and, optionally, spirv-val (SPIRV-Tools).
#
# After recompiling, check the GPU against the CPU reference of snail-ssw:
#   cargo test -p snail-openxr-client --lib ssw_warp -- --nocapture
set -euo pipefail
cd "$(dirname "$0")/../crates/snail-openxr-client/shaders"
for stage in vert frag; do
    glslc -fshader-stage="$stage" --target-env=vulkan1.1 -O "ssw_warp.$stage" -o "ssw_warp.$stage.spv"
    if command -v spirv-val >/dev/null; then
        spirv-val --target-env vulkan1.1 "ssw_warp.$stage.spv"
    fi
    echo "compiled ssw_warp.$stage.spv"
done
