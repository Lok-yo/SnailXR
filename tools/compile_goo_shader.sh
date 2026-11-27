#!/usr/bin/env bash
# Recompiles the «Gota» layer shader of snail-ui (plan BUBBLE_MENU_ROCIO_PLAN.md,
# BUB-5) to the checked-in SPIR-V. Needs glslc (shaderc) and, optionally,
# spirv-val (SPIRV-Tools).
#
# After recompiling, compare the GPU with the CPU reference (needs Vulkan):
#   cargo test -p snail-openxr-client --lib goo_gpu -- --nocapture
set -euo pipefail
cd "$(dirname "$0")/../crates/snail-ui/shaders"
glslc -fshader-stage=compute --target-env=vulkan1.1 -O goo.comp -o goo.comp.spv
if command -v spirv-val >/dev/null; then
    spirv-val --target-env vulkan1.1 goo.comp.spv
fi
echo "compiled goo.comp.spv"
