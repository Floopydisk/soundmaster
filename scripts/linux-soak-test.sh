#!/usr/bin/env bash
set -euo pipefail

# Repeatable Linux Latency / XRUN Soak Test Runner for SoundMaster
# Runs `soundmaster-daemon --soak-test=<SECONDS>` and captures host environment
# metadata plus structured JSON audio telemetry.

DURATION=60
BACKEND="auto"
DAEMON_BIN=""
OUT_FILE=""
EXTRA_ARGS=()

usage() {
  cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Options:
  --duration SECONDS     Soak test duration in seconds (default: 60)
  --backend auto|alsa    Audio backend selection (default: auto [PipeWire preferred])
  --daemon PATH          Path to soundmaster-daemon binary
  --out FILE             Write JSON telemetry report to FILE
  --no-intercept         Pass --no-intercept to soundmaster-daemon
  --tone                 Play periodic L -> R connectivity chimes during soak
  -h, --help             Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --duration)
      DURATION="$2"
      shift 2
      ;;
    --backend)
      BACKEND="$2"
      shift 2
      ;;
    --daemon)
      DAEMON_BIN="$2"
      shift 2
      ;;
    --out)
      OUT_FILE="$2"
      shift 2
      ;;
    --no-intercept)
      EXTRA_ARGS+=("--no-intercept")
      shift
      ;;
    --tone)
      EXTRA_ARGS+=("--test-tone")
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -z "$DAEMON_BIN" ]]; then
  if [[ -x "${SCRIPT_DIR}/soundmaster-daemon" ]]; then
    DAEMON_BIN="${SCRIPT_DIR}/soundmaster-daemon"
  elif [[ -x "./target/release/soundmaster-daemon" ]]; then
    DAEMON_BIN="./target/release/soundmaster-daemon"
  elif [[ -x "./target/debug/soundmaster-daemon" ]]; then
    DAEMON_BIN="./target/debug/soundmaster-daemon"
  elif command -v soundmaster-daemon >/dev/null 2>&1; then
    DAEMON_BIN="$(command -v soundmaster-daemon)"
  else
    echo "Error: soundmaster-daemon binary not found; build first or pass --daemon PATH" >&2
    exit 1
  fi
fi

if [[ "$BACKEND" == "alsa" ]]; then
  export SOUNDMASTER_LINUX_BACKEND="alsa"
elif [[ "$BACKEND" == "auto" ]]; then
  unset SOUNDMASTER_LINUX_BACKEND || true
else
  echo "Error: invalid --backend '$BACKEND' (expected auto or alsa)" >&2
  exit 2
fi

PW_VERSION="$(pipewire --version 2>/dev/null | head -n 1 || echo 'unavailable')"
RTKIT_STATE="$(systemctl is-active rtkit-daemon.service 2>/dev/null || echo 'unknown')"
RTPRIO_LIMIT="$(ulimit -r 2>/dev/null || echo 'unknown')"
MEMLOCK_LIMIT="$(ulimit -l 2>/dev/null || echo 'unknown')"

echo "=== SoundMaster Linux Soak Test ===" >&2
echo "Daemon:        $DAEMON_BIN" >&2
echo "Duration:      ${DURATION}s" >&2
echo "Backend mode:  $BACKEND" >&2
echo "Kernel:        $(uname -srmo)" >&2
echo "PipeWire:      $PW_VERSION" >&2
echo "rtkit-daemon:  $RTKIT_STATE" >&2
echo "ulimit -r / -l: $RTPRIO_LIMIT / $MEMLOCK_LIMIT" >&2
echo "===================================" >&2

# Run soak test; logs go to stderr/tracing while JSON telemetry is printed to stdout.
if [[ -n "$OUT_FILE" ]]; then
  "$DAEMON_BIN" "--soak-test=${DURATION}" "${EXTRA_ARGS[@]}" | tee "$OUT_FILE"
  echo "Saved soak telemetry report to $OUT_FILE" >&2
else
  "$DAEMON_BIN" "--soak-test=${DURATION}" "${EXTRA_ARGS[@]}"
fi
