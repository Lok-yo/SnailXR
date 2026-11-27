# network-lab

M4 PC-to-PC/phone baseline for the real SnailXR protocol over TCP control and
UDP realtime traffic. It exercises handshake, disconnect, heartbeat, 32
complete T1–T4 exchanges, latest-state tracking, stream readiness, synthetic
video fragmentation/assembly, deterministic loss, duplicates, reordering,
keyframe recovery, bounded framing, and per-channel counters. It implements no
PCVR, production codec, Android API, or XR integration.

With no arguments it runs an automated localhost server and client:

```sh
cargo run -p network-lab
```

For two machines, start the server first and use the same numeric TCP and UDP
port through the firewall:

```sh
# Server machine
cargo run -p network-lab -- server 0.0.0.0:39451

# Client machine
cargo run -p network-lab -- client SERVER_IP:39451
```

M4-E adds a bounded sustained-payload mode. With no numeric parameters it
sends 300 measured frames of 16 KiB with a 100 microsecond sleep after each
datagram:

```sh
# Automated localhost run
cargo run -p network-lab -- soak

# Separate endpoints
cargo run -p network-lab -- soak-server 0.0.0.0:39451
cargo run -p network-lab -- soak-client SERVER_IP:39451

# Explicit identical parameters on both endpoints
cargo run -p network-lab -- soak-server 0.0.0.0:39451 3000 16384 300
cargo run -p network-lab -- soak-client SERVER_IP:39451 3000 16384 300
```

The explicit values are `FRAMES FRAME_BYTES PACING_US`. They are bounded to
1–10,000 frames, 1–61,440 bytes per frame, and 1–10,000 microseconds. The
frame-size ceiling ensures that two complete assembler slots, including their
fragment bitmaps, still fit the fixed 128 KiB aggregate budget. The sleep is a
laboratory pacing input, not a precise rate controller.

The video experiment uses codec ID 64 for deterministic opaque bytes, never a
decodable media stream. Each complete UDP application datagram is limited to
1,200 bytes, including the 32-byte SnailXR envelope and 119 bytes of video
metadata. This leaves 1,049 borrowed frame bytes per normal fragment. The
sender paces packets by 100 microseconds. The receiver coalesces into at most
two incomplete frames and at most 128 KiB including fragment bitmaps. This
copy is deliberate until a decoder-buffer lease contract exists.

The scripted video phase sends four frames. It reorders and duplicates one
fragment, omits one fragment from frame 2, completes frame 3, emits one
`KeyframeRequest`, and completes recovery frame 4. All completed payloads are
verified byte-for-byte and retained assembly storage must return to zero.

The sustained phase sends ordered deterministic frames followed by a one-byte
`END_OF_STREAM` marker. That newer complete marker makes a partially received
final data frame observable and releases it without an unbounded timeout. The
reliable TCP `StreamStop` is also polled during sustained reception: if the
UDP terminal is lost, it ends the phase, releases partial assembly storage,
sends final feedback copies, and reports `video_end=control_stop`. Thus a
best-effort terminal packet never owns the reliable session lifecycle. The
report separates measured frames from the marker and includes expected,
received, and missing video datagrams. Missing frames are reported rather than
turning a LAN measurement into a process failure; corruption, invalid terminal
state, timeout, or a leaked assembler allocation still fail the run.

M4-F adds protocol v0.3 `VideoFeedback` to the sustained phase. The client
sends a cumulative snapshot every 256 received video datagrams and three final
latest-state copies after the terminal marker. The server polls feedback
between frames, accepts only newer sequences with non-regressing cumulative
counters, and retains one snapshot. Its final wait is bounded to 500 ms. The
69-byte feedback body reports expected, received and shortfall packets,
duplicates, reordering, completed/dropped frames, and maximum forward sequence
gap. It is observation, not an automatic retransmission or rate decision.

M4-G adds an explicitly experimental `adaptive` profile. It derives packet
deltas from cumulative feedback and evaluates windows containing at least
1,024 expected packets. A window is congested at 1,000 ppm shortfall or above
and stable at 100 ppm or below. Two consecutive congested windows increase
the inter-packet sleep by 25%; four consecutive stable windows reduce it by
10%. Every change starts a three-window cooldown, and pacing is clamped to
50–1,000 microseconds. Intermediate windows reset both evidence streaks. The
first snapshot only establishes a baseline, so a single observation can never
change pacing.

The adaptive policy remains inside `network-lab`; it is not a production
`snail-runtime` or transport responsibility. It changes only the synthetic
sender's pacing input—never bitrate, resolution, frame rate, FEC, retransmit,
codec, or XR state. The fixed `soak` profile remains unchanged as the control
case. Run both endpoints with identical initial parameters:

```sh
# Automated localhost run
cargo run -p network-lab -- adaptive

# Separate endpoints
cargo run -p network-lab -- adaptive-server 0.0.0.0:39451 1200 16384 100
cargo run -p network-lab -- adaptive-client SERVER_IP:39451 1200 16384 100
```

The adaptive report exposes evaluated/congested/stable/neutral windows,
pacing increases/decreases, initial/final pacing, remaining cooldown, and the
last window loss. This makes policy decisions auditable without an unbounded
event queue. The maximum-pacing bound is also used to size the lab's receive
timeout and synthetic deadline horizon.

The server report separately exposes the latest reported post-admission
shortfall: successfully socket-admitted video datagrams minus uniquely
received datagrams in the newest feedback snapshot. Together with intentional
omissions and total feedback shortfall, this keeps sender fault injection
separate from loss after socket admission. A missing or stale final feedback
snapshot remains visible through the optional/latest-state semantics.

M4-H adds a controlled, rate-sensitive impairment to test causality without
depending on the radio. While the sender pacing is below 150 microseconds it
omits exactly every 128th sequence before socket admission. At 150
microseconds or above the impairment is inactive. The sequence still advances,
the omission is counted explicitly, and an `END_OF_STREAM` packet is never
omitted. The default 1,500-frame command runs fixed and adaptive profiles
consecutively and fails unless feedback/accounting agree, adaptive omission is
lower, pacing crosses the recovery boundary, and retained assembler memory
returns to zero:

```sh
# Reproducible localhost fixed/adaptive comparison
cargo run -p network-lab -- impairment

# Optional separate endpoint runs
cargo run -p network-lab -- impairment-fixed-server 0.0.0.0:39451
cargo run -p network-lab -- impairment-fixed-client SERVER_IP:39451
cargo run -p network-lab -- impairment-adaptive-server 0.0.0.0:39451
cargo run -p network-lab -- impairment-adaptive-client SERVER_IP:39451
```

Explicit endpoint parameters remain `FRAMES FRAME_BYTES INITIAL_PACING_US`.
This is a deterministic lab fault injector, not simulated link-layer loss and
not a transport feature.

M4-I.1 makes adaptive decisions auditable without retaining a trace queue.
Every completed controller window is emitted immediately as one
`adaptive_window` line with stable `key=value` fields: window and feedback
sequence, expected/missing packets, ppm, classification, action, reason,
before/after pacing, cooldown, and evidence streaks. The aggregate controller
report retains only counters and the latest event.

At the end of a run, each endpoint also emits a compact `server_summary` or
`client_summary` line before the full Rust `Debug` report. Summaries contain
the delivery decomposition, frame/assembler bounds, RTT percentiles, pacing
changes, and phase duration. They require no serializer dependency and are
intended for repeatable shell capture; field names are part of the lab output,
not the network protocol.

M4-I.2 adds an independent UDP downlink that can compete with the synthetic
video without being mistaken for SnailXR traffic. The source owns a separate
ephemeral socket; the client binds the configured second port. The source
reuses one fixed 1,200-byte maximum buffer; the receiver has one additional
sentinel byte so oversized datagrams cannot look like valid truncated input.
The receiver also uses a fixed 1,024 sequence-slot duplicate window. There is
no application queue. A nonblocking source `WouldBlock` drops that load
attempt and records it instead of retrying into a backlog.

The flow has an explicit three-copy `START`, paced `DATA`, and three-copy
`END` lifecycle. `START` fingerprints the size, pacing, and duration so
mismatched endpoint parameters cannot silently produce a measurement. `END`
reports the number of source-admitted data packets; the sink drains for a
bounded 50 milliseconds and reports source-to-sink shortfall separately from
video loss. Invalid and foreign datagrams, duplicates, reordering, maximum
forward gap, bytes, terminal copies, elapsed time, and source `WouldBlock` are
all observable.

The default offers 1,200-byte datagrams every 100 microseconds for six seconds
(96 Mbit/s of UDP payload before scheduler overhead) to client UDP port 39452.
The synthetic video profile remains 1,500 × 16 KiB starting at 100
microseconds. The automated command runs fixed and adaptive video profiles
sequentially:

```sh
# Automated localhost fixed/adaptive comparison
cargo run -p network-lab -- competition

# Separate LAN/Wi-Fi endpoints; open UDP 39452 on the client if required
cargo run -p network-lab -- competition-fixed-server 0.0.0.0:39451
cargo run -p network-lab -- competition-fixed-client SERVER_IP:39451
cargo run -p network-lab -- competition-adaptive-server 0.0.0.0:39451
cargo run -p network-lab -- competition-adaptive-client SERVER_IP:39451
```

The complete optional parameter list is identical on both endpoints:

```text
FRAMES FRAME_BYTES INITIAL_PACING_US TRAFFIC_PORT TRAFFIC_BYTES
TRAFFIC_PACING_US TRAFFIC_DURATION_MS
```

Bounds are 1–10,000 video frames, 1–61,440 frame bytes, 1–10,000 microseconds
of video pacing, 64–1,200 competing datagram bytes, 1–1,000,000 microseconds
of competing pacing, and 1–900,000 milliseconds of competing duration. The
second flow is a lab adapter and deliberately does not add a message to
`snail-protocol`, a channel to `snail-transport`, or a production congestion
policy.

The 15-minute upper bound was added for the finite M6 hardware qualification
gate. It permits one uninterrupted 10-minute competing-flow observation plus
explicit startup/teardown margin; it does not change the six-second M4 default
or promote the traffic generator into production code.

M4-I.3 adds best-effort socket queue diagnostics without changing socket
ownership. On Linux, a lab-only adapter matches the bound UDP port in
`/proc/net/udp` or `/proc/net/udp6` and samples transmit queue bytes, receive
queue bytes, and the kernel drop counter. It samples at phase boundaries and
each 4,096 data packets, retains only peaks and counters, and caps every proc
file read at 256 KiB. Ambiguous ports or unavailable proc data increment an
observable sample-failure counter instead of changing the experiment.

The primary SnailXR UDP socket and the competing source/sink sockets have
separate reports. On Android and other non-Linux Rust targets the backend is
explicitly `unsupported`; delivery and application shortfall metrics remain
available. The standard library does not expose `SO_SNDBUF`/`SO_RCVBUF`, and
the workspace forbids unsafe code, so configured kernel buffer capacity is
not guessed and no FFI dependency has been introduced.

The report includes min/p50/p95/p99/max clock-probe RTT, maximum adjacent
jitter, sync estimator state, tracking convergence, video and assembly
metrics, duplicates/reordering, and transport counters. The short polling
pause is part of the observed lab RTT; these numbers are baselines, not
production latency claims. Recorded runs are in [RESULTS.md](RESULTS.md).

The scripted baseline has passed both localhost and a PC-server to
Android/Termux-client run over 5 GHz Wi-Fi. The sustained mode also passed
localhost, but real Wi-Fi runs exposed datagram deficits that are invisible to
the sender's successful socket-admission counter. See `RESULTS.md`; short
loss-free runs are not treated as a production throughput guarantee.

Current scope makes localhost/LAN/Wi-Fi runs reproducible while retaining
strict memory bounds. The M4-G/M4-H pacing experiments are not general
adaptive bandwidth control. Repeated competing-traffic Wi-Fi measurements,
configured socket-buffer capacity, forward-error correction experiments, and
production packet/assembler ownership remain subsequent work. The lab
intentionally uses a deterministic session ID and unauthenticated LAN traffic;
neither behavior is suitable for a production or Internet profile.

From the workspace root, check this package with:

```sh
cargo check -p network-lab
cargo test -p network-lab
```
