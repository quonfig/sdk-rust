#!/usr/bin/env bash
#
# Run the cross-SDK chaos harness against sdk-rust (single-upstream rig,
# ITD chaos/scenarios/). Copied from sdk-go's scripts/run-chaos.sh.
#
# 1. Builds api-delivery and starts it in fixture mode on $CHAOS_API_DELIVERY_PORT.
# 2. Boots toxiproxy through the shared launcher (../integration-test-data/chaos/start-chaos.sh).
# 3. Runs the ignored chaos test (src/chaos/runner.rs), which points the seeded
#    sse/http proxies at that api-delivery and runs every scenario.
# 4. Tears everything down on exit (success or failure).
#
# Env knobs (override on the command line):
#   CHAOS_API_DELIVERY_PORT  port for the locally spawned api-delivery (default 6550)
#   CHAOS_ONLY               comma list of scenarios, e.g. "02,05,07,09"
#   CHAOS_SKIP               comma list of scenarios to skip
#   CHAOS_POLL_MS            expectation poll interval (default 250)
#   CHAOS_TIMEOUT            bound on the scenario run (default 70m)
#   QUONFIG_ITD_DIR          integration-test-data checkout (default ../integration-test-data)
#
# Examples:
#   ./scripts/run-chaos.sh
#   CHAOS_ONLY=02,05,07,09 ./scripts/run-chaos.sh
#   CHAOS_SKIP=11          ./scripts/run-chaos.sh   # skip the 30-min null-hypothesis

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SDK_DIR="$(cd "$HERE/.." && pwd)"
REPO_ROOT="$(cd "$SDK_DIR/.." && pwd)"
ITD_DIR="${QUONFIG_ITD_DIR:-$REPO_ROOT/integration-test-data}"
HARNESS_DIR="$ITD_DIR/chaos"
API_DIR="$REPO_ROOT/api-delivery"

if [[ ! -d "$HARNESS_DIR" ]]; then
  echo "chaos harness not found at $HARNESS_DIR — check out integration-test-data next to sdk-rust or set QUONFIG_ITD_DIR" >&2
  exit 1
fi
if [[ ! -d "$API_DIR" ]]; then
  echo "api-delivery not found at $API_DIR — check it out next to sdk-rust" >&2
  exit 1
fi

# Identify ourselves to the shared chaos lock (qfg-47c2.32). The owner PID is
# this wrapper's, so the lock lives as long as the chaos run.
export QUONFIG_CHAOS_SESSION="${QUONFIG_CHAOS_SESSION:-sdk-rust-$$-$(date +%s)}"
export QUONFIG_CHAOS_OWNER_PID=$$

API_PORT="${CHAOS_API_DELIVERY_PORT:-6550}"
CHAOS_TIMEOUT="${CHAOS_TIMEOUT:-70m}"

# GNU coreutils timeout (Ubuntu runners); gtimeout on macOS with coreutils.
# Without either the run is unbounded, as before.
if command -v timeout >/dev/null 2>&1; then
  TIMEOUT_CMD=(timeout --kill-after=1m "$CHAOS_TIMEOUT")
elif command -v gtimeout >/dev/null 2>&1; then
  TIMEOUT_CMD=(gtimeout --kill-after=1m "$CHAOS_TIMEOUT")
else
  echo "warning: no timeout/gtimeout; the chaos run has no time bound" >&2
  TIMEOUT_CMD=()
fi

cleanup_done=0
cleanup() {
  if [[ "$cleanup_done" == "1" ]]; then
    return
  fi
  cleanup_done=1
  echo "==> tearing down chaos harness"
  if [[ -n "${API_DELIVERY_PID:-}" ]]; then
    kill "$API_DELIVERY_PID" 2>/dev/null || true
    wait "$API_DELIVERY_PID" 2>/dev/null || true
  fi
  "$HARNESS_DIR/stop-chaos.sh" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

echo "==> building the chaos test binary"
cd "$SDK_DIR"
cargo test --locked --features test-hooks --lib --no-run

echo "==> building api-delivery binary"
API_BIN="$SDK_DIR/.chaos-api-delivery"
( cd "$API_DIR" && GOWORK=off go build -o "$API_BIN" ./cmd/server )

echo "==> starting api-delivery on :$API_PORT (FIXTURE_DIR=$ITD_DIR/data/integration-tests)"
# SSE_HEARTBEAT_INTERVAL=1s: production heartbeats every 30s, but the chaos
# client uses a 10s SSE read deadline for speed, so the server must keep the
# stream alive faster than that (sdk-go qfg-47c2.28, qfg-f26e).
PORT="$API_PORT" \
  FIXTURE_DIR="$ITD_DIR/data/integration-tests" \
  SDK_KEYS_FILE="$API_DIR/testdata/fixture-sdk-keys.json" \
  QUONFIG_ENVIRONMENT=development \
  SSE_HEARTBEAT_INTERVAL=1s \
  "$API_BIN" >"$SDK_DIR/chaos-api-delivery.log" 2>&1 &
API_DELIVERY_PID=$!

for i in $(seq 1 30); do
  if curl -fsS "http://127.0.0.1:$API_PORT/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
  if [[ $i -eq 30 ]]; then
    echo "api-delivery did not come up on :$API_PORT within 15s" >&2
    exit 1
  fi
done

echo "==> booting toxiproxy via the shared launcher (upstream :$API_PORT)"
CHAOS_UPSTREAM_HOST=host.docker.internal \
  CHAOS_UPSTREAM_SSE="$API_PORT" \
  CHAOS_UPSTREAM_HTTP="$API_PORT" \
  "$HARNESS_DIR/start-chaos.sh"

echo "==> running chaos scenarios (timeout $CHAOS_TIMEOUT)"
# cargo test has no per-test timeout. Bound the run inside the job's
# 90-minute budget (sdk-go GO_TEST_TIMEOUT=70m) so a hang fails the run
# rather than cancelling the job, and the log upload still runs.
QUONFIG_ITD_DIR="$ITD_DIR" \
  CHAOS_API_DELIVERY_URL="http://127.0.0.1:$API_PORT" \
  ${TIMEOUT_CMD[@]+"${TIMEOUT_CMD[@]}"} cargo test --locked --features test-hooks --lib chaos::runner::chaos_single_upstream \
  -- --ignored --exact --nocapture 2>&1 | tee "$SDK_DIR/chaos-run.log"
