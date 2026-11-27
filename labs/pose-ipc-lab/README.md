# pose-ipc-lab

Separate-process synthetic test for the Linux-local pose IPC contract. Start
`serve` in one terminal and `consume` in another. The publisher overwrites one
latest-pose slot; a slower consumer should observe sequence gaps rather than
receive a stale FIFO backlog. All samples are labeled synthetic and already
in the controlled app base space. This lab does not inject OpenXR poses or
validate Quest-space calibration.

Example:

```sh
cargo run -p pose-ipc-lab -- serve /tmp/snailxr-pose.sock 500 2
cargo run -p pose-ipc-lab -- consume /tmp/snailxr-pose.sock 20 8
```

The server accepts one client for this bounded experiment. Its socket path is
not removed automatically; remove the test socket after both processes exit.
