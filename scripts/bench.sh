#!/usr/bin/env bash
# Run the canonical SDK benchmark workload from integration-test-data bench/
# and print one JSON line per scenario x case x telemetry x context_mode, as
# bench/README.md specifies (plan section 8, "Bench"). Copied from sdk-go's
# scripts/bench.sh. Not a CI gate: wall-clock time on shared machines is too
# noisy. Allocations are exact.
#
# The runner is conformance/benches/itd.rs. out-file gets exactly the 40 ITD
# lines. The two lines for the non-ITD scenario many-contexts (a fresh
# context on every read, so telemetry pays its full per-context cost) go to
# extra-out-file, or to stderr prefixed "extra: " when it is not given, so
# the ITD file never carries a scenario other SDKs do not have.
#
# Usage: scripts/bench.sh [out-file] [extra-out-file]   (default: stdout, stderr)
#   QUONFIG_ITD_DIR=<path>     integration-test-data checkout to read
#                              (default: ../integration-test-data)
#   QUONFIG_BENCH_ONLY=<id>    run one scenario (flag-static, flag-targeted,
#                              log-level, miss, many-contexts). miss alone
#                              fails the telemetry sink check: a read of an
#                              unknown key with no context gives the SDK
#                              nothing to send.
# A full run takes about 6 minutes: 42 lines, each a warmup plus 5 measured
# runs of at least 1 s, plus up to 75 s while the runner waits for the
# telemetry sinks to receive a POST (default sync interval 60 s).
set -euo pipefail

cd "$(dirname "$0")/.."

out="${1:-}"
extra="${2:-}"
# cargo bench runs the runner from conformance/, so the runner only ever
# gets absolute paths (temp files), copied to the caller's paths at the end.
tmp="$(mktemp)"
tmp_extra=""
if [ -n "$extra" ]; then
  tmp_extra="$(mktemp)"
fi
trap 'rm -f "$tmp" ${tmp_extra:+"$tmp_extra"}' EXIT

# sdk_version: the Cargo.toml version, plus +<short sha> unless HEAD is the
# v<version> tag and the tree is clean.
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n1)"
if [ "$(git rev-parse HEAD)" != "$(git rev-parse "v${version}^{commit}" 2>/dev/null || true)" ] \
  || ! git diff --quiet HEAD -- 2>/dev/null; then
  version="${version}+$(git rev-parse --short HEAD)"
fi

case "$(uname -s)" in
  Darwin) cpu="$(sysctl -n machdep.cpu.brand_string) $(uname -m)" ;;
  *) cpu="$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2- | sed 's/^ *//') $(uname -m)" ;;
esac

# "rustc 1.92.0" (drops the commit hash and date).
runtime="$(rustc --version | cut -d' ' -f1-2)"

QUONFIG_BENCH_OUT="$tmp" \
QUONFIG_BENCH_EXTRA_OUT="$tmp_extra" \
QUONFIG_BENCH_SDK_VERSION="$version" \
QUONFIG_BENCH_CPU="$cpu" \
QUONFIG_BENCH_RUNTIME="$runtime" \
  cargo bench --locked -p quonfig-conformance --bench itd >&2

if [ -n "$extra" ]; then
  cp "$tmp_extra" "$extra"
fi
if [ -n "$out" ]; then
  cp "$tmp" "$out"
else
  cat "$tmp"
fi
