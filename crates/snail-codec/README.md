# snail-codec

`snail-codec` defines the runtime-neutral, nonblocking decoder contract used by
SnailXR. It separates input-slot admission, encoded access-unit submission,
explicit nonblocking drain admission, asynchronous output completion, output
release, flush, and stop. Every backend must expose its retained input/output
counts and fixed capacities.

The crate depends only on `snail-core`. It does not contain MediaCodec, Android,
OpenXR, SteamVR, networking, packet parsing, or a codec implementation. Native
buffer indices, surfaces, image handles, and synchronization primitives remain
owned by platform adapters.

Its narrow, allocation-free Annex B helper frames explicitly AUD-delimited AVC
probe assets into borrowed access units. It does not parse slice dependencies
or authorize the transport layer to inspect codec syntax.

M8 starts with AVC because it gives the smallest interoperable hardware probe.
HEVC is represented for the next measured profile; AV1 remains deferred.
