# snail-telemetry

Compact trace events, metrics, and aggregation belong here. Observation paths
must be bounded and must never block realtime work. Shared frame identity and
pipeline resource lifetimes must not depend on telemetry being enabled.

## End-to-end latency windows

`LatencyWindow` retains at most 512 recent nanosecond samples and reports
p50/p95 summaries. `E2eLatencyHooks` groups bounded PCVR latency metrics:

| Window | Meaning |
| --- | --- |
| `capture_encode` | PC capture/IPC→encode duration |
| `pose_age_at_present` | Headset `present_now - render_pose_time` |
| `source_mapped_to_present` | Headset `present_now - mapped(source_time)` when Quest mapping exists |
| `lan_source_to_receive` | Host/loopback `receive_time_pc - source_time_pc` |

From the workspace root, check this package with:

```sh
cargo check -p snail-telemetry
cargo test -p snail-telemetry
```

