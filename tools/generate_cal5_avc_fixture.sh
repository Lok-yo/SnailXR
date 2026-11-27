#!/usr/bin/env bash
set -euo pipefail
if [ "$#" -ne 1 ]; then
    echo 'usage: bash tools/generate_cal5_avc_fixture.sh NEW_OUTPUT.h264' >&2
    exit 2
fi
# Synthetic startup asset only; never a live encoder fallback. Refuse overwrite.
ffmpeg -hide_banner -loglevel error -nostdin -n \
    -f lavfi -i 'testsrc2=size=640x360:rate=30,drawbox=x=0:y=0:w=320:h=360:color=red@0.3:t=fill,drawbox=x=320:y=0:w=320:h=360:color=blue@0.3:t=fill,scale=in_color_matrix=bt601:out_color_matrix=bt709' \
    -frames:v 8 -an -c:v libx264 -preset ultrafast -tune zerolatency \
    -profile:v baseline -level:v 3.0 -pix_fmt yuv420p -qp 24 -g 1 -bf 0 \
    -x264-params 'aud=1:repeat-headers=1' -color_range tv \
    -colorspace bt709 -color_primaries bt709 -color_trc bt709 \
    -bsf:v 'h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1' \
    -f h264 "$1"
