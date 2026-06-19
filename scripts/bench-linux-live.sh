#!/usr/bin/env bash
#
# bench-linux-live.sh — the 5 MiB RAM acceptance for the LIVE + DAVE build.
#
# Runs the real `--features live` recorder against real Discord with DAVE E2EE
# (MLS/openmls) active, inside a dedicated cgroup v2, and gates the kernel's
# `memory.peak` against 5 MiB. The cgroup `memory.max` is set WITH HEADROOM (so a
# transient openmls/TLS spike does not OOM-kill mid-handshake); the acceptance is
# the measured `memory.peak`, plus `memory.events` / `memory.stat`.
#
# Acceptance (all required): functionally connected (joined, DAVE group formed),
# not OOM-killed, and cgroup `memory.peak` <= 5242880 bytes (5 MiB).
#
# For a representative DAVE decryption load, have one or more people (normal
# Discord clients) speaking in the channel while this runs — each extra speaker
# adds an MLS decryptor and a little RAM.
#
# Requirements: Linux + cgroup v2 (unified hierarchy), root, curl, python3, and a
# musl release binary BUILT WITH `--features live` for this architecture:
#   RECORDER_MAX_TRACKS=32 cargo build --release --features live \
#       --target aarch64-unknown-linux-musl -p recorder   # or x86_64-...-musl
#
# Credentials (from ./.env or the environment):
#   DISCORD_BOT_TOKEN   (required)   bot token (read only from env; never logged)
#   DISCORD_GUILD_ID    (required)   guild to join
#   DISCORD_CHANNEL_ID  (required)   voice channel to join
#
# Usage:  sudo -E ./scripts/bench-linux-live.sh [DURATION_SECONDS]
set -euo pipefail

DURATION="${1:-600}"                         # default 10 minutes
LIMIT_BYTES=5242880                          # 5 MiB acceptance (memory.peak gate)
MEM_MAX_BYTES="${MEM_MAX_BYTES:-67108864}"   # cgroup memory.max: 64 MiB headroom (avoids spurious OOM)
PORT="${RECORDER_BIND_PORT:-7767}"
CG_ROOT="/sys/fs/cgroup"
CG_NAME="recorder-bench-live-$$"
CG="${CG_ROOT}/${CG_NAME}"
API_TOKEN="bench-token"

die() { echo "FATAL: $*" >&2; exit 1; }

# Load .env if present (DISCORD_* credentials).
if [ -f .env ]; then
  set -a; # shellcheck disable=SC1091
  . ./.env; set +a
fi

[ "$(id -u)" -eq 0 ] || die "must run as root (cgroup writes) — use: sudo -E $0"
[ -f "${CG_ROOT}/cgroup.controllers" ] || die "cgroup v2 unified hierarchy not mounted at ${CG_ROOT}"
: "${DISCORD_BOT_TOKEN:?set DISCORD_BOT_TOKEN (in .env or env; pass with sudo -E)}"
: "${DISCORD_GUILD_ID:?set DISCORD_GUILD_ID}"
: "${DISCORD_CHANNEL_ID:?set DISCORD_CHANNEL_ID (the voice channel to join)}"

# Locate the musl release binary (must be built with --features live).
ARCH="$(uname -m)"
case "${ARCH}" in
  x86_64)        TRIPLE="x86_64-unknown-linux-musl" ;;
  aarch64|arm64) TRIPLE="aarch64-unknown-linux-musl" ;;
  *) die "unsupported arch ${ARCH}" ;;
esac
BIN="${RECORDER_BIN:-target/${TRIPLE}/release/recorder}"
[ -x "${BIN}" ] || die "binary not found: ${BIN}
  build it WITH DAVE: RECORDER_MAX_TRACKS=${RECORDER_MAX_TRACKS:-32} cargo build --release --features live --target ${TRIPLE} -p recorder"

echo "== Discord Voice Recorder — LIVE + DAVE Linux 5 MiB gate =="
echo "arch=${ARCH} triple=${TRIPLE} binary=${BIN}"
echo "duration=${DURATION}s gate=${LIMIT_BYTES} bytes (5 MiB) memory.max=${MEM_MAX_BYTES} (headroom) cgroup=${CG}"
echo "guild=${DISCORD_GUILD_ID} channel=${DISCORD_CHANNEL_ID}"
echo "NOTE: have people speaking in the channel for a representative DAVE load."

# Delegate the memory controller to children.
if ! grep -qw memory "${CG_ROOT}/cgroup.subtree_control"; then
  echo "+memory" > "${CG_ROOT}/cgroup.subtree_control" 2>/dev/null || \
    echo "warn: could not enable memory controller at root; continuing" >&2
fi

cleanup() {
  set +e
  for p in ${CLIENT_PIDS:-}; do kill "${p}" 2>/dev/null; done
  if [ -n "${REC_PID:-}" ]; then
    # Ask for a clean leave, then stop.
    curl -fsS -XDELETE -H "Authorization: Bearer ${API_TOKEN}" \
      "http://127.0.0.1:${PORT}/v1/leave" >/dev/null 2>&1
    sleep 1
    kill "${REC_PID}" 2>/dev/null
  fi
  sleep 1
  [ -d "${CG}" ] && rmdir "${CG}" 2>/dev/null
}
trap cleanup EXIT

# Dedicated cgroup with a generous (non-gating) limit; swap off so we measure RAM.
mkdir -p "${CG}"
echo "${MEM_MAX_BYTES}" > "${CG}/memory.max"
echo 0                  > "${CG}/memory.swap.max"
echo 1                  > "${CG}/memory.oom.group"

# Launch the LIVE recorder (DAVE is mandatory in this build).
RECORDER_API_TOKEN="${API_TOKEN}" \
RECORDER_BIND="127.0.0.1:${PORT}" \
DISCORD_BOT_TOKEN="${DISCORD_BOT_TOKEN}" \
  "${BIN}" &
REC_PID=$!
echo "${REC_PID}" > "${CG}/cgroup.procs"
echo "recorder pid=${REC_PID} placed in ${CG_NAME}"

# Wait for the HTTP API.
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1 && break
  sleep 0.1
done

# Join the real voice channel (this connects gateway + voice + starts DAVE).
curl -fsS -XPOST -H "Authorization: Bearer ${API_TOKEN}" \
  -d "{\"guild_id\":\"${DISCORD_GUILD_ID}\",\"channel_id\":\"${DISCORD_CHANNEL_ID}\"}" \
  "http://127.0.0.1:${PORT}/v1/join" >/dev/null

# The number of tracks depends on how many real people are speaking, but we still
# load the HTTP fan-out up to MAX_CLIENTS over whatever tracks appear.
EXPECT_CLIENTS=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/state" \
  | python3 -c "import sys,json;print(json.load(sys.stdin).get('max_clients',8))" 2>/dev/null || echo 8)
echo "joined; max_clients=${EXPECT_CLIENTS}; sustaining for ${DURATION}s (DAVE handshake + decryption)..."

# Background fan-out loader: keep up to EXPECT_CLIENTS streams open over the
# currently-present tracks (refreshes as speakers come and go).
CLIENT_PIDS=""
( while true; do
    IDS=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/tracks" \
      | python3 -c "import sys,json;print(' '.join(t['track_id'] for t in json.load(sys.stdin)['tracks']))" 2>/dev/null || true)
    # shellcheck disable=SC2206
    ARR=(${IDS}); NT=${#ARR[@]}
    if [ "${NT}" -ge 1 ]; then
      i=0
      while [ "${i}" -lt "${EXPECT_CLIENTS}" ]; do
        t="${ARR[$(( i % NT ))]}"
        curl -fsS -H "Authorization: Bearer ${API_TOKEN}" --max-time 5 \
          "http://127.0.0.1:${PORT}/v1/tracks/${t}/stream" -o /dev/null 2>/dev/null &
        i=$((i+1))
      done
      wait
    fi
    sleep 1
  done ) &
CLIENT_PIDS="$!"

# Sustain; sample peak so a transient spike is visible.
END=$(( $(date +%s) + DURATION ))
while [ "$(date +%s)" -lt "${END}" ]; do
  sleep 30
  PEAK=$(cat "${CG}/memory.peak" 2>/dev/null || echo "?")
  CUR=$(cat "${CG}/memory.current" 2>/dev/null || echo "?")
  ST=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/state" 2>/dev/null \
       | python3 -c "import sys,json;d=json.load(sys.stdin);print('connected=%s tracks=%s reconnects=%s'%(d.get('connected'),d.get('active_tracks'),d.get('reconnects')))" 2>/dev/null || echo "state?")
  echo "  +$(( DURATION - (END - $(date +%s)) ))s  memory.current=${CUR}  memory.peak=${PEAK}  ${ST}"
  if grep -q '^oom_kill [1-9]' "${CG}/memory.events" 2>/dev/null; then
    echo "  (OOM — raise MEM_MAX_BYTES; current=${MEM_MAX_BYTES})" >&2
    break
  fi
done

PEAK=$(cat "${CG}/memory.peak" 2>/dev/null || echo 999999999)
PEAK_MIB=$(python3 -c "print(f'{${PEAK}/1048576:.2f}')" 2>/dev/null || echo "?")
OOM=$(grep -E '^oom(_group)?_kill ' "${CG}/memory.events" 2>/dev/null | awk '{s+=$2} END{print s+0}')
CONNECTED=$(curl -fsS -H "Authorization: Bearer ${API_TOKEN}" "http://127.0.0.1:${PORT}/v1/state" 2>/dev/null \
            | python3 -c "import sys,json;print(json.load(sys.stdin).get('connected'))" 2>/dev/null || echo "?")

echo
echo "==================== LIVE + DAVE 5 MiB RESULT ===================="
echo "memory.peak   : ${PEAK} bytes  (${PEAK_MIB} MiB)  [gate ${LIMIT_BYTES}]"
echo "connected     : ${CONNECTED}"
echo "--- memory.events ---";  cat "${CG}/memory.events"  2>/dev/null || true
echo "--- memory.stat (head) ---"; head -n 20 "${CG}/memory.stat" 2>/dev/null || true
echo "================================================================="

PASS=1
[ "${PEAK}" -le "${LIMIT_BYTES}" ] || { echo "FAIL: memory.peak ${PEAK} > ${LIMIT_BYTES} (5 MiB)"; PASS=0; }
[ "${OOM:-0}" -eq 0 ] || { echo "FAIL: OOM kills=${OOM}"; PASS=0; }
[ "${CONNECTED}" = "True" ] || { echo "FAIL: not connected to Discord"; PASS=0; }

if [ "${PASS}" -eq 1 ]; then
  echo "RESULT: PASS — live+DAVE connected, no OOM, peak ${PEAK} <= ${LIMIT_BYTES} bytes (5 MiB)"
  exit 0
else
  echo "RESULT: FAIL — see above. Do not claim the 5 MiB live+DAVE gate."
  exit 1
fi
