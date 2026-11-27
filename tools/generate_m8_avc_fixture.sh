#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "usage: $0 OUTPUT.h264" >&2
    exit 2
fi

ffmpeg \
    -hide_banner \
    -loglevel error \
    -f lavfi \
    -i 'testsrc2=size=320x180:rate=30:duration=0.266667' \
    -frames:v 8 \
    -an \
    -pix_fmt yuv420p \
    -c:v libx264 \
    -profile:v baseline \
    -level:v 3.0 \
    -preset ultrafast \
    -tune zerolatency \
    -threads 1 \
    -flags:v +bitexact \
    -x264-params 'keyint=1:min-keyint=1:scenecut=0:bframes=0:repeat-headers=1:aud=1:threads=1' \
    -f h264 \
    -y \
    "$1"
