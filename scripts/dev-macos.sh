#!/usr/bin/env bash
#
# dev-macos.sh — Apple Silicon (aarch64-apple-darwin) developer workflow.
#
# Runs fmt, clippy, the full test suite, a release build, then launches the
# service in synthetic mode and prints macOS memory diagnostics (footprint +
# vmmap -summary) at idle / after join / under MAX_TRACKS-track, MAX_CLIENTS-client load (default 64).
#
# Note: macOS RSS / physical footprint / vmmap numbers are for debugging and
# regression comparison only; they do not establish the Linux 5 MiB acceptance,
# which is measured by scripts/bench-linux.sh (and bench-linux-live.sh) on native
# Linux with cgroup v2 and the musl release binary. See docs/MEMORY_BUDGET.md.
set -euo pipefail

cd "$(dirname "$0")/.."
PORT="${RECORDER_BIND_PORT:-7757}"
TOKEN="dev"

echo "== 1/5 cargo fmt --check =="
cargo fmt --all --check

echo "== 2/5 cargo clippy -D warnings (default + live) =="
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p discord-voice --features live --lib -- -D warnings

echo "== 3/5 cargo test (workspace) =="
cargo test --workspace

echo "== 4/5 release build (LTO, strip, panic=abort) =="
cargo build --release -p recorder
ls -lh target/release/recorder | awk '{print "binary:", $5, $9}'

echo "== 5/5 runtime footprint diagnostics (synthetic, NON-authoritative) =="
RECORDER_API_TOKEN="${TOKEN}" RECORDER_SYNTHETIC=1 RECORDER_BIND="127.0.0.1:${PORT}" \
  ./target/release/recorder >/tmp/recorder-dev.log 2>&1 &
PID=$!
trap 'kill ${PID} 2>/dev/null || true' EXIT
sleep 1

foot() { vmmap -summary "${PID}" 2>/dev/null | grep -E "Physical footprint" | sed 's/^/  /'; }

echo "[idle]"; foot
curl -fsS -XPOST -H "Authorization: Bearer ${TOKEN}" \
  -d '{"guild_id":"111","channel_id":"222"}' "http://127.0.0.1:${PORT}/v1/join" >/dev/null
sleep 1
echo "[after join]"; foot

# 8 streaming clients.
TRACKS=$(curl -fsS -H "Authorization: Bearer ${TOKEN}" "http://127.0.0.1:${PORT}/v1/tracks" \
  | python3 -c "import sys,json;print(' '.join(t['track_id'] for t in json.load(sys.stdin)['tracks']))")
for t in ${TRACKS}; do
  curl -fsS -H "Authorization: Bearer ${TOKEN}" --max-time 5 \
    "http://127.0.0.1:${PORT}/v1/tracks/${t}/stream" -o /dev/null &
done
sleep 3
echo "[load: 8 tracks + 8 clients]"; foot
echo "[state latency snapshot]"
curl -fsS -H "Authorization: Bearer ${TOKEN}" "http://127.0.0.1:${PORT}/v1/state" \
  | python3 -m json.tool | grep -E "active_tracks|active_clients|p50|p95|p99|connected" | sed 's/^/  /'

echo
echo "NOTE: the numbers above are macOS-only diagnostics. Run scripts/bench-linux.sh"
echo "on native Linux for the authoritative 5 MiB acceptance."
