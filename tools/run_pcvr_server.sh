#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IPC_DIR="${SNAILXR_IPC_DIR:-$HOME/.local/share/snailxr/run}"
RENDER_NODE="${SNAILXR_RENDER_NODE:-/dev/dri/renderD128}"
CONTROL_PORT="${SNAILXR_CONTROL_PORT:-39451}"
REALTIME_PORT="${SNAILXR_REALTIME_PORT:-39452}"
EYE_W="${SNAILXR_EYE_WIDTH:-1600}"
EYE_H="${SNAILXR_EYE_HEIGHT:-1792}"
HZ="${SNAILXR_REFRESH_HZ:-90}"
BITRATE_MBPS="${SNAILXR_BITRATE_MBPS:-70}"
CODEC="${SNAILXR_CODEC:-auto}"
ABR="${SNAILXR_ABR:-1}"
MIN_SEND_LEAD_MS="${SNAILXR_MIN_SEND_LEAD_MS:-4}"
AUTO_DRS="${SNAILXR_AUTO_DRS:-0}"
MIN_SCALE_PCT="${SNAILXR_MIN_SCALE_PCT:-70}"
MAX_SCALE_PCT="${SNAILXR_MAX_SCALE_PCT:-100}"
RESAMPLE="${SNAILXR_RESAMPLE:-lanczos}"
DURATION="${SNAILXR_DURATION_SECS:-3600}"

mkdir -p "$HOME/.local/share/snailxr"
chmod 700 "$HOME/.local/share/snailxr"
mkdir -p "$IPC_DIR"
chmod 700 "$IPC_DIR"

POSE_SOCK="$IPC_DIR/pose.sock"
FRAME_SOCK="$IPC_DIR/frame.sock"
rm -f "$POSE_SOCK" "$FRAME_SOCK"

LAN_IP="$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="src"){print $(i+1); exit}}' || true)"
[ -z "$LAN_IP" ] && LAN_IP="<PC_LAN_IP>"

cat <<EOF
=== SnailXR Zero-Copy Live PCVR Host ===
IPC sockets (private 0700):
  SNAILXR_POSE_V2_SOCKET=$POSE_SOCK
  SNAILXR_FRAME_SOCKET=$FRAME_SOCK

Quest settings (files/snailxr_settings.conf; tools/build_quest_apk.sh --install writes it):
  version=1
  control=${LAN_IP}:${CONTROL_PORT}
  realtime=${LAN_IP}:${REALTIME_PORT}
  video=pcvr-avc-sbs
  optics=headset

Steam / Proton Launch Options (auto-discovers sockets if omitted when vrclient activated):
  SNAILXR_LOG=1 SNAILXR_POSE_V2_SOCKET="$POSE_SOCK" SNAILXR_FRAME_SOCKET="$FRAME_SOCK" %command%

Interactive server commands while streaming ('help' lists them all):
  r <w> <h> [hz] [bitrate_bps]  -> live VA-API + Quest StreamStart resize
  bitrate <1..100>              -> live target bitrate in Mbps
  abr on | abr off              -> adaptive bitrate (ABR)
  scale <pct> | drs on|off      -> manual render scale / Auto-DRS
  drs <min%> <max%>             -> Auto-DRS bounds
  resample lanczos|bilinear-cas|bilinear|sgsr
  settings | save | status      -> list settings / write server.conf / telemetry
========================================
EOF

DRS_FLAG="--no-auto-drs"
if [ "$AUTO_DRS" = "1" ] || [ "$AUTO_DRS" = "true" ]; then
  DRS_FLAG="--auto-drs"
fi

ABR_FLAG="--abr"
if [ "$ABR" = "0" ] || [ "$ABR" = "false" ]; then
  ABR_FLAG="--no-abr"
fi

cd "$REPO_ROOT"
exec cargo run --release -p snail-server -- pcvr-zero-copy \
    "0.0.0.0:${CONTROL_PORT}" \
    "0.0.0.0:${REALTIME_PORT}" \
    "$POSE_SOCK" \
    "$FRAME_SOCK" \
    "$RENDER_NODE" \
    "$EYE_W" \
    "$EYE_H" \
    "$HZ" \
    "$DURATION" \
    --codec "$CODEC" \
    "$ABR_FLAG" \
    "$DRS_FLAG" \
    --resample "$RESAMPLE" \
    --min-scale "$MIN_SCALE_PCT" \
    --max-scale "$MAX_SCALE_PCT" \
    --bitrate-mbps "$BITRATE_MBPS" \
    --min-send-lead-ms "$MIN_SEND_LEAD_MS" \
    "$@"
