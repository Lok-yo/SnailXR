# snail-transport

M4 transport contracts and PC-to-PC socket baseline. Protocol messages define
meaning; this crate moves caller-owned bytes under explicit delivery,
deadline, and pressure semantics. It depends only on `snail-core` and remains
independent of `snail-protocol`, XR runtimes, codecs, async runtimes, and UI.

## Channel contract

| Channel | Delivery | Ordering | Pressure policy |
| --- | --- | --- | --- |
| Control | reliable | ordered | reject newest |
| Clock sync | best effort | sequenced latest | replace older |
| Heartbeat | best effort | sequenced latest | replace older |
| Tracking | best effort | sequenced latest | replace older |
| Video | best effort | sequenced latest | drop expired |
| Telemetry | best effort | sequenced latest | replace older snapshot |

Capacities belong to the component retaining the work; the static policy does
not hide numerical defaults.

## Baseline implementations

`UdpTransport` is nonblocking, has no internal application queue, rejects
oversized datagrams, checks local deadlines before socket admission, and
requires a receive buffer large enough to avoid silent truncation. Its send
borrow is synchronous: packet bytes are never retained after return.

`TcpControlStream` uses a two-byte little-endian outer length prefix. It retains
at most one partial TX frame and one partial RX frame in fixed arrays. A second
send is rejected until the first finishes, making backpressure observable.
Malformed outer lengths are connection-fatal and the caller must discard that
stream. Callers that cannot tolerate operating-system connection waits can use
the explicit finite `connect_timeout` entry point; established streams remain
nonblocking.

`BoundedQueue` rejects growth and returns ownership of a refused item.
`LatestValue` stores exactly one complete value and counts replacements. These
containers do not create worker threads or decide channel ownership.

Metrics use fixed per-channel counters and immutable snapshots. The producer
owns operational counters; no exporter is invoked from socket paths.

This baseline deliberately uses standard-library TCP/UDP. It does not provide
encryption, discovery, congestion control, Internet streaming, QUIC, FEC,
video retransmission, or frame assembly.

From the workspace root, check this package with:

```sh
cargo check -p snail-transport
cargo test -p snail-transport
```
