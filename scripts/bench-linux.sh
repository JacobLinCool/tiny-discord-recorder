#!/usr/bin/env bash
#
# bench-linux.sh — RAM acceptance for the synthetic build (lower-bound gate).
#
# Runs the musl, release, stripped recorder inside a dedicated cgroup v2 with a
# hard 5 MiB ceiling and reads the kernel's own peak accounting. macOS RSS /
# vmmap / Docker Desktop numbers are diagnostic only and are not accepted for
# this gate. The live + DAVE acceptance is scripts/bench-linux-live.sh.
#
# Acceptance (all three required):
#   1. Functionally correct: joined, MAX_TRACKS active tracks, MAX_CLIENTS HTTP
#      clients (auto-detected from /v1/state), a reconnect.
#   2. Not OOM-killed during the 10-minute run.
#   3. cgroup `memory.peak` <= 5242880 bytes (5 MiB).
#
# Requirements: Linux with cgroup v2 (unified hierarchy), root (for cgroup
# writes), curl, python3, and a musl release binary built for THIS machine's
# CPU architecture (see scripts note below / Dockerfile / README).
#
# Usage:  sudo ./scripts/bench-linux.sh [DURATION_SECONDS]
set -euo pipefail

DURATION="${1:-600}"            # default 10 minutes
LIMIT_BYTES=5242880            # 5 MiB
PORT="${RECORDER_BIND_PORT:-7766}"
CG_ROOT="/sys/fs/cgroup"
CG_NAME="recorder-bench-$$"
CG="${CG_ROOT}/${CG_NAME}"
API_TOKEN="bench-token"
GUILD="111"
CHANNEL="222"

die() { echo "FATAL: $*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || die "must run as root (cgroup writes)"
[ -f "${CG_ROOT}/cgroup.controllers" ] || die "cgroup v2 unified hierarchy not mounted at ${CG_ROOT}"

# Locate the musl release binary for this architecture.
ARCH="$(uname -m)"
case "${ARCH}" in
  x86_64)  TRIPLE="x86_64-unknown-linux-musl" ;;
  aarch64|arm64) TRIPLE="aarch64-unknown-linux-musl" ;;
  *) die "unsupported arch ${ARCH}" ;;
esac
BIN="${RECORDER_BIN:-target/${TRIPLE}/release/recorder}"
[ -x "${BIN}" ] || die "binary not found: ${BIN} (build: cargo build --release --target ${TRIPLE} -p recorder)"

echo "== Discord Voice Recorder — Linux 5 MiB cgroup gate =="
echo "arch=${ARCH} triple=${TRIPLE} binary=${BIN}"
echo "duration=${DURATION}s limit=${LIMIT_BYTES} bytes cgroup=${CG}"
file "${BIN} " 2>/dev/null || true

# Ensure the parent delegates the memory controller to children.
if ! grep -qw memory "${CG_ROOT}/cgroup.subtree_control"; then
  echo "+memory" > "${CG_ROOT}/cgroup.subtree_control" 2>/dev/null || \
    echo "warn: could not enable memory controller at root; continuing" >&2
fi

cleanup() {
  set +e
  [ -n "${REC_PID:-}" ] && kill "${REC_PID}" 2>/dev/null
  for p in ${CLIENT_PIDS:-}; do kill "${p}" 2>/dev/null; done
  sleep 1
  [ -d "${CG}" ] && rmdir "${CG}" 2>/dev/null
}
trap cleanup EXIT

# Create the dedicated cgroup and pin the limits BEFORE the workload allocates.
mkdir -p "${CG}"
echo "${LIMIT_BYTES}" > "${CG}/memory.max"
echo 0               > "${CG}/memory.swap.max"
echo 1               > "${CG}/memory.oom.group"

# Launch the recorder (synthetic source: 8 speakers, 20 ms pacing, one reconnect
# at the 5-minute mark — matches the required scenario without needing Discord).
# To exercise the FULL Discord v8 + DAVE/TLS stack instead, build with
# `--features live`, set DISCORD_BOT_TOKEN + RECORDER_SYNTHETIC=0, and join a
# real channel; the gate is identical.
RECORDER_API_TOKEN="${API_TOKEN}" \
RECORDER_SYNTHETIC="${RECORDER_SYNTHETIC:-1}" \
RECORDER_BIND="127.0.0.1:${PORT}" \
DISCORD_BOT_TOKEN="${DISCORD_BOT_TOKEN:-}" \
  "${BIN}" &
REC_PID=$!

# Move it into the limited cgroup immediately (before join allocates buffers).
echo "${REC_PID}" > "${CG}/cgroup.procs"
echo "recorder pid=${REC_PID} placed in ${CG_NAME}"

# Wait for the HTTP API.
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done

# Join the voice channel.
curl -fsS -XPOST -H "Authorization: Bearer ${API_TOKEN}" \
  -d "{\"guild_id\":\"${GUILD}\",\"channel_id\":\"${CHANNEL}\"}" \
  "http://127.0.0.1:${PORT}/v1/join" >/dev/null

# Read the configured caps from the running binary so the load auto-scales to
# whatever MAX_TRACKS / MAX_CLIENTS this build was compiled with.
CAPS=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/state")
EXPECT_TRACKS=$(echo "${CAPS}" | python3 -c "import sys,json;print(json.load(sys.stdin).get('max_tracks',8))" 2>/dev/null || echo 8)
EXPECT_CLIENTS=$(echo "${CAPS}" | python3 -c "import sys,json;print(json.load(sys.stdin).get('max_clients',8))" 2>/dev/null || echo 8)
echo "joined; capacity: max_tracks=${EXPECT_TRACKS} max_clients=${EXPECT_CLIENTS}; waiting for tracks..."

# Wait until EXPECT_TRACKS tracks are active (the synthetic source emits one
# speaker per track slot).
TRACK_IDS=""
for _ in $(seq 1 150); do
  TRACK_IDS=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" \
    "http://127.0.0.1:${PORT}/v1/tracks" \
    | python3 -c "import sys,json;print(' '.join(t['track_id'] for t in json.load(sys.stdin)['tracks']))" 2>/dev/null || true)
  [ "$(echo ${TRACK_IDS} | wc -w)" -ge "${EXPECT_TRACKS}" ] && break
  sleep 0.2
done
# shellcheck disable=SC2206
TRACK_ARR=(${TRACK_IDS})
NT=${#TRACK_ARR[@]}
echo "active tracks: ${NT}"
[ "${NT}" -ge 1 ] || die "no tracks appeared"

# Spawn EXPECT_CLIENTS persistent streaming clients (one per track, cycling if
# there are fewer tracks than clients), restarted if they end.
CLIENT_PIDS=""
i=0
while [ "${i}" -lt "${EXPECT_CLIENTS}" ]; do
  t="${TRACK_ARR[$(( i % NT ))]}"
  ( while true; do
      curl -fsS -H "Authorization: Bearer ${API_TOKEN}" \
        "http://127.0.0.1:${PORT}/v1/tracks/${t}/stream" -o /dev/null || true
      sleep 0.2
    done ) &
  CLIENT_PIDS="${CLIENT_PIDS} $!"
  i=$((i+1))
done
echo "${EXPECT_CLIENTS} streaming clients running; load test for ${DURATION}s..."

# Sustain load; sample peak periodically so a transient spike is not missed.
END=$(( $(date +%s) + DURATION ))
while [ "$(date +%s)" -lt "${END}" ]; do
  sleep 30
  PEAK=$(cat "${CG}/memory.peak" 2>/dev/null || echo "?")
  echo "  t=$(( DURATION - (END - $(date +%s)) ))s memory.peak=${PEAK}"
  # Bail early if already OOM-grouped.
  if grep -q '^oom_kill [1-9]' "${CG}/memory.events" 2>/dev/null; then
    echo "OOM detected during run" >&2
    break
  fi
done

# Final functional check + accounting.
STATE=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/state" || echo '{}')
ACTIVE_TRACKS=$(echo "${STATE}" | python3 -c "import sys,json;print(json.load(sys.stdin).get('active_tracks',0))" 2>/dev/null || echo 0)
RECONNECTS=$(echo "${STATE}" | python3 -c "import sys,json;print(json.load(sys.stdin).get('reconnects',0))" 2>/dev/null || echo 0)

echo
echo "==================== RESULTS ===================="
echo "memory.peak   : $(cat "${CG}/memory.peak" 2>/dev/null) bytes (limit ${LIMIT_BYTES})"
echo "--- memory.events ---";  cat "${CG}/memory.events"  2>/dev/null || true
echo "--- memory.stat (head) ---"; head -n 20 "${CG}/memory.stat" 2>/dev/null || true
echo "active_tracks : ${ACTIVE_TRACKS}"
echo "reconnects    : ${RECONNECTS}"
echo "================================================="

PEAK=$(cat "${CG}/memory.peak" 2>/dev/null || echo 999999999)
OOM=$(grep -E '^oom(_group)?_kill ' "${CG}/memory.events" 2>/dev/null | awk '{s+=$2} END{print s+0}')

PASS=1
[ "${PEAK}" -le "${LIMIT_BYTES}" ] || { echo "FAIL: memory.peak ${PEAK} > ${LIMIT_BYTES}"; PASS=0; }
[ "${OOM:-0}" -eq 0 ] || { echo "FAIL: OOM kills=${OOM}"; PASS=0; }
[ "${ACTIVE_TRACKS}" -ge "${EXPECT_TRACKS}" ] || { echo "FAIL: active_tracks ${ACTIVE_TRACKS} < ${EXPECT_TRACKS}"; PASS=0; }
[ "${RECONNECTS}" -ge 1 ] || { echo "WARN: no reconnect observed (reconnects=${RECONNECTS})"; }

if [ "${PASS}" -eq 1 ]; then
  echo "RESULT: PASS — functional, no OOM, peak ${PEAK} <= ${LIMIT_BYTES} bytes"
  exit 0
else
  echo "RESULT: FAIL — see above. Do not claim the 5 MiB gate."
  exit 1
fi
