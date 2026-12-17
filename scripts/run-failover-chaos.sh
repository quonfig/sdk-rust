#!/usr/bin/env bash
#
# Run the failover + canonical-ordering chaos rigs against sdk-rust (ITD
# chaos/scenarios-failover/ f01-f05 and chaos/scenarios-ordering/ o01-o05).
# Copied from sdk-go's scripts/run-failover-chaos.sh.
#
# Unlike run-chaos.sh (single upstream), these two rigs spawn their own
# api-delivery fixture upstream(s) from inside the Rust test
# (src/chaos/failover.rs):
#   - chaos_failover drives scenarios-failover/ against ONE upstream behind
#     the primary ('http') + 'secondary' proxies; faults hit the primary leg.
#   - chaos_ordering drives scenarios-ordering/ against TWO upstreams pinned
#     to divergent Meta.generations (fresh ones per scenario).
#
# So this wrapper builds api-delivery and boots toxiproxy; the test repoints
# the seeded 'http'/'secondary'/'sse' proxies at the upstreams it spawns.
#
# Env knobs:
#   CHAOS_RUN         which rigs: "failover", "ordering" or "all" (default all)
#   CHAOS_ONLY        comma list of scenario numbers, e.g. "f02,o03". Under
#                     CHAOS_RUN=all only the rigs it names run (f = failover,
#                     o = ordering), so CHAOS_ONLY=o02 runs just the ordering rig.
#   CHAOS_SKIP        comma list of scenario numbers to skip, e.g. "o01"
#   CHAOS_TIMEOUT     bound on each rig's run (default 15m, sdk-go GO_TEST_TIMEOUT)
#   CHAOS_LIST_RIGS   set to 1 to print the rigs that would run and exit
#   QUONFIG_ITD_DIR   integration-test-data checkout (default ../integration-test-data)
#   API_DELIVERY_DIR  api-delivery checkout (default ../api-delivery)
#
# Examples:
#   ./scripts/run-failover-chaos.sh
#   CHAOS_RUN=failover ./scripts/run-failover-chaos.sh
#   CHAOS_ONLY=o02     ./scripts/run-failover-chaos.sh

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SDK_DIR="$(cd "$HERE/.." && pwd)"
REPO_ROOT="$(cd "$SDK_DIR/.." && pwd)"
ITD_DIR="${QUONFIG_ITD_DIR:-$REPO_ROOT/integration-test-data}"
HARNESS_DIR="$ITD_DIR/chaos"
API_DIR="${API_DELIVERY_DIR:-$REPO_ROOT/api-delivery}"

if [[ ! -d "$HARNESS_DIR" ]]; then
  echo "chaos harness not found at $HARNESS_DIR — check out integration-test-data next to sdk-rust or set QUONFIG_ITD_DIR" >&2
  exit 1
fi
if [[ ! -d "$API_DIR" ]]; then
  echo "api-delivery not found at $API_DIR — check it out next to sdk-rust or set API_DELIVERY_DIR" >&2
  exit 1
fi

# Identify ourselves to the shared chaos lock (qfg-47c2.32). The owner PID is
# this wrapper's, so the lock lives as long as the chaos run.
export QUONFIG_CHAOS_SESSION="${QUONFIG_CHAOS_SESSION:-sdk-rust-failover-$$-$(date +%s)}"
export QUONFIG_CHAOS_OWNER_PID=$$

CHAOS_RUN="${CHAOS_RUN:-all}"
CHAOS_TIMEOUT="${CHAOS_TIMEOUT:-15m}"
case "$CHAOS_RUN" in
  all) TESTS=(chaos::failover::chaos_failover chaos::failover::chaos_ordering) ;;
  failover) TESTS=(chaos::failover::chaos_failover) ;;
  ordering) TESTS=(chaos::failover::chaos_ordering) ;;
  *)
    echo "CHAOS_RUN must be all, failover or ordering (got $CHAOS_RUN)" >&2
    exit 1
    ;;
esac

# A rig whose scenarios CHAOS_ONLY leaves out would select nothing and fail
# (runner.rs asserts ran > 0), so under CHAOS_RUN=all keep only the rigs
# CHAOS_ONLY names. An explicit CHAOS_RUN is honoured as given.
if [[ "$CHAOS_RUN" == "all" && -n "${CHAOS_ONLY:-}" ]]; then
  picked=()
  [[ ",${CHAOS_ONLY// /}," == *,f* ]] && picked+=(chaos::failover::chaos_failover)
  [[ ",${CHAOS_ONLY// /}," == *,o* ]] && picked+=(chaos::failover::chaos_ordering)
  if [[ ${#picked[@]} -eq 0 ]]; then
    echo "CHAOS_ONLY=$CHAOS_ONLY names no failover (fNN) or ordering (oNN) scenario" >&2
    exit 1
  fi
  TESTS=("${picked[@]}")
fi

if [[ "${CHAOS_LIST_RIGS:-}" == "1" ]]; then
  printf '%s\n' "${TESTS[@]}"
  exit 0
fi

# GNU coreutils timeout (Ubuntu runners); gtimeout on macOS with coreutils.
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
  "$HARNESS_DIR/stop-chaos.sh" >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

echo "==> building the chaos test binary"
cd "$SDK_DIR"
cargo test --locked --features test-hooks --lib --no-run

echo "==> building api-delivery binary"
API_BIN="$SDK_DIR/.chaos-api-delivery"
( cd "$API_DIR" && GOWORK=off go build -o "$API_BIN" ./cmd/server )

echo "==> booting toxiproxy via the shared launcher (no upstream; the test spawns its own)"
"$HARNESS_DIR/start-chaos.sh"

echo "==> running failover + ordering scenarios (run=$CHAOS_RUN timeout $CHAOS_TIMEOUT)"
# One cargo test per rig, in order, so their spawned upstreams and proxy
# repointing never overlap (cargo test would otherwise run them in parallel).
status=0
: >"$SDK_DIR/chaos-failover-run.log"
for t in "${TESTS[@]}"; do
  QUONFIG_ITD_DIR="$ITD_DIR" \
    CHAOS_API_DELIVERY_BIN="$API_BIN" \
    CHAOS_SDK_KEYS_FILE="$API_DIR/testdata/fixture-sdk-keys.json" \
    ${TIMEOUT_CMD[@]+"${TIMEOUT_CMD[@]}"} cargo test --locked --features test-hooks --lib "$t" \
    -- --ignored --exact --nocapture 2>&1 | tee -a "$SDK_DIR/chaos-failover-run.log" || status=1
done
exit "$status"
