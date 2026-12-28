#!/usr/bin/env bash
# Reproduce the published benchmarks. Only disposable image files are written.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p experiments/results
cargo build --release --bin strata-bench
BIN=target/release/strata-bench
IMG="${STRATA_BENCH_IMAGE:-/tmp/opencode/strata-bench-suite.img}"

"$BIN" suite --target mem --out experiments/results/bench-mem-suite.json
"$BIN" cache-compare --out experiments/results/bench-cache-compare.json
"$BIN" recovery --total-blocks 4096 --journal-blocks 64 --pending-txns 20 \
  --out experiments/results/bench-recovery.json
"$BIN" suite --target "file:$IMG" --iterations 64 --total-blocks 4096 \
  --out experiments/results/bench-file-suite.json
"$BIN" fragmentation --total-blocks 4096 --iterations 256 \
  --out experiments/results/bench-fragmentation.json
rm -f "$IMG"
python3 experiments/analyze.py
