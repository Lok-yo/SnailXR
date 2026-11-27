# ADR-0001 — M4 realtime transport and recovery boundary

- **Status:** Accepted for the M4 baseline
- **Date:** 2026-09-05
- **Scope:** Pre-PCVR laboratory transport; not a production Internet profile

## Context

SnailXR currently uses reliable TCP control and best-effort UDP realtime
traffic. M4 measurements now include deterministic sender omission, repeated
PC→Termux Wi-Fi runs, receiver feedback, adaptive pacing, a second competing
UDP downlink, bounded assembly, and Linux sender-side socket diagnostics.

Without competing traffic, adaptive pacing reduced deterministic omission and
showed a lower aggregate Wi-Fi shortfall in a small alternating series. With
competing traffic, two runs per profile produced almost equal video loss:
1,437 fixed versus 1,430 adaptive packets out of 48,002. Missing frames were
160 fixed versus 166 adaptive. The competing flow lost 2,558 packets fixed
versus 4,300 adaptive. Current pacing reactions are explainable but do not
improve the whole link consistently.

Loss was bursty: observed forward gaps reached tens of packets. PC sends had
zero `WouldBlock` and Linux reported zero kernel-drop deltas, while Android
socket diagnostics were unavailable. These observations do not identify the
exact radio/Android drop point. They also do not establish the dependency or
recovery behavior of a real encoded video stream.

One run lost the UDP terminal marker and exposed a control-boundary error. The
reliable `StreamStop` path now terminates reception and releases bounded
partial assembly state, so best-effort data no longer owns reliable lifecycle.

## Decision

For the first SnailXR LAN/Quest milestones:

1. Keep TCP as the reliable session/control channel and UDP as the
   deadline-sensitive realtime/video channel.
2. Do not adopt QUIC during M4. QUIC may be reconsidered for authenticated
   setup, connection migration, Internet operation, or a measured datagram
   implementation, but it is not required to prove the current LAN boundary.
3. Do not add FEC during M4. A parity scheme is not selected before real codec
   dependency, keyframe cost, burst distribution, and decode-deadline evidence
   exist. The observed multi-packet gaps make a guessed single-parity design
   particularly weak evidence.
4. Keep the current adaptive pacing controller inside `network-lab`. It is not
   promoted into `snail-runtime` or `snail-transport`.
5. Retain cumulative receiver feedback, bounded incomplete-frame eviction,
   coalesced keyframe requests, deadline admission, and reliable stream-stop
   recovery as the M4 baseline.
6. Preserve caller-owned datagrams and explicit assembly bounds. No recovery
   mechanism may introduce an unbounded retransmission queue or obscure buffer
   ownership in anticipation of later zero-copy decoder leases.

This accepts **bounded application recovery without QUIC or FEC** for the next
milestone. It does not reject either technology permanently.

## Consequences

- M5/M6 can test OpenXR bootstrap and tracking without first selecting a media
  recovery stack.
- M7 synthetic video can reuse the proven message, timing, feedback, and
  bounded-memory boundaries.
- Packet loss remains visible and can reduce completed frames; M4 does not
  claim production PCVR quality.
- Security, authentication, NAT traversal, and Internet transport remain
  unresolved and must not be inferred from the unauthenticated LAN lab.
- Android kernel/socket drop attribution remains unavailable without a
  justified platform adapter.

## Revisit triggers

Reopen this decision before production encoded streaming, or earlier if any
of the following becomes true:

- M7/M8 measurements show keyframe recovery cannot meet the display deadline;
- real codec reference loss produces sustained corruption beyond bounded
  incomplete-frame eviction;
- measured burst statistics support a specific bounded FEC group and overhead;
- encrypted connection setup, migration, NAT traversal, or Internet operation
  becomes an accepted milestone requirement;
- a QUIC datagram implementation demonstrates lower or equal latency and
  bounded memory/copy behavior under the same fixed/adaptive/competing matrix.

Any revisit must compare completed-frame latency and recovery cost, not only
packet delivery percentage. It must state queue bounds, stale-data cancellation,
copy ownership, dependency cost, and behavior when recovery misses its
deadline.

## Evidence

- [`labs/network-lab/RESULTS.md`](../../labs/network-lab/RESULTS.md)
- [`labs/network-lab/README.md`](../../labs/network-lab/README.md)
- [`ROADMAP.md`](../../ROADMAP.md)
