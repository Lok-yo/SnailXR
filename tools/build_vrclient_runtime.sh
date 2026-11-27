#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RUNTIME_DIR="${SNAILXR_OPENVR_DIR:-$REPO_ROOT/target/snailxr-openvr}"
VRPATH_FILE="$HOME/.config/openvr/openvrpaths.vrpath"
VRPATH_BACKUP="$HOME/.config/openvr/openvrpaths.vrpath.snailxr-bak"

ACTION="build"
for arg in "$@"; do
    case "$arg" in
        --activate) ACTION="activate" ;;
        --restore) ACTION="restore" ;;
        --help|-h)
            cat <<'EOF'
Usage: tools/build_vrclient_runtime.sh [--activate | --restore]
  (default)    Build release snail-vrclient and bundle target/snailxr-openvr/bin/linux64/vrclient.so
  --activate   Build + back up ~/.config/openvr/openvrpaths.vrpath and point OpenVR at SnailXR
  --restore    Restore previous ~/.config/openvr/openvrpaths.vrpath backup
EOF
            exit 0
            ;;
        *)
            echo "Unknown argument: $arg" >&2
            exit 2
            ;;
    esac
done

if [ "$ACTION" = "restore" ]; then
    if [ ! -f "$VRPATH_BACKUP" ]; then
        echo "No backup found at $VRPATH_BACKUP" >&2
        exit 1
    fi
    cp "$VRPATH_BACKUP" "$VRPATH_FILE"
    echo "Restored OpenVR runtime path from $VRPATH_BACKUP:"
    cat "$VRPATH_FILE"
    exit 0
fi

cd "$REPO_ROOT"
cargo build -p snail-vrclient --release

mkdir -p "$RUNTIME_DIR/bin/linux64"
: > "$RUNTIME_DIR/bin/version.txt"
cp -f "$REPO_ROOT/target/release/libsnail_vrclient.so" "$RUNTIME_DIR/bin/linux64/vrclient.so"
chmod 755 "$RUNTIME_DIR/bin/linux64/vrclient.so"

printf '{"runtime":["%s"],"version":1}\n' "$RUNTIME_DIR" > "$RUNTIME_DIR/openvrpaths.vrpath"

EXPORTS="$(nm -D "$RUNTIME_DIR/bin/linux64/vrclient.so" | grep -E ' (VRClientCoreFactory|HmdSystemFactory)$' || true)"
if ! echo "$EXPORTS" | grep -q 'VRClientCoreFactory' || ! echo "$EXPORTS" | grep -q 'HmdSystemFactory'; then
    echo "ERROR: vrclient.so missing required OpenVR entry points!" >&2
    exit 1
fi

echo "Built OpenVR runtime bundle at: $RUNTIME_DIR"
echo "Verified symbols:"
echo "$EXPORTS"

if [ "$ACTION" = "activate" ]; then
    mkdir -p "$(dirname "$VRPATH_FILE")"
    if [ -f "$VRPATH_FILE" ] && [ ! -f "$VRPATH_BACKUP" ]; then
        if ! grep -q "$RUNTIME_DIR" "$VRPATH_FILE"; then
            cp "$VRPATH_FILE" "$VRPATH_BACKUP"
            echo "Backed up previous OpenVR runtime config to $VRPATH_BACKUP"
        fi
    fi
    cp "$RUNTIME_DIR/openvrpaths.vrpath" "$VRPATH_FILE"
    echo "Activated SnailXR OpenVR runtime in $VRPATH_FILE:"
    cat "$VRPATH_FILE"
else
    echo "To activate globally for Steam/Proton: $0 --activate"
    echo "To restore previous runtime later:   $0 --restore"
fi
