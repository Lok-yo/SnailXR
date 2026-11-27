# Protocol compatibility rules

SnailXR keeps Quest APKs and PC servers of different builds interoperable.
These rules apply to every change in `snail-protocol` and to every application
that speaks it. Background: [RFC-0006](../../docs/rfcs/RFC-0006-PROTOCOL-NEGOTIATION-SETTINGS-DESKTOP.md).

## Window

| Constant | Value | Meaning |
| --- | ---: | --- |
| `PROTOCOL_MINOR` | 13 | Newest minor this build speaks |
| `OLDEST_NEGOTIATED_MINOR` | 5 | Oldest minor applications negotiate |
| `MIN_PROTOCOL_MINOR` | 1 | Oldest minor the codec can still decode (tools/fixtures) |

Raising `OLDEST_NEGOTIATED_MINOR` drops support for shipped builds. It needs an
explicit owner decision and a note in the release.

## Rules

1. **Negotiate, never require equality.** Servers select the session version with
   `negotiate_version`; clients accept it with `accepts_negotiated_version` and
   may retry with `next_older_proposal` after an exact-version server closes the
   handshake. Every message of a session is encoded and checked in the
   negotiated version, never in `current_version()`.
2. **Never change how existing bytes are interpreted without a new minor and a
   capability bit.** The v0.5 parity change (contiguous → interleaved under the
   same fields) is the counter-example this rule exists for.
3. **New messages** get a new tag and an `introduced_minor`. They may be sent only
   when `negotiated >= introduced_minor` **and** their capability bit was
   negotiated.
4. **New fields** are appended to the end of a body. If ignoring them would be
   unsafe, the envelope sets flag bit 0 (requires a newer minor) so older
   readers fail closed. The encoder emits them only for sessions whose
   negotiated minor defines them.
5. **Unknown optional data is not an error.** Unknown capability bits are kept.
   Unknown settings keys (v0.7) are answered with `Unsupported`, never with a
   disconnect.
6. **Tags and capability bits are never reused**, even after removal.
7. **A layout freezes when a build first advertises its capability.** Until some
   build advertises a capability bit, no peer can send or accept its messages,
   so the PR that first advertises it may still adjust them. From then on rules
   2–4 apply. In v0.7, no build advertises `DESKTOP_V1`, `POINTER_V1` or
   `PAIRING_V1` yet; `SETTINGS_V1` is advertised from UX-5. In v0.8, no build
   advertises `SSW_V1` yet; the server and headset start with PR-6/PR-7.
8. **Check before sending.** Applications gate every message with
   `message_permitted(negotiated_version, negotiated_features, &message)`. It
   checks the minor and the capability, including desktop `StreamContent`.

## LAN discovery

The discovery datagrams (`SNXD`, UDP 39450, see `WIRE_FORMAT.md`) sit outside
the session protocol and have their own format byte. They change only by
appending fields or flag bits; a reader accepts any format ≥ 1 and ignores
what it does not know. Kinds 1 (probe) and 2 (beacon) are never reused. The
advertised window is informative: the session still negotiates as usual.
`tests/discovery.rs` holds their fixed byte vectors.

## Required tests for a protocol change

- Fixed byte vectors for every new or changed layout, in every minor that
  encodes it (`tests/wire.rs`, `tests/wire_v07.rs` … `tests/wire_v12.rs`).
- Handshake coverage: the newest client with a server that only knows the
  previous minor, and the previous client with the newest server
  (`apps/snail-server/src/server.rs`, `apps/snail-quest/src/network.rs`).
- The behavior of a feature when the peer did not negotiate it.

## Capability bits

| Bit | Name | Since |
| ---: | --- | --- |
| `1<<0` | `HEAD_POSE` | v0.4 |
| `1<<1` | `PRIMARY_CONTROLLER_POSE` | v0.4 |
| `1<<2` | `CONTROLLER_INPUT_SNAPSHOT` | v0.4 |
| `1<<3` | `COMPACT_VIDEO_FEC` | v0.5 |
| `1<<4` | `INTERLEAVED_VIDEO_FEC` | v0.6 |
| `1<<5` | `SETTINGS_V1` | v0.7 |
| `1<<6` | `DESKTOP_V1` | v0.7 |
| `1<<7` | `POINTER_V1` | v0.7 |
| `1<<8` | `PAIRING_V1` | v0.7 |
| `1<<9` | `SSW_V1` | v0.8 |
| `1<<10` | `AUDIO_V1` | v0.9 |
| `1<<11` | `MIC_V1` | v0.9 |
| `1<<12` | `DESKTOP_OVERLAY_V1` | v0.9 |
| `1<<13` | `DESKTOP_LAYER_V1` | v0.10 |
| `1<<14` | `KEYBOARD_V1` | v0.11 |
| `1<<15` | reserved (`BODY_V1`, estimated body trackers) | — |
| `1<<16` | `STREAMERS_V1` | v0.12 |
| `1<<17` | `SPACE_DRAG_V1` | v0.13 |

## Matrix

| Client \ Server | 0.5 (exact, before RFC-0006) | 0.6 | 0.7 | 0.8 | 0.9 | 0.10 | 0.11 | 0.12 | 0.13 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 0.5 | 0.5 | 0.5 | 0.5 | 0.5 | 0.5 | 0.5 | 0.5 | 0.5 | 0.5 |
| 0.6 | 0.5 after 1 retry | 0.6 | 0.6 | 0.6 | 0.6 | 0.6 | 0.6 | 0.6 | 0.6 |
| 0.7 | 0.5 after 2 retries | 0.6 | 0.7 | 0.7 | 0.7 | 0.7 | 0.7 | 0.7 | 0.7 |
| 0.8 | 0.5 after 3 retries | 0.6 | 0.7 | 0.8 | 0.8 | 0.8 | 0.8 | 0.8 | 0.8 |
| 0.9 | 0.5 after 4 retries | 0.6 | 0.7 | 0.8 | 0.9 | 0.9 | 0.9 | 0.9 | 0.9 |
| 0.10 | 0.5 after 5 retries | 0.6 | 0.7 | 0.8 | 0.9 | 0.10 | 0.10 | 0.10 | 0.10 |
| 0.11 | 0.5 after 6 retries | 0.6 | 0.7 | 0.8 | 0.9 | 0.10 | 0.11 | 0.11 | 0.11 |
| 0.12 | 0.5 after 7 retries | 0.6 | 0.7 | 0.8 | 0.9 | 0.10 | 0.11 | 0.12 | 0.12 |
| 0.13 | 0.5 after 8 retries | 0.6 | 0.7 | 0.8 | 0.9 | 0.10 | 0.11 | 0.12 | 0.13 |

`version::tests::compatibility_matrix_v05_to_v13` checks this table. The
handshakes run against real sockets in `apps/snail-server/src/server.rs`
(clients 0.5, 0.6, 0.7, 0.8, 0.9 and a future one) and
`apps/snail-quest/src/network.rs` (exact 0.5 server, negotiating 0.6 server,
current server).

SSW (RFC-0007 §6) only runs in a 0.8 session where both hellos carried
`SSW_V1`. A 0.8 client with a ≤ 0.7 server never gets `SSW_V1`: it keeps
repeating frames with ATW and hides settings 15–17. A ≤ 0.7 client with a 0.8
server makes the server compute and send no fields for that session.
`version::tests::ssw_capability_needs_a_v08_session_and_both_peers` and
`tests/wire_v08.rs` check this gating.

The native desktop layer (v0.10) needs a 0.10 session where both hellos carried
`DESKTOP_LAYER_V1`. Otherwise the server keeps compositing the
`DesktopOverlay` quad into the eyes exactly like a 0.9 server, never sends
`DesktopLayerStream`, and hides settings 22–23.
