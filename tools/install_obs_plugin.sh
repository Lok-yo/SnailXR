#!/usr/bin/env bash
# Installs the «SnailXR (VR view)» OBS source for the current user (no root):
#   - native OBS:  ~/.config/obs-studio/plugins/snailxr-source/bin/64bit/
#   - OBS Flatpak: ~/.var/app/com.obsproject.Studio/config/obs-studio/plugins/…
#     plus a Flatpak override so the sandbox can reach the SnailXR socket
#     directory (~/.local/share/snailxr/run).
#
#   tools/install_obs_plugin.sh            build and install
#   tools/install_obs_plugin.sh --uninstall
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
flatpak_app="com.obsproject.Studio"
native_dir="$config_home/obs-studio/plugins"
flatpak_dir="$HOME/.var/app/$flatpak_app/config/obs-studio/plugins"
socket_dir="$HOME/.local/share/snailxr/run"

have_flatpak_obs() {
    command -v flatpak >/dev/null 2>&1 && flatpak info "$flatpak_app" >/dev/null 2>&1
}

case "${1:-}" in
    "") ;;
    --uninstall)
        rm -rf "$native_dir/snailxr-source" "$flatpak_dir/snailxr-source"
        if have_flatpak_obs; then
            flatpak override --user --nofilesystem="$socket_dir" "$flatpak_app" || true
        fi
        echo "SnailXR OBS source removed"
        exit 0
        ;;
    *)
        echo "Usage: $0 [--uninstall]" >&2
        exit 2
        ;;
esac
if [ "$#" -gt 1 ]; then
    echo "Usage: $0 [--uninstall]" >&2
    exit 2
fi

"$repo/integrations/obs-snailxr/build.sh"
so="$repo/integrations/obs-snailxr/build/snailxr-source.so"
if [ ! -f "$so" ]; then
    echo "the plugin was not built: install OBS (its libobs headers) and try again" >&2
    exit 1
fi

install_to() {
    local dir="$1/snailxr-source/bin/64bit"
    mkdir -p "$dir"
    install -m 0755 "$so" "$dir/snailxr-source.so"
    echo "installed $dir/snailxr-source.so"
}

installed=0
if command -v obs >/dev/null 2>&1 || [ -d "$config_home/obs-studio" ]; then
    install_to "$native_dir"
    installed=1
fi
if have_flatpak_obs; then
    install_to "$flatpak_dir"
    mkdir -p "$socket_dir"
    chmod 0700 "$socket_dir"
    # Connecting to a Unix socket needs write access to it: not read-only.
    flatpak override --user --filesystem="$socket_dir" "$flatpak_app"
    echo "OBS Flatpak can now reach $socket_dir"
    installed=1
fi
if [ "$installed" = 0 ]; then
    echo "OBS was not found (neither native nor Flatpak $flatpak_app)" >&2
    exit 1
fi
echo "Restart OBS, then: Sources > + > SnailXR (VR view). Turn on «OBS mirror» in the SnailXR menu."
