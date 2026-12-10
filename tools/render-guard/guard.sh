#!/bin/bash
# CI's render regression guard (the plain-ring ADR, gate (b)).
#
# Runs the render bench three times and takes the median p50 and p99. With a
# baseline for this runner class in tools/render-guard/baseline-<class>.txt it
# fails when either is more than 10 % above it. Without one it only prints the
# line to record (the baseline is recorded on the runner class at landing).
#
#   tools/render-guard/guard.sh <runner-class> [ratio]
#
# With "ratio" it compares the render/memcpy ratios instead of nanoseconds (the
# fallback if a runner class proves too noisy for absolute times).
set -eu
class=${1:?runner class}
mode=${2:-ns}
here=$(cd "$(dirname "$0")" && pwd)
cargo build --release --locked -p scriptorium-stream --example render_bench
bin=${CARGO_TARGET_DIR:-target}/release/examples/render_bench
runs=$(for _ in 1 2 3; do "$bin" 10 8; done)
echo "$runs"
field() { echo "$runs" | sed -n "s/.*$1=\([0-9.]*\).*/\1/p" | sort -n | sed -n 2p; }
if [ "$mode" = ratio ]; then
  p50=$(echo "$runs" | sed -n 's/.*ratio p50=\([0-9.]*\).*/\1/p' | sort -n | sed -n 2p)
  p99=$(echo "$runs" | sed -n 's/.*ratio p50=[0-9.]* p99=\([0-9.]*\).*/\1/p' | sort -n | sed -n 2p)
else
  p50=$(echo "$runs" | sed -n 's/.*render_ns p50=\([0-9]*\).*/\1/p' | sort -n | sed -n 2p)
  p99=$(echo "$runs" | sed -n 's/.*render_ns p50=[0-9]* p99=\([0-9]*\).*/\1/p' | sort -n | sed -n 2p)
fi
echo "median of 3 ($mode): p50=$p50 p99=$p99"
base="$here/baseline-$class-$mode.txt"
if [ ! -f "$base" ]; then
  echo "no baseline for $class ($mode): record it as $(basename "$base") containing: p50=$p50 p99=$p99"
  exit 0
fi
b50=$(sed -n 's/.*p50=\([0-9.]*\).*/\1/p' "$base")
b99=$(sed -n 's/.*p99=\([0-9.]*\).*/\1/p' "$base")
awk -v a="$p50" -v b="$b50" -v c="$p99" -v d="$b99" 'BEGIN {
  bad = 0
  if (a > b * 1.10) { printf "p50 %s is more than 10%% above the baseline %s\n", a, b; bad = 1 }
  if (c > d * 1.10) { printf "p99 %s is more than 10%% above the baseline %s\n", c, d; bad = 1 }
  if (!bad) printf "within 10%% of the baseline (p50 %s, p99 %s)\n", b, d
  exit bad
}'
