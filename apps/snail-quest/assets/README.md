# M8 AVC fixture

`m8_avc_baseline.h264` is a synthetic test pattern generated from FFmpeg's
`testsrc2` source; it does not contain third-party footage. The checked-in
asset was generated with FFmpeg n9.0.1 and libx264 using:

```sh
tools/generate_m8_avc_fixture.sh \
  apps/snail-quest/assets/m8_avc_baseline.h264
```

Expected properties are AVC Constrained Baseline level 3.0, 320x180, 30 Hz,
YUV 4:2:0, no B-frames, and eight AUD-delimited all-IDR access units. Its
canonical SHA-256 is
`e647e8e4852825de3978231016e87b24fb41cb811e19d2b6c252d44be771e4de`.
The committed binary, rather than output from an arbitrary encoder version, is
the canonical test input.

## CAL-5 controlled stereo startup fixture

`cal5_avc_sbs_bt709.h264` is the active synthetic FFmpeg `testsrc2` fixture with
red/blue eye markers, not footage or live PCVR output. Generate a new candidate
explicitly with:

```sh
bash tools/generate_cal5_avc_fixture.sh /tmp/cal5-candidate.h264
```

The script refuses to overwrite its output. The canonical checked-in SHA-256 is
`0f04c7fb2fda2829a475ce049c2a5642a3239128219577d079e5332fbe224842`.
It contains eight AUD-delimited all-IDR AVC Constrained Baseline level 3.0
units, 640×360 at 30 Hz, YUV 4:2:0, no B frames. FFprobe reports limited range
and BT709 matrix, transfer and primaries. The header-only `h264_metadata`
filter explicitly sets all four VUI fields; ordinary FFmpeg color options
alone left the original x264 fixture's transfer/primaries unspecified.
Its libx264 generation is only an offline test-asset step; the live PC source
still requires hardware encoding with no software fallback.

The original `cal5_avc_sbs.h264` remains only to reproduce the failed Build
37–39 startup, SHA-256
`0cfb4c53235cae68fa18e9cdf523722effae78c624d41652679c0f40f52a311e`.
It declares the matrix but not transfer/primaries. On this Quest its startup
decoder produced a BT601 Vulkan conversion (`model=3`), while the live PC
decoder correctly produced BT709 (`model=2`). Build 39 diagnosed this exact
key difference. Build 40 selects the fully declared fixture; no Vulkan
conversion-key comparison or driver query is bypassed.

Only explicit `video=pcvr-avc-sbs` selects this startup fixture and a 640×360
native reader. A visible local startup texture does **not** prove reception,
decoding or stereo presentation of PC frames.
