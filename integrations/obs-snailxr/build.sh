#!/usr/bin/env bash
# Builds the SnailXR OBS source (needs the libobs headers, OBS >= 28) and the
# snailxr-mirror-probe tool (libc only) into integrations/obs-snailxr/build/.
#
# -std=gnu11 keeps glibc's C23 symbol aliases (GLIBC_2.38) out, so the same
# .so also loads inside the OBS Flatpak runtime.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
out="$here/build"
mkdir -p "$out"
cc="${CC:-cc}"
common=(-std=gnu11 -O2 -Wall -Wextra -Werror -fPIC)

"$cc" "${common[@]}" "$here/src/snailxr_mirror_probe.c" "$here/src/snailxr_mirror.c" \
    -o "$out/snailxr-mirror-probe"
echo "built $out/snailxr-mirror-probe"

obs_cflags=()
obs_libs=()
if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists libobs; then
    obs_include=$(pkg-config --variable=includedir libobs 2>/dev/null || true)
    # Some distributions' libobs.pc omit the obs/ include directory.
    raw_cflags=()
    read -ra raw_cflags <<<"$(pkg-config --cflags libobs)"
    for tok in "${raw_cflags[@]}"; do
        case "$tok" in
            -std=*|-Werror) continue ;;
            *) obs_cflags+=("$tok") ;;
        esac
    done
    obs_cflags+=("-I${obs_include:-/usr/include}/obs")
    read -ra obs_libs <<<"$(pkg-config --libs libobs)"
elif [ -f /usr/include/obs/obs-module.h ]; then
    obs_cflags=(-I/usr/include/obs -DHAVE_OBSCONFIG_H)
    obs_libs=(-lobs)
else
    rm -f "$out/snailxr-source.so"
    echo "libobs headers not found (install obs-studio or its -devel package); skipping the plugin" >&2
    exit 0
fi
# libobs' headers include <simde/x86/sse2.h>; use the shim if simde is missing.
if ! echo '#include <simde/x86/sse2.h>' | "$cc" -E -x c - >/dev/null 2>&1; then
    obs_cflags+=("-I$here/compat")
fi
"$cc" "${common[@]}" -fvisibility=hidden -shared "${obs_cflags[@]}" \
    "$here/src/snailxr_source.c" "$here/src/snailxr_mirror.c" \
    "${obs_libs[@]}" -lpthread -o "$out/snailxr-source.so"
echo "built $out/snailxr-source.so"
