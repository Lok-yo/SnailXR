#!/usr/bin/env bash
# Recompiles the SSW motion-estimation shaders of snail-gpu (plan PR-5) to the
# checked-in SPIR-V, the same way as the other shaders (see CAL-5 results).
# Needs glslc (shaderc) and, optionally, spirv-val (SPIRV-Tools).
#
# After recompiling, check the GPU against the CPU reference:
#   cargo test -p snail-gpu --lib gpu_tests -- --nocapture
set -euo pipefail
cd "$(dirname "$0")/../crates/snail-gpu/assets"
for shader in ssw_motion ssw_halve; do
    glslc -fshader-stage=compute --target-env=vulkan1.1 -O "$shader.comp" -o "$shader.spv"
    if command -v spirv-val >/dev/null; then
        spirv-val --target-env vulkan1.1 "$shader.spv"
    fi
    echo "compiled $shader.spv"
done
