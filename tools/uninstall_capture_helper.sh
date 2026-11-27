#!/usr/bin/env bash
# Removes the SnailXR desktop capture helper installed by
# tools/install_capture_helper.sh (and with it its cap_sys_admin).
set -euo pipefail

PREFIX="${SNAILXR_CAPTURE_PREFIX:-/usr/local/libexec/snailxr}"
BINARY="$PREFIX/snail-capture"

if [ ! -e "$BINARY" ]; then
    echo "uninstall_capture_helper: $BINARY is not installed"
    exit 0
fi
sudo rm -f "$BINARY"
sudo rmdir --ignore-fail-on-non-empty "$PREFIX"
echo "Removed $BINARY"
