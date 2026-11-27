#!/usr/bin/env bash
# Installs the SnailXR desktop capture helper with cap_sys_admin (ADR-0010).
#
# Builds snail-capture as you, then (sudo, once) copies it root-owned to
# $PREFIX and grants it cap_sys_admin, which DRM_IOCTL_MODE_GETFB2 needs to
# hand out scanout buffers. snail-server itself never gets the capability.
# Undo with tools/uninstall_capture_helper.sh.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${SNAILXR_CAPTURE_PREFIX:-/usr/local/libexec/snailxr}"
BINARY="$PREFIX/snail-capture"

for tool in cargo sudo install setcap getcap; do
    if ! command -v "$tool" >/dev/null; then
        echo "install_capture_helper: '$tool' not found (setcap/getcap come with libcap)" >&2
        exit 1
    fi
done

echo "Building snail-capture (release)…"
cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml" -p snail-capture
BUILT="$REPO_ROOT/target/release/snail-capture"

echo "Installing $BINARY with cap_sys_admin (sudo)…"
sudo install -d -o root -g root -m 0755 "$PREFIX"
sudo install -o root -g root -m 0755 "$BUILT" "$BINARY"
sudo setcap cap_sys_admin+ep "$BINARY"
getcap "$BINARY"

echo
"$BINARY" probe | tail -n 1
echo
echo "Run it with: $BINARY serve"
