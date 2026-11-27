# snail-protocol

Transport-independent SnailXR wire contracts. This crate implements protocol
milestone M2, the measured v0.3 feedback extension, and the M6 v0.4 tracking
provenance extension without owning sockets, delivery, queues, clocks, codecs,
XR runtimes, or platform APIs.

## Implemented scope

The schema through v0.4 contains:

- handshake: `ClientHello`, `ServerHello`;
- health and timing: `Heartbeat`, `ClockSyncRequest`, `ClockSyncResponse`,
  `ClockSyncComplete`;
- realtime state: `TrackingPacket`, with independent position/orientation
  tracking state and nonzero v0.4 reference-space generation;
- lifecycle: `Disconnect`, `StreamStart`, `StreamReady`, `StreamStop`;
- video and recovery: `VideoPacket`, `KeyframeRequest`, `VideoFeedback`.

v0.5 adds `ClientTelemetry` and compact `VideoShardPacket`; v0.6 adds real
version negotiation and interleaved XOR parity. v0.7 adds, each behind its own
capability bit, the settings messages (`SettingsQuery`, `SettingsSnapshot`,
`SettingsUpdate`, `SettingsResult`), desktop sources (`SourceList`,
`SourceSelect`), the pointer (`PointerMotion`, `PointerButton`,
`PointerScroll`), pairing (`PairingChallenge`, `PairingResponse`) and the
`StreamContent` suffix of `StreamStart`. Lists inside those messages are
`WireList` values: a borrowed slice when encoding, the validated bytes when
decoding, so decoding still allocates nothing. `message_permitted` tells an
application whether a message may be sent in its session.

v0.8 adds synchronous spacewarp behind `SSW_V1`: `MotionFieldChunk` (one
borrowed chunk of a frame's compressed motion field, with its header and
sizes validated) and `SswTelemetry`, plus setting IDs 15–17. Decompressing
and using the field is left to `snail-ssw`; reassembling chunks is left to
the headset, like video.

v0.9 adds bidirectional PCM audio behind `AUDIO_V1` (PC → Quest speaker
downlink) and `MIC_V1` (Quest → PC microphone uplink): `AudioPacket` (one
borrowed `48 kHz` `PCM16` audio frame fitting in a single LAN UDP datagram)
plus setting IDs 18–21 (`AUDIO_ENABLED`, `AUDIO_VOLUME_PERCENT`,
`MIC_ENABLED`, `MIC_GAIN_PERCENT`).

LAN discovery (`encode_discovery` / `decode_discovery`) is a separate,
envelope-less datagram format: the PC's `ServerBeacon` and the headset's
`DiscoveryProbe` on UDP 39450. Each announces its protocol window, so a
headset can tell before connecting which PCs it can talk to.

`snail-core` is the only dependency. Codec IDs describe negotiation values;
they do not implement or select a codec backend. ID 64 is reserved for opaque
deterministic `network-lab` bytes; it is not a production codec or decodable
bitstream. A v0.4 tracking-only endpoint may advertise an empty codec set only
when it advertises at least one optional functional capability; this prevents
M6 from falsely claiming a codec before M8.

## Wire contract

[`WIRE_FORMAT.md`](WIRE_FORMAT.md) is the authoritative byte layout. Every
message uses a 32-byte envelope, literal `SNXR` magic, little-endian integers,
stable message tags, a full 128-bit session ID, and a bounded payload.

`encode_message` writes into a caller-provided slice. `decode_message` borrows
strings and video payloads from its input. Neither realtime path allocates.
`decode_message_prefix` additionally supports length-delimited messages on a
reliable byte stream.

Version behavior is explicit:

- major versions other than `0` are rejected;
- v0.0 is rejected because the base messages were introduced in v0.1;
- v0.1 remains readable and writable for its original messages;
- a newer v0.x message can append optional fields and an older reader skips that suffix;
- a newer message sets the mandatory-extension header flag when those appended
  fields are required, causing an older reader to reject it.

The encoder emits supported v0.1 through v0.4 envelopes and prevents a newer
message body from being emitted under an older minor. A v0.4 tracking body
appends a required nonzero reference-space generation and sets the mandatory
extension flag. Decoded v0.1-v0.3 tracking represents the absent field as
`None`. Optional future fields may only be appended; changing existing field
meaning or order requires a new major version.

## Sequence, time, and recovery semantics

Sequences use wrapping `u32` serial-number arithmetic and are scoped to their
logical stream. Reliable control detects duplicate/idempotent operations;
heartbeat, clock probes, tracking, and video each have independent sequences.
Tracking is latest-state-wins. Capability bits independently negotiate head
pose, primary-controller pose, and controller input snapshots. Button/analog
fields are ignored unless the input-snapshot bit is negotiated; this stream
does not promise discrete input-edge delivery. Video loss is detected but does
not cause automatic retransmission.

`VideoFeedback`, introduced in v0.3, is a fixed 69-byte, cumulative,
replaceable snapshot for one stream generation. It reports packet positions,
received datagrams, current shortfall, duplicate/reorder observations, complete
and dropped frames, and the maximum forward sequence gap. A newer feedback
sequence supersedes an older snapshot; a lost snapshot is repaired by later
cumulative state. It exposes observations only: bitrate adaptation,
retransmission, FEC, and keyframe policy remain outside this crate.

All wire timestamps carry a `ClockDomain`. Clock synchronization uses headset
T1, PC T2/T3, and a headset-local T4 recorded by the receiver.
`ClockSyncComplete` publishes the four immutable times so both endpoints can
run the same estimator. Tracking keeps acquisition time, pose evaluation time,
and display target separate. Every video fragment repeats frame identity,
configuration revision, source/target times, render pose provenance, and
reference-space generation.

Recovery policy remains above this crate: malformed input is rejected, lost
tracking is replaced by newer state, incomplete/late video is dropped by a
future bounded assembler, keyframe requests are coalesced by a future session
coordinator, and stream IDs are never reused within a session.

## Limits

| Category | Maximum payload |
| --- | ---: |
| Control, heartbeat, clock sync | 512 bytes |
| `SettingsSnapshot` (64 settings) | 1,289 bytes |
| `SourceList` (32 sources) | 2,629 bytes |
| `MotionFieldChunk` (36-byte header + 1,352 bytes) | 1,388 bytes |
| Tracking | 256 bytes |
| Encoded video data per packet | 1,200 bytes |
| Complete video payload including metadata | 1,319 bytes |
| Complete encoded frame declared by a packet | 16 MiB |
| Fragments declared for one frame | 16,384 |
| Client diagnostic name | 64 UTF-8 bytes |
| Source name | 64 UTF-8 bytes |

These are parser limits, not queue capacities or transport MTUs. The video
payload limit is an experimental starting point and must be benchmarked before
network integration.

From the workspace root:

```sh
cargo check -p snail-protocol
cargo test -p snail-protocol
```
