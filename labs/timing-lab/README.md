# timing-lab

Deterministic M3 validation for clock offset, RTT, asymmetric paths, bounded
outlier rejection, clock mapping, and deadline admission. It uses only
`snail-core` and `snail-timing`; it performs no networking, XR, codec, or PCVR
work.

The scenarios have known ground truth. In particular, the asymmetric-path case
shows the expected estimator bias instead of treating low RTT as proof of an
exact offset.

From the workspace root, check this package with:

```sh
cargo check -p timing-lab
cargo test -p timing-lab
cargo run -p timing-lab
```
