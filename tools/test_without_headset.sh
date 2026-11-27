#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

MODE="headless"
if [[ "${1:-}" == "--live-gpu" ]]; then
    MODE="live-gpu"
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/snailxr-sim-XXXXXX")"
PIDS=()

cleanup() {
    local pid
    for pid in "${PIDS[@]:-}"; do
        if [[ -n "${pid:-}" ]] && kill -0 "$pid" 2>/dev/null; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "[1/3] Building snail-server and headset-sim..."
cargo build -p snail-server -p headset-sim >/dev/null

SERVER_BIN="$ROOT_DIR/target/debug/snail-server"
SIM_BIN="$ROOT_DIR/target/debug/headset-sim"

if [[ "$MODE" == "headless" ]]; then
    echo "[2/3] Running headless E2E scenarios (no headset, no GPU)..."

    echo "  -> Scenario 1: M6 tracking + recenter"
    "$SERVER_BIN" m6-tracking 127.0.0.1:39610 127.0.0.1:39611 3 >"$TMP_DIR/m6.log" 2>&1 &
    PIDS+=($!)
    sleep 0.25
    "$SIM_BIN" --profile tracking --connect 127.0.0.1:39610 --udp 127.0.0.1:39611 \
        --motion figure8 --input combo --recenter-at-ms 300 --duration 1.0 --expect-frames 0
    wait "${PIDS[-1]}"
    PIDS=("${PIDS[@]:0:${#PIDS[@]}-1}")

    echo "  -> Scenario 2: M7 synthetic stream"
    "$SERVER_BIN" m7-synthetic 127.0.0.1:39620 127.0.0.1:39621 20 5 >"$TMP_DIR/m7.log" 2>&1 &
    PIDS+=($!)
    sleep 0.25
    "$SIM_BIN" --profile synthetic --connect 127.0.0.1:39620 --udp 127.0.0.1:39621 \
        --duration 3 --expect-frames 20
    wait "${PIDS[-1]}"
    PIDS=("${PIDS[@]:0:${#PIDS[@]}-1}")

    echo "  -> Scenario 3: M8 AVC fixture + Annex B + CSV + ffprobe"
    "$SERVER_BIN" m8-avc-fixture 127.0.0.1:39630 127.0.0.1:39631 24 5 >"$TMP_DIR/m8_fix.log" 2>&1 &
    PIDS+=($!)
    sleep 0.25
    "$SIM_BIN" --profile synthetic --connect 127.0.0.1:39630 --udp 127.0.0.1:39631 \
        --duration 3 --record "$TMP_DIR/fixture.h264" --verify-ffprobe \
        --csv "$TMP_DIR/fixture.csv" --expect-frames 20 --max-annexb-errors 0
    wait "${PIDS[-1]}"
    PIDS=("${PIDS[@]:0:${#PIDS[@]}-1}")

    echo "  -> Scenario 4: M8 dependent AVC + qualification loss recovery"
    "$SERVER_BIN" m8-avc-dependent 127.0.0.1:39640 127.0.0.1:39641 24 5 avc-qualification >"$TMP_DIR/m8_dep.log" 2>&1 &
    PIDS+=($!)
    sleep 0.25
    "$SIM_BIN" --profile synthetic --connect 127.0.0.1:39640 --udp 127.0.0.1:39641 \
        --duration 3 --expect-frames 18 --max-annexb-errors 0
    wait "${PIDS[-1]}"
    PIDS=("${PIDS[@]:0:${#PIDS[@]}-1}")

    echo "  -> Scenario 5: Slow Wi-Fi (--read-mbps 4 --delay-ms 15 --jitter-ms 5) queueing delay"
    "$SERVER_BIN" m8-avc-fixture 127.0.0.1:39650 127.0.0.1:39651 20 5 >"$TMP_DIR/wifi.log" 2>&1 &
    PIDS+=($!)
    sleep 0.25
    "$SIM_BIN" --profile synthetic --connect 127.0.0.1:39650 --udp 127.0.0.1:39651 \
        --horizon-ms 55 --read-mbps 4 --delay-ms 15 --jitter-ms 5 --duration 3 \
        --expect-frames 15 --max-annexb-errors 0

    echo "[3/3] All 5 headless E2E scenarios passed."
else
    echo "[2/3] Running live GPU stack (snail-server serve + mock-vr + headset-sim)..."
    IPC_DIR="$TMP_DIR/ipc"
    mkdir -p "$IPC_DIR"
    chmod 700 "$IPC_DIR"

    "$SERVER_BIN" serve --bind 127.0.0.1 --control-port 39751 --realtime-port 39752 \
        --discovery-port 39750 --ipc-dir "$IPC_DIR" --no-desktop --no-audio --no-mic --ssw auto \
        >"$TMP_DIR/serve.log" 2>&1 &
    SERVER_PID=$!
    PIDS+=("$SERVER_PID")

    READY=0
    for _ in $(seq 1 150); do
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "snail-server exited before readiness:" >&2
            cat "$TMP_DIR/serve.log" >&2 || true
            exit 1
        fi
        if grep -q "^ANNOUNCING " "$TMP_DIR/serve.log"; then
            READY=1
            break
        fi
        sleep 0.1
    done
    if [[ "$READY" -ne 1 ]]; then
        echo "snail-server did not announce within 15s:" >&2
        cat "$TMP_DIR/serve.log" >&2 || true
        exit 1
    fi

    RECORD_EXT="h264"
    if grep -q "codec=hevc" "$TMP_DIR/serve.log"; then
        RECORD_EXT="h265"
    fi

    "$SIM_BIN" mock-vr --ipc-dir "$IPC_DIR" --width 640 --height 360 --fps 60 \
        --duration 8 --overlay --haptics >"$TMP_DIR/mock_vr.log" 2>&1 &
    PIDS+=($!)
    sleep 0.3

    if ! "$SIM_BIN" discover --port 39750 --timeout-ms 1500; then
        cat "$TMP_DIR/serve.log" >&2 || true
        cat "$TMP_DIR/mock_vr.log" >&2 || true
        exit 1
    fi
    if ! "$SIM_BIN" --discover --discovery-port 39750 --profile pcvr \
        --motion figure8 --input combo --duration 4 \
        --record "$TMP_DIR/live.$RECORD_EXT" --verify-ffprobe \
        --csv "$TMP_DIR/live.csv" --expect-frames 10 --max-annexb-errors 0; then
        cat "$TMP_DIR/serve.log" >&2 || true
        cat "$TMP_DIR/mock_vr.log" >&2 || true
        exit 1
    fi

    echo "[3/3] Live GPU end-to-end run passed."
fi
